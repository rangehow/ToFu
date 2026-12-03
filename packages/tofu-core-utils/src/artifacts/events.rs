//! SSE lifecycle event payload field shaping for chat artifacts.

use serde_json::{json, Map, Value};

use crate::error::CoreUtilsResult;

fn str_or_empty(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").to_owned()
}

fn int_or(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn bool_or(v: Option<&Value>, default: bool) -> bool {
    match v {
        None => default,
        Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|i| i != 0)
            .or_else(|| n.as_f64().map(|f| f != 0.0))
            .unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

pub fn op_event_fields(payload: &Value) -> CoreUtilsResult<Value> {
    let empty = Map::new();
    let meta = payload
        .get("artifact_meta")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let aid = str_or_empty(meta.get("id"));
    let fmt = str_or_empty(meta.get("format"));
    let url = if aid.is_empty() {
        String::new()
    } else if fmt == "file" {
        format!("/api/artifacts/{aid}/download")
    } else {
        format!("/api/artifacts/{aid}/raw")
    };
    let source_ref = meta
        .get("source_ref")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));

    Ok(json!({
        "id": aid,
        "conv_id": str_or_empty(meta.get("conv_id")),
        "task_id": str_or_empty(meta.get("task_id")),
        "msg_id": str_or_empty(meta.get("msg_id")),
        "source": str_or_empty(meta.get("source")),
        "source_ref": source_ref,
        "format": fmt,
        "title": str_or_empty(meta.get("title")),
        "size_bytes": int_or(meta.get("size_bytes"), 0),
        "version": int_or(meta.get("version"), 1),
        "parent_id": str_or_empty(meta.get("parent_id")),
        "pinned": bool_or(meta.get("pinned"), false),
        "created_at": int_or(meta.get("created_at"), 0),
        "url": url,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_raw_and_download_urls_without_content() {
        let raw = op_event_fields(&json!({
            "artifact_meta": {
                "id": "abc-1",
                "format": "markdown",
                "size_bytes": 42,
                "content": "secret body"
            }
        }))
        .unwrap();
        assert_eq!(raw["url"], "/api/artifacts/abc-1/raw");
        assert_eq!(raw["size_bytes"], 42);
        assert_eq!(raw["version"], 1);
        assert!(raw.get("content").is_none());

        let dl = op_event_fields(&json!({
            "artifact_meta": {
                "id": "file-1",
                "format": "file"
            }
        }))
        .unwrap();
        assert_eq!(dl["url"], "/api/artifacts/file-1/download");
    }
}
