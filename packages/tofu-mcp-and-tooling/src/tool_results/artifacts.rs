//! Tool result artifact slugging, manifest validation, continuation metadata, and spool cleanup.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::{RpcError, RpcResult};

const ALIAS_SLUG_MAX: usize = 24;
const SPOOL_FILE_PREFIX: &str = "tofu-tool-result-";
const SPOOL_FILE_SUFFIX: &str = ".spool";

fn value_to_str(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

pub fn origin_key(artifact_ref: &str) -> String {
    let trimmed = artifact_ref.trim();
    trimmed
        .strip_prefix("tool-result:")
        .unwrap_or(trimmed)
        .to_owned()
}

pub fn alias_slug(tool_name: &str, display: &str) -> String {
    for raw in [display, tool_name] {
        let lower = raw.to_ascii_lowercase();
        let mut slug = String::new();
        let mut prev_dash = true;
        for ch in lower.chars() {
            if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
                slug.push(ch);
                prev_dash = false;
            } else if !prev_dash {
                slug.push('-');
                prev_dash = true;
            }
        }
        let trimmed = slug.trim_matches('-');
        let capped: String = trimmed.chars().take(ALIAS_SLUG_MAX).collect();
        let final_slug = capped.trim_matches('-');
        if !final_slug.is_empty() {
            return final_slug.to_owned();
        }
    }
    "result".to_owned()
}

pub fn validate_digest_ref(artifact_ref: &str) -> RpcResult<String> {
    let digest = artifact_ref
        .strip_prefix("tool-result:")
        .unwrap_or(artifact_ref);
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(RpcError::storage_error(
            "database_protocol_error",
            "Invalid tool artifact ref",
        ));
    }
    Ok(digest.to_owned())
}

fn search_queries(fn_args: &Value) -> Vec<String> {
    let Some(args) = fn_args.as_object() else {
        return Vec::new();
    };
    let mut raw: Vec<&str> = Vec::new();
    if let Some(top) = args.get("query").and_then(Value::as_str) {
        raw.push(top);
    }
    if let Some(searches) = args.get("searches").and_then(Value::as_array) {
        for item in searches {
            if let Some(q) = item
                .as_object()
                .and_then(|o| o.get("query"))
                .and_then(Value::as_str)
            {
                raw.push(q);
            }
        }
    }
    let mut queries: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for val in raw {
        let normalized = val.split_whitespace().collect::<Vec<_>>().join(" ");
        if !normalized.is_empty() && seen.insert(normalized.clone()) {
            queries.push(normalized);
        }
    }
    queries
}

fn continuation_origin_meta(
    fn_name: &str,
    fn_args: &Value,
    provenance: &Value,
) -> Option<Map<String, Value>> {
    let prov = provenance.as_object()?;
    let mut source = prov
        .get("display")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .map(value_to_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if source.is_empty() {
        source = prov
            .get("toolName")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .map(value_to_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
    }
    if source.chars().count() > 96 {
        let prefix: String = source.chars().take(95).collect();
        source = format!("{}…", prefix.trim_end());
    }
    let llm_round = prov
        .get("llmRound")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
    let mut meta = Map::new();
    meta.insert(
        "kind".to_owned(),
        Value::String(if fn_name == "read_tool_artifact" {
            "read".to_owned()
        } else {
            "search".to_owned()
        }),
    );
    meta.insert(
        "sourceRound".to_owned(),
        llm_round.map(|r| json!(r + 1)).unwrap_or(Value::Null),
    );
    meta.insert("source".to_owned(), Value::String(source));
    if let Some(tcid) = prov.get("toolCallId").filter(|v| match v {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        Value::Bool(b) => *b,
        _ => true,
    }) {
        meta.insert(
            "sourceToolCallId".to_owned(),
            Value::String(value_to_str(tcid)),
        );
    }
    if fn_name == "search_tool_artifact" {
        let queries = search_queries(fn_args);
        if !queries.is_empty() {
            meta.insert("query".to_owned(), Value::String(queries[0].clone()));
            meta.insert(
                "queries".to_owned(),
                Value::Array(queries.into_iter().map(Value::String).collect()),
            );
        }
    }
    Some(meta)
}

fn continuation_display_label(fn_name: &str, fn_args: &Value, provenance: &Value) -> String {
    let meta = continuation_origin_meta(fn_name, fn_args, provenance).unwrap_or_default();
    let mut label = if fn_name == "read_tool_artifact" {
        "Read compacted result".to_owned()
    } else {
        "Search compacted result".to_owned()
    };
    if let Some(sr) = meta.get("sourceRound").and_then(Value::as_i64) {
        label.push_str(&format!(" of R{sr}"));
    }
    if let Some(src) = meta
        .get("source")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        label.push_str(&format!(" · {src}"));
    }
    if fn_name == "search_tool_artifact" {
        if let Some(queries) = meta.get("queries").and_then(Value::as_array) {
            if !queries.is_empty() {
                let shown: Vec<String> = queries
                    .iter()
                    .take(3)
                    .filter_map(Value::as_str)
                    .map(|q| {
                        if q.chars().count() <= 48 {
                            q.to_owned()
                        } else {
                            let p: String = q.chars().take(47).collect();
                            format!("{}…", p.trim_end())
                        }
                    })
                    .collect();
                label.push_str(": ");
                label.push_str(&shown.join(" · "));
                if queries.len() > 3 {
                    label.push_str(&format!(" · +{}", queries.len() - 3));
                }
            }
        }
    }
    label
}

fn format_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    let len = s.len();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn op_origin_key(payload: &Value) -> RpcResult<Value> {
    let raw = payload
        .get("artifact_ref")
        .map(value_to_str)
        .unwrap_or_default();
    Ok(Value::String(origin_key(&raw)))
}

pub fn op_alias_slug(payload: &Value) -> RpcResult<Value> {
    let tn = payload
        .get("tool_name")
        .map(value_to_str)
        .unwrap_or_default();
    let disp = payload.get("display").map(value_to_str).unwrap_or_default();
    Ok(Value::String(alias_slug(&tn, &disp)))
}

pub fn op_validate_digest_ref(payload: &Value) -> RpcResult<Value> {
    let raw = payload
        .get("artifact_ref")
        .map(value_to_str)
        .unwrap_or_default();
    Ok(Value::String(validate_digest_ref(&raw)?))
}

pub fn op_validate_manifest(payload: &Value) -> RpcResult<Value> {
    let invalid = || RpcError::storage_error("database_protocol_error", "Invalid result manifest");
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let contract = payload
        .get("contract")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;

    let value: Value = serde_json::from_str(text).map_err(|_| invalid())?;
    let obj = value.as_object().ok_or_else(invalid)?;

    let required: HashSet<&str> = contract
        .get("manifestRequired")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let actual_keys: HashSet<&str> = obj.keys().map(String::as_str).collect();
    if actual_keys != required {
        return Err(invalid());
    }

    let result_id = obj
        .get("resultId")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let parsed_uuid = Uuid::parse_str(result_id).map_err(|_| invalid())?;
    if parsed_uuid.hyphenated().to_string() != result_id {
        return Err(invalid());
    }

    let exec_status = obj
        .get("executionStatus")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let valid_statuses = contract
        .get("executionStatuses")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if !valid_statuses
        .iter()
        .any(|s| s.as_str() == Some(exec_status))
    {
        return Err(invalid());
    }

    for key in ["sourceCoverage", "retentionCoverage"] {
        let val = obj.get(key).and_then(Value::as_str).ok_or_else(invalid)?;
        if !matches!(
            val,
            "complete" | "full" | "partial" | "incomplete" | "unavailable" | "unknown"
        ) {
            return Err(invalid());
        }
    }

    let limits = contract
        .get("limits")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let scan_nodes = limits
        .get("scanNodes")
        .and_then(Value::as_u64)
        .ok_or_else(invalid)? as usize;
    let manifest_bytes = limits
        .get("manifestBytes")
        .and_then(Value::as_u64)
        .ok_or_else(invalid)? as usize;

    let parts = obj
        .get("parts")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let children = obj
        .get("children")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if parts.len() + children.len() > scan_nodes {
        return Err(invalid());
    }

    let optional: HashSet<&str> = contract
        .get("manifestOptionalPartFields")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?
        .iter()
        .filter_map(Value::as_str)
        .collect();

    for part in parts {
        let pobj = part.as_object().ok_or_else(invalid)?;
        let kind = pobj
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let expected: HashSet<&str> = match kind {
            "text" | "json" => HashSet::from(["kind", "text"]),
            "artifact" => HashSet::from(["kind", "artifactRef"]),
            "media" => HashSet::from(["kind", "reference", "mimeType"]),
            _ => return Err(invalid()),
        };
        let pkeys: HashSet<&str> = pobj.keys().map(String::as_str).collect();
        if !expected.is_subset(&pkeys) {
            return Err(invalid());
        }
        for k in &pkeys {
            if !expected.contains(k) && !optional.contains(k) {
                return Err(invalid());
            }
        }
        for k in &expected {
            if !pobj.get(*k).map(Value::is_string).unwrap_or(false) {
                return Err(invalid());
            }
        }
        for k in pkeys.intersection(&optional) {
            let item = pobj.get(*k).ok_or_else(invalid)?;
            if matches!(*k, "sourceOrdinal" | "byteSize" | "omittedCount") {
                let n = item
                    .as_i64()
                    .filter(|_| !item.is_boolean())
                    .ok_or_else(invalid)?;
                if n < 0 {
                    return Err(invalid());
                }
            } else {
                let s = item.as_str().ok_or_else(invalid)?;
                if s.chars().count() > 2048 {
                    return Err(invalid());
                }
                if *k == "sha256"
                    && (s.len() != 64
                        || !s
                            .bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
                {
                    return Err(invalid());
                }
            }
        }
        if kind == "json" {
            let t = pobj
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            serde_json::from_str::<Value>(t).map_err(|_| invalid())?;
        }
        if kind == "artifact" {
            let r = pobj
                .get("artifactRef")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            validate_digest_ref(r).map_err(|_| invalid())?;
        }
        if kind == "media" {
            let reference = pobj
                .get("reference")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            let mime = pobj
                .get("mimeType")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            let status = pobj.get("status").and_then(Value::as_str);
            if (reference.is_empty() && status != Some("unavailable"))
                || reference.chars().count() > 2048
                || mime.chars().count() > 128
            {
                return Err(invalid());
            }
        }
    }

    let child_req = HashSet::from(["name", "callId", "artifactRef"]);
    for child in children {
        let cobj = child.as_object().ok_or_else(invalid)?;
        let ckeys: HashSet<&str> = cobj.keys().map(String::as_str).collect();
        if ckeys != child_req || !cobj.values().all(Value::is_string) {
            return Err(invalid());
        }
        let name = cobj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let call_id = cobj
            .get("callId")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let aref = cobj
            .get("artifactRef")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        if name.chars().count() > 200 || call_id.chars().count() > 200 {
            return Err(invalid());
        }
        validate_digest_ref(aref).map_err(|_| invalid())?;
    }

    if text.len() > manifest_bytes {
        return Err(invalid());
    }
    Ok(value)
}

pub fn op_continuation_origin_meta(payload: &Value) -> RpcResult<Value> {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let prov = payload.get("provenance").unwrap_or(&Value::Null);
    Ok(continuation_origin_meta(fn_name, fn_args, prov)
        .map(Value::Object)
        .unwrap_or(Value::Null))
}

pub fn op_continuation_display_label(payload: &Value) -> RpcResult<Value> {
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let fn_args = payload.get("fn_args").unwrap_or(&Value::Null);
    let prov = payload.get("provenance").unwrap_or(&Value::Null);
    Ok(Value::String(continuation_display_label(
        fn_name, fn_args, prov,
    )))
}

pub fn op_format_preview_text(payload: &Value) -> RpcResult<Value> {
    let head = payload.get("head").and_then(Value::as_str).unwrap_or("");
    let tail = payload.get("tail").and_then(Value::as_str).unwrap_or("");
    let chars = payload
        .get("accepted_chars")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let formatted = format!(
        "{head}\n\n… [output truncated: {} chars total] …\n\n{tail}",
        format_thousands(chars)
    );
    Ok(Value::String(formatted))
}

pub fn op_cleanup_abandoned_spools(payload: &Value) -> RpcResult<Value> {
    let dir = payload
        .get("spool_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    if dir.is_empty() {
        return Ok(json!(0));
    }
    let max_age = payload
        .get("max_age_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(3600.0)
        .max(0.0);
    let now = payload
        .get("now")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0)
        });
    let cutoff = now - max_age;
    let mut removed = 0usize;
    let Ok(entries) = fs::read_dir(Path::new(dir)) else {
        return Ok(json!(0));
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !(name_str.starts_with(SPOOL_FILE_PREFIX) && name_str.ends_with(SPOOL_FILE_SUFFIX)) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        let mtime_secs = mtime
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        if mtime_secs < cutoff && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    Ok(json!(removed))
}
