//! `turn_search_chunks`: search-only chunk extraction and the disposable
//! trigram index; no authority writes.

use std::borrow::Cow;

use serde_json::Value;

use super::text::lower;
use crate::error::{Failure, OpResult};
use crate::session::Session;

pub const CHUNK_SCHEMA: [&str; 2] = [
    "CREATE TABLE IF NOT EXISTS storage_search_chunks (\
     user_id BIGINT NOT NULL,conversation_id TEXT NOT NULL,turn_id TEXT NOT NULL,\
     chunk_index BIGINT NOT NULL,ordinal BIGINT NOT NULL,role TEXT NOT NULL,\
     match_field TEXT NOT NULL,search_text TEXT NOT NULL,folded_text TEXT NOT NULL,\
     generation_token TEXT NOT NULL,PRIMARY KEY(user_id,conversation_id,turn_id,chunk_index))",
    "CREATE INDEX IF NOT EXISTS idx_storage_search_chunks_owner ON \
     storage_search_chunks(user_id,conversation_id,ordinal,turn_id,chunk_index)",
];

pub const FIELDS: [&str; 4] = ["originalContent", "content", "translatedContent", "thinking"];

/// `field_text(value)`: only public text parts.
pub fn field_text(value: Option<&Value>) -> Cow<'_, str> {
    match value {
        Some(Value::String(text)) => Cow::Borrowed(text.as_str()),
        Some(Value::Array(parts)) => {
            let mut text_parts = parts.iter().filter_map(|part| match part {
                Value::Object(map) if map.get("type").and_then(Value::as_str) == Some("text") => {
                    map.get("text").and_then(Value::as_str)
                }
                _ => None,
            });
            let Some(first) = text_parts.next() else {
                return Cow::Borrowed("");
            };
            let Some(second) = text_parts.next() else {
                return Cow::Borrowed(first);
            };
            let mut out = String::with_capacity(first.len() + second.len());
            out.push_str(first);
            out.push_str(second);
            for part in text_parts {
                out.push_str(part);
            }
            Cow::Owned(out)
        }
        _ => Cow::Borrowed(""),
    }
}

/// One `(index, role, field, text, folded)` chunk.
pub struct Chunk {
    pub index: i64,
    pub role: String,
    pub field: &'static str,
    pub text: String,
    pub folded: String,
}

const CHUNK_WINDOW_CHARS: usize = 4096;
const CHUNK_STRIDE_CHARS: usize = 3584;

/// `chunks(projection, actor)`.
pub fn chunks(projection: &Value, actor: &str) -> Vec<Chunk> {
    let Value::Object(projection) = projection else { return Vec::new() };
    let role: &str = match projection.get("role") {
        Some(Value::String(role)) if role == "user" || role == "assistant" => role.as_str(),
        _ => {
            if matches!(actor, "human" | "critic" | "virtual_user" | "user") {
                "user"
            } else {
                "assistant"
            }
        }
    };
    let mut result = Vec::new();
    let mut index = 0i64;
    for field in FIELDS {
        let raw = field_text(projection.get(field));
        if raw.is_empty() {
            continue;
        }
        if raw.is_ascii() {
            let mut start = 0usize;
            while start < raw.len() {
                let end = (start + CHUNK_WINDOW_CHARS).min(raw.len());
                let slice = &raw[start..end];
                let folded = slice.to_ascii_lowercase();
                result.push(Chunk { index, role: role.to_owned(), field, text: slice.to_owned(), folded });
                index += 1;
                if start + CHUNK_WINDOW_CHARS >= raw.len() {
                    break;
                }
                start += CHUNK_STRIDE_CHARS;
            }
        } else {
            let mut start_byte = 0usize;
            while start_byte < raw.len() {
                let mut next_start_byte: Option<usize> = None;
                let mut end_byte = raw.len();
                let mut has_more = false;
                for (count, (rel, _)) in raw[start_byte..].char_indices().enumerate() {
                    if count == CHUNK_STRIDE_CHARS {
                        next_start_byte = Some(start_byte + rel);
                    } else if count == CHUNK_WINDOW_CHARS {
                        end_byte = start_byte + rel;
                        has_more = true;
                        break;
                    }
                }
                let slice = &raw[start_byte..end_byte];
                let folded = lower(slice);
                result.push(Chunk { index, role: role.to_owned(), field, text: slice.to_owned(), folded });
                index += 1;
                if !has_more {
                    break;
                }
                start_byte = next_start_byte.expect("stride < window");
            }
        }
    }
    result
}

/// `install_fts(session)`: optional acceleration.
pub fn install_fts(session: &Session<'_>) -> OpResult<()> {
    match session.execute(
        "CREATE VIRTUAL TABLE IF NOT EXISTS storage_search_chunks_fts USING \
         fts5(folded_text,content='storage_search_chunks',content_rowid='rowid',tokenize='trigram')",
        &[],
    ) {
        Ok(_) => {}
        // `except sqlite3.OperationalError: return` (SQLITE_ERROR class).
        Err(Failure::Sqlite(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == rusqlite::ErrorCode::Unknown =>
        {
            return Ok(())
        }
        Err(other) => return Err(other),
    }
    session.execute(
        "CREATE TRIGGER IF NOT EXISTS search_chunks_ai AFTER INSERT ON storage_search_chunks BEGIN \
         INSERT INTO storage_search_chunks_fts(rowid,folded_text) VALUES(new.rowid,new.folded_text); END",
        &[],
    )?;
    session.execute(
        "CREATE TRIGGER IF NOT EXISTS search_chunks_ad AFTER DELETE ON storage_search_chunks BEGIN \
         INSERT INTO storage_search_chunks_fts(storage_search_chunks_fts,rowid,folded_text) \
         VALUES('delete',old.rowid,old.folded_text); END",
        &[],
    )?;
    session.execute(
        "CREATE TRIGGER IF NOT EXISTS search_chunks_au AFTER UPDATE ON storage_search_chunks BEGIN \
         INSERT INTO storage_search_chunks_fts(storage_search_chunks_fts,rowid,folded_text) \
         VALUES('delete',old.rowid,old.folded_text); \
         INSERT INTO storage_search_chunks_fts(rowid,folded_text) VALUES(new.rowid,new.folded_text); END",
        &[],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chunks_streaming_windows_match_char_reference() {
        for len in [0usize, 1, 3584, 4095, 4096, 4097, 7680, 7681] {
            for sample in ["A".repeat(len), "验".repeat(len)] {
                let projection = json!({"role": "user", "content": sample});
                let got = chunks(&projection, "human");
                let chars: Vec<char> = sample.chars().collect();
                let mut expected: Vec<String> = Vec::new();
                let mut start = 0usize;
                while start < chars.len() {
                    let end = (start + 4096).min(chars.len());
                    expected.push(chars[start..end].iter().collect());
                    if start + 4096 >= chars.len() {
                        break;
                    }
                    start += 3584;
                }
                let got_texts: Vec<&str> = got.iter().map(|c| c.text.as_str()).collect();
                let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
                assert_eq!(got_texts, expected_refs, "mismatch at len={len}");
            }
        }
    }
}
