//! Owner-scoped paper artifact, library, and retained-build repository validators
//! and projection codecs (`artifact_repository.py`, `library_repository.py`,
//! `builds/artifact_repository.py`).

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::build_ops::base64_decode_strict;
use crate::error::{PaperError, PaperResult};

pub const PAPER_FANIN_MAX_PAPERS: usize = 40;
pub const PAPER_FANIN_MAX_TEXT_CHARS: i64 = 6_000;
pub const PAPER_QA_MAX_SOURCE_CHARS: i64 = 1_000_000;
pub const PAPER_REPORT_REOPEN_MAX_SIBLINGS: usize = 8;
pub const DEFAULT_RETAINED_CHUNK_BYTES: u64 = 262_144;
pub const DEFAULT_RETAINED_GC_CHUNKS: u64 = 32;

fn strict_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) if !n.is_f64() => n.as_i64(),
        _ => None,
    }
}

fn str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                String::new()
            }
        }
        Some(other) => {
            if crate::paper_tools::py_truthy(other) {
                other.to_string()
            } else {
                String::new()
            }
        }
    }
}

fn int_or_zero(v: Option<&Value>) -> i64 {
    match v {
        None | Some(Value::Null) => 0,
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn f64_or_zero(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => 0.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn write_py_json_unsorted_spaced(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()));
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json_unsorted_spaced(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, val)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string()));
                out.push_str(": ");
                write_py_json_unsorted_spaced(val, out);
            }
            out.push('}');
        }
    }
}

/// Op: `validate_report_get_request`
pub fn validate_report_get_request(payload: &Value) -> PaperResult<Value> {
    let paper_hash = payload
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("");
    let mut query = Map::new();
    query.insert(
        "paper_hash".to_string(),
        Value::String(paper_hash.to_string()),
    );
    query.insert("lang".to_string(), Value::String(lang.to_string()));

    if let Some(mc) = payload.get("max_chars").filter(|v| !v.is_null()) {
        let Some(n) = strict_int(mc) else {
            return Err(PaperError::value_error(format!(
                "paper report max_chars must be 1..{PAPER_FANIN_MAX_TEXT_CHARS}"
            )));
        };
        if !(1..=PAPER_FANIN_MAX_TEXT_CHARS).contains(&n) {
            return Err(PaperError::value_error(format!(
                "paper report max_chars must be 1..{PAPER_FANIN_MAX_TEXT_CHARS}"
            )));
        }
        query.insert("max_report_chars".to_string(), json!(n));
    }
    Ok(Value::Object(query))
}

/// Op: `validate_reopen_report_request`
pub fn validate_reopen_report_request(payload: &Value) -> PaperResult<Value> {
    let paper_hash = payload
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("");
    let preferred_lang = payload
        .get("preferred_lang")
        .and_then(Value::as_str)
        .unwrap_or("");
    let fallback_lang = payload
        .get("fallback_lang")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let sibling_groups_raw = payload.get("sibling_langs_by_base");
    let groups_obj = match sibling_groups_raw {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Err(PaperError::value_error(
                "paper report sibling groups must be a mapping",
            ))
        }
    };

    let mut allowed_bases: HashSet<&str> = HashSet::new();
    allowed_bases.insert(preferred_lang);
    if let Some(fb) = fallback_lang {
        allowed_bases.insert(fb);
    }

    let mut normalized_groups = Map::new();
    let mut sibling_count: usize = 0;

    for (base_lang, offered_siblings) in &groups_obj {
        if !allowed_bases.contains(base_lang.as_str()) {
            return Err(PaperError::value_error(
                "paper report sibling group has an unknown base",
            ));
        }
        let Some(arr) = offered_siblings.as_array() else {
            return Err(PaperError::value_error(
                "paper report sibling groups must contain sequences",
            ));
        };
        let mut normalized_siblings: Vec<String> = Vec::new();
        for offered in arr {
            let Some(s) = offered.as_str() else {
                return Err(PaperError::value_error(
                    "paper report sibling languages must be non-empty",
                ));
            };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(PaperError::value_error(
                    "paper report sibling languages must be non-empty",
                ));
            }
            if !normalized_siblings.iter().any(|x| x == trimmed) {
                normalized_siblings.push(trimmed.to_string());
            }
        }
        sibling_count += normalized_siblings.len();
        if sibling_count > PAPER_REPORT_REOPEN_MAX_SIBLINGS {
            return Err(PaperError::value_error(format!(
                "paper report reopen requires at most {PAPER_REPORT_REOPEN_MAX_SIBLINGS} sibling languages"
            )));
        }
        normalized_groups.insert(base_lang.clone(), json!(normalized_siblings));
    }

    let mut query = Map::new();
    query.insert(
        "paper_hash".to_string(),
        Value::String(paper_hash.to_string()),
    );
    query.insert(
        "preferred_lang".to_string(),
        Value::String(preferred_lang.to_string()),
    );
    query.insert(
        "sibling_langs_by_base".to_string(),
        Value::Object(normalized_groups),
    );
    if let Some(fb) = fallback_lang {
        if fb != preferred_lang {
            query.insert("fallback_lang".to_string(), Value::String(fb.to_string()));
        }
    }
    Ok(Value::Object(query))
}

/// Op: `validate_report_excerpts_request`
pub fn validate_report_excerpts_request(payload: &Value) -> PaperResult<Value> {
    let mc = payload.get("max_chars").unwrap_or(&Value::Null);
    let Some(max_chars) = strict_int(mc) else {
        return Err(PaperError::value_error(format!(
            "paper report max_chars must be 1..{PAPER_FANIN_MAX_TEXT_CHARS}"
        )));
    };
    if !(1..=PAPER_FANIN_MAX_TEXT_CHARS).contains(&max_chars) {
        return Err(PaperError::value_error(format!(
            "paper report max_chars must be 1..{PAPER_FANIN_MAX_TEXT_CHARS}"
        )));
    }
    let raw_hashes = payload
        .get("paper_hashes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut normalized: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (index, val) in raw_hashes.iter().enumerate() {
        if index >= PAPER_FANIN_MAX_PAPERS {
            return Err(PaperError::value_error(format!(
                "paper report excerpts accept at most {PAPER_FANIN_MAX_PAPERS} paper hashes"
            )));
        }
        let Some(s) = val.as_str() else {
            return Err(PaperError::value_error(
                "paper report hashes must be strings",
            ));
        };
        let candidate = s.trim();
        if !candidate.is_empty() && seen.insert(candidate.to_string()) {
            normalized.push(candidate.to_string());
        }
    }

    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("");
    Ok(json!({
        "paper_hashes": normalized,
        "payload": {
            "paper_hashes": normalized,
            "lang": lang,
            "max_report_chars": max_chars,
        },
    }))
}

/// Op: `validate_library_by_arxiv_ids_request`
pub fn validate_library_by_arxiv_ids_request(payload: &Value) -> PaperResult<Value> {
    let mtc_val = payload
        .get("max_text_chars")
        .cloned()
        .unwrap_or_else(|| json!(0));
    let Some(max_text_chars) = strict_int(&mtc_val) else {
        return Err(PaperError::value_error(format!(
            "paper input lookup max_text_chars must be 0..{PAPER_FANIN_MAX_TEXT_CHARS}"
        )));
    };
    if !(0..=PAPER_FANIN_MAX_TEXT_CHARS).contains(&max_text_chars) {
        return Err(PaperError::value_error(format!(
            "paper input lookup max_text_chars must be 0..{PAPER_FANIN_MAX_TEXT_CHARS}"
        )));
    }

    let raw_ids = payload
        .get("arxiv_ids")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut normalized: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (index, val) in raw_ids.iter().enumerate() {
        if index >= PAPER_FANIN_MAX_PAPERS {
            return Err(PaperError::value_error(format!(
                "paper input lookup accepts at most {PAPER_FANIN_MAX_PAPERS} arxiv ids"
            )));
        }
        let Some(s) = val.as_str() else {
            return Err(PaperError::value_error(
                "paper input lookup arxiv ids must be strings",
            ));
        };
        let candidate = s.trim();
        if !candidate.is_empty() && seen.insert(candidate.to_string()) {
            normalized.push(candidate.to_string());
        }
    }

    Ok(json!({
        "arxiv_ids": normalized,
        "max_text_chars": max_text_chars,
    }))
}

/// Op: `validate_library_identity_request`
pub fn validate_library_identity_request(payload: &Value) -> PaperResult<Value> {
    let max_text_chars: Option<i64> = match payload.get("max_text_chars") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let Some(n) = strict_int(v) else {
                return Err(PaperError::value_error(format!(
                    "paper identity max_text_chars must be 0..{PAPER_QA_MAX_SOURCE_CHARS} or None"
                )));
            };
            if !(0..=PAPER_QA_MAX_SOURCE_CHARS).contains(&n) {
                return Err(PaperError::value_error(format!(
                    "paper identity max_text_chars must be 0..{PAPER_QA_MAX_SOURCE_CHARS} or None"
                )));
            }
            Some(n)
        }
    };

    let include_text_length = match payload.get("include_text_length") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(PaperError::value_error(
                "paper identity include_text_length must be boolean",
            ))
        }
    };

    if !include_text_length && max_text_chars != Some(0) {
        return Err(PaperError::value_error(
            "paper identity may omit text length only for a zero-text projection",
        ));
    }

    let mut query = Map::new();
    if let Some(uid) = payload.get("user_id").and_then(Value::as_i64) {
        query.insert("user_id".to_string(), json!(uid));
    }
    query.insert(
        "paper_hash".to_string(),
        Value::String(
            payload
                .get("paper_hash")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    if let Some(n) = max_text_chars {
        query.insert("max_text_chars".to_string(), json!(n));
    }
    if !include_text_length {
        query.insert("include_text_length".to_string(), Value::Bool(false));
    }
    Ok(Value::Object(query))
}

/// Op: `normalize_paper_artifact_projection`
pub fn normalize_paper_artifact_projection(payload: &Value) -> PaperResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let value = payload.get("value").unwrap_or(&Value::Null);
    let obj = value.as_object();

    match kind {
        "report" => {
            let Some(m) = obj else {
                return Ok(Value::Null);
            };
            let meta = m
                .get("meta")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(json!({
                "paper_hash": str_or_empty(m.get("paper_hash")),
                "lang": str_or_empty(m.get("lang")),
                "report": str_or_empty(m.get("report")),
                "model": str_or_empty(m.get("model")),
                "meta": Value::Object(meta),
                "created_at": int_or_zero(m.get("created_at")),
            }))
        }
        "report_reopen" => {
            let m = obj.cloned().unwrap_or_default();
            let report = match m.get("report").filter(|v| v.is_object()) {
                Some(rv) => {
                    normalize_paper_artifact_projection(&json!({"kind": "report", "value": rv}))?
                }
                None => Value::Null,
            };
            let mut siblings = Map::new();
            if let Some(arr) = m.get("siblings").and_then(Value::as_array) {
                for offered in arr {
                    if !offered.is_object() {
                        continue;
                    }
                    let sib = normalize_paper_artifact_projection(
                        &json!({"kind": "report", "value": offered}),
                    )?;
                    let slang = sib.get("lang").and_then(Value::as_str).unwrap_or("");
                    if !slang.is_empty() {
                        siblings.insert(slang.to_string(), sib);
                    }
                }
            }
            Ok(json!({
                "report": report,
                "siblings": Value::Object(siblings),
            }))
        }
        "translation" => {
            let Some(m) = obj else {
                return Ok(Value::Null);
            };
            Ok(json!({
                "paper_hash": str_or_empty(m.get("paper_hash")),
                "lang": str_or_empty(m.get("lang")),
                "text": str_or_empty(m.get("text")),
                "model": str_or_empty(m.get("model")),
                "created_at": int_or_zero(m.get("created_at")),
            }))
        }
        "note" => {
            let Some(m) = obj else {
                return Ok(Value::Null);
            };
            let anchor = m
                .get("anchor")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(json!({
                "note_id": str_or_empty(m.get("id").or_else(|| m.get("note_id"))),
                "paper_hash": str_or_empty(m.get("paper_hash")),
                "lang": str_or_empty(m.get("lang")),
                "anchor": Value::Object(anchor),
                "note": str_or_empty(m.get("note")),
                "created_at": int_or_zero(m.get("created_at")),
                "updated_at": int_or_zero(m.get("updated_at")),
            }))
        }
        "podcast" => {
            let Some(m) = obj else {
                return Ok(Value::Null);
            };
            let script = m
                .get("script_json")
                .or_else(|| m.get("script"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let meta = m
                .get("meta")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Ok(json!({
                "paper_hash": str_or_empty(m.get("paper_hash")),
                "mode": str_or_empty(m.get("mode")),
                "lang": str_or_empty(m.get("lang")),
                "voice": str_or_empty(m.get("voice")),
                "status": str_or_empty(m.get("status")),
                "script": Value::Object(script),
                "file_path": str_or_empty(m.get("file_path")),
                "duration_sec": f64_or_zero(m.get("duration_sec")),
                "model": str_or_empty(m.get("model")),
                "tts_model": str_or_empty(m.get("tts_model")),
                "meta": Value::Object(meta),
                "created_at": int_or_zero(m.get("created_at")),
                "updated_at": int_or_zero(m.get("updated_at")),
            }))
        }
        "library_entry" => {
            let Some(m) = obj else {
                return Ok(Value::Null);
            };
            let parsed_text = str_or_empty(m.get("parsedText"));
            let parsed_len = int_or_zero(m.get("parsedTextLength"));
            let effective_len = if parsed_len > 0 {
                parsed_len
            } else {
                parsed_text.chars().count() as i64
            };
            Ok(json!({
                "paper_id": str_or_empty(m.get("id")),
                "title": str_or_empty(m.get("title")),
                "pdf_url": str_or_empty(m.get("pdfUrl")),
                "pdf_filename": str_or_empty(m.get("pdfFilename")),
                "arxiv_id": str_or_empty(m.get("arxivId")),
                "paper_hash": str_or_empty(m.get("paperHash")),
                "parsed_text": parsed_text,
                "parsed_text_length": effective_len,
                "parser_version": str_or_empty(m.get("parserVersion")),
                "qa_history": m.get("qaHistory").and_then(Value::as_array).cloned().unwrap_or_default(),
                "images": m.get("images").and_then(Value::as_array).cloned().unwrap_or_default(),
                "babel_cache": m.get("babelCache").and_then(Value::as_object).cloned().unwrap_or_default(),
                "page_count": int_or_zero(m.get("pageCount")),
                "folder_id": str_or_empty(m.get("folderId")),
                "created_at": int_or_zero(m.get("createdAt")),
                "updated_at": int_or_zero(m.get("updatedAt")),
                "has_report": m.get("hasReport").map(crate::paper_tools::py_truthy).unwrap_or(false),
            }))
        }
        "library_identity" => {
            let Some(m) = obj else {
                return Ok(Value::Null);
            };
            let parsed_text = str_or_empty(m.get("parsed_text"));
            let parsed_len = int_or_zero(m.get("parsed_text_length"));
            let effective_len = if parsed_len > 0 {
                parsed_len
            } else {
                parsed_text.chars().count() as i64
            };
            Ok(json!({
                "title": str_or_empty(m.get("title")),
                "arxiv_id": str_or_empty(m.get("arxiv_id")),
                "parsed_text": parsed_text,
                "parsed_text_length": effective_len,
            }))
        }
        other => Err(PaperError::value_error(format!(
            "unknown artifact projection kind: {other:?}"
        ))),
    }
}

/// Op: `encode_paper_library_storage_payload`
pub fn encode_paper_library_storage_payload(payload: &Value) -> PaperResult<Value> {
    let entry = payload.get("entry").unwrap_or(payload);
    let owner_user_id = payload
        .get("owner_user_id")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let qa_val = entry
        .get("qa_history")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let images_val = entry.get("images").cloned().unwrap_or_else(|| json!([]));
    let babel_val = entry
        .get("babel_cache")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let mut qa_str = String::new();
    write_py_json_unsorted_spaced(&qa_val, &mut qa_str);
    let mut images_str = String::new();
    write_py_json_unsorted_spaced(&images_val, &mut images_str);
    let mut babel_str = String::new();
    write_py_json_unsorted_spaced(&babel_val, &mut babel_str);

    Ok(json!({
        "id": str_or_empty(entry.get("paper_id").or_else(|| entry.get("id"))),
        "user_id": owner_user_id,
        "title": str_or_empty(entry.get("title")),
        "pdf_url": str_or_empty(entry.get("pdf_url")),
        "pdf_filename": str_or_empty(entry.get("pdf_filename")),
        "arxiv_id": str_or_empty(entry.get("arxiv_id")),
        "paper_hash": str_or_empty(entry.get("paper_hash")),
        "parsed_text": str_or_empty(entry.get("parsed_text")),
        "parser_version": str_or_empty(entry.get("parser_version")),
        "qa_history": qa_str,
        "images": images_str,
        "babel_cache": babel_str,
        "page_count": int_or_zero(entry.get("page_count")),
        "folder_id": str_or_empty(entry.get("folder_id")),
        "created_at": int_or_zero(entry.get("created_at")),
        "updated_at": int_or_zero(entry.get("updated_at")),
    }))
}

/// Op: `plan_retained_upload_gc`
pub fn plan_retained_upload_gc(payload: &Value) -> PaperResult<Value> {
    let owner_user_id = payload
        .get("owner_user_id")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let receipt = payload.get("receipt").unwrap_or(&Value::Null);
    if receipt.get("owner_user_id").and_then(Value::as_i64) != Some(owner_user_id) {
        return Err(PaperError::build_error(
            "build_identity",
            "Retained build belongs to a different owner",
        ));
    }
    let chunk_bytes = payload
        .get("retained_chunk_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_RETAINED_CHUNK_BYTES)
        .max(1);
    let gc_chunks = payload
        .get("retained_gc_chunks")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_RETAINED_GC_CHUNKS)
        .max(1);

    let artifacts = receipt
        .get("artifacts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let chunks: u64 = artifacts
        .iter()
        .map(|row| {
            let sz = row.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
            if sz == 0 {
                0
            } else {
                sz.div_ceil(chunk_bytes)
            }
        })
        .sum();
    let steps = if chunks == 0 {
        0
    } else {
        chunks.div_ceil(gc_chunks)
    };

    Ok(json!({
        "chunks": chunks,
        "steps": steps,
        "artifact_count": artifacts.len(),
    }))
}

/// Op: `verify_retained_receipt_identity`
pub fn verify_retained_receipt_identity(payload: &Value) -> PaperResult<Value> {
    let owner_user_id = payload
        .get("owner_user_id")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let document_id = payload
        .get("document_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let build_id = payload
        .get("build_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let receipt = payload.get("receipt").unwrap_or(&Value::Null);

    if receipt.get("owner_user_id").and_then(Value::as_i64) != Some(owner_user_id)
        || receipt.get("document_id").and_then(Value::as_str) != Some(document_id)
        || receipt.get("build_id").and_then(Value::as_str) != Some(build_id)
    {
        return Err(PaperError::build_error(
            "build_identity",
            "Retained receipt belongs to a different build",
        ));
    }

    if let Some(chunk_b64) = payload.get("chunk_data_b64").filter(|v| !v.is_null()) {
        let Some(s) = chunk_b64.as_str() else {
            return Err(PaperError::build_error(
                "artifact_changed",
                "Retained paper chunk is invalid",
            ));
        };
        let decoded = base64_decode_strict(s).map_err(|_| {
            PaperError::build_error("artifact_changed", "Retained paper chunk is invalid")
        })?;
        if let Some(expected_len) = payload.get("expected_len").and_then(Value::as_u64) {
            if decoded.len() as u64 != expected_len {
                return Err(PaperError::build_error(
                    "artifact_changed",
                    "Retained paper chunk has an invalid length",
                ));
            }
        }
        return Ok(json!({"ok": true, "decoded_len": decoded.len()}));
    }

    Ok(json!({"ok": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_validators_reject_out_of_bounds_and_invalid_types() {
        assert!(validate_report_get_request(
            &json!({"paper_hash": "h", "lang": "en", "max_chars": 0})
        )
        .is_err());
        assert!(validate_report_get_request(
            &json!({"paper_hash": "h", "lang": "en", "max_chars": true})
        )
        .is_err());
        let ok = validate_report_get_request(
            &json!({"paper_hash": "h", "lang": "en", "max_chars": 500}),
        )
        .unwrap();
        assert_eq!(ok["max_report_chars"], 500);

        let reopen = validate_reopen_report_request(&json!({
            "paper_hash": "h",
            "preferred_lang": "zh",
            "fallback_lang": "en",
            "sibling_langs_by_base": {"zh": ["insight:zh", "insight:zh"], "en": ["insight:en"]},
        }))
        .unwrap();
        assert_eq!(reopen["sibling_langs_by_base"]["zh"], json!(["insight:zh"]));

        assert!(validate_library_identity_request(&json!({
            "paper_hash": "h",
            "max_text_chars": 100,
            "include_text_length": false,
        }))
        .is_err());
    }

    #[test]
    fn retained_gc_and_identity() {
        let gc = plan_retained_upload_gc(&json!({
            "owner_user_id": 5,
            "receipt": {
                "owner_user_id": 5,
                "artifacts": [
                    {"name": "document.pdf", "size_bytes": 600_000},
                    {"name": "build.log", "size_bytes": 100},
                ]
            },
        }))
        .unwrap();
        assert_eq!(gc["chunks"], 4);
        assert_eq!(gc["steps"], 1);
    }
}
