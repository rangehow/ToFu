//! Batch arXiv title planning and Atom XML title parsing helpers.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::error::{PaperError, PaperResult};

use super::{
    atom_feed_root_tag, extract_xml_blocks, first_xml_tag_text, normalize_arxiv_id,
    strip_arxiv_text, ARXIV_API_URL, PAPER_TITLE_BATCH_MAX_IDS,
};

/// Op: `plan_arxiv_titles_batch`
pub fn plan_arxiv_titles_batch(payload: &Value) -> PaperResult<Value> {
    let raw_ids = payload
        .get("arxiv_ids")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut requested: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (index, val) in raw_ids.iter().enumerate() {
        if index >= PAPER_TITLE_BATCH_MAX_IDS {
            return Err(PaperError::value_error(format!(
                "arXiv title batch accepts at most {PAPER_TITLE_BATCH_MAX_IDS} ids"
            )));
        }
        let normalized = normalize_arxiv_id(val);
        if !normalized.is_empty() && seen.insert(normalized.clone()) {
            requested.push(normalized);
        }
    }
    if requested.is_empty() {
        return Ok(json!({
            "requested": [],
            "url": "",
        }));
    }
    let joined = requested.join(",");
    // Python `urllib.parse.quote(s)` keeps unreserved ASCII + `/`.
    const PY_QUOTE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~')
        .remove(b'/');
    let id_list = percent_encoding::utf8_percent_encode(&joined, PY_QUOTE_SET).to_string();
    let url = format!(
        "{ARXIV_API_URL}?id_list={id_list}&start=0&max_results={}",
        requested.len()
    );
    Ok(json!({
        "requested": requested,
        "url": url,
    }))
}

/// Op: `parse_arxiv_atom_title`
pub fn parse_arxiv_atom_title(payload: &Value) -> PaperResult<Value> {
    let xml = payload.get("xml").and_then(Value::as_str).unwrap_or("");
    let _ =
        atom_feed_root_tag(xml).map_err(|_| PaperError::value_error("malformed arXiv Atom XML"))?;
    let Some(entry) = extract_xml_blocks(xml, "entry").into_iter().next() else {
        return Ok(Value::String(String::new()));
    };
    let title = strip_arxiv_text(&first_xml_tag_text(entry, "title"));
    Ok(Value::String(title))
}

/// Op: `parse_arxiv_atom_titles_batch`
pub fn parse_arxiv_atom_titles_batch(payload: &Value) -> PaperResult<Value> {
    let xml = payload.get("xml").and_then(Value::as_str).unwrap_or("");
    let _ =
        atom_feed_root_tag(xml).map_err(|_| PaperError::value_error("malformed arXiv Atom XML"))?;
    let requested_set: HashSet<String> = payload
        .get("requested")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut titles = Map::new();
    for entry in extract_xml_blocks(xml, "entry") {
        let id_raw = first_xml_tag_text(entry, "id");
        let normalized = normalize_arxiv_id(&Value::String(id_raw));
        if normalized.is_empty() || !requested_set.contains(&normalized) {
            continue;
        }
        let title = strip_arxiv_text(&first_xml_tag_text(entry, "title"));
        if !title.is_empty() {
            titles.entry(normalized).or_insert(Value::String(title));
        }
    }
    Ok(Value::Object(titles))
}
