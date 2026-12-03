//! Batch crawl + parse-once ingest planning and settlement (`lib/paper/harvest.py`).

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{PaperError, PaperResult};

pub const HARVEST_ID_PREFIX: &str = "harvest_";
pub const HARVEST_MAX_PAPERS: usize = 40;
pub const PAPER_TITLE_BATCH_MAX_IDS: usize = 20;
pub const PAPER_TITLE_HINT_MAX_CHARS: usize = 500;

pub const LIB_PARSED_TEXT_CAP: usize = 200_000;
pub const LIB_IMAGES_CAP: usize = 60;
pub const LIB_TITLE_CAP: usize = 500;

fn harvest_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^\w.\-]").expect("valid harvest id regex"))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Deterministic bookshelf id for a harvested arXiv paper.
pub fn harvest_paper_id(arxiv_id: &str) -> String {
    let trimmed = arxiv_id.trim();
    let safe = harvest_id_re().replace_all(trimmed, "_");
    format!("{HARVEST_ID_PREFIX}{safe}")
}

/// Op: `plan_harvest_batch`
pub fn plan_harvest_batch(payload: &Value) -> PaperResult<Value> {
    let max_papers = payload
        .get("max_papers")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(HARVEST_MAX_PAPERS);
    let title_hint_max_chars = payload
        .get("title_hint_max_chars")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(PAPER_TITLE_HINT_MAX_CHARS);
    let title_batch_max_ids = payload
        .get("title_batch_max_ids")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(PAPER_TITLE_BATCH_MAX_IDS)
        .max(1);

    let raw_ids = payload
        .get("arxiv_ids")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut seen: HashSet<String> = HashSet::new();
    let mut ids: Vec<String> = Vec::new();
    for (index, raw) in raw_ids.iter().enumerate() {
        if index >= max_papers {
            return Err(PaperError::value_error(format!(
                "paper harvest accepts at most {max_papers} arxiv ids"
            )));
        }
        let Some(s) = raw.as_str() else {
            return Err(PaperError::value_error(
                "paper harvest arxiv ids must be strings",
            ));
        };
        let aid = s.trim();
        if !aid.is_empty() && seen.insert(aid.to_string()) {
            ids.push(aid.to_string());
        }
    }

    let titles_map = payload.get("titles_by_arxiv_id").and_then(Value::as_object);
    let mut title_hints = Map::new();
    if let Some(tmap) = titles_map {
        for aid in &ids {
            if let Some(candidate) = tmap.get(aid).and_then(Value::as_str) {
                let trimmed = candidate.trim();
                if !trimmed.is_empty() {
                    title_hints.insert(
                        aid.clone(),
                        Value::String(truncate_chars(trimmed, title_hint_max_chars)),
                    );
                }
            }
        }
    }

    let prefetched_hits = payload.get("prefetched_hits").and_then(Value::as_object);

    let unresolved_titles: Vec<String> = ids
        .iter()
        .filter(|aid| {
            !title_hints.contains_key(aid.as_str())
                && !prefetched_hits
                    .map(|hits| hits.contains_key(aid.as_str()))
                    .unwrap_or(false)
        })
        .cloned()
        .collect();

    let title_batches: Vec<Vec<String>> = unresolved_titles
        .chunks(title_batch_max_ids)
        .map(|chunk| chunk.to_vec())
        .collect();

    let total = ids.len();
    Ok(json!({
        "ids": ids,
        "total": total,
        "title_hints": Value::Object(title_hints),
        "unresolved_titles": unresolved_titles,
        "title_batches": title_batches,
    }))
}

/// Op: `select_existing_harvest_hits`
pub fn select_existing_harvest_hits(payload: &Value) -> PaperResult<Value> {
    let entries = payload
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let expected_version = payload
        .get("expected_parser_version")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut hits = Map::new();
    let mut results_by_arxiv_id = Map::new();

    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let arxiv_id = obj.get("arxiv_id").and_then(Value::as_str).unwrap_or("");
        if arxiv_id.is_empty() || hits.contains_key(arxiv_id) {
            continue;
        }
        let parsed_text_length = obj
            .get("parsed_text_length")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| {
                obj.get("parsed_text")
                    .and_then(Value::as_str)
                    .map(|s| s.chars().count() as i64)
                    .unwrap_or(0)
            });
        let parser_version = obj
            .get("parser_version")
            .and_then(Value::as_str)
            .unwrap_or("");
        if parsed_text_length <= 0 || parser_version != expected_version {
            continue;
        }
        let paper_id = obj
            .get("paper_id")
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let paper_hash = obj.get("paper_hash").and_then(Value::as_str).unwrap_or("");
        let title = obj.get("title").and_then(Value::as_str).unwrap_or("");
        let page_count = obj.get("page_count").and_then(Value::as_i64).unwrap_or(0);

        hits.insert(
            arxiv_id.to_string(),
            json!({
                "id": paper_id,
                "paper_hash": paper_hash,
                "title": title,
                "text_length": parsed_text_length,
                "page_count": page_count,
            }),
        );
        results_by_arxiv_id.insert(
            arxiv_id.to_string(),
            json!({
                "arxivId": arxiv_id,
                "status": "cache_hit",
                "phash": paper_hash,
                "title": title,
                "pageCount": page_count,
                "textLength": parsed_text_length,
                "paperId": paper_id,
                "error": "",
                "degraded": false,
            }),
        );
    }

    Ok(json!({
        "hits": Value::Object(hits),
        "results_by_arxiv_id": Value::Object(results_by_arxiv_id),
    }))
}

/// Op: `build_harvest_library_entry`
pub fn build_harvest_library_entry(payload: &Value) -> PaperResult<Value> {
    let paper_id = payload
        .get("paper_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let title = payload.get("title").and_then(Value::as_str).unwrap_or("");
    let arxiv_id = payload
        .get("arxiv_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let phash = payload
        .get("phash")
        .or_else(|| payload.get("paper_hash"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let parsed_text = payload
        .get("parsed_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let page_count = payload
        .get("page_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let folder_id = payload
        .get("folder_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let parser_version = payload
        .get("parser_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now_ms = payload.get("now_ms").and_then(Value::as_i64).unwrap_or(0);

    let title_cap = payload
        .get("title_cap")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(LIB_TITLE_CAP);
    let parsed_text_cap = payload
        .get("parsed_text_cap")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(LIB_PARSED_TEXT_CAP);
    let images_cap = payload
        .get("images_cap")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(LIB_IMAGES_CAP);

    let existing = payload.get("existing").and_then(Value::as_object);

    let filename = if !arxiv_id.is_empty() {
        format!("arxiv_{}.pdf", arxiv_id.replace('/', "_"))
    } else {
        String::new()
    };
    let pdf_url = if !filename.is_empty() {
        format!("/api/paper/pdf/{filename}")
    } else {
        String::new()
    };

    let images: Vec<Value> = payload
        .get("images")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().take(images_cap).cloned().collect())
        .unwrap_or_default();

    let qa_history = existing
        .and_then(|e| e.get("qa_history"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let babel_cache = existing
        .and_then(|e| e.get("babel_cache"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let created_at = existing
        .and_then(|e| e.get("created_at"))
        .and_then(Value::as_i64)
        .unwrap_or(now_ms);
    let has_report = existing
        .and_then(|e| e.get("has_report"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(json!({
        "paper_id": paper_id,
        "title": truncate_chars(title, title_cap),
        "pdf_url": pdf_url,
        "pdf_filename": truncate_chars(&filename, 500),
        "arxiv_id": truncate_chars(arxiv_id, 64),
        "paper_hash": truncate_chars(phash, 64),
        "parsed_text": truncate_chars(parsed_text, parsed_text_cap),
        "parser_version": truncate_chars(parser_version, 128),
        "qa_history": qa_history,
        "images": images,
        "babel_cache": Value::Object(babel_cache),
        "page_count": page_count,
        "folder_id": truncate_chars(folder_id, 128),
        "created_at": created_at,
        "updated_at": now_ms,
        "has_report": has_report,
    }))
}

/// Op: `classify_harvest_parse_result`
pub fn classify_harvest_parse_result(payload: &Value) -> PaperResult<Value> {
    let arxiv_id = payload
        .get("arxiv_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let parse_result = payload.get("parse_result").and_then(Value::as_object);
    let parsed_text = parse_result
        .and_then(|r| r.get("text"))
        .and_then(Value::as_str)
        .or_else(|| payload.get("parsed_text").and_then(Value::as_str))
        .unwrap_or("");
    let page_count = parse_result
        .and_then(|r| r.get("totalPages"))
        .and_then(Value::as_i64)
        .or_else(|| payload.get("page_count").and_then(Value::as_i64))
        .unwrap_or(0);

    if parsed_text.trim().is_empty() {
        return Ok(json!({
            "ok": false,
            "error": "parser produced empty text",
            "page_count": page_count,
            "result": {
                "arxivId": arxiv_id,
                "status": "error",
                "phash": "",
                "title": "",
                "pageCount": page_count,
                "textLength": 0,
                "paperId": "",
                "error": "parser produced empty text",
                "degraded": false,
            }
        }));
    }

    let has_pymupdf4llm = payload
        .get("has_pymupdf4llm")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let raw_extractor = parse_result
        .and_then(|r| r.get("extractor"))
        .and_then(Value::as_str)
        .or_else(|| payload.get("extractor").and_then(Value::as_str))
        .unwrap_or("")
        .trim();
    let extractor = if !raw_extractor.is_empty() {
        raw_extractor.to_string()
    } else if has_pymupdf4llm {
        "pymupdf4llm".to_string()
    } else {
        "pymupdf-raw".to_string()
    };

    let parser_version = payload
        .get("parser_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected_parser_version = payload
        .get("expected_parser_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let degraded = !parser_version.is_empty() && parser_version != expected_parser_version;

    let title_hint = payload
        .get("title_hint")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(|s| truncate_chars(s, PAPER_TITLE_HINT_MAX_CHARS))
        .unwrap_or_default();
    let resolved_title = payload
        .get("resolved_title")
        .and_then(Value::as_str)
        .unwrap_or("");
    let title = if !title_hint.is_empty() {
        title_hint
    } else if !resolved_title.is_empty() {
        resolved_title.to_string()
    } else {
        format!("arXiv:{arxiv_id}")
    };

    let paper_id = harvest_paper_id(arxiv_id);
    let filename = format!("arxiv_{}.pdf", arxiv_id.replace('/', "_"));
    let text_length = parsed_text.chars().count();
    let phash = payload.get("phash").and_then(Value::as_str).unwrap_or("");

    Ok(json!({
        "ok": true,
        "paper_id": paper_id,
        "title": title,
        "filename": filename,
        "page_count": page_count,
        "text_length": text_length,
        "extractor": extractor,
        "parser_version": parser_version,
        "degraded": degraded,
        "result": {
            "arxivId": arxiv_id,
            "status": "parsed",
            "phash": phash,
            "title": title,
            "pageCount": page_count,
            "textLength": text_length,
            "paperId": paper_id,
            "error": "",
            "degraded": degraded,
        }
    }))
}

/// Op: `summarize_harvest_batch`
pub fn summarize_harvest_batch(payload: &Value) -> PaperResult<Value> {
    let results = payload
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = payload
        .get("total")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(results.len());
    let aborted = payload
        .get("aborted")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut parsed: usize = 0;
    let mut cache_hits: usize = 0;
    let mut errors: usize = 0;
    let mut degraded: usize = 0;

    for item in &results {
        let status = item.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "parsed" {
            parsed += 1;
            if item
                .get("degraded")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                degraded += 1;
            }
        } else if status == "cache_hit" {
            cache_hits += 1;
        } else {
            errors += 1;
        }
    }

    Ok(json!({
        "total": total,
        "parsed": parsed,
        "cache_hits": cache_hits,
        "errors": errors,
        "reparse_count": parsed,
        "degraded": degraded,
        "results": results,
        "aborted": aborted,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harvest_id_and_batch_planning() {
        assert_eq!(harvest_paper_id("hep-th/0601001"), "harvest_hep-th_0601001");
        assert_eq!(harvest_paper_id(" 2502.09992v1 "), "harvest_2502.09992v1");

        let plan = plan_harvest_batch(&json!({
            "arxiv_ids": ["2501.00001", "2501.00002", "2501.00001", ""],
            "titles_by_arxiv_id": {"2501.00001": "  Paper One  "},
            "prefetched_hits": {}
        }))
        .unwrap();
        assert_eq!(plan["ids"], json!(["2501.00001", "2501.00002"]));
        assert_eq!(plan["title_hints"]["2501.00001"], "Paper One");
        assert_eq!(plan["unresolved_titles"], json!(["2501.00002"]));

        let too_many: Vec<String> = (0..41).map(|i| format!("2501.{i:05}")).collect();
        let err = plan_harvest_batch(&json!({"arxiv_ids": too_many})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn hits_and_summary() {
        let hits = select_existing_harvest_hits(&json!({
            "expected_parser_version": "pymupdf4llm-v2",
            "entries": [
                {"arxiv_id": "2501.00001", "paper_id": "p1", "paper_hash": "h1", "title": "T1", "parsed_text_length": 100, "page_count": 5, "parser_version": "pymupdf4llm-v2"},
                {"arxiv_id": "2501.00002", "paper_id": "p2", "paper_hash": "h2", "title": "T2", "parsed_text_length": 100, "page_count": 5, "parser_version": "pymupdf-raw"},
            ]
        }))
        .unwrap();
        assert!(hits["hits"].get("2501.00001").is_some());
        assert!(hits["hits"].get("2501.00002").is_none());

        let sum = summarize_harvest_batch(&json!({
            "total": 3,
            "results": [
                {"status": "parsed", "degraded": true},
                {"status": "cache_hit", "degraded": false},
                {"status": "error", "degraded": false},
            ],
            "aborted": false
        }))
        .unwrap();
        assert_eq!(sum["parsed"], 1);
        assert_eq!(sum["reparse_count"], 1);
        assert_eq!(sum["degraded"], 1);
        assert_eq!(sum["cache_hits"], 1);
        assert_eq!(sum["errors"], 1);
    }
}
