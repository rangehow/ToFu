//! Language-agnostic FTS tokenization (ASCII identifiers + subparts + CJK bi/tri-grams)
//! and batched chunk indexing for the local knowledge corpus.

use crate::error::{StudioError, StudioResult};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

/// Maximum characters per indexed FTS term (mirrors the storage sidecar contract).
pub const MAX_TERM_CHARS: usize = 128;

#[inline]
fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}')
}

#[inline]
fn is_word_sep(b: u8) -> bool {
    matches!(b, b'_' | b'.' | b'+' | b'/' | b'#' | b'-')
}

#[inline]
fn is_word_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || is_word_sep(b)
}

fn add_token(
    tokens: &mut Vec<String>,
    seen: &mut HashSet<String>,
    limit: Option<usize>,
    raw: &str,
) {
    if let Some(max_len) = limit {
        if tokens.len() >= max_len {
            return;
        }
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let lowered = trimmed.to_lowercase();
    if lowered.chars().count() <= MAX_TERM_CHARS && seen.insert(lowered.clone()) {
        tokens.push(lowered);
    }
}

/// Tokenize `text` identically to Python `lib.knowledge.store.search_tokens`.
pub fn search_tokens(text: &str, cap: Option<i64>) -> Vec<String> {
    let limit = match cap {
        Some(c) if c <= 0 => return Vec::new(),
        Some(c) => Some(c as usize),
        None => None,
    };

    let mut tokens: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // Pass 1: ASCII words `[A-Za-z0-9][A-Za-z0-9_.+/#-]*` + subparts on `[_.+/#-]+`.
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphanumeric() {
            let start = i;
            i += 1;
            while i < bytes.len() && is_word_cont(bytes[i]) {
                i += 1;
            }
            let word = &text[start..i];
            add_token(&mut tokens, &mut seen, limit, word);
            let mut p = start;
            while p < i {
                while p < i && is_word_sep(bytes[p]) {
                    p += 1;
                }
                let ps = p;
                while p < i && !is_word_sep(bytes[p]) {
                    p += 1;
                }
                if p - ps >= 2 {
                    add_token(&mut tokens, &mut seen, limit, &text[ps..p]);
                }
            }
            if let Some(max_len) = limit {
                if tokens.len() >= max_len {
                    return tokens;
                }
            }
        } else {
            i += 1;
        }
    }

    // Pass 2: CJK runs `[\u3400-\u4dbf\u4e00-\u9fff]+` -> unigram if len==1, else bi/tri-grams.
    let mut run_starts: Vec<usize> = Vec::new();
    let mut run_end: usize = 0;

    let flush_run = |run_starts: &mut Vec<usize>,
                     run_end: usize,
                     text: &str,
                     tokens: &mut Vec<String>,
                     seen: &mut HashSet<String>| {
        let count = run_starts.len();
        if count == 0 {
            return;
        }
        let mut push_gram = |s: &str| -> bool {
            if let Some(max_len) = limit {
                if tokens.len() >= max_len {
                    return true;
                }
            }
            if seen.insert(s.to_owned()) {
                tokens.push(s.to_owned());
            }
            limit.is_some_and(|max_len| tokens.len() >= max_len)
        };
        if count == 1 {
            let s = &text[run_starts[0]..run_end];
            let _ = push_gram(s);
        } else {
            for n in [2usize, 3usize] {
                if count >= n {
                    for idx in 0..=count - n {
                        let b_start = run_starts[idx];
                        let b_end = if idx + n < count {
                            run_starts[idx + n]
                        } else {
                            run_end
                        };
                        if push_gram(&text[b_start..b_end]) {
                            run_starts.clear();
                            return;
                        }
                    }
                }
            }
        }
        run_starts.clear();
    };

    for (bpos, ch) in text.char_indices() {
        if is_cjk(ch) {
            run_starts.push(bpos);
            run_end = bpos + ch.len_utf8();
        } else if !run_starts.is_empty() {
            flush_run(&mut run_starts, run_end, text, &mut tokens, &mut seen);
            if let Some(max_len) = limit {
                if tokens.len() >= max_len {
                    return tokens;
                }
            }
        }
    }
    if !run_starts.is_empty() {
        flush_run(&mut run_starts, run_end, text, &mut tokens, &mut seen);
    }

    tokens
}

/// Build the tokenized FTS index string for one chunk.
pub fn index_text(name: &str, section: &str, content: &str, cap: Option<i64>) -> String {
    let combined = format!("{name} {section} {section} {content}");
    search_tokens(&combined, cap).join(" ")
}

/// RPC: `knowledge_search_tokens`
pub fn op_search_tokens(payload: &Value) -> StudioResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let cap = payload.get("cap").and_then(Value::as_i64);
    Ok(json!(search_tokens(text, cap)))
}

/// RPC: `knowledge_index_text`
pub fn op_index_text(payload: &Value) -> StudioResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let section = payload.get("section").and_then(Value::as_str).unwrap_or("");
    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    let cap = payload.get("cap").and_then(Value::as_i64);
    Ok(Value::String(index_text(name, section, content, cap)))
}

/// RPC: `knowledge_indexed_chunks` (single-call batch for arbitrarily large chunk lists).
pub fn op_indexed_chunks(payload: &Value) -> StudioResult<Value> {
    let display_name = payload
        .get("display_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let chunks = payload
        .get("chunks")
        .and_then(Value::as_array)
        .ok_or_else(|| StudioError::value_error("missing array field 'chunks'"))?;

    let mut out = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let obj = chunk
            .as_object()
            .ok_or_else(|| StudioError::type_error("chunk entry must be an object"))?;
        let ordinal = obj
            .get("ordinal")
            .cloned()
            .ok_or_else(|| StudioError::key_error("ordinal"))?;
        let content_val = obj
            .get("content")
            .ok_or_else(|| StudioError::key_error("content"))?;
        let content = content_val.as_str().unwrap_or("");
        let section = obj.get("section").and_then(Value::as_str).unwrap_or("");
        let location = obj.get("location").and_then(Value::as_str).unwrap_or("");
        let assets = match obj.get("assets") {
            Some(Value::Array(arr)) => Value::Array(arr.clone()),
            _ => Value::Array(Vec::new()),
        };
        let search_text = index_text(display_name, section, content, None);

        let mut item = Map::with_capacity(6);
        item.insert("ordinal".into(), ordinal);
        item.insert("section".into(), Value::String(section.to_owned()));
        item.insert("location".into(), Value::String(location.to_owned()));
        item.insert("content".into(), Value::String(content.to_owned()));
        item.insert("search_text".into(), Value::String(search_text));
        item.insert("assets".into(), assets);
        out.push(Value::Object(item));
    }
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_search_tokens_ascii_and_subparts_and_cjk() {
        let toks = search_tokens("ATLAS-NEBULA_v2 边缘计算 啊", None);
        assert_eq!(
            toks,
            vec![
                "atlas-nebula_v2",
                "atlas",
                "nebula",
                "v2",
                "边缘",
                "缘计",
                "计算",
                "边缘计",
                "缘计算",
                "啊",
            ]
        );
    }

    #[test]
    fn test_overlong_ascii_dropped_but_subparts_kept() {
        let long_word = format!("{}_watermark", "A".repeat(150));
        let toks = search_tokens(&long_word, None);
        assert_eq!(toks, vec!["watermark"]);
    }

    #[test]
    fn test_cap_zero_and_positive() {
        assert!(search_tokens("hello world", Some(0)).is_empty());
        assert_eq!(
            search_tokens("alpha beta gamma", Some(2)),
            vec!["alpha", "beta"]
        );
    }
}
