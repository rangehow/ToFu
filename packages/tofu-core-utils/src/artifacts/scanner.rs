//! Linear-time assistant prose scanner for inline renderable artifacts
//! (fenced ```/~~~ blocks, inline code masking, and bare HTML documents).

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::CoreUtilsResult;

use super::{opt_i64, opt_str};

fn inline_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`[^`\n]+?`").expect("valid inline code regex"))
}

fn doctype_open_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<!doctype\s+html[^>]*>").expect("valid doctype regex"))
}

fn bare_html_open_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<html(?:\s[^>]*)?>").expect("valid bare html regex"))
}

fn html_close_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</html\s*>").expect("valid html close regex"))
}

fn md_h1_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\s*#\s+(.+?)\s*$").expect("valid md h1 regex"))
}

fn html_title_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<title[^>]*>\s*(.*?)\s*</title>").expect("valid html title regex")
    })
}

fn svg_title_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("valid svg title regex"))
}

fn tag_strip_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>").expect("valid tag strip regex"))
}

pub(crate) fn lang_to_format(lang: &str) -> Option<&'static str> {
    let tag = lang.split_whitespace().next()?.to_lowercase();
    match tag.as_str() {
        "html" | "htm" | "xhtml" => Some("html"),
        "markdown" | "md" | "mdx" => Some("markdown"),
        "svg" => Some("svg"),
        _ => None,
    }
}

pub(crate) fn extract_title(content: &str, fmt: &str) -> String {
    match fmt {
        "markdown" => md_h1_re()
            .captures(content)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().trim().chars().take(200).collect())
            .unwrap_or_default(),
        "html" => html_title_re()
            .captures(content)
            .and_then(|c| c.get(1))
            .map(|m| {
                tag_strip_re()
                    .replace_all(m.as_str(), "")
                    .trim()
                    .chars()
                    .take(200)
                    .collect()
            })
            .unwrap_or_default(),
        "svg" => svg_title_re()
            .captures(content)
            .and_then(|c| c.get(1))
            .map(|m| {
                tag_strip_re()
                    .replace_all(m.as_str(), "")
                    .trim()
                    .chars()
                    .take(200)
                    .collect()
            })
            .unwrap_or_default(),
        _ => String::new(),
    }
}

struct FenceMatch<'a> {
    start: usize,
    end: usize,
    lang: &'a str,
    body_start: usize,
    body_end: usize,
    body: &'a str,
}

/// Linear-time exact equivalent of Python's
/// `r'(?:^|\n)(?P<fence>```|~~~)(?P<lang>[^\n`]*)\n(?P<body>.*?)(?:\n)(?P=fence)(?=\n|$)'`
/// with `re.DOTALL`, avoiding catastrophic backtracking on multi-megabyte bodies.
fn find_all_fences(text: &str) -> Vec<FenceMatch<'_>> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut no_more_backtick_close = false;
    let mut no_more_tilde_close = false;

    while pos < n {
        let (match_start, fence_start) =
            if pos == 0 && (text.starts_with("```") || text.starts_with("~~~")) {
                (0, 0)
            } else if bytes[pos] == b'\n'
                && pos + 1 < n
                && (text[pos + 1..].starts_with("```") || text[pos + 1..].starts_with("~~~"))
            {
                (pos, pos + 1)
            } else {
                match bytes[pos + 1..].iter().position(|&b| b == b'\n') {
                    Some(rel) => {
                        pos = pos + 1 + rel;
                        continue;
                    }
                    None => break,
                }
            };

        let is_backtick = bytes[fence_start] == b'`';
        let lang_start = fence_start + 3;
        let mut i = lang_start;
        let mut valid_lang = false;
        while i < n {
            if bytes[i] == b'\n' {
                valid_lang = true;
                break;
            }
            if bytes[i] == b'`' {
                break;
            }
            i += 1;
        }
        if !valid_lang {
            match bytes[i..].iter().position(|&b| b == b'\n') {
                Some(rel) => {
                    pos = i + rel;
                    continue;
                }
                None => break,
            }
        }
        let nl_pos = i;
        let body_start = nl_pos + 1;

        let already_exhausted = if is_backtick {
            no_more_backtick_close
        } else {
            no_more_tilde_close
        };
        let mut found_close = None;
        if !already_exhausted && body_start < n {
            let needle = if is_backtick { "\n```" } else { "\n~~~" };
            let mut search_from = body_start;
            while let Some(rel) = text[search_from..].find(needle) {
                let close_nl = search_from + rel;
                let after_fence = close_nl + 4;
                if after_fence == n || bytes[after_fence] == b'\n' {
                    found_close = Some((close_nl, after_fence));
                    break;
                }
                search_from = close_nl + 1;
            }
        }

        if let Some((body_end, match_end)) = found_close {
            out.push(FenceMatch {
                start: match_start,
                end: match_end,
                lang: &text[lang_start..nl_pos],
                body_start,
                body_end,
                body: &text[body_start..body_end],
            });
            pos = match_end;
        } else {
            if is_backtick {
                no_more_backtick_close = true;
            } else {
                no_more_tilde_close = true;
            }
            pos = nl_pos;
        }
    }
    out
}

/// Fast monotonic UTF-8 byte-index to Unicode char-index converter.
struct CharCursor<'a> {
    text: &'a str,
    is_ascii: bool,
    byte_pos: usize,
    char_pos: usize,
}

impl<'a> CharCursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            is_ascii: text.is_ascii(),
            byte_pos: 0,
            char_pos: 0,
        }
    }

    fn char_index(&mut self, byte_idx: usize) -> usize {
        if self.is_ascii {
            return byte_idx;
        }
        if byte_idx < self.byte_pos {
            self.byte_pos = 0;
            self.char_pos = 0;
        }
        self.char_pos += self.text[self.byte_pos..byte_idx].chars().count();
        self.byte_pos = byte_idx;
        self.char_pos
    }
}

fn detect_fenced_blocks(
    text: &str,
    min_fence_bytes: usize,
    min_fence_lines: usize,
    max_bytes: usize,
) -> (Vec<Value>, Vec<Value>) {
    let mut out = Vec::new();
    let mut skipped_oversize = Vec::new();
    let mut cursor = CharCursor::new(text);

    for (i, m) in find_all_fences(text).into_iter().enumerate() {
        let Some(fmt) = lang_to_format(m.lang) else {
            continue;
        };
        if m.body.trim().is_empty() {
            continue;
        }
        let size = m.body.len();
        let line_count = m.body.as_bytes().iter().filter(|&&b| b == b'\n').count() + 1;
        if size < min_fence_bytes && line_count < min_fence_lines {
            continue;
        }
        if max_bytes > 0 && size > max_bytes {
            skipped_oversize.push(json!({
                "format": fmt,
                "size": size,
                "cap": max_bytes,
            }));
            continue;
        }
        let extracted = extract_title(m.body, fmt);
        let title = if extracted.is_empty() {
            format!("inline.{fmt}")
        } else {
            extracted
        };
        let start_char = cursor.char_index(m.body_start);
        let end_char = cursor.char_index(m.body_end);
        out.push(json!({
            "format": fmt,
            "content": m.body,
            "title": title,
            "source_ref": {
                "kind": "fence",
                "language": m.lang.trim(),
                "fence_index": i,
                "start": start_char,
                "end": end_char,
            },
            "source": "inline_fence",
        }));
    }
    (out, skipped_oversize)
}

fn mask_all_code_regions(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for m in find_all_fences(text) {
        spans.push((m.start, m.end));
    }
    for m in inline_code_re().find_iter(text) {
        spans.push((m.start(), m.end()));
    }
    if spans.is_empty() {
        return text.to_owned();
    }
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (s, e) in spans {
        match merged.last_mut() {
            Some(last) if s <= last.1 => {
                last.1 = last.1.max(e);
            }
            _ => merged.push((s, e)),
        }
    }

    let mut out = String::with_capacity(text.len());
    let mut span_idx = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        while span_idx < merged.len() && byte_idx >= merged[span_idx].1 {
            span_idx += 1;
        }
        if span_idx < merged.len() && byte_idx >= merged[span_idx].0 && ch != '\n' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn find_html_doc_spans(text: &str, open_rx: &Regex) -> Vec<(usize, usize)> {
    let close_rx = html_close_re();
    let mut spans = Vec::new();
    let mut pos = 0usize;
    let n = text.len();
    while pos < n {
        let Some(open) = open_rx.find_at(text, pos) else {
            break;
        };
        let start = open.start();
        let end = match close_rx.find_at(text, open.end()) {
            Some(close) => close.end(),
            None => n,
        };
        spans.push((start, end));
        pos = end;
    }
    spans
}

fn detect_bare_html_docs(text: &str, min_doc_bytes: usize, max_bytes: usize) -> Vec<Value> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen_spans: Vec<(usize, usize)> = Vec::new();
    let mut cursor = CharCursor::new(text);

    for open_rx in [doctype_open_re(), bare_html_open_re()] {
        for (start, end) in find_html_doc_spans(text, open_rx) {
            if seen_spans.iter().any(|&(s, e)| start < e && end > s) {
                continue;
            }
            let body = &text[start..end];
            let size = body.len();
            if size < min_doc_bytes || (max_bytes > 0 && size > max_bytes) {
                continue;
            }
            let extracted = extract_title(body, "html");
            let title = if extracted.is_empty() {
                "inline.html".to_owned()
            } else {
                extracted
            };
            let start_char = cursor.char_index(start);
            let end_char = cursor.char_index(end);
            out.push(json!({
                "format": "html",
                "content": body,
                "title": title,
                "source_ref": {
                    "kind": "doc",
                    "start": start_char,
                    "end": end_char,
                },
                "source": "inline_doc",
            }));
            seen_spans.push((start, end));
        }
    }
    out
}

pub fn op_lang_to_format(payload: &Value) -> CoreUtilsResult<Value> {
    let lang = opt_str(payload, "lang").unwrap_or("");
    Ok(match lang_to_format(lang) {
        Some(fmt) => Value::String(fmt.to_owned()),
        None => Value::Null,
    })
}

pub fn op_extract_title(payload: &Value) -> CoreUtilsResult<Value> {
    let content = opt_str(payload, "content").unwrap_or("");
    let fmt = opt_str(payload, "format").unwrap_or("");
    Ok(Value::String(extract_title(content, fmt)))
}

pub fn op_detect_fenced_blocks(payload: &Value) -> CoreUtilsResult<Value> {
    let text = opt_str(payload, "text").unwrap_or("");
    let min_bytes = opt_i64(payload, "min_fence_bytes").unwrap_or(2048).max(0) as usize;
    let min_lines = opt_i64(payload, "min_fence_lines").unwrap_or(80).max(0) as usize;
    let max_bytes = opt_i64(payload, "max_bytes").unwrap_or(0).max(0) as usize;
    let (blocks, skipped) = detect_fenced_blocks(text, min_bytes, min_lines, max_bytes);
    Ok(json!({
        "blocks": blocks,
        "skipped_oversize": skipped,
    }))
}

pub fn op_all_fence_spans(payload: &Value) -> CoreUtilsResult<Value> {
    let text = opt_str(payload, "text").unwrap_or("");
    let mut cursor = CharCursor::new(text);
    let spans: Vec<Value> = find_all_fences(text)
        .into_iter()
        .map(|m| json!([cursor.char_index(m.start), cursor.char_index(m.end)]))
        .collect();
    Ok(Value::Array(spans))
}

pub fn op_all_inline_code_spans(payload: &Value) -> CoreUtilsResult<Value> {
    let text = opt_str(payload, "text").unwrap_or("");
    let mut cursor = CharCursor::new(text);
    let spans: Vec<Value> = inline_code_re()
        .find_iter(text)
        .map(|m| json!([cursor.char_index(m.start()), cursor.char_index(m.end())]))
        .collect();
    Ok(Value::Array(spans))
}

pub fn op_mask_code_regions(payload: &Value) -> CoreUtilsResult<Value> {
    let text = opt_str(payload, "text").unwrap_or("");
    Ok(Value::String(mask_all_code_regions(text)))
}

pub fn op_detect_bare_html_docs(payload: &Value) -> CoreUtilsResult<Value> {
    let text = opt_str(payload, "text").unwrap_or("");
    let min_doc_bytes = opt_i64(payload, "min_doc_bytes").unwrap_or(200).max(0) as usize;
    let max_bytes = opt_i64(payload, "max_bytes").unwrap_or(0).max(0) as usize;
    Ok(Value::Array(detect_bare_html_docs(
        text,
        min_doc_bytes,
        max_bytes,
    )))
}

pub fn op_extract_candidates(payload: &Value) -> CoreUtilsResult<Value> {
    let text = opt_str(payload, "text").unwrap_or("");
    let min_fence_bytes = opt_i64(payload, "min_fence_bytes").unwrap_or(2048).max(0) as usize;
    let min_fence_lines = opt_i64(payload, "min_fence_lines").unwrap_or(80).max(0) as usize;
    let min_doc_bytes = opt_i64(payload, "min_doc_bytes").unwrap_or(200).max(0) as usize;
    let max_bytes = opt_i64(payload, "max_bytes").unwrap_or(0).max(0) as usize;

    let (mut fence_blocks, skipped) =
        detect_fenced_blocks(text, min_fence_bytes, min_fence_lines, max_bytes);
    let fence_count = fence_blocks.len();
    let masked = mask_all_code_regions(text);
    let doc_blocks = detect_bare_html_docs(&masked, min_doc_bytes, max_bytes);
    let doc_count = doc_blocks.len();
    fence_blocks.extend(doc_blocks);
    Ok(json!({
        "candidates": fence_blocks,
        "fence_count": fence_count,
        "doc_count": doc_count,
        "skipped_oversize": skipped,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fence_detection_and_prose_masking_avoid_false_positives() {
        let prose = format!(
            "Here is some explanation.\n\n```python\nbody = '<html>{}</html>'\n```\n\nWe mention `</html>`.\n",
            "hello world ".repeat(60)
        );
        let res = op_extract_candidates(&json!({ "text": prose })).unwrap();
        assert_eq!(res["candidates"].as_array().unwrap().len(), 0);

        let html = format!(
            "<!doctype html><html><head><title>Big Doc</title></head><body>{}</body></html>",
            "<p>hello world </p>".repeat(200)
        );
        let fenced = format!("Report:\n\n```html\n{html}\n```\n");
        let res2 = op_extract_candidates(&json!({ "text": fenced })).unwrap();
        let cands = res2["candidates"].as_array().unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0]["source"], "inline_fence");
        assert_eq!(cands[0]["title"], "Big Doc");
    }

    #[test]
    fn unicode_markdown_title_and_offsets_match_char_indices() {
        let body = format!("# 标题\n\n{}", "中文段落 ".repeat(200));
        let msg = format!("前言\n```markdown\n{body}\n```");
        let (blocks, _) = detect_fenced_blocks(&msg, 2048, 80, 0);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["title"], "标题");
        let start = blocks[0]["source_ref"]["start"].as_u64().unwrap() as usize;
        // "前言\n```markdown\n" has 2 + 1 + 11 + 1 = 15 Unicode chars.
        assert_eq!(start, 15);
    }

    #[test]
    fn handles_multi_megabyte_html_in_linear_time() {
        let body = format!(
            "<!doctype html><html><!--{}--><p>late</p></html>",
            "x".repeat(3 * 1024 * 1024)
        );
        let msg = format!("```html\n{body}\n```");
        let (fenced, _) = detect_fenced_blocks(&msg, 2048, 80, 0);
        assert_eq!(fenced.len(), 1);
        let bare = detect_bare_html_docs(&body, 200, 0);
        assert_eq!(bare.len(), 1);
        let (capped, skipped) = detect_fenced_blocks(&msg, 2048, 80, 1024);
        assert!(capped.is_empty());
        assert_eq!(skipped.len(), 1);
    }
}
