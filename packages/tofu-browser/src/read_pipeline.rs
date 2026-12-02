//! Shared read pipeline helpers for native site operations (`lib/browser/read_pipeline.py`).

use serde_json::{json, Map, Value};

use crate::content::WorkBudget;
use crate::content_contract::{JsonReadSource, ReadTarget};
use crate::error::BrowserError;
use crate::url_util::{py_json_dumps, unquote_lossy, unquote_plus_lossy, val_to_str};

pub fn extract_result(receipt: &Value) -> Value {
    let result = receipt.as_object().and_then(|m| m.get("result"));
    if let Some(rm) = result.and_then(Value::as_object) {
        if let Some(v) = rm.get("value") {
            return v.clone();
        }
    }
    result.cloned().unwrap_or(Value::Null)
}

pub fn receipt_document_url(receipt: &Value) -> String {
    receipt
        .as_object()
        .and_then(|m| m.get("page"))
        .and_then(Value::as_object)
        .and_then(|p| p.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

pub fn names_query(url: &str, query: &str) -> bool {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    unquote_lossy(url).to_lowercase().contains(&needle)
        || unquote_plus_lossy(url).to_lowercase().contains(&needle)
}

pub fn prepare_page_content_payload(
    payload: &Value,
    target: Option<&Value>,
    candidates: Option<&Value>,
) -> Value {
    let mut out_payload = payload.as_object().cloned().unwrap_or_default();
    let mut out_target = target.cloned().unwrap_or(Value::Null);
    if let Some(cands) = candidates.and_then(Value::as_array) {
        if !cands.is_empty() {
            let mut snapshot = out_payload
                .get("contentSnapshot")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let query = out_target
                .as_object()
                .and_then(|m| m.get("query"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let url = val_to_str(
                out_payload
                    .get("finalUrl")
                    .or_else(|| out_payload.get("url")),
            );
            if names_query(&url, query) {
                for k in ["network", "networkResponses", "initialStatePayloads"] {
                    out_payload.remove(k);
                }
                snapshot.insert(
                    "records".into(),
                    Value::Array(cands.iter().take(100).cloned().collect()),
                );
                if let Some(tm) = out_target.as_object_mut() {
                    tm.insert("query".into(), json!(""));
                }
            } else {
                let mut combined = snapshot
                    .get("records")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                combined.extend(cands.iter().cloned());
                combined.truncate(100);
                snapshot.insert("records".into(), Value::Array(combined));
            }
            if !snapshot.contains_key("text") {
                let fallback_text = out_payload
                    .get("text")
                    .or_else(|| out_payload.get("collectedText"))
                    .cloned()
                    .unwrap_or(json!(""));
                snapshot.insert("text".into(), fallback_text);
            }
            out_payload.insert("contentSnapshot".into(), Value::Object(snapshot));
        }
    }
    json!({
        "payload": Value::Object(out_payload),
        "target": out_target,
    })
}

pub fn shape_search_records(
    content: &Value,
    limit: usize,
    source_id: &str,
    source_name: &str,
) -> Result<Value, BrowserError> {
    let records = content
        .get("records")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let status = content.get("status").and_then(Value::as_str).unwrap_or("");
    if records.is_empty() && status != "empty" {
        return Err(BrowserError::adapter_execution(
            "extraction_incomplete",
            "Page loaded without validated result records",
            true,
            None,
        ));
    }
    let coverage = content.get("coverage").cloned().unwrap_or(json!({}));
    let out: Vec<Value> = records
        .iter()
        .take(limit)
        .map(|rec| {
            let mut m = rec.as_object().cloned().unwrap_or_default();
            m.insert("source".into(), Value::String(source_name.to_owned()));
            m.insert(
                "metadata".into(),
                json!({"adapter": source_id, "coverage": coverage}),
            );
            Value::Object(m)
        })
        .collect();
    Ok(Value::Array(out))
}

pub fn shape_detail_result(content: &Value, fields: Option<&Value>) -> Value {
    let mut out: Map<String, Value> = fields
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    out.insert(
        "title".into(),
        content.get("title").cloned().unwrap_or(json!("")),
    );
    out.insert(
        "url".into(),
        content.get("url").cloned().unwrap_or(json!("")),
    );
    out.insert(
        "content".into(),
        content.get("content").cloned().unwrap_or(json!("")),
    );
    out.insert(
        "status".into(),
        content.get("status").cloned().unwrap_or(json!("")),
    );
    out.insert(
        "coverage".into(),
        content.get("coverage").cloned().unwrap_or(json!({})),
    );
    Value::Object(out)
}

pub fn validate_json_payload_source(
    payload: &Value,
    document_url: &str,
    site: &str,
) -> Result<Value, BrowserError> {
    let empty = Map::new();
    let map = payload.as_object().unwrap_or(&empty);
    let mut parsed_source: Option<JsonReadSource> = None;
    if let Some(sv) = map.get("source") {
        if !sv.is_null() {
            parsed_source = Some(JsonReadSource::from_value(sv, document_url).map_err(|_| {
                BrowserError::adapter_execution(
                    "source_unverified",
                    format!("{site} JSON source could not be verified"),
                    false,
                    None,
                )
            })?);
        }
    }
    let ok = map.get("ok").and_then(Value::as_bool) == Some(true);
    let status_int = match map.get("status") {
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    };
    if !ok || !status_int.is_some_and(|s| (200..300).contains(&s)) {
        let shown = status_int
            .map(|s| s.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        return Err(BrowserError::adapter_execution(
            "fetch_failed",
            format!("{site} data API returned HTTP {shown}"),
            true,
            None,
        ));
    }
    let Some(src) = parsed_source else {
        return Err(BrowserError::adapter_execution(
            "source_unverified",
            format!(
                "{site} JSON payload must identify its document, request and final response URLs"
            ),
            false,
            None,
        ));
    };
    let mut dedup_urls = Vec::new();
    for u in [&src.document_url, &src.request_url, &src.response_url] {
        if !dedup_urls.contains(u) {
            dedup_urls.push(u.clone());
        }
    }
    Ok(json!({
        "document_url": src.document_url,
        "urls": dedup_urls,
    }))
}

pub fn clean_json_payload_data(
    payload: &Value,
    document_url: &str,
    site: &str,
    data_field: &str,
    coverage_scope: &str,
    max_output_bytes: usize,
) -> Result<Value, BrowserError> {
    let map = payload.as_object().ok_or_else(|| {
        BrowserError::adapter_execution(
            "invalid_json_payload",
            format!("{site} JSON payload is missing its declared data field"),
            false,
            None,
        )
    })?;
    let Some(raw_data) = map.get(data_field) else {
        return Err(BrowserError::adapter_execution(
            "invalid_json_payload",
            format!("{site} JSON payload is missing its declared data field"),
            false,
            None,
        ));
    };
    let mut work = WorkBudget::new();
    let target = ReadTarget {
        kind: "record".to_owned(),
        query: String::new(),
        fields: Vec::new(),
    };
    let data = work.clean(raw_data, &target, document_url, 0);
    let truncated = work.truncated
        || map
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let result = json!({
        "status": if truncated { "partial" } else { "ok" },
        "data": data,
        "coverage": {
            "scope": coverage_scope,
            "truncated": truncated,
        }
    });
    if py_json_dumps(&result).len() > max_output_bytes {
        return Err(BrowserError::adapter_execution(
            "output_budget_exhausted",
            format!("{site} attributes exceeded the output budget; request fewer items"),
            false,
            None,
        ));
    }
    Ok(result)
}
