//! Pure-Rust HTML readability, Markdown extraction, charset decoding, streaming
//! restoration, fragment focusing, publication date parsing, and HTML SERP parsers.
//!
//! Built directly on `crate::html::tokenizer` and `crate::html::tree::Dom` with
//! zero CPython / lxml / trafilatura / bs4 / dateutil dependencies.

use std::collections::{HashMap, HashSet};

use chrono::{Datelike, NaiveDate, NaiveDateTime, Utc};
use encoding_rs::Encoding;
use percent_encoding::percent_decode_str;

use crate::chars;
use crate::html::extract::{extract_document, Rendering};
use crate::html::tokenizer::parse;
use crate::html::tree::{Attr, Data, Dom, StrKind, ROOT};
use crate::pyre::{collapse_runs, starts_with_ci, strip, word_boundary};
use crate::pyurl;
use crate::safety::{is_bot_extracted_text, is_bot_protection_html, looks_like_login_wall};
use crate::vertical_parsers::{decode_bing_redirect_url, unwrap_ddg_url, EngineRow};

/// Extract the declared character encoding from a Content-Type header.
pub fn parse_charset_from_ct(ct: &str) -> Option<String> {
    ct.split(';').skip(1).find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        let value = value.trim().trim_matches(['"', '\'']);
        (key.trim().eq_ignore_ascii_case("charset") && !value.is_empty()).then(|| value.to_owned())
    })
}

// ═══════════════════════════════════════════════════════
//  Charset Decoding (`decode_html_bytes`)
// ═══════════════════════════════════════════════════════

const CATCHALL_CHARSETS: &[&str] = &["iso-8859-1", "latin-1", "latin1", "ascii", "us-ascii"];

fn sniff_meta_charset(raw: &[u8]) -> Option<String> {
    let head = &raw[..raw.len().min(4096)];
    let lower: Vec<u8> = head.iter().map(|b| b.to_ascii_lowercase()).collect();
    let needle = b"charset";
    let mut pos = 0;
    while let Some(rel) = lower[pos..].windows(needle.len()).position(|w| w == needle) {
        let mut i = pos + rel + needle.len();
        while i < lower.len() && lower[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= lower.len() || lower[i] != b'=' {
            pos += rel + needle.len();
            continue;
        }
        i += 1;
        while i < lower.len() && lower[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < lower.len() && (lower[i] == b'"' || lower[i] == b'\'') {
            i += 1;
        }
        while i < lower.len() && lower[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        while i < head.len()
            && (head[i].is_ascii_alphanumeric() || head[i] == b'-' || head[i] == b'_')
        {
            i += 1;
        }
        if i > start {
            if let Ok(s) = std::str::from_utf8(&head[start..i]) {
                return Some(s.to_string());
            }
        }
        pos = i;
    }
    None
}

fn decode_utf32_strict(bytes: &[u8], little_endian: bool) -> Option<String> {
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = String::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        let arr = [chunk[0], chunk[1], chunk[2], chunk[3]];
        let code = if little_endian {
            u32::from_le_bytes(arr)
        } else {
            u32::from_be_bytes(arr)
        };
        out.push(char::from_u32(code)?);
    }
    Some(out)
}

fn decode_utf16_strict(bytes: &[u8], little_endian: bool) -> Option<String> {
    if bytes.len() % 2 != 0 {
        return None;
    }
    let units = bytes.chunks_exact(2).map(|c| {
        if little_endian {
            u16::from_le_bytes([c[0], c[1]])
        } else {
            u16::from_be_bytes([c[0], c[1]])
        }
    });
    let mut out = String::with_capacity(bytes.len() / 2);
    for decoded in char::decode_utf16(units) {
        out.push(decoded.ok()?);
    }
    Some(out)
}

/// Decode standard RFC 4648 base64 into raw bytes (zero external deps).
pub fn decode_base64_std(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(format!("invalid base64 byte: 0x{b:02x}")),
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

/// Decode raw HTTP bytes into UTF-8 text with BOM/meta/hint/CJK charset fallback.
/// Matches `tofu_search/fetch/utils:_decode_bytes`.
pub fn decode_html_bytes(raw: &[u8], hint: Option<&str>) -> (String, String) {
    if raw.is_empty() {
        return (String::new(), "utf-8".to_string());
    }
    // Check Unicode BOMs first (UTF-32 must precede UTF-16 because FF FE 00 00 starts with FF FE).
    if let Some(rest) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(s) = std::str::from_utf8(rest) {
            return (s.to_string(), "utf-8-sig".to_string());
        }
    } else if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE, 0x00, 0x00]) {
        if let Some(s) = decode_utf32_strict(rest, true) {
            return (s, "utf-32-le".to_string());
        }
    } else if let Some(rest) = raw.strip_prefix(&[0x00, 0x00, 0xFE, 0xFF]) {
        if let Some(s) = decode_utf32_strict(rest, false) {
            return (s, "utf-32-be".to_string());
        }
    } else if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        if let Some(s) = decode_utf16_strict(rest, true) {
            return (s, "utf-16-le".to_string());
        }
    } else if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        if let Some(s) = decode_utf16_strict(rest, false) {
            return (s, "utf-16-be".to_string());
        }
    }
    let meta_enc = sniff_meta_charset(raw);
    let mut cands: Vec<String> = Vec::new();
    if let Some(m) = meta_enc {
        cands.push(m);
    }
    cands.push("utf-8".to_string());
    if let Some(h) = hint {
        let norm = h.trim().to_ascii_lowercase().replace('_', "-");
        if !norm.is_empty() && !CATCHALL_CHARSETS.contains(&norm.as_str()) {
            cands.push(norm);
        }
    }
    for fb in ["gb18030", "gbk", "big5", "latin-1"] {
        cands.push(fb.to_string());
    }
    let mut seen: HashSet<String> = HashSet::new();
    for cand in cands {
        let key = cand.to_ascii_lowercase().replace('_', "-");
        if key.is_empty() || !seen.insert(key.clone()) {
            continue;
        }
        if key == "utf-8" || key == "utf8" {
            if let Ok(s) = std::str::from_utf8(raw) {
                return (s.to_string(), "utf-8".to_string());
            }
            continue;
        }
        if key == "latin-1" || key == "iso-8859-1" || key == "latin1" {
            let s: String = raw.iter().map(|&b| b as char).collect();
            return (s, "latin-1".to_string());
        }
        if let Some(enc) = Encoding::for_label(key.as_bytes()) {
            let (cow, _, had_errors) = enc.decode(raw);
            if !had_errors {
                return (cow.into_owned(), enc.name().to_lowercase());
            }
        }
    }
    (
        String::from_utf8_lossy(raw).into_owned(),
        "utf-8".to_string(),
    )
}

// ═══════════════════════════════════════════════════════
//  DOM Serialization & Visibility Helpers
// ═══════════════════════════════════════════════════════

const VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "keygen", "link", "menuitem",
    "meta", "param", "source", "track", "wbr",
];

const REMOVED_TAGS: &[&str] = &[
    "script", "style", "nav", "header", "footer", "aside", "iframe", "noscript", "form", "svg",
    "input", "select", "textarea",
];

const NOISE_WORDS: &[&str] = &[
    "cookie", "popup", "modal", "banner", "advert", "sidebar", "menu", "nav",
];

fn escape_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn serialize_node(dom: &Dom, id: usize, out: &mut String) {
    match &dom.nodes[id].data {
        Data::Str { kind, text } => match kind {
            StrKind::Comment => {
                out.push_str("<!--");
                out.push_str(text);
                out.push_str("-->");
            }
            StrKind::Doctype => {
                out.push_str("<!DOCTYPE ");
                out.push_str(text);
                out.push('>');
            }
            StrKind::Script | StrKind::Stylesheet => out.push_str(text),
            StrKind::CData => {
                out.push_str("<![CDATA[");
                out.push_str(text);
                out.push_str("]]>");
            }
            StrKind::Declaration => {
                out.push_str("<!");
                out.push_str(text);
                out.push('>');
            }
            StrKind::ProcessingInstruction => {
                out.push_str("<?");
                out.push_str(text);
                out.push('>');
            }
            _ => out.push_str(&escape_text(text)),
        },
        Data::Element { name, attrs } => {
            if name == "[document]" {
                for &child in &dom.nodes[id].children {
                    serialize_node(dom, child, out);
                }
                return;
            }
            out.push('<');
            out.push_str(name);
            for (k, v) in attrs {
                out.push(' ');
                out.push_str(k);
                let val = match v {
                    Attr::One(s) => s.clone(),
                    Attr::List(xs) => xs.join(" "),
                };
                out.push_str("=\"");
                out.push_str(&escape_attr(&val));
                out.push('"');
            }
            out.push('>');
            if VOID_TAGS.contains(&name.as_str()) {
                return;
            }
            for &child in &dom.nodes[id].children {
                serialize_node(dom, child, out);
            }
            out.push_str("</");
            out.push_str(name);
            out.push('>');
        }
    }
}

fn display_none(style: &str) -> bool {
    let c: Vec<char> = style.chars().collect();
    (0..c.len()).any(|p| {
        if !starts_with_ci(&c, p, "display") {
            return false;
        }
        let mut k = p + 7;
        while k < c.len() && chars::is_space(c[k]) {
            k += 1;
        }
        if c.get(k) != Some(&':') {
            return false;
        }
        k += 1;
        while k < c.len() && chars::is_space(c[k]) {
            k += 1;
        }
        starts_with_ci(&c, k, "none")
    })
}

fn explicitly_hidden(dom: &Dom, id: usize) -> bool {
    dom.attr(id, "hidden").is_some()
        || chars::lower(strip(&dom.attr_str(id, "aria-hidden").unwrap_or_default())) == "true"
        || display_none(&dom.attr_str(id, "style").unwrap_or_default())
}

fn noise_class(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let source: Vec<char> = value.chars().collect();
    let mut cleaned: Vec<char> = Vec::with_capacity(source.len());
    let mut i = 0;
    while i < source.len() {
        if source[i] == '[' {
            if let Some(close) = source[i + 1..].iter().position(|&c| c == ']') {
                i += close + 2;
                continue;
            }
        }
        cleaned.push(source[i]);
        i += 1;
    }
    (0..cleaned.len()).any(|p| {
        word_boundary(&cleaned, p)
            && NOISE_WORDS
                .iter()
                .any(|w| starts_with_ci(&cleaned, p, w) && word_boundary(&cleaned, p + w.len()))
    })
}

fn attr_has_noise_class(dom: &Dom, id: usize) -> bool {
    match dom.attr(id, "class") {
        None => false,
        Some(Attr::One(v)) => noise_class(v),
        Some(Attr::List(items)) => {
            items.iter().any(|v| noise_class(v))
                || (items.len() != 1 && noise_class(&items.join(" ")))
        }
    }
}

fn has_class(dom: &Dom, id: usize, wanted: &str) -> bool {
    match dom.attr(id, "class") {
        None => false,
        Some(Attr::One(v)) => v.split_whitespace().any(|c| c == wanted),
        Some(Attr::List(items)) => items.iter().any(|c| c == wanted),
    }
}

fn sanitize_dom(dom: &mut Dom) {
    for tag in REMOVED_TAGS {
        for node in dom.find_all_named(ROOT, tag) {
            dom.decompose(node);
        }
    }
    let hidden: Vec<usize> = dom
        .descendants(ROOT)
        .into_iter()
        .filter(|&n| dom.is_element(n) && explicitly_hidden(dom, n))
        .collect();
    for node in hidden {
        dom.decompose(node);
    }
    let noisy: Vec<usize> = dom
        .descendants(ROOT)
        .into_iter()
        .filter(|&n| dom.is_element(n) && attr_has_noise_class(dom, n))
        .collect();
    for node in noisy {
        dom.decompose(node);
    }
}

// ═══════════════════════════════════════════════════════
//  React/Fizz Streaming HTML Restoration
// ═══════════════════════════════════════════════════════

const INERT_STREAM_TAGS: &[&str] = &["template", "noscript", "textarea", "title", "svg", "math"];

fn skip_js_function_body(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = start;
    while i < bytes.len() {
        let ch = bytes[i];
        if ch == b'"' || ch == b'\'' {
            let q = ch;
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                if bytes[i] == b'\\' {
                    i += 1;
                } else if bytes[i] == b'\r' || bytes[i] == b'\n' {
                    return None;
                }
                i += 1;
            }
            if i >= bytes.len() {
                return None;
            }
        } else if ch == b'/' {
            if bytes[i..].starts_with(b"//") {
                let rel = bytes[i + 2..].iter().position(|&b| b == b'\n')?;
                i = i + 2 + rel;
            } else if bytes[i..].starts_with(b"/*") {
                let rel = bytes[i + 2..].windows(2).position(|w| w == b"*/")?;
                i = i + 2 + rel + 1;
            } else {
                return None;
            }
        } else if ch == b'`' {
            return None;
        } else if ch == b'{' {
            depth += 1;
        } else if ch == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn parse_json_string_literal(s: &str, start: usize) -> Option<(String, usize)> {
    let rest = &s[start..];
    if !rest.starts_with('"') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            let slice = &rest[..=i];
            let val: String = serde_json::from_str(slice).ok()?;
            return Some((val, start + i + 1));
        }
        i += 1;
    }
    None
}

fn match_boundary_and_segment(boundary: &str, segment: &str) -> bool {
    let Some(b_pos) = boundary.rfind("B:") else {
        return false;
    };
    let prefix = &boundary[..b_pos];
    let b_hex = &boundary[b_pos + 2..];
    if b_hex.is_empty()
        || !b_hex
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return false;
    }
    let Some(s_rest) = segment.strip_prefix(prefix) else {
        return false;
    };
    let Some(s_hex) = s_rest.strip_prefix("S:") else {
        return false;
    };
    !s_hex.is_empty()
        && s_hex
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_fizz_completion_calls(source: &str) -> Vec<(String, String)> {
    let bytes = source.as_bytes();
    let mut calls: Vec<(String, String)> = Vec::new();
    let mut idx = 0usize;
    let skip_ws = |mut i: usize| -> usize {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    while idx < bytes.len() {
        idx = skip_ws(idx);
        if idx >= bytes.len() {
            break;
        }
        if calls.is_empty() {
            // Optional `$RC=function(...){...};` or `$RV=function(...){...};`
            if bytes[idx..].starts_with(b"$RC") || bytes[idx..].starts_with(b"$RV") {
                let mut k = skip_ws(idx + 3);
                if k < bytes.len() && bytes[k] == b'=' {
                    k = skip_ws(k + 1);
                    if bytes[k..].starts_with(b"function") {
                        k = skip_ws(k + 8);
                        if k < bytes.len() && bytes[k] == b'(' {
                            k += 1;
                            while k < bytes.len()
                                && (bytes[k].is_ascii_alphanumeric()
                                    || matches!(
                                        bytes[k],
                                        b'_' | b'$' | b',' | b' ' | b'\t' | b'\r' | b'\n'
                                    ))
                            {
                                k += 1;
                            }
                            if k < bytes.len() && bytes[k] == b')' {
                                k = skip_ws(k + 1);
                                if k < bytes.len() && bytes[k] == b'{' {
                                    let Some(end_fn) = skip_js_function_body(bytes, k + 1) else {
                                        return Vec::new();
                                    };
                                    let after_ws = skip_ws(end_fn);
                                    if after_ws >= bytes.len() || bytes[after_ws] != b';' {
                                        return Vec::new();
                                    }
                                    idx = after_ws + 1;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
            // Optional `$RB=[];`
            if bytes[idx..].starts_with(b"$RB") {
                let mut k = skip_ws(idx + 3);
                if k < bytes.len() && bytes[k] == b'=' {
                    k = skip_ws(k + 1);
                    if k < bytes.len() && bytes[k] == b'[' {
                        k = skip_ws(k + 1);
                        if k < bytes.len() && bytes[k] == b']' {
                            k = skip_ws(k + 1);
                            if k < bytes.len() && bytes[k] == b';' {
                                idx = k + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        // Expect `$RC(`
        if !bytes[idx..].starts_with(b"$RC") {
            return Vec::new();
        }
        idx = skip_ws(idx + 3);
        if idx >= bytes.len() || bytes[idx] != b'(' {
            return Vec::new();
        }
        idx = skip_ws(idx + 1);
        let Some((boundary, after_b)) = parse_json_string_literal(source, idx) else {
            return Vec::new();
        };
        idx = skip_ws(after_b);
        if idx >= bytes.len() || bytes[idx] != b',' {
            return Vec::new();
        }
        idx = skip_ws(idx + 1);
        let Some((segment, after_s)) = parse_json_string_literal(source, idx) else {
            return Vec::new();
        };
        idx = skip_ws(after_s);
        if idx >= bytes.len() || bytes[idx] != b')' {
            return Vec::new();
        }
        idx = skip_ws(idx + 1);
        if !match_boundary_and_segment(&boundary, &segment) {
            return Vec::new();
        }
        calls.push((boundary, segment));
        if idx < bytes.len() {
            if bytes[idx] != b';' {
                return Vec::new();
            }
            idx += 1;
        }
    }
    calls
}

fn is_ancestor(dom: &Dom, node: usize, maybe_anc: usize) -> bool {
    let mut cur = dom.nodes[node].parent;
    while let Some(p) = cur {
        if p == maybe_anc {
            return true;
        }
        cur = dom.nodes[p].parent;
    }
    false
}

fn is_valid_js_type(dom: &Dom, id: usize) -> bool {
    let t = dom
        .attr_str(id, "type")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        t.as_str(),
        "" | "text/javascript" | "application/javascript"
    )
}

/// Port of `fetch/html_streaming:restore_completed_streams`.
pub fn restore_completed_streams(html: &str) -> String {
    if !html.contains("$RC") || !html.contains("<template") || !html.contains("hidden") {
        return html.to_string();
    }
    let mut dom = parse(html);
    let mut positions: HashMap<usize, usize> = HashMap::new();
    let mut identifiers: HashMap<String, Option<usize>> = HashMap::new();
    let mut instructions: Vec<(String, String, usize)> = Vec::new();
    let mut comment_stacks: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
    let mut comment_ends: HashMap<usize, usize> = HashMap::new();

    for (pos, node) in dom.descendants(ROOT).into_iter().enumerate() {
        positions.insert(node, pos);
        match &dom.nodes[node].data {
            Data::Str {
                kind: StrKind::Comment,
                text,
            } => {
                let stack = comment_stacks.entry(dom.nodes[node].parent).or_default();
                if matches!(text.as_str(), "$" | "$?" | "$~" | "$!" | "&") {
                    stack.push(node);
                } else if matches!(text.as_str(), "/$" | "/&") {
                    if let Some(start) = stack.pop() {
                        let expected_close = match &dom.nodes[start].data {
                            Data::Str { text: st, .. } if st == "&" => "/&",
                            _ => "/$",
                        };
                        if text == expected_close {
                            comment_ends.insert(start, node);
                        } else {
                            stack.clear();
                        }
                    }
                }
            }
            Data::Element { name, .. } => {
                if let Some(id_val) = dom.attr_str(node, "id") {
                    identifiers
                        .entry(id_val)
                        .and_modify(|e| *e = None)
                        .or_insert(Some(node));
                }
                if name == "script"
                    && dom.attr(node, "src").is_none()
                    && is_valid_js_type(&dom, node)
                    && !dom.has_ancestor_named(node, INERT_STREAM_TAGS)
                {
                    let src = if dom.nodes[node].children.len() == 1 {
                        match &dom.nodes[dom.nodes[node].children[0]].data {
                            Data::Str { text, .. } => text.clone(),
                            _ => String::new(),
                        }
                    } else {
                        String::new()
                    };
                    if src.contains("$RC") {
                        for (b, s) in parse_fizz_completion_calls(&src) {
                            instructions.push((b, s, node));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut b_counts: HashMap<&str, usize> = HashMap::new();
    let mut s_counts: HashMap<&str, usize> = HashMap::new();
    for (b, s, _) in &instructions {
        *b_counts.entry(b.as_str()).or_insert(0) += 1;
        *s_counts.entry(s.as_str()).or_insert(0) += 1;
    }

    let mut changed = false;
    for (boundary_id, segment_id, script) in &instructions {
        if b_counts.get(boundary_id.as_str()).copied().unwrap_or(0) != 1
            || s_counts.get(segment_id.as_str()).copied().unwrap_or(0) != 1
        {
            continue;
        }
        let Some(Some(template)) = identifiers.get(boundary_id) else {
            continue;
        };
        let Some(Some(segment)) = identifiers.get(segment_id) else {
            continue;
        };
        let (template, segment) = (*template, *segment);
        let template_ok = dom.name(template) == Some("template")
            && dom.nodes[template].children.is_empty()
            && dom.nodes[template].parent.is_some();
        let segment_ok = match &dom.nodes[segment].data {
            Data::Element { name, attrs } => {
                name == "div"
                    && attrs.iter().any(|(k, _)| k == "hidden")
                    && attrs.iter().all(|(k, _)| k == "hidden" || k == "id")
                    && dom.nodes[segment].parent.is_some()
            }
            _ => false,
        };
        if !template_ok || !segment_ok {
            continue;
        }
        let t_pos = positions.get(&template).copied().unwrap_or(usize::MAX);
        let s_pos = positions.get(&segment).copied().unwrap_or(usize::MAX);
        let sc_pos = positions.get(script).copied().unwrap_or(0);
        if t_pos.max(s_pos) >= sc_pos
            || dom.has_ancestor_named(template, INERT_STREAM_TAGS)
            || dom.has_ancestor_named(segment, INERT_STREAM_TAGS)
            || is_ancestor(&dom, *script, segment)
            || is_ancestor(&dom, *script, template)
            || is_ancestor(&dom, segment, template)
        {
            continue;
        }
        let Some(parent) = dom.nodes[template].parent else {
            continue;
        };
        let Some(t_idx) = dom.nodes[parent]
            .children
            .iter()
            .position(|&c| c == template)
        else {
            continue;
        };
        if t_idx == 0 {
            continue;
        }
        let start = dom.nodes[parent].children[t_idx - 1];
        let start_ok = matches!(
            &dom.nodes[start].data,
            Data::Str { kind: StrKind::Comment, text } if text == "$?" || text == "$~"
        );
        if !start_ok {
            continue;
        }
        let Some(&end) = comment_ends.get(&start) else {
            continue;
        };
        if dom.nodes[end].parent != Some(parent)
            || positions.get(&end).copied().unwrap_or(usize::MAX) >= sc_pos
            || is_ancestor(&dom, end, segment)
        {
            continue;
        }
        let Some(end_idx) = dom.nodes[parent].children.iter().position(|&c| c == end) else {
            continue;
        };
        if end_idx < t_idx {
            continue;
        }
        let discarded: Vec<usize> = dom.nodes[parent].children[t_idx..end_idx].to_vec();
        if discarded
            .iter()
            .any(|&n| n == segment || is_ancestor(&dom, segment, n))
        {
            continue;
        }

        // Detach segment from its current parent.
        dom.decompose(segment);
        // Remove discarded siblings between start and end.
        for &d in &discarded {
            dom.decompose(d);
        }
        // Move segment's children right before `end`.
        let moved_children: Vec<usize> = std::mem::take(&mut dom.nodes[segment].children);
        for &child in &moved_children {
            dom.nodes[child].parent = Some(parent);
        }
        if let Some(new_end_idx) = dom.nodes[parent].children.iter().position(|&c| c == end) {
            dom.nodes[parent]
                .children
                .splice(new_end_idx..new_end_idx, moved_children);
        }
        if let Data::Str { text, .. } = &mut dom.nodes[start].data {
            *text = "$".to_string();
        }
        changed = true;
    }

    if !changed {
        return html.to_string();
    }
    let mut out = String::with_capacity(html.len());
    serialize_node(&dom, ROOT, &mut out);
    out
}

// ═══════════════════════════════════════════════════════
//  HTML Fragment Selection (`fragment_identifier`, `select_fragment_html`)
// ═══════════════════════════════════════════════════════

const HEADING_TAGS: &[&str] = &["h1", "h2", "h3", "h4", "h5", "h6"];
const CONTAINER_TAGS: &[&str] = &["section", "article", "main", "div", "details"];
const BLOCK_TAGS: &[&str] = &["p", "pre", "table", "li"];

pub fn fragment_identifier(url: &str) -> Option<String> {
    let split = pyurl::urlsplit(url, "").ok()?;
    let frag = split.fragment;
    if frag.is_empty() || frag.contains(":~:") {
        return None;
    }
    percent_decode_str(&frag)
        .decode_utf8()
        .ok()
        .map(|s| s.into_owned())
}

fn find_parent_named(dom: &Dom, id: usize, names: &[&str]) -> Option<usize> {
    let mut cur = dom.nodes[id].parent;
    while let Some(p) = cur {
        if dom.name(p).is_some_and(|n| names.contains(&n)) {
            return Some(p);
        }
        cur = dom.nodes[p].parent;
    }
    None
}

fn render_fragment_nodes(dom: &Dom, nodes: &[usize], wrapper: &str) -> Option<String> {
    if !nodes.iter().any(|&n| !dom.get_text(n, "", true).is_empty()) {
        return None;
    }
    let mut content = String::new();
    for &n in nodes {
        serialize_node(dom, n, &mut content);
    }
    if !wrapper.is_empty() {
        content = format!("<{wrapper}>{content}</{wrapper}>");
    }
    Some(format!("<html><body><main>{content}</main></body></html>"))
}

fn heading_level(name: &str) -> Option<u8> {
    match name {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

fn next_siblings(dom: &Dom, id: usize) -> Vec<usize> {
    let Some(parent) = dom.nodes[id].parent else {
        return Vec::new();
    };
    let siblings = &dom.nodes[parent].children;
    let Some(idx) = siblings.iter().position(|&c| c == id) else {
        return Vec::new();
    };
    siblings[idx + 1..].to_vec()
}

fn prev_siblings_rev(dom: &Dom, id: usize) -> Vec<usize> {
    let Some(parent) = dom.nodes[id].parent else {
        return Vec::new();
    };
    let siblings = &dom.nodes[parent].children;
    let Some(idx) = siblings.iter().position(|&c| c == id) else {
        return Vec::new();
    };
    siblings[..idx].iter().rev().copied().collect()
}

fn definition_html(dom: &Dom, term: usize) -> Option<String> {
    let parent = dom.nodes[term].parent?;
    if dom.name(parent) != Some("dl") {
        return None;
    }
    let mut first = term;
    for prev in prev_siblings_rev(dom, term) {
        if dom.name(prev) == Some("dt") {
            first = prev;
        } else if dom.is_element(prev) {
            break;
        }
    }
    let siblings = &dom.nodes[parent].children;
    let start_idx = siblings.iter().position(|&c| c == first)?;
    let mut nodes = Vec::new();
    let mut definitions = false;
    for &node in &siblings[start_idx..] {
        if !dom.is_element(node) {
            continue;
        }
        let name = dom.name(node).unwrap_or("");
        if name != "dt" && name != "dd" {
            break;
        }
        if name == "dt" && definitions {
            break;
        }
        if name == "dd" {
            definitions = true;
        }
        nodes.push(node);
    }
    if definitions {
        render_fragment_nodes(dom, &nodes, "dl")
    } else {
        None
    }
}

fn heading_html(dom: &Dom, heading: usize) -> Option<String> {
    let level = dom.name(heading).and_then(heading_level)?;
    let mut node = heading;
    while let Some(parent) = dom.nodes[node].parent {
        if dom.name(parent) != Some("div") {
            break;
        }
        let all_h: Vec<usize> = dom
            .descendants(parent)
            .into_iter()
            .filter(|&d| dom.name(d).is_some_and(|n| HEADING_TAGS.contains(&n)))
            .collect();
        if all_h == [heading] {
            node = parent;
        } else {
            break;
        }
    }
    let mut nodes = vec![node];
    for sib in next_siblings(dom, node) {
        if !dom.is_element(sib) {
            if let Data::Str { text, .. } = &dom.nodes[sib].data {
                if !text.trim().is_empty() {
                    return None;
                }
            }
            continue;
        }
        let sib_headings: Vec<usize> = if dom.name(sib).is_some_and(|n| HEADING_TAGS.contains(&n)) {
            vec![sib]
        } else {
            dom.descendants(sib)
                .into_iter()
                .filter(|&d| dom.name(d).is_some_and(|n| HEADING_TAGS.contains(&n)))
                .collect()
        };
        if sib_headings.iter().any(|&h| {
            dom.name(h)
                .and_then(heading_level)
                .is_some_and(|l| l <= level)
        }) {
            break;
        }
        nodes.push(sib);
    }
    render_fragment_nodes(dom, &nodes, "")
}

/// Select a scoped fragment document from sanitized HTML, returning `(scoped_html, full_sanitized_text)`.
pub fn select_fragment_from_html(html: &str, identifier: &str) -> (Option<String>, String) {
    let mut dom = parse(html);
    sanitize_dom(&mut dom);
    let doc_text = dom.get_text(ROOT, " ", true);
    let mut targets: Vec<usize> = dom
        .descendants(ROOT)
        .into_iter()
        .filter(|&n| dom.is_element(n) && dom.attr_str(n, "id").as_deref() == Some(identifier))
        .collect();
    if targets.is_empty() {
        targets = dom
            .descendants(ROOT)
            .into_iter()
            .filter(|&n| {
                dom.name(n) == Some("a") && dom.attr_str(n, "name").as_deref() == Some(identifier)
            })
            .collect();
    }
    if targets.len() != 1 {
        return (None, doc_text);
    }
    let target = targets[0];
    let tname = dom.name(target).unwrap_or("");

    let summary = if tname == "summary" {
        Some(target)
    } else {
        find_parent_named(&dom, target, &["summary"])
    };
    if let Some(s) = summary {
        if let Some(p) = dom.nodes[s].parent {
            if dom.name(p) == Some("details") {
                return (render_fragment_nodes(&dom, &[p], ""), doc_text);
            }
        }
    }

    let term = if tname == "dt" {
        Some(target)
    } else {
        find_parent_named(&dom, target, &["dt"])
    };
    if let Some(t) = term {
        return (definition_html(&dom, t), doc_text);
    }

    let heading = if HEADING_TAGS.contains(&tname) {
        Some(target)
    } else {
        find_parent_named(&dom, target, HEADING_TAGS)
    };
    if let Some(h) = heading {
        return (heading_html(&dom, h), doc_text);
    }

    if CONTAINER_TAGS.contains(&tname) {
        return (render_fragment_nodes(&dom, &[target], ""), doc_text);
    }

    let block = if BLOCK_TAGS.contains(&tname) {
        Some(target)
    } else {
        find_parent_named(&dom, target, BLOCK_TAGS)
    };
    if let Some(b) = block {
        if !dom.get_text(b, "", true).is_empty() {
            return (render_fragment_nodes(&dom, &[b], ""), doc_text);
        }
    }
    if dom.get_text(target, "", true).is_empty() {
        let base = block.unwrap_or(target);
        for sib in next_siblings(&dom, base) {
            if !dom.is_element(sib) {
                continue;
            }
            if dom.name(sib).is_some_and(|n| HEADING_TAGS.contains(&n)) {
                return (heading_html(&dom, sib), doc_text);
            }
            break;
        }
    }
    (None, doc_text)
}

// ═══════════════════════════════════════════════════════
//  Rendering Signals (`needs_rendering`)
// ═══════════════════════════════════════════════════════

pub fn empty_application_main(sig: Option<Rendering>) -> bool {
    sig.is_some_and(|s| s.application_root && s.primary_region && !s.readable_primary)
}

pub fn needs_rendering(html_length: usize, extracted_text: &str, sig: Option<Rendering>) -> bool {
    let s = sig.unwrap_or(Rendering {
        application_root: false,
        primary_region: false,
        readable_primary: false,
        requires_javascript: false,
    });
    if s.readable_primary {
        return false;
    }
    if empty_application_main(Some(s)) {
        return true;
    }
    let text_length = extracted_text.chars().count();
    if s.application_root && (s.requires_javascript || text_length < 150) {
        return true;
    }
    html_length > 2000 && text_length < 100
}

// ═══════════════════════════════════════════════════════
//  Publication Date Extraction (pure Rust, zero dateutil)
// ═══════════════════════════════════════════════════════

fn month_name_to_num(word: &str) -> Option<u32> {
    match word.to_ascii_lowercase().trim_end_matches('.') {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn validate_pub_date(d: NaiveDate) -> Option<String> {
    let max_date = (Utc::now() + chrono::Duration::days(2)).date_naive();
    if d.year() < 2000 || d > max_date {
        return None;
    }
    Some(d.format("%Y-%m-%d").to_string())
}

pub fn parse_publish_date_str(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // 1. RFC 3339 / ISO-8601 with timezone (normalizes to UTC date)
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return validate_pub_date(dt.with_timezone(&Utc).date_naive());
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(s) {
        return validate_pub_date(dt.with_timezone(&Utc).date_naive());
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S%z",
        "%Y-%m-%dT%H:%M%z",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y/%m/%d %H:%M:%S",
    ] {
        if let Ok(dt) = chrono::DateTime::parse_from_str(s, fmt) {
            return validate_pub_date(dt.with_timezone(&Utc).date_naive());
        }
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return validate_pub_date(ndt.date());
        }
    }
    // 2. ISO date prefix `YYYY-MM-DD` or `YYYY/MM/DD` or `YYYY.MM.DD` or `YYYY年M月D日`
    if let Some(d) = extract_ymd_numeric(s) {
        return validate_pub_date(d);
    }
    // 3. English month name formats: `March 15, 2024` or `15 March 2024` or `2024 March 15`
    let tokens: Vec<&str> = s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    for w in tokens.windows(3) {
        // Month DD YYYY
        if let (Some(m), Ok(day), Ok(year)) = (
            month_name_to_num(w[0]),
            w[1].parse::<u32>(),
            w[2].parse::<i32>(),
        ) {
            if let Some(d) = NaiveDate::from_ymd_opt(year, m, day) {
                return validate_pub_date(d);
            }
        }
        // DD Month YYYY
        if let (Ok(day), Some(m), Ok(year)) = (
            w[0].parse::<u32>(),
            month_name_to_num(w[1]),
            w[2].parse::<i32>(),
        ) {
            if let Some(d) = NaiveDate::from_ymd_opt(year, m, day) {
                return validate_pub_date(d);
            }
        }
        // YYYY Month DD
        if let (Ok(year), Some(m), Ok(day)) = (
            w[0].parse::<i32>(),
            month_name_to_num(w[1]),
            w[2].parse::<u32>(),
        ) {
            if let Some(d) = NaiveDate::from_ymd_opt(year, m, day) {
                return validate_pub_date(d);
            }
        }
    }
    None
}

fn extract_ymd_numeric(s: &str) -> Option<NaiveDate> {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    for i in 0..n {
        if i + 4 > n || !chars[i..i + 4].iter().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if i > 0 && chars[i - 1].is_ascii_digit() {
            continue;
        }
        let year: i32 = chars[i..i + 4].iter().collect::<String>().parse().ok()?;
        if !(2000..=2100).contains(&year) {
            continue;
        }
        let mut j = i + 4;
        if j >= n || !matches!(chars[j], '-' | '/' | '.' | '年') {
            continue;
        }
        let sep = chars[j];
        j += 1;
        let m_start = j;
        while j < n && chars[j].is_ascii_digit() && j - m_start < 2 {
            j += 1;
        }
        if j == m_start {
            continue;
        }
        let month: u32 = chars[m_start..j].iter().collect::<String>().parse().ok()?;
        if j >= n || (sep == '年' && chars[j] != '月') || (sep != '年' && chars[j] != sep) {
            continue;
        }
        j += 1;
        let d_start = j;
        while j < n && chars[j].is_ascii_digit() && j - d_start < 2 {
            j += 1;
        }
        if j == d_start {
            continue;
        }
        let day: u32 = chars[d_start..j].iter().collect::<String>().parse().ok()?;
        if let Some(d) = NaiveDate::from_ymd_opt(year, month, day) {
            return Some(d);
        }
    }
    None
}

/// Extract publication date (`YYYY-MM-DD` or `""`) from HTML meta/JSON-LD/`<time>`.
pub fn extract_html_publish_date(html: &str) -> String {
    if html.is_empty() {
        return String::new();
    }
    let head: String = html.chars().take(50_000).collect();
    let dom = parse(&head);

    let metas = dom.find_all_named(ROOT, "meta");
    let meta_props = [
        "article:published_time",
        "article:published",
        "og:article:published_time",
        "og:published_time",
    ];
    for prop in meta_props {
        if let Some(&m) = metas
            .iter()
            .find(|&&m| dom.attr_str(m, "property").as_deref() == Some(prop))
        {
            if let Some(content) = dom.attr_str(m, "content") {
                if let Some(d) = parse_publish_date_str(&content) {
                    return d;
                }
            }
        }
    }

    let meta_names = [
        "pubdate",
        "publishdate",
        "publish_date",
        "date",
        "dc.date",
        "dc.date.issued",
        "sailthru.date",
        "article.published",
        "published_time",
        "creation_date",
    ];
    for wanted in meta_names {
        if let Some(&m) = metas.iter().find(|&&m| {
            dom.attr_str(m, "name").is_some_and(|n| {
                // Match Python re.I (Unicode case-insensitive including Turkish İ -> i).
                let norm: String = n
                    .chars()
                    .flat_map(|c| {
                        if c == '\u{0130}' || c == '\u{0131}' {
                            vec!['i']
                        } else {
                            c.to_lowercase().collect::<Vec<_>>()
                        }
                    })
                    .collect();
                norm == wanted
            })
        }) {
            if let Some(content) = dom.attr_str(m, "content") {
                if let Some(d) = parse_publish_date_str(&content) {
                    return d;
                }
            }
        }
    }

    // JSON-LD
    for script in dom.find_all_named(ROOT, "script") {
        if dom.attr_str(script, "type").as_deref() != Some("application/ld+json") {
            continue;
        }
        let raw_ld = dom.get_text(script, "", true);
        if raw_ld.is_empty() {
            continue;
        }
        let Ok(ld) = serde_json::from_str::<serde_json::Value>(&raw_ld) else {
            continue;
        };
        let items: Vec<&serde_json::Value> = match &ld {
            serde_json::Value::Array(arr) => arr.iter().collect(),
            obj @ serde_json::Value::Object(_) => vec![obj],
            _ => Vec::new(),
        };
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            for key in ["datePublished", "dateCreated", "uploadDate"] {
                if let Some(val) = obj.get(key).and_then(|v| v.as_str()) {
                    if let Some(d) = parse_publish_date_str(val) {
                        return d;
                    }
                }
            }
            if let Some(graph) = obj.get("@graph").and_then(|v| v.as_array()) {
                for g in graph {
                    let Some(gobj) = g.as_object() else { continue };
                    for key in ["datePublished", "dateCreated"] {
                        if let Some(val) = gobj.get(key).and_then(|v| v.as_str()) {
                            if let Some(d) = parse_publish_date_str(val) {
                                return d;
                            }
                        }
                    }
                }
            }
        }
    }

    // <time datetime="...">
    for t in dom.find_all_named(ROOT, "time") {
        if let Some(dt) = dom.attr_str(t, "datetime") {
            if let Some(d) = parse_publish_date_str(&dt) {
                return d;
            }
        }
    }
    String::new()
}

// ═══════════════════════════════════════════════════════
//  GitHub Blob JSON Code Extraction
// ═══════════════════════════════════════════════════════

fn find_nested_json_key<'a>(
    val: &'a serde_json::Value,
    key: &str,
    depth: usize,
) -> Option<&'a serde_json::Value> {
    if depth > 12 {
        return None;
    }
    match val {
        serde_json::Value::Object(map) => {
            if let Some(v) = map.get(key) {
                return Some(v);
            }
            for v in map.values() {
                if let Some(found) = find_nested_json_key(v, key, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                if let Some(found) = find_nested_json_key(v, key, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn is_github_blob_url(url: &str) -> bool {
    let Ok(parsed) = pyurl::urlsplit(url, "") else {
        return false;
    };
    if !matches!(parsed.scheme.as_str(), "http" | "https")
        || !parsed.netloc.eq_ignore_ascii_case("github.com")
    {
        return false;
    }
    let parts: Vec<&str> = parsed.path.trim_start_matches('/').split('/').collect();
    if parts.len() < 5 || parts[2] != "blob" {
        return false;
    }
    let last = parts[parts.len() - 1];
    if let Some((_, ext)) = last.rsplit_once('.') {
        !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    } else {
        false
    }
}

pub fn try_extract_github_blob(html_text: &str) -> Option<String> {
    let dom = parse(html_text);
    for script in dom.find_all_named(ROOT, "script") {
        if dom.attr_str(script, "type").as_deref() != Some("application/json") {
            continue;
        }
        if dom.attr_str(script, "data-target").as_deref() != Some("react-app.embeddedData") {
            continue;
        }
        let body = dom.get_text(script, "", false);
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(&body) else {
            continue;
        };
        let Some(raw_lines_val) = find_nested_json_key(&payload, "rawLines", 0) else {
            continue;
        };
        let Some(arr) = raw_lines_val.as_array() else {
            continue;
        };
        let lines: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
        if lines.is_empty() {
            continue;
        }
        let code = lines.join("\n");
        if code.len() < 10 {
            continue;
        }
        let file_path = find_nested_json_key(&payload, "path", 0)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let language = find_nested_json_key(&payload, "language", 0)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mut parts = Vec::new();
        if !file_path.is_empty() {
            let mut header = format!("File: {file_path}");
            if !language.is_empty() {
                header.push_str(&format!("  ({language})"));
            }
            header.push_str(&format!("  — {} lines", lines.len()));
            parts.push(header);
            parts.push(String::new());
        }
        parts.push(code);
        return Some(parts.join("\n"));
    }
    None
}

pub fn try_extract_code_blob(html_text: &str, url: &str) -> Option<String> {
    if is_github_blob_url(url) {
        return try_extract_github_blob(html_text);
    }
    None
}

// ═══════════════════════════════════════════════════════
//  Pure-Rust Readability Markdown & Quality Extraction
// ═══════════════════════════════════════════════════════

#[derive(Debug, Clone, Default)]
pub struct PageMetadata {
    pub title: String,
    pub description: String,
    pub canonical_url: String,
    pub author: String,
    pub publish_date: String,
}

#[derive(Debug, Clone)]
pub struct ContentQuality {
    pub char_count: usize,
    pub word_count: usize,
    pub link_density: f64,
    pub text_to_html_ratio: f64,
    pub score: f64,
    pub is_bot_challenge: bool,
    pub is_login_wall: bool,
    pub needs_js_rendering: bool,
}

#[derive(Debug, Clone)]
pub struct ReadableDocument {
    pub text: Option<String>,
    pub metadata: PageMetadata,
    pub quality: ContentQuality,
    pub rendering: Option<Rendering>,
    pub fragment_matched: Option<String>,
}

pub fn extract_metadata(html: &str) -> PageMetadata {
    let head: String = html.chars().take(60_000).collect();
    let dom = parse(&head);
    let mut meta = PageMetadata {
        publish_date: extract_html_publish_date(html),
        ..Default::default()
    };
    if let Some(t) = dom.find_named(ROOT, "title") {
        meta.title = collapse_runs(&dom.get_text(t, " ", true));
    }
    for m in dom.find_all_named(ROOT, "meta") {
        let content = dom.attr_str(m, "content").unwrap_or_default();
        let content = content.trim();
        if content.is_empty() {
            continue;
        }
        let name = dom.attr_str(m, "name").unwrap_or_default().to_lowercase();
        let prop = dom
            .attr_str(m, "property")
            .unwrap_or_default()
            .to_lowercase();
        if meta.title.is_empty() && prop == "og:title" {
            meta.title = collapse_runs(content);
        }
        if meta.description.is_empty() && (name == "description" || prop == "og:description") {
            meta.description = collapse_runs(content);
        }
        if meta.author.is_empty() && (name == "author" || prop == "article:author") {
            meta.author = collapse_runs(content);
        }
    }
    for link in dom.find_all_named(ROOT, "link") {
        if dom.attr_str(link, "rel").is_some_and(|r| {
            r.split_whitespace()
                .any(|w| w.eq_ignore_ascii_case("canonical"))
        }) {
            if let Some(href) = dom.attr_str(link, "href") {
                if !href.trim().is_empty() {
                    meta.canonical_url = href.trim().to_string();
                    break;
                }
            }
        }
    }
    meta
}

fn score_readability_container(dom: &Dom, id: usize) -> f64 {
    let text = dom.get_text(id, " ", true);
    let char_len = text.chars().count();
    if char_len < 40 {
        return 0.0;
    }
    let link_chars: usize = dom
        .find_all_named(id, "a")
        .into_iter()
        .map(|a| dom.get_text(a, " ", true).chars().count())
        .sum();
    let link_density = (link_chars as f64) / (char_len.max(1) as f64);
    let p_count = dom.find_all_named(id, "p").len();
    let code_count = dom.find_all_named(id, "pre").len();
    let table_count = dom.find_all_named(id, "table").len();
    let punct = text
        .chars()
        .filter(|&c| matches!(c, '.' | ',' | ';' | '。' | '，' | '；'))
        .count();
    let tag_bonus = match dom.name(id).unwrap_or("") {
        "main" => 1.35,
        "article" => 1.25,
        "section" => 1.05,
        _ => 1.0,
    };
    let raw = (char_len as f64) * 0.25
        + (p_count as f64) * 25.0
        + (code_count as f64) * 40.0
        + (table_count as f64) * 35.0
        + (punct as f64) * 3.0;
    raw * tag_bonus * (1.0 - (link_density * 0.8).min(0.85))
}

fn select_primary_content_node(dom: &Dom) -> usize {
    if let Some(m) = dom.find_named(ROOT, "main") {
        if dom.get_text(m, "", true).chars().count() > 50 {
            return m;
        }
    }
    for n in dom.descendants(ROOT) {
        if dom.is_element(n)
            && dom.attr_str(n, "role").as_deref() == Some("main")
            && dom.get_text(n, "", true).chars().count() > 50
        {
            return n;
        }
    }
    // Score article / section / div candidates; prefer <article> when single high-density block.
    let mut best_id = dom.find_named(ROOT, "body").unwrap_or(ROOT);
    let mut best_score = score_readability_container(dom, best_id) * 0.85;
    for n in dom.descendants(ROOT) {
        let Some(tag) = dom.name(n) else { continue };
        if !matches!(tag, "article" | "section" | "div") {
            continue;
        }
        let score = score_readability_container(dom, n);
        if score > best_score {
            best_score = score;
            best_id = n;
        }
    }
    best_id
}

fn render_inline_md(dom: &Dom, id: usize, base_url: &str, out: &mut String) {
    match &dom.nodes[id].data {
        Data::Str { kind, text } => {
            if !matches!(kind, StrKind::Text | StrKind::CData) {
                return;
            }
            let collapsed = collapse_inline_ws(text);
            if !collapsed.is_empty() {
                if !out.is_empty()
                    && !out.ends_with([' ', '\n', '(', '[', '`', '*', '_'])
                    && !collapsed.starts_with([
                        ' ', '.', ',', ';', ':', '!', '?', ')', ']', '。', '，', '、',
                    ])
                    && text.starts_with(char::is_whitespace)
                {
                    out.push(' ');
                }
                out.push_str(&collapsed);
            } else if !text.is_empty() && !out.is_empty() && !out.ends_with([' ', '\n']) {
                out.push(' ');
            }
        }
        Data::Element { name, .. } => match name.as_str() {
            "br" => out.push('\n'),
            "code" => {
                let inner = dom.get_text(id, "", false);
                let trimmed = inner.trim();
                if !trimmed.is_empty() {
                    if trimmed.contains('`') {
                        out.push_str("`` ");
                        out.push_str(trimmed);
                        out.push_str(" ``");
                    } else {
                        out.push('`');
                        out.push_str(trimmed);
                        out.push('`');
                    }
                }
            }
            "a" => {
                let mut inner = String::new();
                for &c in &dom.nodes[id].children {
                    render_inline_md(dom, c, base_url, &mut inner);
                }
                let label = inner.trim();
                if label.is_empty() {
                    return;
                }
                let href = dom.attr_str(id, "href").unwrap_or_default();
                let href = href.trim();
                if !href.is_empty()
                    && !href.starts_with('#')
                    && !href.starts_with("javascript:")
                    && !href.starts_with("mailto:")
                    && !href.starts_with("tel:")
                {
                    let resolved = if !base_url.is_empty()
                        && !href.starts_with("http://")
                        && !href.starts_with("https://")
                    {
                        pyurl::urljoin(base_url, href).unwrap_or_else(|_| href.to_string())
                    } else {
                        href.to_string()
                    };
                    if !out.is_empty() && !out.ends_with([' ', '\n', '(', '[']) {
                        out.push(' ');
                    }
                    out.push('[');
                    out.push_str(label);
                    out.push_str("](");
                    out.push_str(&resolved);
                    out.push(')');
                } else {
                    out.push_str(label);
                }
            }
            "strong" | "b" => {
                let mut inner = String::new();
                for &c in &dom.nodes[id].children {
                    render_inline_md(dom, c, base_url, &mut inner);
                }
                let t = inner.trim();
                if !t.is_empty() {
                    out.push_str("**");
                    out.push_str(t);
                    out.push_str("**");
                }
            }
            "em" | "i" => {
                let mut inner = String::new();
                for &c in &dom.nodes[id].children {
                    render_inline_md(dom, c, base_url, &mut inner);
                }
                let t = inner.trim();
                if !t.is_empty() {
                    out.push('*');
                    out.push_str(t);
                    out.push('*');
                }
            }
            _ => {
                for &c in &dom.nodes[id].children {
                    render_inline_md(dom, c, base_url, out);
                }
            }
        },
    }
}

fn collapse_inline_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_ws = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim_end().to_string()
}

fn fenced_code_block(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim_matches('\n');
    if trimmed.trim().is_empty() {
        return String::new();
    }
    let mut max_run = 0usize;
    let mut cur = 0usize;
    for b in trimmed.bytes() {
        if b == b'`' {
            cur += 1;
            max_run = max_run.max(cur);
        } else {
            cur = 0;
        }
    }
    let fence: String = "`".repeat(3usize.max(max_run + 1));
    format!("{fence}\n{trimmed}\n{fence}")
}

fn render_table_md(dom: &Dom, table: usize) -> String {
    // Markdown has no row or column spans. Preserve the source cell geometry
    // in sanitized table markup when flattening would move text to another column.
    let rows: Vec<_> = dom
        .find_all_named(table, "tr")
        .into_iter()
        .filter(|&row| {
            let mut ancestor = dom.nodes[row].parent;
            while let Some(id) = ancestor {
                if dom.name(id) == Some("table") {
                    return id == table;
                }
                ancestor = dom.nodes[id].parent;
            }
            false
        })
        .collect();
    let cells = |row: usize| {
        dom.nodes[row]
            .children
            .iter()
            .copied()
            .filter(|&cell| matches!(dom.name(cell), Some("th") | Some("td")))
    };
    let spans = |cell| {
        ["rowspan", "colspan"].into_iter().filter_map(move |name| {
            let value = dom.attr_str(cell, name)?.trim().parse::<u32>().ok()?;
            (value > 1 || (name == "rowspan" && value == 0)).then_some((name, value))
        })
    };
    if rows
        .iter()
        .copied()
        .flat_map(cells)
        .any(|cell| spans(cell).next().is_some())
    {
        use std::fmt::Write as _;
        let mut markup = String::from("<table>\n");
        let mut group = None;
        for row in rows {
            let parent = dom.nodes[row].parent.and_then(|id| {
                dom.name(id)
                    .filter(|&name| matches!(name, "thead" | "tbody" | "tfoot"))
                    .map(|name| (id, name))
            });
            if group != parent {
                if let Some((_, name)) = group {
                    let _ = writeln!(markup, "</{name}>");
                }
                if let Some((_, name)) = parent {
                    let _ = writeln!(markup, "<{name}>");
                }
                group = parent;
            }
            markup.push_str("<tr>");
            for cell in cells(row) {
                let tag = dom.name(cell).unwrap_or("td");
                let _ = write!(markup, "<{tag}");
                for (name, value) in spans(cell) {
                    let _ = write!(markup, " {name}=\"{value}\"");
                }
                let text = collapse_runs(&dom.get_text(cell, " ", true))
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                let _ = write!(markup, ">{text}</{tag}>");
            }
            markup.push_str("</tr>\n");
        }
        if let Some((_, name)) = group {
            let _ = writeln!(markup, "</{name}>");
        }
        markup.push_str("</table>");
        return markup;
    }
    let table_rows = rows;
    let mut rows: Vec<Vec<String>> = Vec::new();
    for tr in table_rows {
        let cells: Vec<String> = cells(tr)
            .map(|cell| collapse_runs(&dom.get_text(cell, " ", true)).replace('|', "\\|"))
            .collect();
        if !cells.is_empty() {
            rows.push(cells);
        }
    }
    if rows.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = Vec::with_capacity(rows.len() + 1);
    for (idx, row) in rows.iter().enumerate() {
        lines.push(format!("| {} |", row.join(" | ")));
        if idx == 0 && rows.len() > 1 {
            let sep = vec!["---"; row.len()].join(" | ");
            lines.push(format!("| {sep} |"));
        }
    }
    lines.join("\n")
}

fn render_block_md(dom: &Dom, id: usize, base_url: &str, blocks: &mut Vec<String>) {
    match &dom.nodes[id].data {
        Data::Str { kind, text } => {
            if matches!(kind, StrKind::Text | StrKind::CData) {
                let t = collapse_runs(text);
                if !t.is_empty() {
                    blocks.push(t);
                }
            }
        }
        Data::Element { name, .. } => match name.as_str() {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = heading_level(name).unwrap_or(1) as usize;
                let mut inner = String::new();
                for &c in &dom.nodes[id].children {
                    render_inline_md(dom, c, base_url, &mut inner);
                }
                let t = inner.trim();
                if !t.is_empty() {
                    blocks.push(format!("{} {t}", "#".repeat(level)));
                }
            }
            "pre" => {
                let block = fenced_code_block(&dom.get_text(id, "", false));
                if !block.is_empty() {
                    blocks.push(block);
                }
            }
            "table" => {
                let tbl = render_table_md(dom, id);
                if !tbl.is_empty() {
                    blocks.push(tbl);
                }
            }
            "p" | "dt" | "dd" => {
                let mut inner = String::new();
                for &c in &dom.nodes[id].children {
                    render_inline_md(dom, c, base_url, &mut inner);
                }
                let t = inner.trim();
                if !t.is_empty() {
                    if name == "dt" {
                        blocks.push(format!("**{t}**"));
                    } else {
                        blocks.push(t.to_string());
                    }
                }
            }
            "blockquote" => {
                let mut sub = Vec::new();
                for &c in &dom.nodes[id].children {
                    render_block_md(dom, c, base_url, &mut sub);
                }
                if !sub.is_empty() {
                    let quoted = sub
                        .join("\n")
                        .lines()
                        .map(|l| format!("> {l}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    blocks.push(quoted);
                }
            }
            "ul" | "ol" => {
                let ordered = name == "ol";
                let mut item_lines = Vec::new();
                let mut idx = 1usize;
                for &child in &dom.nodes[id].children {
                    if dom.name(child) != Some("li") {
                        continue;
                    }
                    // Preserve nested <pre> inside <li>
                    let has_pre = !dom.find_all_named(child, "pre").is_empty();
                    if has_pre {
                        let mut sub = Vec::new();
                        for &c in &dom.nodes[child].children {
                            render_block_md(dom, c, base_url, &mut sub);
                        }
                        if !sub.is_empty() {
                            let prefix = if ordered {
                                format!("{idx}. ")
                            } else {
                                "- ".to_string()
                            };
                            item_lines.push(format!("{prefix}{}", sub[0]));
                            for extra in &sub[1..] {
                                item_lines.push(extra.clone());
                            }
                            idx += 1;
                        }
                    } else {
                        let mut inner = String::new();
                        for &c in &dom.nodes[child].children {
                            render_inline_md(dom, c, base_url, &mut inner);
                        }
                        let t = inner.trim();
                        if !t.is_empty() {
                            let prefix = if ordered {
                                format!("{idx}. ")
                            } else {
                                "- ".to_string()
                            };
                            item_lines.push(format!("{prefix}{t}"));
                            idx += 1;
                        }
                    }
                }
                if !item_lines.is_empty() {
                    blocks.push(item_lines.join("\n"));
                }
            }
            "hr" => blocks.push("---".to_string()),
            _ => {
                // Check if element has block children or purely inline content.
                let has_block_child = dom.nodes[id].children.iter().any(|&c| {
                    dom.name(c).is_some_and(|n| {
                        matches!(
                            n,
                            "div"
                                | "section"
                                | "article"
                                | "main"
                                | "p"
                                | "h1"
                                | "h2"
                                | "h3"
                                | "h4"
                                | "h5"
                                | "h6"
                                | "ul"
                                | "ol"
                                | "dl"
                                | "pre"
                                | "table"
                                | "blockquote"
                                | "details"
                                | "figure"
                        )
                    })
                });
                if has_block_child {
                    for &c in &dom.nodes[id].children {
                        render_block_md(dom, c, base_url, blocks);
                    }
                } else {
                    let mut inner = String::new();
                    for &c in &dom.nodes[id].children {
                        render_inline_md(dom, c, base_url, &mut inner);
                    }
                    let t = inner.trim();
                    if !t.is_empty() {
                        blocks.push(t.to_string());
                    }
                }
            }
        },
    }
}

/// Extract clean Markdown from sanitized HTML without external dependencies.
pub fn extract_readability_markdown(html: &str, base_url: &str) -> Option<String> {
    let mut dom = parse(html);
    sanitize_dom(&mut dom);
    let container = select_primary_content_node(&dom);
    let mut blocks: Vec<String> = Vec::new();
    render_block_md(&dom, container, base_url, &mut blocks);
    // Deduplicate adjacent identical boilerplate lines while keeping distinct code/values.
    let mut out: Vec<String> = Vec::with_capacity(blocks.len());
    for b in blocks {
        let trimmed = b.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push(trimmed.to_string());
    }
    let joined = out.join("\n\n");
    if joined.chars().count() < 20 {
        return None;
    }
    Some(joined)
}

/// Complete pure-Rust HTML extraction pipeline (code-blob -> streaming restore ->
/// fragment scope -> readability markdown -> supplemental DOM assembly + links + quality).
pub fn extract_readable_document(
    html: &str,
    url: &str,
    max_chars: Option<i64>,
    want_rendering: bool,
) -> ReadableDocument {
    let metadata = extract_metadata(html);
    let bot_html = is_bot_protection_html(html);

    if let Some(mut code) = try_extract_code_blob(html, url) {
        if let Some(limit) = max_chars {
            if limit > 0 {
                let lim = limit as usize;
                if code.chars().count() > lim {
                    let prefix: String = code.chars().take(lim).collect();
                    code = format!("{prefix}\n[…truncated]");
                }
            }
        }
        let words = code.split_whitespace().count();
        let chars_n = code.chars().count();
        return ReadableDocument {
            text: Some(code),
            metadata,
            quality: ContentQuality {
                char_count: chars_n,
                word_count: words,
                link_density: 0.0,
                text_to_html_ratio: (chars_n as f64) / (html.len().max(1) as f64),
                score: 1.0,
                is_bot_challenge: false,
                is_login_wall: false,
                needs_js_rendering: false,
            },
            rendering: None,
            fragment_matched: None,
        };
    }

    let restored = restore_completed_streams(html);
    let mut fragment_matched = None;
    let mut rendering_override: Option<Rendering> = None;

    let target_html: String = if let Some(frag) = fragment_identifier(url) {
        let (scoped_opt, _doc_text) = select_fragment_from_html(&restored, &frag);
        if let Some(scoped) = scoped_opt {
            if want_rendering {
                let full_probe = extract_document(&restored, None, url, None, true);
                rendering_override = full_probe.rendering;
            }
            fragment_matched = Some(frag);
            scoped
        } else {
            restored.clone()
        }
    } else {
        restored.clone()
    };

    let md = extract_readability_markdown(&target_html, url);
    let extracted = extract_document(
        &target_html,
        md.as_deref(),
        url,
        max_chars,
        want_rendering && rendering_override.is_none(),
    );
    let final_rendering = rendering_override.or(extracted.rendering);
    let text = extracted.text;
    let body_text = text
        .as_deref()
        .unwrap_or("")
        .split("--- Page Links ---")
        .next()
        .unwrap_or("");
    let char_count = body_text.chars().count();
    let word_count = body_text.split_whitespace().count();
    let text_to_html_ratio = (char_count as f64) / (html.len().max(1) as f64);
    let is_bot_challenge = bot_html || is_bot_extracted_text(body_text);
    let is_login_wall = looks_like_login_wall(body_text);
    let needs_js = needs_rendering(html.len(), body_text, final_rendering);

    // Compute normalized readability quality score in [0.0, 1.0].
    let mut score =
        ((word_count as f64) / 250.0).min(1.0) * 0.7 + (text_to_html_ratio * 3.0).min(1.0) * 0.3;
    if is_bot_challenge || is_login_wall || needs_js {
        score *= 0.1;
    }

    ReadableDocument {
        text,
        metadata,
        quality: ContentQuality {
            char_count,
            word_count,
            link_density: 0.0,
            text_to_html_ratio,
            score: (score * 1000.0).round() / 1000.0,
            is_bot_challenge,
            is_login_wall,
            needs_js_rendering: needs_js,
        },
        rendering: final_rendering,
        fragment_matched,
    }
}

// ═══════════════════════════════════════════════════════
//  HTML SERP Parsers (Bing, DuckDuckGo HTML/Lite, Brave)
// ═══════════════════════════════════════════════════════

fn clean_serp_text(s: &str) -> String {
    collapse_runs(s)
}

fn make_serp_row(title: &str, snippet: &str, url: &str, source: &str) -> EngineRow {
    let t = clean_serp_text(title);
    let s = clean_serp_text(snippet);
    let t_trunc: String = t.chars().take(200).collect();
    let s_trunc: String = s.chars().take(500).collect();
    EngineRow {
        title: t_trunc,
        snippet: s_trunc,
        url: url.trim().to_string(),
        source: source.to_string(),
        full_content: String::new(),
        published_date: String::new(),
        upstream_engines: Vec::new(),
        engine_count: 0,
    }
}

/// Pure-Rust port of `search/engines/bing:parse_bing_html_text`.
pub fn parse_yahoo_japan_html(html: &str, max_results: usize) -> Result<Vec<EngineRow>, String> {
    let dom = parse(html);
    let web = dom
        .descendants(ROOT)
        .into_iter()
        .find(|&node| dom.attr_str(node, "id").as_deref() == Some("web"))
        .ok_or("Yahoo Japan response lacks the web results section")?;
    let Some(list) = dom.find_named(web, "ol") else {
        return Ok(Vec::new());
    };
    Ok(dom.nodes[list]
        .children
        .iter()
        .copied()
        .filter(|&row| dom.name(row) == Some("li"))
        .filter_map(|row| {
            let anchor = dom.find_named(row, "a")?;
            let href = dom.attr_str(anchor, "href")?;
            let url = crate::pyurl::urlsplit(&href, "").ok()?;
            if !matches!(url.scheme.as_str(), "http" | "https")
                || crate::pyurl::hostname(&url.netloc).is_none()
                || url.netloc.contains('@')
            {
                return None;
            }
            let title = collapse_runs(&dom.get_text(anchor, " ", true));
            if title.is_empty() {
                return None;
            }
            let snippet = dom.nodes[row]
                .children
                .iter()
                .find(|&&node| dom.name(node) == Some("div"))
                .map(|&node| collapse_runs(&dom.get_text(node, " ", true)))
                .unwrap_or_default();
            Some(EngineRow {
                title,
                snippet,
                url: href,
                source: "Yahoo Japan".into(),
                ..Default::default()
            })
        })
        .take(max_results)
        .collect())
}

pub fn parse_bing_html(html: &str, max_results: usize, source: &str) -> Vec<EngineRow> {
    if html.is_empty() || max_results == 0 {
        return Vec::new();
    }
    let dom = parse(html);
    let mut results = Vec::new();
    for li in dom.find_all_named(ROOT, "li") {
        if !has_class(&dom, li, "b_algo") {
            continue;
        }
        // Find first `h2` -> `a[href]`
        let mut link = None;
        for h2 in dom.find_all_named(li, "h2") {
            for a in dom.find_all_named(h2, "a") {
                if dom.attr(a, "href").is_some() {
                    link = Some(a);
                    break;
                }
            }
            if link.is_some() {
                break;
            }
        }
        let Some(a) = link else { continue };
        let raw_href = dom.attr_str(a, "href").unwrap_or_default();
        let Some(url) = decode_bing_redirect_url(&raw_href) else {
            continue;
        };
        let Ok(dest) = pyurl::urlsplit(&url, "") else {
            continue;
        };
        if !matches!(dest.scheme.as_str(), "http" | "https")
            || pyurl::hostname(&dest.netloc).is_none()
        {
            continue;
        }
        let title = dom.get_text(a, " ", true);
        let snippet = dom
            .find_named(li, "p")
            .map(|p| dom.get_text(p, " ", true))
            .unwrap_or_default();
        results.push(make_serp_row(&title, &snippet, &url, source));
        if results.len() >= max_results {
            break;
        }
    }
    results
}

fn find_parent_with_class(dom: &Dom, id: usize, class_name: &str) -> Option<usize> {
    let mut cur = dom.nodes[id].parent;
    while let Some(p) = cur {
        if has_class(dom, p, class_name) {
            return Some(p);
        }
        cur = dom.nodes[p].parent;
    }
    None
}

fn find_descendant_with_class(dom: &Dom, id: usize, class_name: &str) -> Option<usize> {
    dom.descendants(id)
        .into_iter()
        .find(|&n| dom.is_element(n) && has_class(dom, n, class_name))
}

/// Pure-Rust port of `search/engines/ddg:parse_ddg_html_text`.
pub fn parse_ddg_html(html: &str, max_results: Option<usize>, source: &str) -> Vec<EngineRow> {
    if html.is_empty() {
        return Vec::new();
    }
    let dom = parse(html);
    let mut results = Vec::new();
    for a in dom.find_all_named(ROOT, "a") {
        if let Some(cap) = max_results {
            if results.len() >= cap {
                break;
            }
        }
        let is_html_link = has_class(&dom, a, "result__a");
        let is_lite_link = has_class(&dom, a, "result-link");
        if (!is_html_link && !is_lite_link) || dom.attr(a, "href").is_none() {
            continue;
        }
        let raw_href = dom.attr_str(a, "href").unwrap_or_default();
        let Some(url) = unwrap_ddg_url(&raw_href) else {
            continue;
        };
        if find_parent_with_class(&dom, a, "result--ad").is_some() {
            continue;
        }
        let title = dom.get_text(a, " ", true);
        let mut snippet = String::new();
        if let Some(block) = find_parent_with_class(&dom, a, "result") {
            if let Some(snip) = find_descendant_with_class(&dom, block, "result__snippet") {
                snippet = dom.get_text(snip, " ", true);
            }
        } else if is_lite_link {
            if let Some(row) = find_parent_named(&dom, a, &["tr"]) {
                for sib in next_siblings(&dom, row) {
                    if dom.name(sib) != Some("tr") {
                        continue;
                    }
                    let has_next_link = dom
                        .find_all_named(sib, "a")
                        .into_iter()
                        .any(|el| has_class(&dom, el, "result-link"));
                    if has_next_link {
                        break;
                    }
                    if let Some(snip) = find_descendant_with_class(&dom, sib, "result-snippet") {
                        snippet = dom.get_text(snip, " ", true);
                        break;
                    }
                }
            }
        }
        results.push(make_serp_row(&title, &snippet, &url, source));
    }
    results
}

fn strip_ago_prefix(s: &str) -> &str {
    // Strip leading `<digits> <word> ago [-–—] `
    let trimmed = s.trim_start();
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return s;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let w_start = i;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    if i == w_start {
        return s;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if !trimmed[i..].starts_with("ago") {
        return s;
    }
    let rest = trimmed[i + 3..].trim_start();
    for dash in ["-", "–", "—"] {
        if let Some(after) = rest.strip_prefix(dash) {
            return after.trim_start();
        }
    }
    s
}

/// Pure-Rust port of `search/engines/brave:_parse_brave`.
pub fn parse_brave_html(html: &str, max_results: usize) -> Vec<EngineRow> {
    if html.is_empty() || max_results == 0 {
        return Vec::new();
    }
    let dom = parse(html);
    let mut results = Vec::new();
    for block in dom.descendants(ROOT) {
        if !dom.is_element(block) || dom.attr(block, "data-pos").is_none() {
            continue;
        }
        let link = dom.find_all_named(block, "a").into_iter().find(|&a| {
            dom.attr_str(a, "href")
                .is_some_and(|h| h.starts_with("http"))
        });
        let Some(a) = link else { continue };
        let url = dom.attr_str(a, "href").unwrap_or_default();
        if url.contains("search.brave.com") || url.contains("brave.com/search") {
            continue;
        }
        let title_node = find_descendant_with_class(&dom, block, "search-snippet-title")
            .or_else(|| find_descendant_with_class(&dom, block, "title"));
        let mut title = title_node
            .map(|tn| {
                dom.attr_str(tn, "title")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| dom.get_text(tn, " ", true))
            })
            .unwrap_or_default();
        if title.is_empty() {
            title = dom
                .attr_str(a, "title")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| dom.get_text(a, " ", true));
        }
        if title.is_empty() {
            continue;
        }
        let snip_node = find_descendant_with_class(&dom, block, "snippet-content")
            .or_else(|| find_descendant_with_class(&dom, block, "content"))
            .or_else(|| find_descendant_with_class(&dom, block, "snippet-description"));
        let raw_snip = snip_node
            .map(|sn| dom.get_text(sn, " ", true))
            .unwrap_or_default();
        let unescaped = crate::html::entities::html_unescape(&raw_snip);
        let snippet = strip_ago_prefix(&unescaped);
        results.push(make_serp_row(&title, snippet, &url, "Brave"));
        if results.len() >= max_results {
            break;
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_gbk_and_meta_charsets() {
        let gbk_bytes: &[u8] = &[0xd6, 0xd0, 0xce, 0xc4]; // "中文" in GBK
        let (decoded, enc) = decode_html_bytes(gbk_bytes, None);
        assert_eq!(decoded, "中文");
        assert!(enc.contains("gb"));
    }

    #[test]
    fn extracts_publish_date_from_meta_jsonld_and_time() {
        let html_meta = r#"<html><head><meta property="article:published_time" content="2024-06-15T12:30:00Z"></head></html>"#;
        assert_eq!(extract_html_publish_date(html_meta), "2024-06-15");

        let html_ld = r#"<html><head><script type="application/ld+json">{"datePublished":"2025-03-01"}</script></head></html>"#;
        assert_eq!(extract_html_publish_date(html_ld), "2025-03-01");

        let html_time =
            r#"<html><body><time datetime="2023-11-20">Nov 20, 2023</time></body></html>"#;
        assert_eq!(extract_html_publish_date(html_time), "2023-11-20");
    }

    #[test]
    fn readability_preserves_headings_tables_code_and_strips_nav() {
        let html = r#"<html><head><title>Rust Async Guide</title></head><body>
            <nav><a href="/home">Home</a><a href="/login">Sign in</a></nav>
            <main>
                <h1>Async Rust Overview</h1>
                <p>Tokio provides a multi-threaded runtime for asynchronous Rust programs with structured concurrency.</p>
                <pre><code>async fn run() {
    println!("hello");
}</code></pre>
                <table><tr><th>Crate</th><th>Role</th></tr><tr><td>tokio</td><td>runtime</td></tr></table>
            </main>
            <div class="cookie-banner">Accept cookies</div>
        </body></html>"#;
        let doc = extract_readable_document(html, "https://docs.example.test/async", None, true);
        let text = doc.text.unwrap();
        assert!(text.contains("# Async Rust Overview"));
        assert!(text.contains("async fn run()"));
        assert!(text.contains("| tokio | runtime |"));
        assert!(!text.contains("Accept cookies"));
        assert_eq!(doc.metadata.title, "Rust Async Guide");
        assert!(doc.quality.word_count >= 10);
    }

    #[test]
    fn readability_keeps_merged_cells_in_their_original_row_groups() {
        let html = r#"<main><h1>震度階級</h1>
            <table>
            <thead><tr><th colspan="3">Observation</th></tr></thead>
            <tbody><tr><th>６強</th><td rowspan="2">立っていられない &amp; &lt; Caution</td><td>室内</td></tr>
            <tr><th>７</th><td>家具が移動する</td></tr></tbody>
            </table></main>"#;
        let doc = extract_readable_document(html, "https://jma.example.test/table", None, false);
        let text = doc.text.unwrap();
        assert!(
            text.contains("<th colspan=\"3\">Observation</th>"),
            "{text}"
        );
        assert!(
            text.contains("<td rowspan=\"2\">立っていられない &amp; &lt; Caution</td>"),
            "{text}"
        );
        assert!(
            text.contains("<tr><th>７</th><td>家具が移動する</td></tr>"),
            "{text}"
        );
    }

    #[test]
    fn parses_bing_ddg_and_brave_serps() {
        let bing = r#"<html><body><ol><li class="b_algo"><h2><a href="https://www.bing.com/ck/a?u=a1aHR0cHM6Ly90b2tpby5ycy8">Tokio Runtime</a></h2><p>Async runtime for Rust</p></li></ol></body></html>"#;
        let b_rows = parse_bing_html(bing, 5, "Bing");
        assert_eq!(b_rows.len(), 1);
        assert_eq!(b_rows[0].url, "https://tokio.rs/");
        assert_eq!(b_rows[0].title, "Tokio Runtime");

        let ddg = r#"<html><body><div class="result"><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F">Rust Lang</a><div class="result__snippet">Systems language</div></div></body></html>"#;
        let d_rows = parse_ddg_html(ddg, Some(5), "DuckDuckGo");
        assert_eq!(d_rows.len(), 1);
        assert_eq!(d_rows[0].url, "https://rust-lang.org/");

        let brave = r#"<html><body><div data-pos="0"><a href="https://serde.rs/"><span class="title">Serde</span></a><div class="snippet-content">2 days ago - Fast Rust serialization</div></div></body></html>"#;
        let br_rows = parse_brave_html(brave, 5);
        assert_eq!(br_rows.len(), 1);
        assert_eq!(br_rows[0].url, "https://serde.rs/");
        assert_eq!(br_rows[0].snippet, "Fast Rust serialization");
    }

    #[test]
    fn yahoo_japan_uses_only_the_organic_web_list() {
        let html = r#"<a href="https://unrelated.example/">Navigation</a>
            <div id="web"><h2>ウェブ</h2><ol>
            <li><a href="javascript:alert(1)">Bad result</a></li>
            <li><a href="https://www.jma.go.jp/jma/kishou/know/shindo/kaisetsu.html" ping="/tracking"><b>気象庁震度階級関連解説表</b></a>
                <div>地震動について</div><em>Display URL</em></li>
            </ol></div>"#;
        let rows = parse_yahoo_japan_html(html, 1).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "気象庁震度階級関連解説表");
        assert_eq!(rows[0].snippet, "地震動について");
        assert!(rows[0].url.ends_with("/shindo/kaisetsu.html"));
        assert_eq!(
            parse_yahoo_japan_html("<h1>Verify you are human</h1>", 5).unwrap_err(),
            "Yahoo Japan response lacks the web results section"
        );
    }

    #[test]
    fn restores_react_fizz_streams_and_selects_fragments() {
        let html = r#"<html><body><!--$?--><template id="B:0"></template><p>Loading...</p><!--/$--><div hidden id="S:0"><p>Loaded Content Here</p></div><script>$RC("B:0","S:0")</script></body></html>"#;
        let restored = restore_completed_streams(html);
        assert!(restored.contains("Loaded Content Here"));
        assert!(!restored.contains("Loading..."));

        let frag_html = r#"<html><body><main><h2 id="install">Install</h2><p>Run cargo build.</p><h2 id="usage">Usage</h2><p>Run CLI.</p></main></body></html>"#;
        let (scoped, _) = select_fragment_from_html(frag_html, "install");
        let scoped = scoped.unwrap();
        assert!(scoped.contains("Run cargo build."));
        assert!(!scoped.contains("Run CLI."));
    }
}
