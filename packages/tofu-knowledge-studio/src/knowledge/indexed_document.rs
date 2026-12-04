//! Parse a supported immutable source and build its knowledge index rows.
use std::io::Cursor;

use serde_json::{json, Value};

use super::{chunking::chunk_document, ingest, tokenize::index_text};
use crate::error::{StudioError, StudioResult};

pub struct IndexedDocument {
    pub kind: String,
    pub mime_type: &'static str,
    pub method: String,
    pub warnings: Value,
    pub text_chars: usize,
    pub pages: u64,
    pub chunks: Vec<Value>,
}

/// `None` identifies a recognized format without an installed local parser.
pub fn parse(name: &str, bytes: &[u8]) -> StudioResult<Option<IndexedDocument>> {
    let kind = ingest::detect_document_kind(name, &mut Cursor::new(bytes))?;
    let (parsed, mime_type) = match kind.as_str() {
        ".csv" | ".tsv" => (
            ingest::delimited_text_bytes(bytes, &kind, usize::MAX),
            if kind == ".csv" {
                "text/csv"
            } else {
                "text/tab-separated-values"
            },
        ),
        ".rtf" => (
            ingest::extract_rtf_bytes(bytes, usize::MAX),
            "application/rtf",
        ),
        kind if ingest::PLAIN_EXTENSIONS.contains(&kind) => {
            let (text, warnings) = ingest::decode_plaintext_bytes(bytes, usize::MAX);
            (
                json!({"text":text,"method":"text-local","warnings":warnings}),
                "text/plain",
            )
        }
        _ => return Ok(None),
    };
    let text = parsed["text"]
        .as_str()
        .ok_or_else(|| StudioError::knowledge_ingest_error("Document parser returned no text"))?;
    let mut chunks = chunk_document(text);
    if chunks.is_empty() {
        return Err(StudioError::knowledge_ingest_error(
            "No document text could be indexed",
        ));
    }
    for chunk in &mut chunks {
        let section = chunk["section"].as_str().unwrap_or("");
        let content = chunk["content"].as_str().unwrap_or("");
        chunk["search_text"] = Value::String(index_text(name, section, content, None));
    }
    let method = parsed["method"]
        .as_str()
        .ok_or_else(|| StudioError::knowledge_ingest_error("Document parser returned no method"))?;
    Ok(Some(IndexedDocument {
        kind: kind.trim_start_matches('.').to_owned(),
        mime_type,
        method: method.to_owned(),
        warnings: parsed["warnings"].clone(),
        text_chars: text.chars().count(),
        pages: parsed["pages"].as_u64().unwrap_or(0),
        chunks,
    }))
}
