//! Model-only result projections: text framing, file-read projections,
//! native artifact page projections, and `execute_tools` receipt projections.
//!
//! Mirrors `lib/tools/result_projection_text.py`, `lib/tools/result_projection.py`,
//! `lib/tools/artifact_result_projection.py`, and `lib/tools/gateway_result_projection.py`.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::json_exact::{dump_python_json, parse_exact_json, ExactJson};

pub const FILE_READ_RESULT_ITEM_TYPE: &str = "file_read/v1";
const FILE_READ_SOURCE_PREVIEW_CHARS: usize = 8_192;
const FILE_READ_PATH_CHARS: usize = 384;
const FILE_READ_STATUSES: &[&str] = &["ok", "partial", "error", "skipped", "unknown"];

// ── Shared length-labelled text framing (`result_projection_text.py`) ────

pub fn text_section(field: &str, body: &str) -> String {
    format!("{field} (text; {} chars):\n{body}", body.chars().count())
}

fn has_disallowed_control_char(body: &str) -> bool {
    body.chars()
        .any(|c| (c as u32) < 32 && !matches!(c, '\t' | '\n' | '\r'))
}

pub fn compact_text_field_exact(
    entries: &[(String, ExactJson)],
    field: &str,
    original: Option<&str>,
) -> String {
    let owned_orig;
    let orig_str = match original {
        Some(s) => s,
        None => {
            owned_orig = ExactJson::Object(entries.to_vec()).dump_compact();
            &owned_orig
        }
    };
    let Some((_, ExactJson::String(body))) = entries.iter().find(|(k, _)| k == field) else {
        return orig_str.to_string();
    };
    if has_disallowed_control_char(body) {
        return orig_str.to_string();
    }
    if !body
        .chars()
        .any(|c| matches!(c, '"' | '\\' | '\t' | '\n' | '\r'))
    {
        return orig_str.to_string();
    }
    let metadata: Vec<(String, ExactJson)> = entries
        .iter()
        .filter(|(k, _)| k != field)
        .cloned()
        .collect();
    let candidate = format!(
        "{}\n{}",
        ExactJson::Object(metadata).dump_compact(),
        text_section(field, body)
    );
    if candidate.len() < orig_str.len() {
        candidate
    } else {
        orig_str.to_string()
    }
}

pub fn compact_text_field_value(
    value: &Map<String, Value>,
    field: &str,
    original: Option<&str>,
    sort_keys: bool,
) -> String {
    let owned_orig;
    let orig_str = match original {
        Some(s) => s,
        None => {
            owned_orig = dump_python_json(&Value::Object(value.clone()), false, sort_keys);
            &owned_orig
        }
    };
    let Some(Value::String(body)) = value.get(field) else {
        return orig_str.to_string();
    };
    if has_disallowed_control_char(body) {
        return orig_str.to_string();
    }
    if !body
        .chars()
        .any(|c| matches!(c, '"' | '\\' | '\t' | '\n' | '\r'))
    {
        return orig_str.to_string();
    }
    let mut metadata = Map::with_capacity(value.len());
    for (k, v) in value {
        if k != field {
            metadata.insert(k.clone(), v.clone());
        }
    }
    let candidate = format!(
        "{}\n{}",
        dump_python_json(&Value::Object(metadata), false, sort_keys),
        text_section(field, body)
    );
    if candidate.len() < orig_str.len() {
        candidate
    } else {
        orig_str.to_string()
    }
}

pub fn load_text_field(text: &str, field: &str) -> Option<Value> {
    let (metadata, tail) = text.split_once('\n')?;
    let (label, body) = tail.split_once('\n')?;
    let prefix = format!("{field} (text; ");
    let rest = label.strip_prefix(&prefix)?;
    let num_str = rest.strip_suffix(" chars):")?;
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let declared_len: usize = num_str.parse().ok()?;
    if declared_len != body.chars().count() {
        return None;
    }
    let parsed: Value = serde_json::from_str(metadata).ok()?;
    let mut obj = parsed.as_object()?.clone();
    if obj.contains_key(field) {
        return None;
    }
    obj.insert(field.to_string(), Value::String(body.to_string()));
    Some(Value::Object(obj))
}

// ── File-read result projection (`result_projection.py`) ─────────────────

fn clip_middle(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_string();
    }
    let head = ((limit.saturating_sub(1)) / 2).max(1);
    let tail_len = limit.saturating_sub(head + 1);
    let head_str: String = chars[..head].iter().collect();
    let tail_str: String = chars[chars.len() - tail_len..].iter().collect();
    format!("{head_str}\u{2026}{tail_str}")
}

fn read_status(text: &str) -> &'static str {
    let stripped = text.trim_start();
    if stripped.starts_with("Error:")
        || stripped.starts_with("File not found:")
        || stripped.starts_with("Error reading ")
        || stripped.starts_with("Path traversal blocked:")
        || stripped.starts_with("No project base path")
    {
        return "error";
    }
    let chars: Vec<char> = stripped.chars().collect();
    let head: String = chars.iter().take(512).collect();
    let tail_start = chars.len().saturating_sub(512);
    let tail: String = chars[tail_start..].iter().collect();
    let diagnostic = format!("{head}{tail}");
    for marker in [
        "batch budget exceeded",
        "[truncated",
        "… [truncated",
        "[DATA FILE — showing first",
        "[Binary file:",
    ] {
        if diagnostic.contains(marker) {
            return "partial";
        }
    }
    "ok"
}

fn value_as_opt_i64(v: Option<&Value>) -> Option<i64> {
    let val = v?;
    if val.is_null() {
        return None;
    }
    if let Some(i) = val.as_i64() {
        return Some(i);
    }
    if let Some(u) = val.as_u64() {
        return i64::try_from(u).ok();
    }
    if let Some(f) = val.as_f64() {
        if f.is_finite() {
            return Some(f as i64);
        }
    }
    if let Some(b) = val.as_bool() {
        return Some(i64::from(b));
    }
    if let Some(s) = val.as_str() {
        return s.trim().parse::<i64>().ok();
    }
    None
}

pub fn file_read_result_projection_item(
    index: i64,
    path: &str,
    result: &Value,
    start_line: Option<&Value>,
    end_line: Option<&Value>,
    status: Option<&str>,
) -> Value {
    let mut media = String::new();
    let text = if let Some(obj) = result.as_object() {
        let is_ss = obj
            .get("__screenshot__")
            .is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)));
        if is_ss {
            media = obj
                .get("format")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("image")
                .chars()
                .take(32)
                .collect();
            obj.get("_text_fallback")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Image loaded.")
                .to_string()
        } else {
            result.to_string()
        }
    } else if let Some(s) = result.as_str() {
        s.to_string()
    } else {
        result.to_string()
    };

    let mut effective_status = status
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| read_status(&text))
        .trim()
        .to_lowercase();
    if !FILE_READ_STATUSES.contains(&effective_status.as_str()) {
        effective_status = "unknown".to_string();
    }

    let char_count = text.chars().count();
    let preview: String = text.chars().take(FILE_READ_SOURCE_PREVIEW_CHARS).collect();
    let preview_truncated = char_count > FILE_READ_SOURCE_PREVIEW_CHARS;

    let mut requested_range = Map::new();
    if let Some(sl) = value_as_opt_i64(start_line) {
        requested_range.insert("startLine".into(), Value::Number(sl.into()));
    }
    if let Some(el) = value_as_opt_i64(end_line) {
        requested_range.insert("endLine".into(), Value::Number(el.into()));
    }

    let mut item = Map::new();
    item.insert(
        "type".into(),
        Value::String(FILE_READ_RESULT_ITEM_TYPE.into()),
    );
    item.insert("index".into(), Value::Number(index.max(1).into()));
    item.insert(
        "path".into(),
        Value::String(clip_middle(path, FILE_READ_PATH_CHARS)),
    );
    item.insert("status".into(), Value::String(effective_status));
    item.insert("rawBytes".into(), Value::Number(text.len().into()));
    item.insert("preview".into(), Value::String(preview));
    item.insert("previewTruncated".into(), Value::Bool(preview_truncated));
    if !requested_range.is_empty() {
        item.insert("requestedRange".into(), Value::Object(requested_range));
    }
    if !media.is_empty() {
        item.insert("media".into(), Value::String(media));
    }
    Value::Object(item)
}

fn requested_file_specs(tool_arguments: Option<&Map<String, Value>>) -> Vec<Map<String, Value>> {
    let Some(args) = tool_arguments else {
        return Vec::new();
    };
    let reads: Vec<Value> = match args.get("reads") {
        None | Some(Value::Null) if args.get("path").is_some_and(|v| !v.is_null()) => {
            vec![Value::Object(args.clone())]
        }
        Some(Value::Array(arr)) => arr.clone(),
        _ => return Vec::new(),
    };
    let mut requested = Vec::new();
    for (idx, raw) in reads.into_iter().enumerate() {
        let index = (idx + 1) as i64;
        if let Some(obj) = raw.as_object() {
            if obj.get("path").is_some_and(|v| !v.is_null()) {
                let mut spec = Map::new();
                spec.insert("index".into(), Value::Number(index.into()));
                spec.insert(
                    "path".into(),
                    Value::String(
                        obj.get("path")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    ),
                );
                if let Some(sl) = obj.get("start_line") {
                    spec.insert("start_line".into(), sl.clone());
                }
                if let Some(el) = obj.get("end_line") {
                    spec.insert("end_line".into(), el.clone());
                }
                requested.push(spec);
            }
        } else if let Some(s) = raw.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                let mut spec = Map::new();
                spec.insert("index".into(), Value::Number(index.into()));
                spec.insert("path".into(), Value::String(trimmed.to_string()));
                requested.push(spec);
            }
        }
    }
    requested
}

pub fn normalize_file_read_projection_items(
    raw_items: Option<&[Value]>,
    tool_arguments: Option<&Map<String, Value>>,
) -> Vec<Value> {
    let mut normalized: Vec<Value> = Vec::new();
    if let Some(items) = raw_items {
        for (pos, raw) in items.iter().enumerate() {
            let Some(obj) = raw.as_object() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) != Some(FILE_READ_RESULT_ITEM_TYPE) {
                continue;
            }
            let idx = value_as_opt_i64(obj.get("index"))
                .filter(|&i| i != 0)
                .unwrap_or((pos + 1) as i64);
            let path = obj
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("?");
            let preview_str = obj.get("preview").and_then(Value::as_str).unwrap_or("");
            let req_range = obj.get("requestedRange").and_then(Value::as_object);
            let sl = req_range.and_then(|r| r.get("startLine"));
            let el = req_range.and_then(|r| r.get("endLine"));
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");

            let mut item = file_read_result_projection_item(
                idx,
                path,
                &Value::String(preview_str.to_string()),
                sl,
                el,
                Some(status),
            );
            if let Some(im) = item.as_object_mut() {
                if let Some(rb) = value_as_opt_i64(obj.get("rawBytes")) {
                    im.insert("rawBytes".into(), Value::Number(rb.max(0).into()));
                }
                let orig_trunc = obj
                    .get("previewTruncated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let item_trunc = im
                    .get("previewTruncated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                im.insert(
                    "previewTruncated".into(),
                    Value::Bool(orig_trunc || item_trunc),
                );
                if let Some(media) = obj
                    .get("media")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    im.insert(
                        "media".into(),
                        Value::String(media.chars().take(32).collect()),
                    );
                }
            }
            normalized.push(item);
        }
    }

    let requested = requested_file_specs(tool_arguments);
    let mut represented_indices: HashSet<i64> = normalized
        .iter()
        .map(|item| value_as_opt_i64(item.get("index")).unwrap_or(0))
        .collect();
    for spec in requested {
        let index = value_as_opt_i64(spec.get("index")).unwrap_or(0);
        if represented_indices.contains(&index) {
            continue;
        }
        let path = spec.get("path").and_then(Value::as_str).unwrap_or("");
        normalized.push(file_read_result_projection_item(
            index,
            &clip_middle(path, FILE_READ_PATH_CHARS),
            &Value::String(
                "No independently attributable preview was emitted for this requested file."
                    .to_string(),
            ),
            spec.get("start_line"),
            spec.get("end_line"),
            Some("unknown"),
        ));
        represented_indices.insert(index);
    }

    normalized.sort_by_key(|item| value_as_opt_i64(item.get("index")).unwrap_or(0));
    for (idx, item) in normalized.iter_mut().enumerate() {
        if let Some(im) = item.as_object_mut() {
            im.insert("index".into(), Value::Number(((idx + 1) as i64).into()));
        }
    }
    normalized
}

pub fn is_file_read_projection(items: &[Value]) -> bool {
    !items.is_empty()
        && items.iter().all(|item| {
            item.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some(FILE_READ_RESULT_ITEM_TYPE)
        })
}

// ── Artifact Result Projection (`artifact_result_projection.py`) ─────────

fn is_artifact_error(value: &ExactJson) -> bool {
    value.get("status").and_then(ExactJson::as_str) == Some("error")
        && value
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(ExactJson::as_str)
            .is_some()
}

fn is_artifact_page(name: &str, value: &ExactJson) -> bool {
    let Some(_) = value.as_object() else {
        return false;
    };
    if value.get("status").and_then(ExactJson::as_str) != Some("ok") {
        return false;
    }
    if value
        .get("artifactRef")
        .and_then(ExactJson::as_str)
        .is_none()
    {
        return false;
    }
    let cov_ok = matches!(
        value.get("coverage").and_then(ExactJson::as_str),
        Some("complete" | "incomplete" | "unavailable")
    );
    if !cov_ok
        || value
            .get("truncated")
            .and_then(ExactJson::as_bool)
            .is_none()
    {
        return false;
    }
    if let Some(nc) = value.get("nextCursor") {
        if !matches!(nc, ExactJson::Null | ExactJson::String(_)) {
            return false;
        }
    }
    if name == "read_tool_artifact" {
        if value.get("content").and_then(ExactJson::as_str).is_none() {
            return false;
        }
        if !value
            .get("offset")
            .is_some_and(ExactJson::is_nonneg_int_token)
        {
            return false;
        }
        if let Some(prov) = value.get("provenance") {
            let Some(rows) = prov.as_array() else {
                return false;
            };
            return rows
                .iter()
                .all(|r| r.get("artifactRef").and_then(ExactJson::as_str).is_some());
        }
        return true;
    }
    if value.get("query").and_then(ExactJson::as_str).is_none() {
        return false;
    }
    let Some(items) = value.get("items").and_then(ExactJson::as_array) else {
        return false;
    };
    items.iter().all(|m| {
        m.get("offset").is_some_and(ExactJson::is_nonneg_int_token)
            && m.get("text").and_then(ExactJson::as_str).is_some()
            && m.get("artifactRef").and_then(ExactJson::as_str).is_some()
    })
}

fn exact_entries_eq_unordered(a: &[(String, ExactJson)], b: &[(String, ExactJson)]) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|(k, v)| b.iter().any(|(bk, bv)| bk == k && bv == v))
}

fn compact_artifact_matches(matches: &[ExactJson]) -> Vec<ExactJson> {
    let allowed: &[&str] = &["offset", "text", "artifactRef", "path"];
    let mut result: Vec<ExactJson> = Vec::new();
    let mut previous: Option<Vec<(String, ExactJson)>> = None;

    for m in matches {
        let Some(entries) = m.as_object() else {
            result.push(m.clone());
            previous = None;
            continue;
        };
        let path_ok = match m.get("path") {
            None => true,
            Some(ExactJson::Array(parts)) => parts.iter().all(|p| p.as_str().is_some()),
            _ => false,
        };
        let known = entries.iter().all(|(k, _)| allowed.contains(&k.as_str())) && path_ok;
        let shared: Option<Vec<(String, ExactJson)>> = if known {
            Some(
                entries
                    .iter()
                    .filter(|(k, _)| k != "offset")
                    .cloned()
                    .collect(),
            )
        } else {
            None
        };

        if let (Some(ref sh), Some(ref prev)) = (&shared, &previous) {
            if exact_entries_eq_unordered(sh, prev) {
                let offset_val = m.get("offset").cloned().unwrap_or(ExactJson::Null);
                let last = result.last_mut().unwrap();
                let has_offsets = last.contains_key("offsets");
                if !has_offsets {
                    let first_offset = last.get("offset").cloned().unwrap_or(ExactJson::Null);
                    let mut grouped = sh.clone();
                    grouped.push((
                        "offsets".to_string(),
                        ExactJson::Array(vec![first_offset, offset_val]),
                    ));
                    *last = ExactJson::Object(grouped);
                } else if let Some(last_entries) = last.as_object_mut() {
                    if let Some((_, ExactJson::Array(arr))) =
                        last_entries.iter_mut().find(|(k, _)| k == "offsets")
                    {
                        arr.push(offset_val);
                    }
                }
                previous = shared;
                continue;
            }
        }
        result.push(m.clone());
        previous = shared;
    }
    result
}

fn compact_artifact_references(
    name: &str,
    key: &str,
    value: ExactJson,
    parent_ref: &str,
) -> ExactJson {
    let allowed: &[&str] = match (name, key) {
        ("read_tool_artifact", "provenance") => &["artifactRef", "path", "segment", "start", "end"],
        ("search_tool_artifact", "items") => &["artifactRef", "path", "offset", "offsets", "text"],
        _ => return value,
    };
    if parent_ref.is_empty() {
        return value;
    }
    let ExactJson::Array(rows) = value else {
        return value;
    };
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let omit_ref = if let Some(entries) = row.as_object() {
            let base_ok = row.get("artifactRef").and_then(ExactJson::as_str) == Some(parent_ref)
                && entries.iter().all(|(k, _)| allowed.contains(&k.as_str()));
            if !base_ok {
                false
            } else if key == "provenance" {
                row.get("path").and_then(ExactJson::as_array).is_some()
                    && row
                        .get("segment")
                        .and_then(ExactJson::as_array)
                        .is_some_and(|seg| seg.iter().all(ExactJson::is_nonneg_int_token))
                    && row.get("start").is_some_and(ExactJson::is_nonneg_int_token)
                    && row.get("end").is_some_and(ExactJson::is_nonneg_int_token)
            } else {
                let path_ok = match row.get("path") {
                    None => true,
                    Some(ExactJson::Array(parts)) => parts.iter().all(|p| p.as_str().is_some()),
                    _ => false,
                };
                let text_ok = row.get("text").and_then(ExactJson::as_str).is_some();
                let single_off = row
                    .get("offset")
                    .is_some_and(ExactJson::is_nonneg_int_token)
                    && !row.contains_key("offsets");
                let multi_off = !row.contains_key("offset")
                    && row
                        .get("offsets")
                        .and_then(ExactJson::as_array)
                        .is_some_and(|arr| {
                            !arr.is_empty() && arr.iter().all(ExactJson::is_nonneg_int_token)
                        });
                text_ok && path_ok && (single_off || multi_off)
            }
        } else {
            false
        };
        if omit_ref {
            if let ExactJson::Object(entries) = row {
                let filtered: Vec<(String, ExactJson)> = entries
                    .into_iter()
                    .filter(|(k, _)| k != "artifactRef")
                    .collect();
                result.push(ExactJson::Object(filtered));
            }
        } else {
            result.push(row);
        }
    }
    ExactJson::Array(result)
}

fn compact_artifact_page(name: &str, value: &ExactJson) -> ExactJson {
    let entries = value.as_object().unwrap();
    let complete_view = match value.get("outputTruncated") {
        None => true,
        Some(ExactJson::Bool(b)) => !b,
        _ => false,
    };
    let partial = value.get("truncated") == Some(&ExactJson::Bool(true))
        || value.get("outputTruncated") == Some(&ExactJson::Bool(true));
    let parent_ref = value
        .get("artifactRef")
        .and_then(ExactJson::as_str)
        .unwrap_or("");

    let mut out: Vec<(String, ExactJson)> = Vec::with_capacity(entries.len());
    for (key, item) in entries {
        if key == "resumeCursor" && complete_view {
            if let Some(s) = item.as_str() {
                if s.starts_with("trq1.") || s.starts_with("trq2.") || s.starts_with("trq3.") {
                    continue;
                }
            }
        }
        if !partial {
            let is_default = match (key.as_str(), item) {
                ("nextCursor", ExactJson::Null) => true,
                ("truncated", ExactJson::Bool(false)) => true,
                ("outputTruncated", ExactJson::Bool(false)) => true,
                ("unavailable", ExactJson::Array(arr)) if arr.is_empty() => true,
                _ => false,
            };
            if is_default {
                continue;
            }
        }
        let projected = if name == "search_tool_artifact" && key == "items" {
            match item.as_array() {
                Some(arr) => ExactJson::Array(compact_artifact_matches(arr)),
                None => item.clone(),
            }
        } else {
            item.clone()
        };
        let compacted = compact_artifact_references(name, key, projected, parent_ref);
        out.push((key.clone(), compacted));
    }
    ExactJson::Object(out)
}

fn read_page_text(value: &ExactJson, original: Option<&str>) -> String {
    if value.get("status").and_then(ExactJson::as_str) != Some("ok") {
        return match original {
            Some(s) => s.to_string(),
            None => value.dump_compact(),
        };
    }
    let Some(entries) = value.as_object() else {
        return value.dump_compact();
    };
    compact_text_field_exact(entries, "content", original)
}

fn render_artifact(name: &str, value: &ExactJson, batch: bool) -> String {
    let original = value.dump_compact();
    if name != "read_tool_artifact" {
        return original;
    }
    if !batch {
        return read_page_text(value, Some(&original));
    }
    let Some(entries) = value.as_object() else {
        return original;
    };
    let top: Vec<(String, ExactJson)> = entries
        .iter()
        .filter(|(k, _)| k != "items")
        .cloned()
        .collect();
    let mut lines = vec![ExactJson::Object(top).dump_compact()];
    if let Some(pages) = value.get("items").and_then(ExactJson::as_array) {
        for (index, page) in pages.iter().enumerate() {
            lines.push(format!("\n## items[{index}]"));
            lines.push(read_page_text(page, None));
        }
    }
    let candidate = lines.join("\n");
    if candidate.len() < original.len() {
        candidate
    } else {
        original
    }
}

pub fn project_artifact_result(tool_name: &str, text: &str) -> Option<String> {
    if tool_name != "read_tool_artifact" && tool_name != "search_tool_artifact" {
        return None;
    }
    let value = parse_exact_json(text).ok()?;
    if is_artifact_page(tool_name, &value) {
        return Some(render_artifact(
            tool_name,
            &compact_artifact_page(tool_name, &value),
            false,
        ));
    }
    let entries = value.as_object()?;
    if !matches!(
        value.get("status").and_then(ExactJson::as_str),
        Some("ok" | "partial_failure")
    ) || value.contains_key("contractVersion")
    {
        return None;
    }
    let pages = value.get("items").and_then(ExactJson::as_array)?;
    if pages.is_empty()
        || !pages.iter().all(|page| {
            page.as_object().is_some()
                && page
                    .get("index")
                    .is_some_and(ExactJson::is_nonneg_int_token)
                && (is_artifact_page(tool_name, page) || is_artifact_error(page))
        })
    {
        return None;
    }
    let projected_pages: Vec<ExactJson> = pages
        .iter()
        .map(|page| {
            if is_artifact_page(tool_name, page) {
                compact_artifact_page(tool_name, page)
            } else {
                page.clone()
            }
        })
        .collect();
    let mut out_entries: Vec<(String, ExactJson)> = Vec::with_capacity(entries.len());
    for (k, v) in entries {
        if k == "items" {
            out_entries.push((k.clone(), ExactJson::Array(projected_pages.clone())));
        } else {
            out_entries.push((k.clone(), v.clone()));
        }
    }
    Some(render_artifact(
        tool_name,
        &ExactJson::Object(out_entries),
        true,
    ))
}

// ── Gateway Result Projection (`gateway_result_projection.py`) ───────────

const CHILD_CONTROLS: &[&str] = &[
    "duration",
    "source",
    "raw_output_bytes",
    "output_bytes",
    "canonical",
    "resultId",
];

const MEDIA_KEYS: &[&str] = &[
    "__screenshot__",
    "image_url",
    "imageData",
    "audio",
    "video",
    "media",
    "mediaBlocks",
    "contentBlocks",
    "modelBlocks",
];

const MEDIA_TYPES: &[&str] = &[
    "image",
    "image_url",
    "input_image",
    "audio",
    "input_audio",
    "video",
    "resource",
    "resource_link",
];

fn has_media_exact(value: &ExactJson) -> bool {
    match value {
        ExactJson::Object(entries) => {
            for (k, v) in entries {
                if MEDIA_KEYS.contains(&k.as_str()) {
                    return true;
                }
                if k == "type" && v.as_str().is_some_and(|t| MEDIA_TYPES.contains(&t)) {
                    return true;
                }
                if has_media_exact(v) {
                    return true;
                }
            }
            false
        }
        ExactJson::Array(items) => items.iter().any(has_media_exact),
        _ => false,
    }
}

fn is_default_not_required_approval(val: &ExactJson) -> bool {
    let Some(entries) = val.as_object() else {
        return false;
    };
    entries.len() == 2
        && val.get("required") == Some(&ExactJson::Bool(false))
        && val.get("status").and_then(ExactJson::as_str) == Some("not_required")
}

pub fn project_gateway_result(tool_name: &str, text: &str) -> Option<String> {
    if tool_name != "execute_tools" {
        return None;
    }
    let value = parse_exact_json(text).ok()?;
    let entries = value.as_object()?;
    if value.get("status").and_then(ExactJson::as_str).is_none()
        || value.get("results").and_then(ExactJson::as_array).is_none()
        || value
            .get("warnings")
            .and_then(ExactJson::as_array)
            .is_none()
        || value.contains_key("contractVersion")
        || has_media_exact(&value)
    {
        return None;
    }
    let children = value.get("results").and_then(ExactJson::as_array)?;
    let all_children_valid = children.iter().all(|c| {
        c.as_object().is_some()
            && c.get("name").and_then(ExactJson::as_str).is_some()
            && c.get("call_id").and_then(ExactJson::as_str).is_some()
            && c.get("status").and_then(ExactJson::as_str).is_some()
    });
    if !all_children_valid {
        return None;
    }
    let top_entries: Vec<(String, ExactJson)> = entries
        .iter()
        .filter(|(k, _)| k != "results")
        .cloned()
        .collect();
    let mut lines: Vec<String> = vec![ExactJson::Object(top_entries).dump_compact()];
    if children.is_empty() {
        lines.push("results: []".to_string());
    }
    for (index, child) in children.iter().enumerate() {
        let child_entries = child.as_object().unwrap();
        let output_truncated_truthy = match child.get("output_truncated") {
            None | Some(ExactJson::Null) | Some(ExactJson::Bool(false)) => false,
            Some(ExactJson::String(s)) => !s.is_empty(),
            Some(ExactJson::Number(n)) => n != "0",
            Some(ExactJson::Array(a)) => !a.is_empty(),
            Some(ExactJson::Object(o)) => !o.is_empty(),
            Some(ExactJson::Bool(true)) => true,
        };
        let mut metadata: Vec<(String, ExactJson)> = Vec::new();
        let mut bodies: Vec<(&str, &str)> = Vec::new();
        for (key, item) in child_entries {
            if CHILD_CONTROLS.contains(&key.as_str())
                && (key != "resultId" || !output_truncated_truthy)
            {
                continue;
            }
            if key == "approval" && is_default_not_required_approval(item) {
                continue;
            }
            if (key == "output" || key == "error") && item.as_str().is_some() {
                bodies.push((key.as_str(), item.as_str().unwrap()));
            } else {
                metadata.push((key.clone(), item.clone()));
            }
        }
        lines.push(format!("\n## results[{index}]"));
        lines.push(ExactJson::Object(metadata).dump_compact());
        for (key, body) in bodies {
            lines.push(text_section(key, body));
        }
    }
    Some(lines.join("\n"))
}

fn body_label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(output|error) \(text; ([0-9]+) chars\):$").expect("valid regex")
    })
}

/// Returns compact JSON string of the parsed children array (preserving exact numbers!),
/// or `None` if `text` is not a recognized canonical/projected `execute_tools` receipt.
pub fn gateway_result_children_json(text: &str) -> Option<String> {
    if let Ok(value) = parse_exact_json(text) {
        if let Some(ExactJson::Array(results)) = value.get("results") {
            if results.iter().all(|c| c.as_object().is_some()) {
                return Some(ExactJson::Array(results.clone()).dump_compact());
            }
        }
        return None;
    }
    let (head, mut rest) = text.split_once('\n')?;
    let top = parse_exact_json(head).ok()?;
    if top.as_object().is_none() || top.contains_key("results") {
        return None;
    }
    if rest == "results: []" {
        return Some("[]".to_string());
    }
    let mut children: Vec<ExactJson> = Vec::new();
    while !rest.is_empty() {
        let heading = format!("\n## results[{}]\n", children.len());
        rest = rest.strip_prefix(&heading)?;
        let (line, mut has_newline, after_line) = match rest.split_once('\n') {
            Some((l, r)) => (l, true, r),
            None => (rest, false, ""),
        };
        rest = after_line;
        let mut child = parse_exact_json(line).ok()?;
        child.as_object()?;
        while has_newline && !rest.is_empty() && !rest.starts_with("\n## results[") {
            let (label, tail) = rest.split_once('\n')?;
            let caps = body_label_re().captures(label)?;
            let field = caps[1].to_string();
            let size: usize = caps[2].parse().ok()?;
            // Consume `size` Unicode scalar values
            let byte_end = if size == 0 {
                0
            } else {
                match tail.char_indices().nth(size) {
                    Some((idx, _)) => idx,
                    None => {
                        if tail.chars().count() == size {
                            tail.len()
                        } else {
                            return None;
                        }
                    }
                }
            };
            let body_slice = &tail[..byte_end];
            if let Some(entries) = child.as_object_mut() {
                if let Some(existing) = entries.iter_mut().find(|(k, _)| k == &field) {
                    existing.1 = ExactJson::String(body_slice.to_string());
                } else {
                    entries.push((field, ExactJson::String(body_slice.to_string())));
                }
            }
            rest = &tail[byte_end..];
            if rest.starts_with('\n') && !rest.starts_with("\n## results[") {
                rest = &rest[1..];
                has_newline = true;
            } else if !rest.is_empty() && !rest.starts_with("\n## results[") {
                return None;
            } else {
                has_newline = false;
            }
        }
        children.push(child);
    }
    Some(ExactJson::Array(children).dump_compact())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_framing_roundtrip() {
        let mut map = Map::new();
        map.insert("status".into(), json!("ok"));
        map.insert(
            "content".into(),
            json!("line1\nline2\n\"quoted\"\nline4\nline5\n\"more\"\nline7\nline8\n\"and\"\nline10\n\"end\"\n"),
        );
        let framed = compact_text_field_value(&map, "content", None, false);
        assert!(framed.contains("content (text;"));
        let loaded = load_text_field(&framed, "content").unwrap();
        assert_eq!(loaded["content"], map["content"]);
    }

    #[test]
    fn gateway_projection_roundtrips_children() {
        let receipt = r#"{"status":"ok","warnings":[],"results":[{"name":"read_files","call_id":"c1","status":"done","duration":12,"output":"a\nb\nc"}]}"#;
        let projected = project_gateway_result("execute_tools", receipt).unwrap();
        assert!(projected.contains("## results[0]"));
        assert!(!projected.contains("duration"));
        let parsed = gateway_result_children_json(&projected).unwrap();
        let arr: Value = serde_json::from_str(&parsed).unwrap();
        assert_eq!(arr[0]["output"], "a\nb\nc");
    }
}
