//! Parse a supported immutable source and build its knowledge index rows.
use std::io::Cursor;

use serde_json::{json, Value};

use super::{chunking::chunk_document, ingest, tokenize::index_text};

/// Maximum uncompressed XML member read by the existing Office parsers.
pub const MAX_OFFICE_XML_MEMBER_BYTES: u64 = 8 * 1024 * 1024;

pub enum ParseError {
    Unsupported,
    Invalid,
}

pub struct IndexedDocument {
    pub kind: String,
    pub mime_type: &'static str,
    pub method: String,
    pub warnings: Value,
    pub text_chars: usize,
    pub pages: u64,
    pub chunks: Vec<Value>,
}

pub fn parse(name: &str, bytes: &[u8]) -> Result<IndexedDocument, ParseError> {
    let kind = ingest::detect_document_kind(name, &mut Cursor::new(bytes))
        .map_err(|_| ParseError::Unsupported)?;
    let (parsed, mime_type) = match kind.as_str() {
        ".csv" | ".tsv" => (
            ingest::delimited_text_bytes(bytes, &kind, usize::MAX),
            "text/plain",
        ),
        ".rtf" => (
            ingest::extract_rtf_bytes(bytes, usize::MAX),
            "application/rtf",
        ),
        ".docx" => {
            let text =
                ingest::extract_word_document_text(Cursor::new(bytes), MAX_OFFICE_XML_MEMBER_BYTES)
                    .map_err(|_| ParseError::Invalid)?;
            (
                json!({"text":text,"method":"docx-local","warnings":[]}),
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            )
        }
        kind if ingest::PLAIN_EXTENSIONS.contains(&kind) => {
            let (text, warnings) = ingest::decode_plaintext_bytes(bytes, usize::MAX);
            (
                json!({"text":text,"method":"text-local","warnings":warnings}),
                "text/plain",
            )
        }
        _ => return Err(ParseError::Unsupported),
    };
    let text = parsed["text"].as_str().ok_or(ParseError::Invalid)?;
    let mut chunks = chunk_document(text);
    if chunks.is_empty() {
        return Err(ParseError::Invalid);
    }
    for chunk in &mut chunks {
        let section = chunk["section"].as_str().ok_or(ParseError::Invalid)?;
        let content = chunk["content"].as_str().ok_or(ParseError::Invalid)?;
        chunk["search_text"] = Value::String(index_text(name, section, content, None));
    }
    let method = parsed["method"].as_str().ok_or(ParseError::Invalid)?;
    Ok(IndexedDocument {
        kind: kind.trim_start_matches('.').to_owned(),
        mime_type,
        method: method.to_owned(),
        warnings: parsed["warnings"].clone(),
        text_chars: text.chars().count(),
        pages: parsed["pages"].as_u64().unwrap_or(0),
        chunks,
    })
}
