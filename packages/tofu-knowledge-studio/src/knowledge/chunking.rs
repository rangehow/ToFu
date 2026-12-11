//! Structure-aware document chunking for the local knowledge base.
//!
//! Pure-Rust parity port of `packages/tofu-knowledge-studio/src`.

use crate::error::StudioResult;
use crate::util::char_suffix;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

const TARGET_CHARS: usize = 1800;
const MAX_CHARS: usize = 2600;
const OVERLAP_CHARS: usize = 240;

fn heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s{0,3}(#{1,6})\s+(.+?)\s*$").expect("valid heading regex"))
}

fn numbered_heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:(?:[一二三四五六七八九十百]+|\d+(?:\.\d+)*)[、.．]|【[^】]+】)")
            .expect("valid numbered heading regex")
    })
}

fn sheet_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*##\s+(?:Sheet|Worksheet)\s*:\s*(.+?)\s*$").expect("valid sheet regex")
    })
}

fn table_separator_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*\|(?:\s*:?-+:?\s*\|)+\s*$").expect("valid table separator regex")
    })
}

fn trailing_ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t]+\n").expect("valid trailing ws regex"))
}

fn multi_nl_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n{4,}").expect("valid multi nl regex"))
}

/// Python-equivalent `str.splitlines()` (without keeping line endings).
pub fn py_splitlines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            lines.push(&s[start..i]);
            i += 1;
            start = i;
        } else if b == b'\r' {
            lines.push(&s[start..i]);
            i += 1;
            if i < bytes.len() && bytes[i] == b'\n' {
                i += 1;
            }
            start = i;
        } else if matches!(b, 0x0b | 0x0c | 0x1c | 0x1d | 0x1e) {
            lines.push(&s[start..i]);
            i += 1;
            start = i;
        } else if b >= 0x80 {
            let ch = s[i..].chars().next().unwrap_or('\0');
            let clen = ch.len_utf8();
            if matches!(ch, '\u{0085}' | '\u{2028}' | '\u{2029}') {
                lines.push(&s[start..i]);
                i += clen;
                start = i;
            } else {
                i += clen;
            }
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        lines.push(&s[start..]);
    }
    lines
}

/// Python-equivalent whitespace check including ASCII control separators (`\x1c`..`\x1f`).
#[inline]
pub fn py_is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\x1c'..='\x1f')
}

#[inline]
pub fn py_trim(s: &str) -> &str {
    s.trim_matches(py_is_space)
}

#[inline]
pub fn py_trim_start(s: &str) -> &str {
    s.trim_start_matches(py_is_space)
}

fn clean(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let normalized = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\0', "");
    let step1 = trailing_ws_re().replace_all(&normalized, "\n");
    let step2 = multi_nl_re().replace_all(&step1, "\n\n\n");
    py_trim(&step2).to_owned()
}

fn rich_heading(line: &str) -> String {
    let stripped = py_trim(line);
    if !stripped.starts_with("**")
        || stripped.chars().count() > 220
        || stripped.matches("**").count() < 2
    {
        return String::new();
    }
    let candidate = py_trim(&stripped.replace("**", "")).to_owned();
    if candidate.is_empty() || candidate.contains("返回主页面") {
        return String::new();
    }
    if numbered_heading_re().is_match(&candidate) {
        return candidate;
    }
    if (candidate.contains(" — ") || candidate.contains(" – ")) && candidate.chars().count() <= 140
    {
        return candidate;
    }
    String::new()
}

fn sections(text: &str) -> Vec<(String, Vec<(usize, String)>)> {
    let mut out: Vec<(String, Vec<(usize, String)>)> = Vec::new();
    let mut title = String::new();
    let mut buf: Vec<(usize, String)> = Vec::new();

    for (idx, line) in py_splitlines(text).into_iter().enumerate() {
        let line_no = idx + 1;
        let heading = match heading_re().captures(line) {
            Some(caps) => caps
                .get(2)
                .map(|m| py_trim(m.as_str()).to_owned())
                .unwrap_or_default(),
            None => rich_heading(line),
        };
        if !heading.is_empty() && !buf.is_empty() {
            out.push((title.clone(), std::mem::take(&mut buf)));
        }
        if !heading.is_empty() {
            title = py_trim(&heading.replace('*', "")).to_owned();
        }
        buf.push((line_no, line.to_owned()));
    }
    if !buf.is_empty() {
        out.push((title, buf));
    }
    out
}

/// Split a long line on sentence punctuation `(?<=[。！？.!?；;])\s*` matching Python `re.split`.
fn split_sentences(line: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0usize;
    let mut iter = line.char_indices().peekable();
    while let Some((bpos, ch)) = iter.next() {
        if matches!(ch, '。' | '！' | '？' | '.' | '!' | '?' | '；' | ';') {
            let after_punct = bpos + ch.len_utf8();
            pieces.push(&line[start..after_punct]);
            let mut next_start = after_punct;
            while let Some(&(ws_pos, ws_ch)) = iter.peek() {
                if py_is_space(ws_ch) {
                    next_start = ws_pos + ws_ch.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            start = next_start;
        }
    }
    if start < line.len() {
        pieces.push(&line[start..]);
    }
    pieces
}

fn split_long_line(line: &str) -> Vec<(String, usize)> {
    let char_len = line.chars().count();
    if char_len <= MAX_CHARS {
        return vec![(line.to_owned(), char_len)];
    }
    let mut out: Vec<(String, usize)> = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for piece in split_sentences(line) {
        if piece.is_empty() {
            continue;
        }
        let piece_len = piece.chars().count();
        if !current.is_empty() && current_len + piece_len > MAX_CHARS {
            let overlap = char_suffix(&current, OVERLAP_CHARS).to_owned();
            let overlap_len = overlap.chars().count();
            out.push((current, current_len));
            current = overlap;
            current.push_str(piece);
            current_len = overlap_len + piece_len;
        } else {
            current.push_str(piece);
            current_len += piece_len;
        }
    }
    if !current.is_empty() {
        out.push((current, current_len));
    }
    out
}

/// Chunk `text` identically to `lib.knowledge.chunking.chunk_document`.
pub fn chunk_document(text: &str) -> Vec<Value> {
    let cleaned = clean(text);
    if cleaned.is_empty() {
        return Vec::new();
    }

    let mut chunks: Vec<Value> = Vec::new();
    let mut ordinal: usize = 0;

    for (section, numbered_lines) in sections(&cleaned) {
        let mut expanded: Vec<(usize, String, usize)> = Vec::with_capacity(numbered_lines.len());
        for (line_no, line) in &numbered_lines {
            for (piece, plen) in split_long_line(line) {
                expanded.push((*line_no, piece, plen));
            }
        }

        let sheet_name: Option<String> = numbered_lines
            .first()
            .and_then(|(_, first_line)| sheet_re().captures(first_line))
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_owned());

        let mut start: usize = 0;
        let mut table_header: Vec<String> = Vec::new();

        while start < expanded.len() {
            let mut end = start;
            let mut size = 0usize;
            let mut lines: Vec<String> = Vec::new();

            while end < expanded.len() {
                let added = expanded[end].2 + 1;
                if !lines.is_empty() && size + added > TARGET_CHARS {
                    break;
                }
                lines.push(expanded[end].1.clone());
                size += added;
                end += 1;
                if size >= MAX_CHARS {
                    break;
                }
            }

            // Merge tiny trailing fragment (<= 2 lines) if within MAX_CHARS.
            if end < expanded.len() && expanded.len() - end <= 2 && size < MAX_CHARS {
                while end < expanded.len() {
                    let added = expanded[end].2 + 1;
                    if size + added > MAX_CHARS {
                        break;
                    }
                    lines.push(expanded[end].1.clone());
                    size += added;
                    end += 1;
                }
            }

            // Track Markdown table headers and repeat on continuation chunks.
            if lines.len() >= 2 {
                for i in 0..lines.len() - 1 {
                    if py_trim_start(&lines[i]).starts_with('|')
                        && table_separator_re().is_match(&lines[i + 1])
                    {
                        table_header = vec![lines[i].clone(), lines[i + 1].clone()];
                    }
                }
            }
            if start > 0
                && !table_header.is_empty()
                && !lines.is_empty()
                && py_trim_start(&lines[0]).starts_with('|')
            {
                let already_prefixed =
                    lines.len() >= 2 && lines[0] == table_header[0] && lines[1] == table_header[1];
                if !already_prefixed {
                    let mut prefixed = Vec::with_capacity(lines.len() + 2);
                    prefixed.push(table_header[0].clone());
                    prefixed.push(table_header[1].clone());
                    prefixed.extend(lines);
                    lines = prefixed;
                }
            }

            let joined = lines.join("\n");
            let content = py_trim(&joined).to_owned();
            if !content.is_empty() {
                let first_line = expanded[start].0;
                let last_line = expanded[start.max(end.saturating_sub(1))].0;
                let location = match &sheet_name {
                    Some(name) => format!("sheet {name}, lines {first_line}-{last_line}"),
                    None => format!("lines {first_line}-{last_line}"),
                };
                let mut obj = Map::with_capacity(4);
                obj.insert("ordinal".into(), json!(ordinal));
                obj.insert("section".into(), Value::String(section.clone()));
                obj.insert("location".into(), Value::String(location));
                obj.insert("content".into(), Value::String(content));
                chunks.push(Value::Object(obj));
                ordinal += 1;
            }

            if end >= expanded.len() {
                break;
            }
            let mut overlap = 0usize;
            let mut next_start = end;
            while next_start > start + 1 && overlap < OVERLAP_CHARS {
                next_start -= 1;
                overlap += expanded[next_start].2 + 1;
            }
            start = (start + 1).max(next_start);
        }
    }

    chunks
}

/// RPC: `knowledge_chunk_document`
pub fn op_chunk_document(payload: &Value) -> StudioResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    Ok(Value::Array(chunk_document(text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bold_pdf_headings_split_handbook() {
        let handbook = "# **办公电脑配置指引**\n\n\
            **一、大象 — 与公司同事进行业务沟通**\n\n\
            统一通讯软件大象，公司电脑默认安装客户端。\n\n\
            **二、邮件系统 — 查看公司邮件**\n\n\
            网页版邮箱或大象 App 均可使用。\n\n\
            **返回主页面**\n\n\
            **三、Zoom — 召开或参与视频会议**\n\n\
            Zoom 客户端需要完成安装。";
        let chunks = chunk_document(handbook);
        assert_eq!(chunks.len(), 4);
        assert_eq!(chunks[0]["section"], "办公电脑配置指引");
        assert_eq!(chunks[1]["section"], "一、大象 — 与公司同事进行业务沟通");
        assert_eq!(chunks[2]["section"], "二、邮件系统 — 查看公司邮件");
        assert_eq!(chunks[3]["section"], "三、Zoom — 召开或参与视频会议");
    }

    #[test]
    fn test_sheet_table_header_carryover() {
        let mut lines = vec![
            "## Sheet: Inventory".to_owned(),
            "| Item | Owner |".to_owned(),
            "| --- | --- |".to_owned(),
        ];
        for i in 0..80 {
            lines.push(format!("| Widget-{i:03} | Department-{i:03} |"));
        }
        let chunks = chunk_document(&lines.join("\n"));
        assert!(chunks.len() >= 2);
        assert!(chunks[0]["location"]
            .as_str()
            .unwrap()
            .starts_with("sheet Inventory, lines "));
        assert!(chunks[1]["content"]
            .as_str()
            .unwrap()
            .starts_with("| Item | Owner |\n| --- | --- |"));
    }
}
