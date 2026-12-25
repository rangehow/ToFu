//! Pure-Rust domain projections, validation, and normalization for `packages/tofu-knowledge-studio/src`.

use crate::error::{StudioError, StudioResult};
use crate::knowledge::chunking::py_trim;
use crate::knowledge::ingest::py_splitext_ext;
use crate::knowledge::tokenize::index_text;
use crate::util::char_prefix;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

fn source_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\.[a-z0-9]{1,10}$").expect("valid source suffix regex"))
}

fn asset_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\.[a-z0-9]{1,8}$").expect("valid asset suffix regex"))
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn val_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn classify_category(kind_lower: &str, existing_category: &str) -> String {
    if kind_lower == ".pdf" {
        return "pdf".into();
    }
    if matches!(kind_lower, ".doc" | ".docx" | ".odt" | ".rtf") {
        return "document".into();
    }
    if matches!(kind_lower, ".xls" | ".xlsx" | ".ods" | ".csv" | ".tsv") {
        return "spreadsheet".into();
    }
    if matches!(kind_lower, ".ppt" | ".pptx" | ".odp") {
        return "presentation".into();
    }
    if matches!(
        kind_lower,
        ".png" | ".jpg" | ".jpeg" | ".gif" | ".webp" | ".bmp"
    ) {
        return "image".into();
    }
    if kind_lower == ".eml" {
        return "email".into();
    }
    if kind_lower == ".epub" {
        return "ebook".into();
    }
    if matches!(
        kind_lower,
        ".txt"
            | ".md"
            | ".markdown"
            | ".json"
            | ".jsonl"
            | ".xml"
            | ".html"
            | ".htm"
            | ".yaml"
            | ".yml"
            | ".toml"
            | ".ini"
            | ".cfg"
            | ".rst"
            | ".log"
            | ".tex"
            | ".bib"
            | ".srt"
            | ".vtt"
            | ".sql"
            | ".py"
            | ".js"
            | ".ts"
            | ".java"
            | ".c"
            | ".cpp"
            | ".h"
            | ".hpp"
            | ".go"
            | ".rs"
            | ".rb"
            | ".php"
            | ".sh"
            | ".bash"
            | ".zsh"
            | ".css"
            | ".scss"
            | ".less"
            | ".r"
            | ".m"
            | ".swift"
    ) {
        return "text".into();
    }
    if !existing_category.is_empty() {
        existing_category.to_owned()
    } else {
        "other".into()
    }
}

/// Convert a durable storage document row into the public document projection.
pub fn row_to_document(row: &Map<String, Value>) -> StudioResult<Value> {
    let warnings = match row.get("warnings_json") {
        Some(Value::String(s)) if !s.is_empty() => {
            serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::Array(Vec::new()))
        }
        _ => Value::Array(Vec::new()),
    };
    let media_metadata = match row.get("media_metadata_json") {
        Some(Value::String(s)) if !s.is_empty() => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(m)) => Value::Object(m),
            _ => Value::Object(Map::new()),
        },
        _ => Value::Object(Map::new()),
    };

    let kind_str = val_str(row.get("kind"));
    let kind_lower = kind_str.to_lowercase();
    let row_category = val_str(row.get("category"));
    let computed_category = classify_category(&kind_lower, &row_category);
    let final_category = if !row_category.is_empty() {
        row_category
    } else {
        computed_category
    };

    let req = |k: &str| -> StudioResult<Value> {
        row.get(k).cloned().ok_or_else(|| StudioError::key_error(k))
    };

    let scope = {
        let s = val_str(row.get("scope"));
        if s.is_empty() {
            "library".to_owned()
        } else {
            s
        }
    };

    let mut out = Map::with_capacity(17);
    out.insert("id".into(), req("id")?);
    out.insert("name".into(), req("name")?);
    out.insert("kind".into(), req("kind")?);
    out.insert("category".into(), Value::String(final_category));
    out.insert("size_bytes".into(), req("size_bytes")?);
    out.insert("method".into(), req("method")?);
    out.insert("warnings".into(), warnings);
    out.insert("text_chars".into(), req("text_chars")?);
    out.insert("chunk_count".into(), req("chunk_count")?);
    out.insert("asset_count".into(), json!(val_i64(row.get("asset_count"))));
    out.insert(
        "pending_asset_count".into(),
        json!(val_i64(row.get("pending_asset_count"))),
    );
    out.insert(
        "asset_issue_count".into(),
        json!(val_i64(row.get("asset_issue_count"))),
    );
    out.insert("pages".into(), req("pages")?);
    out.insert("scope".into(), Value::String(scope));
    out.insert("media_metadata".into(), media_metadata);
    out.insert("created_at".into(), req("created_at")?);
    out.insert("updated_at".into(), req("updated_at")?);
    Ok(Value::Object(out))
}

pub fn public_document(document: &Map<String, Value>) -> StudioResult<Value> {
    if !document.contains_key("assets") {
        return row_to_document(document);
    }
    let mut row = document.clone();
    let assets = row
        .get("assets")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let asset_count = assets.len();
    let mut pending_count = 0usize;
    let mut issue_count = 0usize;
    for asset in &assets {
        let status = asset
            .get("enrichment_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if matches!(status, "pending" | "running") {
            pending_count += 1;
        } else if matches!(status, "no_vision" | "failed") {
            issue_count += 1;
        }
    }
    row.insert("asset_count".into(), json!(asset_count));
    row.insert("pending_asset_count".into(), json!(pending_count));
    row.insert("asset_issue_count".into(), json!(issue_count));
    row_to_document(&row)
}

/// RPC: `knowledge_row_to_document`
pub fn op_row_to_document(payload: &Value) -> StudioResult<Value> {
    let row = payload
        .get("row")
        .and_then(Value::as_object)
        .ok_or_else(|| StudioError::type_error("missing object field 'row'"))?;
    row_to_document(row)
}

/// RPC: `knowledge_public_document`
pub fn op_public_document(payload: &Value) -> StudioResult<Value> {
    let doc = payload
        .get("document")
        .and_then(Value::as_object)
        .ok_or_else(|| StudioError::type_error("missing object field 'document'"))?;
    public_document(doc)
}

/// RPC: `knowledge_rows_to_documents` (batch)
pub fn op_rows_to_documents(payload: &Value) -> StudioResult<Value> {
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| StudioError::type_error("missing array field 'rows'"))?;
    let mut out = Vec::with_capacity(rows.len());
    for item in rows {
        let obj = item
            .as_object()
            .ok_or_else(|| StudioError::type_error("row must be an object"))?;
        out.push(row_to_document(obj)?);
    }
    Ok(Value::Array(out))
}

/// RPC: `knowledge_public_documents` (batch)
pub fn op_public_documents(payload: &Value) -> StudioResult<Value> {
    let docs = payload
        .get("documents")
        .and_then(Value::as_array)
        .ok_or_else(|| StudioError::type_error("missing array field 'documents'"))?;
    let mut out = Vec::with_capacity(docs.len());
    for item in docs {
        let obj = item
            .as_object()
            .ok_or_else(|| StudioError::type_error("document must be an object"))?;
        out.push(public_document(obj)?);
    }
    Ok(Value::Array(out))
}

/// RPC: `knowledge_safe_source_name`
pub fn op_safe_source_name(payload: &Value) -> StudioResult<Value> {
    let digest = val_str(payload.get("digest"));
    let kind = val_str(payload.get("kind"));
    let document_id = val_str(payload.get("document_id"));
    validate_stored_name_component("digest", &digest)?;
    validate_stored_name_component("document_id", &document_id)?;
    let suffix = if source_suffix_re().is_match(&kind) {
        kind.as_str()
    } else {
        ".bin"
    };
    let stored_name = format!("{digest}-{document_id}{suffix}");
    if !is_safe_basename(&stored_name) {
        return Err(StudioError::value_error("invalid stored_name"));
    }
    Ok(Value::String(stored_name))
}

/// RPC: `knowledge_merged_document_scope`
pub fn op_merged_document_scope(payload: &Value) -> StudioResult<Value> {
    let existing = val_str(payload.get("existing_scope"));
    let requested = val_str(payload.get("requested_scope"));
    let merged = if requested == "draft" || existing == "shared" {
        existing
    } else if existing == "draft" {
        requested
    } else if existing == requested {
        existing
    } else if (existing == "library" && requested == "attachment")
        || (existing == "attachment" && requested == "library")
    {
        "shared".to_owned()
    } else {
        existing
    };
    Ok(Value::String(merged))
}

/// RPC: `knowledge_sanitize_display_name`
pub fn op_sanitize_display_name(payload: &Value) -> StudioResult<Value> {
    if let Some(allowed) = payload.get("allowed_scopes").and_then(Value::as_array) {
        let scope = val_str(payload.get("scope"));
        let ok = allowed.iter().any(|v| v.as_str() == Some(scope.as_str()));
        if !ok {
            let msg = payload
                .get("scope_error")
                .and_then(Value::as_str)
                .unwrap_or("invalid document scope");
            return Err(StudioError::value_error(msg));
        }
    }

    let default_name = payload
        .get("default_name")
        .and_then(Value::as_str)
        .unwrap_or("document");
    let raw_name = match payload.get("filename") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => default_name,
    };
    let normalized = raw_name.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("");
    let no_nul = base.replace('\0', "");
    let bounded = char_prefix(&no_nul, 240);
    let filtered: String = bounded.chars().filter(|&c| c >= ' ' || c == '\t').collect();
    let trimmed = py_trim(&filtered);
    let display_name = if trimmed.is_empty() {
        default_name.to_owned()
    } else {
        trimmed.to_owned()
    };

    let extract_kind = payload
        .get("extract_media_kind")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if extract_kind {
        let ext = py_splitext_ext(&display_name);
        let kind = if source_suffix_re().is_match(&ext) {
            ext
        } else {
            ".bin".to_owned()
        };
        Ok(json!({
            "display_name": display_name,
            "kind": kind,
        }))
    } else {
        Ok(json!({
            "display_name": display_name,
        }))
    }
}

/// RPC: `knowledge_decode_document_assets`
pub fn op_decode_document_assets(payload: &Value) -> StudioResult<Value> {
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| StudioError::type_error("missing array field 'rows'"))?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut item = row
            .as_object()
            .ok_or_else(|| StudioError::type_error("asset row must be an object"))?
            .clone();
        let metadata = match item.get("metadata_json") {
            Some(Value::String(s)) if !s.is_empty() => match serde_json::from_str::<Value>(s) {
                Ok(Value::Object(m)) => Value::Object(m),
                _ => Value::Object(Map::new()),
            },
            _ => Value::Object(Map::new()),
        };
        item.insert("metadata".into(), metadata);
        out.push(Value::Object(item));
    }
    Ok(Value::Array(out))
}

/// RPC: `knowledge_patch_media_metadata`
pub fn op_patch_media_metadata(payload: &Value) -> StudioResult<Value> {
    let mut current = match payload.get("current_json") {
        Some(Value::String(s)) if !s.is_empty() => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        },
        _ => Map::new(),
    };
    if let Some(Value::Object(updates)) = payload.get("updates") {
        for (k, v) in updates {
            current.insert(k.clone(), v.clone());
        }
    }
    let encoded = serde_json::to_string(&Value::Object(current))
        .map_err(|e| StudioError::value_error(format!("failed to encode media metadata: {e}")))?;
    if encoded.chars().count() > 100_000 {
        return Err(StudioError::value_error(
            "media metadata exceeds 100000 characters",
        ));
    }
    Ok(Value::String(encoded))
}

/// RPC: `knowledge_plan_media_assets`
/// Validates scope and builds canonical stored names + row templates for `replace_media_evidence`.
pub fn op_plan_media_assets(payload: &Value) -> StudioResult<Value> {
    let scope = payload
        .get("scope")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("library");
    if !matches!(scope, "draft" | "attachment" | "shared") {
        return Err(StudioError::value_error(
            "media evidence can only replace an attachment source",
        ));
    }
    let document_id = val_str(payload.get("document_id"));
    validate_stored_name_component("document_id", &document_id)?;
    let now = payload.get("now").cloned().unwrap_or_else(|| json!(0.0));
    let candidates = payload
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| StudioError::type_error("missing array field 'assets'"))?;

    let mut rows = Vec::with_capacity(candidates.len());
    for (ordinal, cand_val) in candidates.iter().enumerate() {
        let cand = cand_val
            .as_object()
            .ok_or_else(|| StudioError::type_error("asset candidate must be an object"))?;
        let asset_id = val_str(cand.get("asset_id"));
        validate_stored_name_component("asset_id", &asset_id)?;
        let raw_suffix = {
            let s = val_str(cand.get("suffix"));
            if s.is_empty() {
                ".jpg".to_owned()
            } else {
                s.to_lowercase()
            }
        };
        let suffix = if asset_suffix_re().is_match(&raw_suffix) {
            raw_suffix.as_str()
        } else {
            ".bin"
        };
        let stored_name = format!("{document_id}-{ordinal:04}-{asset_id}{suffix}");
        if !is_safe_basename(&stored_name) {
            return Err(StudioError::value_error("invalid stored_name"));
        }
        let kind = {
            let s = val_str(cand.get("kind"));
            if s.is_empty() {
                "media_frame".to_owned()
            } else {
                s
            }
        };
        let mime_type = {
            let s = val_str(cand.get("mime_type"));
            if s.is_empty() {
                "image/jpeg".to_owned()
            } else {
                s
            }
        };
        let metadata_val = match cand.get("metadata") {
            Some(Value::Null) | None => Value::Object(Map::new()),
            Some(other) => other.clone(),
        };
        let metadata_json = serde_json::to_string(&metadata_val)
            .map_err(|e| StudioError::value_error(format!("invalid asset metadata: {e}")))?;

        rows.push(json!({
            "id": asset_id,
            "ordinal": ordinal,
            "kind": kind,
            "stored_name": stored_name,
            "mime_type": mime_type,
            "sha256": "",
            "size_bytes": 0,
            "width": val_i64(cand.get("width")),
            "height": val_i64(cand.get("height")),
            "page": val_i64(cand.get("page")),
            "pages_json": "[]",
            "bbox_json": "[]",
            "caption": val_str(cand.get("caption")),
            "ocr_text": "",
            "description": val_str(cand.get("description")),
            "enrichment_status": "not_requested",
            "enrichment_model": "",
            "enrichment_error": "",
            "metadata_json": metadata_json,
            "created_at": now.clone(),
            "updated_at": now.clone(),
        }));
    }
    Ok(Value::Array(rows))
}

/// RPC: `knowledge_finalize_media_evidence`
/// Validates chunk asset refs, computes `text_chars`, builds batched `indexed_chunks`,
/// extracts `warnings`, and sets default `poster_asset_id`.
pub fn op_finalize_media_evidence(payload: &Value) -> StudioResult<Value> {
    let display_name = payload
        .get("display_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("media");
    let asset_ids: Vec<String> = payload
        .get("asset_ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| val_str(Some(v))).collect())
        .unwrap_or_default();
    let chunks = payload
        .get("chunks")
        .and_then(Value::as_array)
        .ok_or_else(|| StudioError::type_error("missing array field 'chunks'"))?;

    let mut indexed_chunks = Vec::with_capacity(chunks.len());
    let mut text_chars: usize = 0;

    for (ordinal, cand_val) in chunks.iter().enumerate() {
        let cand = cand_val
            .as_object()
            .ok_or_else(|| StudioError::type_error("chunk entry must be an object"))?;
        let mut refs = Vec::new();
        if let Some(Value::Array(ords)) = cand.get("asset_ordinals") {
            for ord_val in ords {
                let idx = match ord_val {
                    Value::Number(n) => n
                        .as_i64()
                        .ok_or_else(|| StudioError::value_error("invalid asset ordinal"))?,
                    Value::String(s) => s
                        .trim()
                        .parse::<i64>()
                        .map_err(|_| StudioError::value_error("invalid asset ordinal"))?,
                    _ => return Err(StudioError::value_error("invalid asset ordinal")),
                };
                if idx < 0 || (idx as usize) >= asset_ids.len() {
                    return Err(StudioError::value_error(
                        "media chunk references an unknown asset",
                    ));
                }
                refs.push(json!({
                    "id": asset_ids[idx as usize],
                    "relation": "evidence",
                }));
            }
        }
        let section = val_str(cand.get("section"));
        let location = val_str(cand.get("location"));
        let content = val_str(cand.get("content"));
        text_chars += content.chars().count();
        let search_text = index_text(display_name, &section, &content, None);

        indexed_chunks.push(json!({
            "ordinal": ordinal,
            "section": section,
            "location": location,
            "content": content,
            "search_text": search_text,
            "assets": refs,
        }));
    }

    let mut final_media_metadata = match payload.get("media_metadata") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let warnings = match final_media_metadata.get("warnings") {
        Some(Value::Array(arr)) => arr.clone(),
        _ => Vec::new(),
    };
    if let Some(first_id) = asset_ids.first() {
        if !final_media_metadata.contains_key("poster_asset_id") {
            final_media_metadata.insert("poster_asset_id".into(), Value::String(first_id.clone()));
        }
    }

    Ok(json!({
        "indexed_chunks": indexed_chunks,
        "text_chars": text_chars,
        "warnings": warnings,
        "final_media_metadata": Value::Object(final_media_metadata),
    }))
}

pub fn is_safe_basename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && !name.chars().any(char::is_control)
}

fn validate_stored_name_component(field: &str, value: &str) -> StudioResult<()> {
    if !is_safe_basename(value) || value.contains("..") {
        return Err(StudioError::value_error(format!(
            "invalid stored_name component '{field}'"
        )));
    }
    Ok(())
}

/// RPC: `knowledge_filter_safe_basenames`
pub fn op_filter_safe_basenames(payload: &Value) -> StudioResult<Value> {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| StudioError::type_error("missing array field 'items'"))?;
    let mut out = Vec::new();
    for item in items {
        let name = match item {
            Value::Object(m) => val_str(m.get("stored_name")),
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        if is_safe_basename(&name) {
            out.push(Value::String(name));
        }
    }
    Ok(Value::Array(out))
}

/// RPC: `knowledge_verify_portable_original`
pub fn op_verify_portable_original(payload: &Value) -> StudioResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("metadata");
    if mode == "snapshot" {
        let snap_size = val_i64(payload.get("snapshot_size"));
        let expected_size = val_i64(payload.get("size"));
        let snap_sha = val_str(payload.get("snapshot_sha256"));
        let expected_sha = val_str(payload.get("digest"));
        if snap_size != expected_size || snap_sha != expected_sha {
            return Err(StudioError::knowledge_ingest_error(
                "Imported original bytes do not match the archive",
            ));
        }
        return Ok(json!({
            "document_id": val_str(payload.get("document_id")),
            "stored_name": val_str(payload.get("stored_name")),
        }));
    }

    let Some(doc) = payload.get("document").and_then(Value::as_object) else {
        return Err(StudioError::knowledge_ingest_error(
            "Imported original metadata is invalid",
        ));
    };
    let doc_id = match doc.get("id") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => {
            return Err(StudioError::knowledge_ingest_error(
                "Imported original metadata is invalid",
            ));
        }
    };
    let stored_name = match doc.get("stored_name") {
        Some(Value::String(s)) if is_safe_basename(s) => s.as_str(),
        _ => {
            return Err(StudioError::knowledge_ingest_error(
                "Imported original metadata is invalid",
            ));
        }
    };
    Ok(json!({
        "document_id": doc_id,
        "stored_name": stored_name,
    }))
}

/// RPC: `knowledge_validate_portable_receipt`
pub fn op_validate_portable_receipt(payload: &Value) -> StudioResult<Value> {
    let staged_ids: Vec<String> = payload
        .get("staged_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let staged_set: HashSet<&str> = staged_ids.iter().map(String::as_str).collect();

    let Some(retained_arr) = payload.get("retained").and_then(Value::as_array) else {
        return Err(StudioError::knowledge_ingest_error(
            "Invalid portable original publication receipt",
        ));
    };

    let mut retained_set: HashSet<&str> = HashSet::with_capacity(retained_arr.len());
    for item in retained_arr {
        let Some(doc_id) = item.as_str() else {
            return Err(StudioError::knowledge_ingest_error(
                "Invalid portable original publication receipt",
            ));
        };
        if !staged_set.contains(doc_id) || !retained_set.insert(doc_id) {
            return Err(StudioError::knowledge_ingest_error(
                "Invalid portable original publication receipt",
            ));
        }
    }

    let unused: Vec<Value> = staged_ids
        .iter()
        .filter(|id| !retained_set.contains(id.as_str()))
        .map(|id| Value::String(id.clone()))
        .collect();
    Ok(json!({ "unused_ids": unused }))
}

/// RPC: `knowledge_build_visual_asset_row`
/// Normalizes one extracted visual asset (without raw bytes) into its durable row + proxy chunk header.
pub fn op_build_visual_asset_row(payload: &Value) -> StudioResult<Value> {
    let document_id = val_str(payload.get("document_id"));
    let asset_id = val_str(payload.get("asset_id"));
    validate_stored_name_component("document_id", &document_id)?;
    validate_stored_name_component("asset_id", &asset_id)?;
    let ordinal = val_i64(payload.get("ordinal")).max(0) as usize;
    let now = payload.get("now").cloned().unwrap_or_else(|| json!(0.0));
    let enrich_visuals = payload
        .get("enrich_visuals")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let default_ext = Map::new();
    let extracted = payload
        .get("extracted")
        .and_then(Value::as_object)
        .unwrap_or(&default_ext);

    let raw_suffix = {
        let s = val_str(extracted.get("suffix"));
        if s.is_empty() {
            ".bin".to_owned()
        } else {
            s
        }
    };
    let suffix = if asset_suffix_re().is_match(&raw_suffix) {
        raw_suffix.as_str()
    } else {
        ".bin"
    };
    let stored_name = format!("{document_id}-{ordinal:04}-{asset_id}{suffix}");
    if !is_safe_basename(&stored_name) {
        return Err(StudioError::value_error("invalid stored_name"));
    }
    let page = val_i64(extracted.get("page"));
    let kind = {
        let s = val_str(extracted.get("kind"));
        if s.is_empty() {
            "image".to_owned()
        } else {
            s
        }
    };
    let mime_type = {
        let s = val_str(extracted.get("mime_type"));
        if s.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            s
        }
    };
    let sha256 = {
        let s = val_str(extracted.get("sha256"));
        if s.is_empty() {
            val_str(payload.get("computed_sha256"))
        } else {
            s
        }
    };
    let size_bytes = val_i64(payload.get("size_bytes"));
    let pages_val = extracted
        .get("pages")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let bbox_val = extracted
        .get("bbox")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let metadata_val = extracted
        .get("metadata")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let caption = val_str(extracted.get("caption"));
    let ocr_text = val_str(extracted.get("ocr_text"));
    let description = val_str(extracted.get("description"));

    let row = json!({
        "id": asset_id,
        "ordinal": ordinal,
        "kind": kind,
        "stored_name": stored_name.clone(),
        "mime_type": mime_type,
        "sha256": sha256,
        "size_bytes": size_bytes,
        "width": val_i64(extracted.get("width")),
        "height": val_i64(extracted.get("height")),
        "page": page,
        "pages_json": serde_json::to_string(&pages_val).unwrap_or_else(|_| "[]".into()),
        "bbox_json": serde_json::to_string(&bbox_val).unwrap_or_else(|_| "[]".into()),
        "caption": caption.clone(),
        "ocr_text": ocr_text,
        "description": description,
        "enrichment_status": if enrich_visuals { "pending" } else { "not_requested" },
        "enrichment_model": "",
        "enrichment_error": "",
        "metadata_json": serde_json::to_string(&metadata_val).unwrap_or_else(|_| "{}".into()),
        "created_at": now.clone(),
        "updated_at": now,
    });
    let section = if caption.is_empty() {
        "Visual evidence".to_owned()
    } else {
        caption
    };
    let location = if page != 0 {
        format!("Page {page}")
    } else {
        "Image attachment".to_owned()
    };

    Ok(json!({
        "stored_name": stored_name,
        "row": row,
        "section": section,
        "location": location,
    }))
}

/// RPC: `knowledge_build_portable_document`
pub fn op_build_portable_document(payload: &Value) -> StudioResult<Value> {
    let user_id = val_i64(payload.get("user_id"));
    let doc_id = val_str(payload.get("document_id"));
    let digest = val_str(payload.get("digest"));
    validate_stored_name_component("document_id", &doc_id)?;
    validate_stored_name_component("digest", &digest)?;
    let size_bytes = val_i64(payload.get("size_bytes"));
    let now = payload.get("now").cloned().unwrap_or_else(|| json!(0.0));
    let stored_name = format!("{digest}-{doc_id}.bin");
    if !is_safe_basename(&stored_name) {
        return Err(StudioError::value_error("invalid stored_name"));
    }
    Ok(json!({
        "stored_name": stored_name.clone(),
        "entry": {
            "user_id": user_id,
            "document_id": doc_id.clone(),
            "document": {
                "id": doc_id,
                "sha256": digest,
                "name": "Imported original.bin",
                "stored_name": stored_name,
                "kind": ".bin",
                "size_bytes": size_bytes,
                "method": "portable_import",
                "warnings_json": "[]",
                "text_chars": 0,
                "chunk_count": 0,
                "pages": 0,
                "scope": "attachment",
                "media_metadata_json": "{\"status\":\"ready\",\"mime_type\":\"application/octet-stream\"}",
                "created_at": now.clone(),
                "updated_at": now,
                "chunks": [],
                "assets": [],
            },
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merged_scope_matrix() {
        let merge = |a: &str, b: &str| {
            op_merged_document_scope(&json!({"existing_scope": a, "requested_scope": b}))
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(merge("library", "draft"), "library");
        assert_eq!(merge("draft", "attachment"), "attachment");
        assert_eq!(merge("attachment", "library"), "shared");
        assert_eq!(merge("library", "attachment"), "shared");
        assert_eq!(merge("shared", "library"), "shared");
    }

    #[test]
    fn test_sanitize_display_name_and_media_kind() {
        let res = op_sanitize_display_name(&json!({
            "filename": r"C:\Users\bob\video\clip.MP4",
            "default_name": "media",
            "extract_media_kind": true,
        }))
        .unwrap();
        assert_eq!(res["display_name"], "clip.MP4");
        assert_eq!(res["kind"], ".mp4");
    }

    #[test]
    fn test_patch_media_metadata_limit() {
        let huge = "x".repeat(100_005);
        let err = op_patch_media_metadata(&json!({
            "current_json": "{}",
            "updates": {"blob": huge}
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("100000"));
    }

    #[test]
    fn test_row_to_document_categories_public_asset_counts_and_key_error() {
        let base_row = |kind: &str| {
            json!({
                "id": "doc-1",
                "name": format!("file{kind}"),
                "kind": kind,
                "size_bytes": 128,
                "method": "local",
                "warnings_json": "[\"w1\"]",
                "media_metadata_json": "{\"pages\":2}",
                "text_chars": 50,
                "chunk_count": 1,
                "pages": 2,
                "created_at": 100.0,
                "updated_at": 101.0,
            })
        };

        for (ext, expected_cat) in [
            (".pdf", "pdf"),
            (".docx", "document"),
            (".xlsx", "spreadsheet"),
            (".pptx", "presentation"),
            (".png", "image"),
            (".eml", "email"),
            (".epub", "ebook"),
            (".rs", "text"),
            (".unknown", "other"),
        ] {
            let projected = op_row_to_document(&json!({"row": base_row(ext)})).unwrap();
            assert_eq!(projected["category"], expected_cat, "ext={ext}");
            assert_eq!(projected["scope"], "library");
            assert_eq!(projected["warnings"], json!(["w1"]));
        }

        // public_document aggregates asset statuses
        let mut doc = base_row(".pdf").as_object().unwrap().clone();
        doc.insert("warnings_json".into(), json!("{corrupt"));
        doc.insert(
            "assets".into(),
            json!([
                {"enrichment_status": "pending"},
                {"enrichment_status": "running"},
                {"enrichment_status": "no_vision"},
                {"enrichment_status": "failed"},
                {"enrichment_status": "done"}
            ]),
        );
        let pub_doc = public_document(&doc).unwrap();
        assert_eq!(pub_doc["asset_count"], 5);
        assert_eq!(pub_doc["pending_asset_count"], 2);
        assert_eq!(pub_doc["asset_issue_count"], 2);
        assert_eq!(pub_doc["warnings"], json!([]));

        // Missing required key returns KeyError
        let err = row_to_document(&Map::new()).unwrap_err();
        assert_eq!(err.error_type, "KeyError");
        assert_eq!(err.message, "id");
    }

    #[test]
    fn test_media_planning_finalization_basenames_and_portable_receipts() {
        // Scope enforcement on sanitize_display_name & plan_media_assets
        let scope_err = op_sanitize_display_name(&json!({
            "filename": "a.txt",
            "scope": "invalid",
            "allowed_scopes": ["library", "attachment"],
            "scope_error": "scope disallowed",
        }))
        .unwrap_err();
        assert_eq!(scope_err.error_type, "ValueError");
        assert_eq!(scope_err.message, "scope disallowed");

        let lib_err = op_plan_media_assets(&json!({
            "scope": "library",
            "document_id": "d1",
            "assets": []
        }))
        .unwrap_err();
        assert_eq!(
            lib_err.message,
            "media evidence can only replace an attachment source"
        );

        let planned = op_plan_media_assets(&json!({
            "scope": "attachment",
            "document_id": "doc9",
            "now": 1234.5,
            "assets": [
                {"asset_id": "a1", "suffix": ".PNG", "width": 800, "height": 600},
                {"asset_id": "a2", "suffix": ".bad/ext"}
            ]
        }))
        .unwrap();
        assert_eq!(planned[0]["stored_name"], "doc9-0000-a1.png");
        assert_eq!(planned[1]["stored_name"], "doc9-0001-a2.bin");

        // Finalize media evidence sets poster_asset_id and rejects out-of-bounds asset ordinal
        let fin = op_finalize_media_evidence(&json!({
            "display_name": "demo.mp4",
            "asset_ids": ["a1", "a2"],
            "chunks": [{"section": "Intro", "location": "00:01", "content": "Hello", "asset_ordinals": [1]}],
            "media_metadata": {"warnings": ["muted"]}
        }))
        .unwrap();
        assert_eq!(fin["text_chars"], 5);
        assert_eq!(fin["indexed_chunks"][0]["assets"][0]["id"], "a2");
        assert_eq!(fin["final_media_metadata"]["poster_asset_id"], "a1");
        assert_eq!(fin["warnings"], json!(["muted"]));

        let bad_ord = op_finalize_media_evidence(&json!({
            "asset_ids": ["a1"],
            "chunks": [{"content": "x", "asset_ordinals": [5]}]
        }))
        .unwrap_err();
        assert_eq!(bad_ord.message, "media chunk references an unknown asset");

        // Safe basename filter rejects traversal, slashes, NUL, empty
        let safe = op_filter_safe_basenames(&json!({
            "items": [
                "ok.bin",
                "..",
                ".",
                "a/b.bin",
                r"a\b.bin",
                "bad\0name",
                {"stored_name": "nested-ok.pdf"},
                {"stored_name": "../escape"}
            ]
        }))
        .unwrap();
        assert_eq!(safe, json!(["ok.bin", "nested-ok.pdf"]));

        // Portable original verification (snapshot mismatch & metadata unsafe basename)
        let snap_err = op_verify_portable_original(&json!({
            "mode": "snapshot",
            "snapshot_size": 10,
            "size": 11,
            "snapshot_sha256": "abc",
            "digest": "abc"
        }))
        .unwrap_err();
        assert_eq!(
            snap_err.message,
            "Imported original bytes do not match the archive"
        );

        let meta_err = op_verify_portable_original(&json!({
            "mode": "metadata",
            "document": {"id": "d1", "stored_name": "../evil.bin"}
        }))
        .unwrap_err();
        assert_eq!(meta_err.message, "Imported original metadata is invalid");

        // Portable receipt validation: unused IDs + duplicate/unknown refusal
        let rcpt = op_validate_portable_receipt(&json!({
            "staged_ids": ["d1", "d2", "d3"],
            "retained": ["d2"]
        }))
        .unwrap();
        assert_eq!(rcpt["unused_ids"], json!(["d1", "d3"]));

        let dup_rcpt = op_validate_portable_receipt(&json!({
            "staged_ids": ["d1", "d2"],
            "retained": ["d1", "d1"]
        }))
        .unwrap_err();
        assert_eq!(
            dup_rcpt.message,
            "Invalid portable original publication receipt"
        );

        let unknown_rcpt = op_validate_portable_receipt(&json!({
            "staged_ids": ["d1"],
            "retained": ["d9"]
        }))
        .unwrap_err();
        assert_eq!(
            unknown_rcpt.message,
            "Invalid portable original publication receipt"
        );

        // Visual asset row and safe source name
        assert_eq!(
            op_safe_source_name(&json!({"digest": "abc", "kind": ".pdf", "document_id": "d1"}))
                .unwrap(),
            "abc-d1.pdf"
        );
        assert_eq!(
            op_safe_source_name(&json!({"digest": "abc", "kind": "../sh", "document_id": "d1"}))
                .unwrap(),
            "abc-d1.bin"
        );
        let vis = op_build_visual_asset_row(&json!({
            "document_id": "d1",
            "asset_id": "a9",
            "ordinal": 3,
            "enrich_visuals": true,
            "computed_sha256": "deadbeef",
            "size_bytes": 512,
            "extracted": {"suffix": ".png", "page": 4, "caption": ""}
        }))
        .unwrap();
        assert_eq!(vis["stored_name"], "d1-0003-a9.png");
        assert_eq!(vis["section"], "Visual evidence");
        assert_eq!(vis["location"], "Page 4");
        assert_eq!(vis["row"]["enrichment_status"], "pending");
    }

    #[test]
    fn test_stored_name_component_validation_rejects_traversal_and_control_chars() {
        assert!(!is_safe_basename("bad\nname"));
        assert!(!is_safe_basename("bad\x07name"));
        assert!(!is_safe_basename("bad\x7fname"));

        for bad in [
            "",
            ".",
            "..",
            "../escape",
            "a/b",
            r"a\b",
            "a..b",
            "null\0id",
            "ctrl\nid",
            "bell\x07id",
        ] {
            let err = op_safe_source_name(&json!({
                "digest": bad,
                "kind": ".pdf",
                "document_id": "d1"
            }))
            .unwrap_err();
            assert_eq!(err.error_type, "ValueError", "safe_source digest={bad:?}");

            let err = op_safe_source_name(&json!({
                "digest": "abc",
                "kind": ".pdf",
                "document_id": bad
            }))
            .unwrap_err();
            assert_eq!(err.error_type, "ValueError", "safe_source doc={bad:?}");

            let err = op_plan_media_assets(&json!({
                "scope": "attachment",
                "document_id": bad,
                "assets": [{"asset_id": "a1"}]
            }))
            .unwrap_err();
            assert_eq!(err.error_type, "ValueError", "plan_media doc={bad:?}");

            let err = op_plan_media_assets(&json!({
                "scope": "attachment",
                "document_id": "d1",
                "assets": [{"asset_id": bad}]
            }))
            .unwrap_err();
            assert_eq!(err.error_type, "ValueError", "plan_media asset={bad:?}");

            let err = op_build_visual_asset_row(&json!({
                "document_id": bad,
                "asset_id": "a1",
                "ordinal": 0
            }))
            .unwrap_err();
            assert_eq!(err.error_type, "ValueError", "visual doc={bad:?}");

            let err = op_build_visual_asset_row(&json!({
                "document_id": "d1",
                "asset_id": bad,
                "ordinal": 0
            }))
            .unwrap_err();
            assert_eq!(err.error_type, "ValueError", "visual asset={bad:?}");

            let err = op_build_portable_document(&json!({
                "user_id": 1,
                "document_id": bad,
                "digest": "abc",
                "size_bytes": 10
            }))
            .unwrap_err();
            assert_eq!(err.error_type, "ValueError", "portable doc={bad:?}");

            let err = op_build_portable_document(&json!({
                "user_id": 1,
                "document_id": "d1",
                "digest": bad,
                "size_bytes": 10
            }))
            .unwrap_err();
            assert_eq!(err.error_type, "ValueError", "portable digest={bad:?}");
        }

        // Valid portable document still builds cleanly
        let ok = op_build_portable_document(&json!({
            "user_id": 7,
            "document_id": "doc_123",
            "digest": "deadbeef",
            "size_bytes": 42
        }))
        .unwrap();
        assert_eq!(ok["stored_name"], "deadbeef-doc_123.bin");
    }
}
