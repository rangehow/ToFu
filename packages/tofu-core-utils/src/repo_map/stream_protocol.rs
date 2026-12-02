//! Pure protocol parsing, budget admission, discovery negotiation, selection
//! encoding, row validation, and scope-config validation for native streams.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use indexmap::IndexMap;
use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::repo_map::catalog::{is_catalog_code_path, is_generated, is_test_path};
use crate::repo_map::wire::PyStr;

const STREAM_FORMAT: &str = "tofu.repository-stream/v2";
const ALLOWED_GRAMMAR_ERRORS: &[&str] = &[
    "invalid_language",
    "grammar_unavailable",
    "grammar_abi",
    "parse_failed",
    "grammar_admission",
];

fn exact_bounded_pos_int(val: &Value, sys_maxsize: i64) -> Option<i64> {
    // Reject booleans, floats, strings, null, and out-of-range integers.
    let v = val.as_i64()?;
    if v > 0 && v < sys_maxsize {
        Some(v)
    } else {
        None
    }
}

pub fn source_read_minimum_val(max_source_bytes: i64, max_ref_bytes: i64) -> i64 {
    max_source_bytes.max(max_ref_bytes.saturating_mul(4).saturating_add(4))
}

pub fn op_source_read_minimum(payload: &Value) -> CoreUtilsResult<Value> {
    let max_source_bytes = payload
        .get("max_source_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(512 * 1024);
    let max_ref_bytes = payload
        .get("max_ref_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(64 * 1024);
    Ok(json!(source_read_minimum_val(
        max_source_bytes,
        max_ref_bytes
    )))
}

pub fn op_validate_stream_limits(payload: &Value) -> CoreUtilsResult<Value> {
    let sys_maxsize = payload
        .get("sys_maxsize")
        .and_then(Value::as_i64)
        .unwrap_or(i64::MAX);
    let max_source_bytes = payload
        .get("max_source_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(512 * 1024);
    let max_ref_bytes = payload
        .get("max_ref_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(64 * 1024);

    let keys = [
        "path_bytes",
        "request_bytes",
        "file_frame_bytes",
        "source_read_bytes",
    ];
    let mut vals = [0i64; 4];
    for (i, key) in keys.iter().enumerate() {
        let Some(v) = payload
            .get(*key)
            .and_then(|x| exact_bounded_pos_int(x, sys_maxsize))
        else {
            return Err(CoreUtilsError::value_error(
                "stream budgets must be positive bounded integers",
            ));
        };
        vals[i] = v;
    }

    let minimum = source_read_minimum_val(max_source_bytes, max_ref_bytes);
    if vals[3] < minimum {
        return Err(CoreUtilsError::value_error(
            "source budget cannot hold canonical source/reference limits",
        ));
    }

    Ok(json!(vals))
}

pub fn op_limits_from_launch_policy(payload: &Value) -> CoreUtilsResult<Value> {
    let is_mapping = payload
        .get("is_mapping")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sys_maxsize = payload
        .get("sys_maxsize")
        .and_then(Value::as_i64)
        .unwrap_or(i64::MAX);
    let max_source_bytes = payload
        .get("max_source_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(512 * 1024);
    let max_ref_bytes = payload
        .get("max_ref_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(64 * 1024);
    let minimum = source_read_minimum_val(max_source_bytes, max_ref_bytes);

    let capacity = if is_mapping {
        payload
            .get("capacity")
            .and_then(|x| exact_bounded_pos_int(x, sys_maxsize))
    } else {
        None
    };

    let Some(cap) = capacity else {
        return Err(CoreUtilsError::value_error(
            "native repository requires valid launch capacity for canonical source admission",
        ));
    };
    if cap < minimum {
        return Err(CoreUtilsError::value_error(
            "native repository requires valid launch capacity for canonical source admission",
        ));
    }

    Ok(json!([cap, cap, cap, minimum]))
}

pub fn op_build_discovery_fallback_plan(payload: &Value) -> CoreUtilsResult<Value> {
    let output_b64 = payload
        .get("output_b64")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("output_b64 must be a string"))?;
    let returncode = payload.get("returncode").and_then(Value::as_i64);
    let depth_limit = payload
        .get("depth_limit")
        .and_then(Value::as_i64)
        .unwrap_or(8);
    let file_limit = payload
        .get("file_limit")
        .and_then(Value::as_i64)
        .unwrap_or(100_000);
    let request_bytes = payload
        .get("request_bytes")
        .and_then(Value::as_u64)
        .ok_or_else(|| CoreUtilsError::value_error("request_bytes must be an integer"))?
        as usize;

    let plan = if matches!(returncode, Some(0 | 1)) {
        let raw = BASE64
            .decode(output_b64)
            .map_err(|e| CoreUtilsError::value_error(format!("invalid output_b64: {e}")))?;
        let paths: Vec<String> = raw
            .split(|&b| b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect();
        json!({
            "paths": paths,
            "ignored_directories": [],
            "depth_limit": depth_limit,
            "file_limit": file_limit,
        })
    } else {
        let mut ignored: Vec<String> = payload
            .get("ignore_dirs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        ignored.sort();
        ignored.dedup();
        json!({
            "paths": Value::Null,
            "ignored_directories": ignored,
            "depth_limit": depth_limit,
            "file_limit": file_limit,
        })
    };

    let encoded = serde_json::to_vec(&plan)
        .map_err(|e| CoreUtilsError::runtime_error(format!("encode fallback plan failed: {e}")))?;
    if encoded.len() > request_bytes {
        return Err(CoreUtilsError::value_error(
            "repository discovery plan exceeds caller request budget",
        ));
    }

    Ok(Value::String(BASE64.encode(encoded)))
}

pub fn op_stream_prepare_selection(payload: &Value) -> CoreUtilsResult<Value> {
    let raw_b64 = payload
        .get("raw_b64")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("raw_b64 must be a string"))?;
    let path_wire = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let focus_wire = payload.get("focus").and_then(Value::as_str).unwrap_or("");
    let include_refs = payload
        .get("include_refs")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let include_tests = payload
        .get("include_tests")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_source_bytes = payload
        .get("max_source_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(512 * 1024);
    let max_ref_bytes = payload
        .get("max_ref_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(64 * 1024);
    let request_bytes = payload
        .get("request_bytes")
        .and_then(Value::as_u64)
        .ok_or_else(|| CoreUtilsError::value_error("request_bytes must be an integer"))?
        as usize;

    let raw = BASE64
        .decode(raw_b64)
        .map_err(|e| CoreUtilsError::value_error(format!("invalid raw_b64: {e}")))?;

    if raw.is_empty() || !matches!(raw[0], 0..=2) {
        return Err(CoreUtilsError::value_error(
            "native discovery returned an invalid path codec",
        ));
    }
    let codec = raw[0];
    let rest = &raw[1..];
    if !rest.is_empty()
        && (!rest.ends_with(b"\0")
            || rest.starts_with(b"\0")
            || rest.windows(2).any(|w| w == b"\0\0"))
    {
        return Err(CoreUtilsError::value_error(
            "native discovery returned an invalid path frame",
        ));
    }

    let mut discovered: Vec<(PyStr, usize)> = if rest.is_empty() {
        Vec::new()
    } else {
        // Strip trailing NUL so split produces exact entry count.
        let trimmed = &rest[..rest.len() - 1];
        trimmed
            .split(|&b| b == 0)
            .enumerate()
            .map(|(index, entry)| {
                let name = if codec == 1 {
                    PyStr::from_os_bytes(entry)
                } else {
                    PyStr::from_utf8_replace(entry)
                };
                (name, index)
            })
            .collect()
    };

    // Git (codec 0) deduplicates decoded names keeping the last index (matching `dict(discovered)`).
    if codec == 0 {
        let mut dedup: IndexMap<PyStr, usize> = IndexMap::with_capacity(discovered.len());
        for (name, idx) in discovered {
            dedup.insert(name, idx);
        }
        discovered = dedup.into_iter().collect();
    }

    discovered.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, _) in &discovered {
        if name.is_posix_abs() || name.has_dotdot_segment() {
            return Err(CoreUtilsError::value_error(
                "native discovery returned a path outside its root",
            ));
        }
    }

    let path_str = PyStr::from_wire(path_wire)?;
    if !path_str.is_empty() {
        let (prefix, exact) = path_str.strip_slashes_prefix();
        discovered.retain(|(name, _)| name.starts_with(&prefix) || name == &exact);
    }

    let focus_str = PyStr::from_wire(focus_wire)?;
    if !focus_str.is_empty() {
        let needle = focus_str.to_lowercase();
        discovered.retain(|(name, _)| name.to_lowercase().contains_subseq(&needle));
    }

    let files: Vec<Value> = discovered
        .iter()
        .map(|(name, _)| Value::String(name.to_wire()))
        .collect();

    let mut selected_wire: Vec<Value> = Vec::new();
    let mut path_indexes: Vec<usize> = Vec::new();
    for (name, index) in &discovered {
        if is_catalog_code_path(name)
            && !is_generated(name)
            && (include_tests || !is_test_path(name))
        {
            selected_wire.push(json!([name.to_wire(), *index]));
            path_indexes.push(*index);
        }
    }

    let req_obj = json!({
        "format": STREAM_FORMAT,
        "path_indexes": path_indexes,
        "max_source_bytes": max_source_bytes,
        "max_reference_chars": max_ref_bytes,
        "include_refs": include_refs,
    });
    let req_bytes = serde_json::to_vec(&req_obj)
        .map_err(|e| CoreUtilsError::runtime_error(format!("encode selection failed: {e}")))?;
    if req_bytes.len() > request_bytes {
        return Err(CoreUtilsError::value_error(
            "native repository selection exceeds caller budget",
        ));
    }

    Ok(json!({
        "files": files,
        "selected": selected_wire,
        "payload_b64": BASE64.encode(req_bytes),
    }))
}

pub fn op_stream_validate_row(payload: &Value) -> CoreUtilsResult<Value> {
    let raw_b64 = payload
        .get("raw_b64")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("raw_b64 must be a string"))?;
    let expected_index = payload
        .get("expected_index")
        .and_then(Value::as_i64)
        .ok_or_else(|| CoreUtilsError::value_error("expected_index must be an integer"))?;
    let name_wire = payload
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("name must be a string"))?;
    let strict = payload
        .get("strict")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let raw = BASE64
        .decode(raw_b64)
        .map_err(|e| CoreUtilsError::value_error(format!("invalid raw_b64: {e}")))?;
    let row_val: Value = serde_json::from_slice(&raw)
        .map_err(|e| CoreUtilsError::value_error(format!("invalid native row JSON: {e}")))?;
    let Some(row) = row_val.as_object() else {
        return Err(CoreUtilsError::value_error(
            "native repository returned another file or malformed row",
        ));
    };

    if row.len() != 5
        || !row.contains_key("path_index")
        || !row.contains_key("text")
        || !row.contains_key("admitted")
        || !row.contains_key("tags")
        || !row.contains_key("grammar_error")
    {
        return Err(CoreUtilsError::value_error(
            "native repository returned another file or malformed row",
        ));
    }

    // Reject booleans, floats, and mismatched indices.
    let Some(path_index) = row["path_index"].as_i64() else {
        return Err(CoreUtilsError::value_error(
            "native repository returned another file or malformed row",
        ));
    };
    if path_index != expected_index {
        return Err(CoreUtilsError::value_error(
            "native repository returned another file or malformed row",
        ));
    }

    let Some(admitted) = row["admitted"].as_bool() else {
        return Err(CoreUtilsError::value_error(
            "native repository returned invalid source metadata",
        ));
    };
    let Some(tags_arr) = row["tags"].as_array() else {
        return Err(CoreUtilsError::value_error(
            "native repository returned invalid source metadata",
        ));
    };

    let text_val = &row["text"];
    let grammar_error_val = &row["grammar_error"];

    if text_val.is_null() {
        if !tags_arr.is_empty() || admitted || !grammar_error_val.is_null() {
            return Err(CoreUtilsError::value_error(
                "unreadable native source returned partial contents",
            ));
        }
        return Ok(json!({ "skip": true }));
    }

    let Some(text) = text_val.as_str() else {
        return Err(CoreUtilsError::value_error(
            "native repository returned invalid source text",
        ));
    };

    if !grammar_error_val.is_null() {
        let Some(err_str) = grammar_error_val.as_str() else {
            return Err(CoreUtilsError::value_error(
                "native repository returned invalid grammar failure",
            ));
        };
        if !admitted || !ALLOWED_GRAMMAR_ERRORS.contains(&err_str) {
            return Err(CoreUtilsError::value_error(
                "native repository returned invalid grammar failure",
            ));
        }
        if !tags_arr.is_empty() {
            return Err(CoreUtilsError::value_error(
                "native grammar error returned partial tags",
            ));
        }
        if strict || err_str == "grammar_admission" {
            return Err(CoreUtilsError::runtime_error(format!(
                "native extraction failed for an admitted file: {err_str}"
            )));
        }
    }

    let name = PyStr::from_wire(name_wire)?;
    if admitted && name.ends_with_ascii(".py") {
        if !tags_arr.is_empty() || !grammar_error_val.is_null() {
            return Err(CoreUtilsError::value_error(
                "native worker replaced canonical Python AST",
            ));
        }
        return Ok(json!({
            "skip": false,
            "text": text,
            "is_py": true,
            "tags": [],
            "extracted": false,
        }));
    }

    for tag_val in tags_arr {
        let Some(tag_obj) = tag_val.as_object() else {
            return Err(CoreUtilsError::value_error(
                "native worker returned malformed tag fields",
            ));
        };
        if tag_obj.len() != 5
            || !tag_obj.contains_key("name")
            || !tag_obj.contains_key("line")
            || !tag_obj.contains_key("kind")
            || !tag_obj.contains_key("signature")
            || !tag_obj.contains_key("indent")
        {
            return Err(CoreUtilsError::value_error(
                "native worker returned malformed tag fields",
            ));
        }
    }
    if !admitted && !tags_arr.is_empty() {
        return Err(CoreUtilsError::value_error(
            "native worker returned inadmissible tags",
        ));
    }

    let mut validated_tags = Vec::with_capacity(tags_arr.len());
    for tag_val in tags_arr {
        let tag_obj = tag_val.as_object().ok_or_else(|| {
            CoreUtilsError::value_error("native worker returned malformed tag fields")
        })?;
        let Some(line) = tag_obj["line"].as_i64() else {
            return Err(CoreUtilsError::value_error(
                "native worker returned invalid tag fields",
            ));
        };
        let Some(indent) = tag_obj["indent"].as_i64() else {
            return Err(CoreUtilsError::value_error(
                "native worker returned invalid tag fields",
            ));
        };
        let Some(kind) = tag_obj["kind"].as_str() else {
            return Err(CoreUtilsError::value_error(
                "native worker returned invalid tag fields",
            ));
        };
        let Some(tname) = tag_obj["name"].as_str() else {
            return Err(CoreUtilsError::value_error(
                "native worker returned invalid tag fields",
            ));
        };
        let Some(sig) = tag_obj["signature"].as_str() else {
            return Err(CoreUtilsError::value_error(
                "native worker returned invalid tag fields",
            ));
        };
        if line < 1 || indent < 0 || (kind != "def" && kind != "class") {
            return Err(CoreUtilsError::value_error(
                "native worker returned invalid tag fields",
            ));
        }
        validated_tags.push(json!({
            "name": tname,
            "line": line,
            "kind": kind,
            "signature": sig,
            "indent": indent,
        }));
    }

    Ok(json!({
        "skip": false,
        "text": text,
        "is_py": false,
        "tags": validated_tags,
        "extracted": admitted,
    }))
}

pub fn op_validate_owned_scope(payload: &Value) -> CoreUtilsResult<Value> {
    let strict_is_bool = payload
        .get("strict_is_bool")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !strict_is_bool {
        return Err(CoreUtilsError::value_error(
            "native repository grammar policy must be boolean",
        ));
    }
    let has_runtime = payload
        .get("has_runtime")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let runtime_valid_type = payload
        .get("runtime_valid_type")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_binary = payload
        .get("has_binary")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_runtime {
        let rb = payload.get("runtime_binary").unwrap_or(&Value::Null);
        let b = payload.get("binary").unwrap_or(&Value::Null);
        let rs = payload.get("runtime_sha256").unwrap_or(&Value::Null);
        let es = payload.get("expected_sha256").unwrap_or(&Value::Null);
        if !runtime_valid_type || rb != b || rs != es {
            return Err(CoreUtilsError::value_error(
                "native runtime image does not match the task artifact",
            ));
        }
    }
    if !has_binary && !has_runtime {
        return Err(CoreUtilsError::value_error(
            "native execution requires an artifact or runtime image",
        ));
    }
    Ok(Value::Bool(true))
}

pub fn op_validate_runtime_binding(payload: &Value) -> CoreUtilsResult<Value> {
    let session_matches = payload
        .get("session_matches")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !session_matches {
        return Err(CoreUtilsError::permission_error(
            "native repository scan requires its owned execution session",
        ));
    }
    let closed = payload
        .get("closed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if closed {
        return Err(CoreUtilsError::runtime_error(
            "native repository execution is closed",
        ));
    }
    let has_previous = payload
        .get("has_previous")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_previous {
        let previous_matches = payload
            .get("previous_matches")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !previous_matches {
            return Err(CoreUtilsError::permission_error(
                "native repository scanner belongs to another execution root or owner",
            ));
        }
        return Ok(json!({ "reuse": true }));
    }
    Ok(json!({ "reuse": false }))
}

pub fn op_stream_classify_eof(payload: &Value) -> CoreUtilsResult<Value> {
    let returncode = payload
        .get("returncode")
        .and_then(Value::as_i64)
        .ok_or_else(|| CoreUtilsError::value_error("returncode must be an integer"))?;
    let expired = payload
        .get("expired")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cancelled = payload
        .get("cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stage = payload
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("completion");
    let effective_expired = returncode == 3 || expired;
    if cancelled {
        Ok(json!({
            "kind": "cancelled",
            "message": "native stream ended after cancellation",
            "timed_out": effective_expired,
        }))
    } else if effective_expired {
        Ok(json!({
            "kind": "timeout",
            "message": "native stream ended after deadline",
        }))
    } else {
        Ok(json!({
            "kind": "failure",
            "status": returncode,
            "stage": stage,
        }))
    }
}

pub fn op_stream_frame_length(payload: &Value) -> CoreUtilsResult<Value> {
    let header_b64 = payload
        .get("header_b64")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("header_b64 must be a string"))?;
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .ok_or_else(|| CoreUtilsError::value_error("limit must be a non-negative integer"))?;
    let allow_fallback = payload
        .get("allow_fallback")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw = BASE64
        .decode(header_b64)
        .map_err(|e| CoreUtilsError::value_error(format!("invalid header_b64: {e}")))?;
    let header: [u8; 8] = raw.try_into().map_err(|_| {
        CoreUtilsError::value_error("native repository frame header must be 8 bytes")
    })?;
    let length = u64::from_le_bytes(header);
    if allow_fallback && length == u64::MAX {
        return Ok(Value::Null);
    }
    if length > limit {
        return Err(CoreUtilsError::value_error(
            "native repository frame exceeds caller budget",
        ));
    }
    Ok(json!(length))
}
