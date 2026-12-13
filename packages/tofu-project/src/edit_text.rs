//! Pure text / fuzzy-match / indent-normalization helpers for `write_tools`.
//!
//! Pure-Rust port of `packages/tofu-project/src`.

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use crate::difflib_compat::{OpTag, SequenceMatcher};

fn unicode_escape_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\U[0-9a-fA-F]{8}|\\u[0-9a-fA-F]{4}|\\x[0-9a-fA-F]{2}")
            .expect("unicode escape regex")
    })
}

#[inline]
fn has_unicode_escape_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' && matches!(bytes[i + 1], b'u' | b'U' | b'x') {
            return true;
        }
        i += 1;
    }
    false
}

fn decode_unicode_escapes_cow(s: &str) -> Cow<'_, str> {
    if !has_unicode_escape_prefix(s) {
        return Cow::Borrowed(s);
    }
    unicode_escape_re().replace_all(s, |caps: &regex::Captures<'_>| {
        let full = caps.get(0).expect("full").as_str();
        u32::from_str_radix(&full[2..], 16)
            .ok()
            .and_then(char::from_u32)
            .map_or_else(|| full.to_owned(), |c| c.to_string())
    })
}

pub fn decode_unicode_escapes(s: &str) -> String {
    decode_unicode_escapes_cow(s).into_owned()
}

/// CRLF→LF normalization that borrows the input unchanged when it contains
/// no CRLF (the overwhelmingly common case for edited files).
fn normalize_crlf(s: &str) -> Cow<'_, str> {
    if s.contains("\r\n") {
        Cow::Owned(s.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(s)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ClosestMatch {
    pub text: String,
    pub line: usize,
    pub similarity: f64,
}

fn char_prefix(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

pub fn find_closest_match(content: &str, search: &str, threshold: f64) -> Option<ClosestMatch> {
    let search_lines: Vec<&str> = search.split('\n').collect();
    let n = search_lines.len();
    if n == 0 || content.trim().is_empty() {
        return None;
    }
    let content_lines: Vec<&str> = content.split('\n').collect();
    if content_lines.len() < n {
        return None;
    }

    let search_first_stripped = char_prefix(search_lines[0].trim(), 40);
    let search_last_stripped = if n > 1 {
        char_prefix(search_lines[n - 1].trim(), 40)
    } else {
        search_first_stripped
    };

    let mut candidate_starts: BTreeSet<usize> = BTreeSet::new();
    for (i, line) in content_lines.iter().enumerate() {
        let ls = line.trim();
        if (!search_first_stripped.is_empty() && ls.contains(search_first_stripped))
            || (!search_last_stripped.is_empty() && ls.contains(search_last_stripped))
        {
            let lo = i.saturating_sub(n - 1);
            let hi = (content_lines.len() - n + 1).min(i + 1);
            for offset in lo..hi {
                candidate_starts.insert(offset);
            }
        }
    }

    if candidate_starts.is_empty() {
        let step = ((content_lines.len() - n) / 500 + 1).max(1);
        let mut pos = 0;
        while pos <= content_lines.len() - n {
            candidate_starts.insert(pos);
            pos += step;
        }
    }

    let search_chars: Vec<char> = search.chars().collect();
    let mut best_ratio = 0.0f64;
    let mut best_start = 0usize;
    let mut window_chars: Vec<char> = Vec::new();
    for start in candidate_starts {
        window_chars.clear();
        for (k, line) in content_lines[start..start + n].iter().enumerate() {
            if k > 0 {
                window_chars.push('\n');
            }
            window_chars.extend(line.chars());
        }
        let ratio = SequenceMatcher::new(&search_chars, &window_chars).ratio();
        if ratio > best_ratio {
            best_ratio = ratio;
            best_start = start;
        }
    }

    if best_ratio >= threshold {
        let mut best_text = content_lines[best_start..best_start + n].join("\n");
        if best_text.chars().count() > 600 {
            let cut = char_prefix(&best_text, 600).to_owned();
            best_text = format!("{cut}\n… (truncated)");
        }
        return Some(ClosestMatch {
            text: best_text,
            line: best_start + 1,
            similarity: best_ratio,
        });
    }
    None
}

pub fn describe_duplicate_matches(
    content: &str,
    search: &str,
    context: usize,
    max_show: usize,
) -> String {
    let search_lines: Vec<&str> = search.split('\n').collect();
    let n = search_lines.len();
    let content_lines: Vec<&str> = content.split('\n').collect();
    if n == 0 || content_lines.len() < n {
        return String::new();
    }
    let starts: Vec<usize> = (0..=content_lines.len() - n)
        .filter(|&i| content_lines[i..i + n] == search_lines[..])
        .collect();
    if starts.is_empty() {
        return String::new();
    }

    let mut parts: Vec<String> = Vec::new();
    for (idx, &start) in starts.iter().take(max_show).enumerate() {
        let lo = start.saturating_sub(context);
        let hi = content_lines.len().min(start + n + context);
        let mut block = Vec::with_capacity(hi - lo);
        for (ln, line) in content_lines[lo..hi].iter().enumerate() {
            let abs_ln = lo + ln;
            let marker = if abs_ln >= start && abs_ln < start + n {
                '>'
            } else {
                ' '
            };
            block.push(format!("{marker} {}: {line}", abs_ln + 1));
        }
        parts.push(format!(
            "Match {} (line {}):\n{}",
            idx + 1,
            start + 1,
            block.join("\n")
        ));
    }
    let mut out = parts.join("\n\n");
    if starts.len() > max_show {
        out.push_str(&format!(
            "\n\n… and {} more match(es).",
            starts.len() - max_show
        ));
    }
    out
}

pub fn uniform_indent_offset(
    search_lines: &[String],
    content_lines: &[String],
    decode: bool,
) -> Option<(String, String)> {
    let search_refs: Vec<&str> = search_lines.iter().map(String::as_str).collect();
    let content_refs: Vec<&str> = content_lines.iter().map(String::as_str).collect();
    uniform_indent_offset_ref(&search_refs, &content_refs, decode)
}

fn uniform_indent_offset_ref(
    search_lines: &[&str],
    content_lines: &[&str],
    decode: bool,
) -> Option<(String, String)> {
    fn body(line: &str, decode: bool) -> Cow<'_, str> {
        let trimmed = line.trim_start_matches([' ', '\t']).trim_end();
        if decode {
            decode_unicode_escapes_cow(trimmed)
        } else {
            Cow::Borrowed(trimmed)
        }
    }

    let mut offset: Option<(String, String)> = None;
    for (search, content) in search_lines.iter().zip(content_lines.iter()) {
        let search_body = body(search, decode);
        let content_body = body(content, decode);
        if search_body.is_empty() && content_body.is_empty() {
            continue;
        }
        if search_body.is_empty() || content_body.is_empty() {
            return None;
        }
        if search_body != content_body {
            return None;
        }
        let s_lead_len = search.len() - search.trim_start_matches([' ', '\t']).len();
        let c_lead_len = content.len() - content.trim_start_matches([' ', '\t']).len();
        let search_prefix = &search[..s_lead_len];
        let content_prefix = &content[..c_lead_len];
        if offset.is_none() {
            if let Some(added) = content_prefix.strip_suffix(search_prefix) {
                offset = Some((String::new(), added.to_owned()));
            } else {
                let removed = search_prefix.strip_suffix(content_prefix)?;
                offset = Some((removed.to_owned(), String::new()));
            }
        }
        let (removed, added) = offset.as_ref().expect("set above");
        let rest = search_prefix.strip_prefix(removed.as_str())?;
        if added.len() + rest.len() != content_prefix.len()
            || !content_prefix.starts_with(added.as_str())
            || &content_prefix[added.len()..] != rest
        {
            return None;
        }
    }
    offset
}

pub fn reindent_block(lines: &[String], from_prefix: &str, to_prefix: &str) -> Vec<String> {
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    reindent_block_ref(&refs, from_prefix, to_prefix)
}

fn reindent_block_ref(lines: &[&str], from_prefix: &str, to_prefix: &str) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                (*line).to_owned()
            } else if from_prefix.is_empty() {
                format!("{to_prefix}{line}")
            } else if let Some(rest) = line.strip_prefix(from_prefix) {
                format!("{to_prefix}{rest}")
            } else {
                format!("{to_prefix}{}", line.trim_start())
            }
        })
        .collect()
}

pub const EK_MATCH_NOT_FOUND: &str = "match-not-found";
pub const EK_AMBIGUOUS_MATCH: &str = "ambiguous-match";
pub const EK_INVALID_EDIT: &str = "invalid-edit";

fn count_non_overlapping(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return haystack.chars().count() + 1;
    }
    haystack.matches(needle).count()
}

fn rstrip_lines(s: &str) -> String {
    s.split('\n')
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Trailing-whitespace-stripped view of `s` that borrows when no line
/// actually carries trailing whitespace.
fn rstrip_lines_cow(s: &str) -> Cow<'_, str> {
    if s.split('\n').any(|l| l.len() != l.trim_end().len()) {
        Cow::Owned(rstrip_lines(s))
    } else {
        Cow::Borrowed(s)
    }
}

/// Comparison form of one line for the indent-tolerant rung: trimmed,
/// borrowing the line itself when no decoding is requested.
fn cmp_form<'a>(line: &'a str, decode: bool) -> Cow<'a, str> {
    if decode {
        Cow::Owned(decode_unicode_escapes(line).trim().to_owned())
    } else {
        Cow::Borrowed(line.trim())
    }
}

/// One line of the unicode-escape rung's comparison form: escape-decoded and
/// trailing-whitespace-trimmed, borrowing whenever neither step changes it.
fn esc_line(line: &str) -> Cow<'_, str> {
    match decode_unicode_escapes_cow(line) {
        Cow::Borrowed(b) => Cow::Borrowed(b.trim_end()),
        Cow::Owned(mut o) => {
            let keep = o.trim_end().len();
            o.truncate(keep);
            Cow::Owned(o)
        }
    }
}

/// Allocation-free round-trip check for the reverse patch: true iff applying
/// `search` for the first `replace` occurrence in `new_content` reproduces
/// `pre_edit_text` exactly (the `replacen` result without materializing it).
fn reverse_roundtrip_matches(new_content: &str, replace: &str, search: &str, pre: &str) -> bool {
    match new_content.find(replace) {
        None => new_content == pre,
        Some(idx) => {
            let suffix_start = idx + replace.len();
            pre.len() == idx + search.len() + (new_content.len() - suffix_start)
                && pre.starts_with(&new_content[..idx])
                && pre[idx..].starts_with(search)
                && pre[idx + search.len()..] == new_content[suffix_start..]
        }
    }
}

#[inline]
fn push_reindented_line(out: &mut String, line: &str, from_prefix: &str, to_prefix: &str) {
    if line.trim().is_empty() {
        out.push_str(line);
    } else if from_prefix.is_empty() {
        out.push_str(to_prefix);
        out.push_str(line);
    } else if let Some(rest) = line.strip_prefix(from_prefix) {
        out.push_str(to_prefix);
        out.push_str(rest);
    } else {
        out.push_str(to_prefix);
        out.push_str(line.trim_start());
    }
}

/// Splice literal `replace_lines` into `content_lines` at sorted `starts`
/// directly into a single pre-sized `String` without cloning untouched lines.
fn splice_lines_into_string(
    content_lines: &[&str],
    norm_content_len: usize,
    starts: &[usize],
    span_len: usize,
    replace_norm: &str,
    replace_all: bool,
) -> String {
    let overlapping = replace_all && starts.windows(2).any(|w| w[0] + span_len > w[1]);
    if overlapping {
        let mut work: Vec<String> = content_lines.iter().map(|l| (*l).to_owned()).collect();
        let mut replace_owned: Option<Vec<String>> =
            Some(replace_norm.split('\n').map(str::to_owned).collect());
        for (idx, &start_idx) in starts.iter().rev().enumerate() {
            let last = idx + 1 == starts.len();
            let items = if last {
                replace_owned.take().expect("replacement lines present")
            } else {
                replace_owned
                    .as_ref()
                    .expect("replacement lines present")
                    .clone()
            };
            work.splice(start_idx..start_idx + span_len, items);
            if !replace_all {
                break;
            }
        }
        return work.join("\n");
    }

    let replace_lines: Vec<&str> = replace_norm.split('\n').collect();
    let count = if replace_all { starts.len() } else { 1 };
    let mut out =
        String::with_capacity(norm_content_len + replace_norm.len().saturating_mul(count));
    let mut cursor = 0usize;
    let mut emitted_any = false;
    for &start in starts.iter().take(count) {
        for line in &content_lines[cursor..start] {
            if emitted_any {
                out.push('\n');
            }
            out.push_str(line);
            emitted_any = true;
        }
        for line in &replace_lines {
            if emitted_any {
                out.push('\n');
            }
            out.push_str(line);
            emitted_any = true;
        }
        cursor = start + span_len;
    }
    for line in &content_lines[cursor..] {
        if emitted_any {
            out.push('\n');
        }
        out.push_str(line);
        emitted_any = true;
    }
    out
}

pub fn indent_tolerant_splice(
    norm_content: &str,
    norm_search: &str,
    replace: &str,
    replace_all: bool,
    decode: bool,
    rel_path: &str,
) -> Value {
    if norm_search.trim().is_empty() {
        return json!({"ok": false});
    }
    let content_lines: Vec<&str> = norm_content.split('\n').collect();
    let search_lines: Vec<&str> = norm_search.split('\n').collect();
    indent_tolerant_splice_lines(
        &content_lines,
        norm_content.len(),
        &search_lines,
        norm_search,
        replace,
        replace_all,
        decode,
        rel_path,
    )
}

#[allow(clippy::too_many_arguments)]
fn indent_tolerant_splice_lines(
    content_lines: &[&str],
    norm_content_len: usize,
    search_lines: &[&str],
    norm_search: &str,
    replace: &str,
    replace_all: bool,
    decode: bool,
    rel_path: &str,
) -> Value {
    if norm_search.trim().is_empty() {
        return json!({"ok": false});
    }
    let n = search_lines.len();
    if n == 0 || content_lines.len() < n {
        return json!({"ok": false});
    }
    let mut offsets: BTreeMap<usize, (String, String)> = BTreeMap::new();
    let mut decoded_cmp_content: Option<Vec<Cow<'_, str>>> = None;
    let cmp_search: Vec<Cow<'_, str>> = search_lines.iter().map(|l| cmp_form(l, decode)).collect();
    if !decode {
        let first_search = cmp_search[0].as_ref();
        for i in 0..=(content_lines.len() - n) {
            if content_lines[i].trim() != first_search {
                continue;
            }
            let mut all_match = true;
            for k in 1..n {
                if content_lines[i + k].trim() != cmp_search[k].as_ref() {
                    all_match = false;
                    break;
                }
            }
            if !all_match {
                continue;
            }
            if let Some(offset) =
                uniform_indent_offset_ref(search_lines, &content_lines[i..i + n], false)
            {
                offsets.insert(i, offset);
            }
        }
    } else {
        let cmp_content: Vec<Cow<'_, str>> =
            content_lines.iter().map(|l| cmp_form(l, true)).collect();
        for i in 0..=(cmp_content.len() - n) {
            if cmp_content[i..i + n] != cmp_search[..] {
                continue;
            }
            if let Some(offset) =
                uniform_indent_offset_ref(search_lines, &content_lines[i..i + n], true)
            {
                offsets.insert(i, offset);
            }
        }
        decoded_cmp_content = Some(cmp_content);
    }
    let starts: Vec<usize> = offsets.keys().copied().collect();
    if starts.is_empty() {
        return json!({"ok": false});
    }
    let note = if decode {
        "unicode-escape + indentation"
    } else {
        "indentation"
    };
    if starts.len() > 1 && !replace_all {
        let cmp_content_text = match &decoded_cmp_content {
            Some(cmp_content) => cmp_content
                .iter()
                .map(|c| c.as_ref())
                .collect::<Vec<&str>>()
                .join("\n"),
            None => content_lines
                .iter()
                .map(|l| l.trim())
                .collect::<Vec<&str>>()
                .join("\n"),
        };
        let cmp_search_text = cmp_search
            .iter()
            .map(|c| c.as_ref())
            .collect::<Vec<&str>>()
            .join("\n");
        let locs = describe_duplicate_matches(&cmp_content_text, &cmp_search_text, 2, 5);
        let mut error_msg = format!(
            "Search text matches {} locations (after {note} normalization). Make it more specific (add surrounding lines so it matches exactly once), or set replace_all=true to replace all occurrences.",
            starts.len()
        );
        if !locs.is_empty() {
            error_msg.push_str("\n\n");
            error_msg.push_str(&locs);
        }
        return json!({
            "ok": false,
            "action": "apply_diff",
            "path": rel_path,
            "error": error_msg,
            "errorKind": EK_AMBIGUOUS_MATCH,
        });
    }
    let replace_norm = normalize_crlf(replace);
    let replace_lines: Vec<&str> = replace_norm.split('\n').collect();
    for (removed, _added) in offsets.values() {
        if !removed.is_empty()
            && replace_lines
                .iter()
                .any(|line| !line.trim().is_empty() && !line.starts_with(removed.as_str()))
        {
            return json!({"ok": false});
        }
    }

    let matched_search = if starts.len() == 1 {
        let s = starts[0];
        content_lines[s..s + n].join("\n")
    } else {
        norm_search.to_owned()
    };

    let overlapping = replace_all && starts.windows(2).any(|w| w[0] + n > w[1]);
    let new_content = if overlapping {
        let mut work: Vec<String> = content_lines.iter().map(|l| (*l).to_owned()).collect();
        for &start in starts.iter().rev() {
            let (removed, added) = &offsets[&start];
            let reindented = reindent_block_ref(&replace_lines, removed, added);
            work.splice(start..start + n, reindented);
            if !replace_all {
                break;
            }
        }
        work.join("\n")
    } else {
        let count = if replace_all { starts.len() } else { 1 };
        let mut out =
            String::with_capacity(norm_content_len + replace_norm.len().saturating_mul(count));
        let mut cursor = 0usize;
        let mut emitted_any = false;
        for &start in starts.iter().take(count) {
            for line in &content_lines[cursor..start] {
                if emitted_any {
                    out.push('\n');
                }
                out.push_str(line);
                emitted_any = true;
            }
            let (removed, added) = &offsets[&start];
            for line in &replace_lines {
                if emitted_any {
                    out.push('\n');
                }
                push_reindented_line(&mut out, line, removed, added);
                emitted_any = true;
            }
            cursor = start + n;
        }
        for line in &content_lines[cursor..] {
            if emitted_any {
                out.push('\n');
            }
            out.push_str(line);
            emitted_any = true;
        }
        out
    };

    json!({
        "ok": true,
        "new_content": new_content,
        "matched_search": matched_search,
        "count": starts.len(),
        "note": note,
    })
}

pub fn compute_diff(
    content_in: &str,
    rel_path: &str,
    search_in: &str,
    replace: &str,
    replace_all: bool,
) -> Value {
    let pre_edit_text = content_in;
    // Output buffers are filled only on the path that needs them; the
    // normalization rungs below borrow the inputs directly instead of
    // cloning both strings up front.
    let mut content = String::new();
    let mut search = String::new();
    let mut tw_replaced = false;
    let mut norm_content_opt: Option<String> = None;
    let mut count = count_non_overlapping(content_in, search_in);

    if count == 0 {
        let norm_content = normalize_crlf(content_in);
        let norm_search = normalize_crlf(search_in);
        count = count_non_overlapping(&norm_content, &norm_search);
        if count == 0 {
            let norm_content_lines: Vec<&str> = norm_content.split('\n').collect();
            let norm_search_lines: Vec<&str> = norm_search.split('\n').collect();
            let has_escapes =
                has_unicode_escape_prefix(&norm_content) || has_unicode_escape_prefix(&norm_search);

            let tw_content = rstrip_lines_cow(&norm_content);
            let tw_search = rstrip_lines_cow(&norm_search);
            let mut tw_count = count_non_overlapping(&tw_content, &tw_search);

            if tw_count >= 1 {
                if tw_count > 1 && !replace_all {
                    let locs = describe_duplicate_matches(&tw_content, &tw_search, 2, 5);
                    let mut error_msg = format!(
                        "Search text matches {tw_count} locations (after trailing-whitespace normalization). Make it more specific (add surrounding lines so it matches exactly once), or set replace_all=true to replace all occurrences."
                    );
                    if !locs.is_empty() {
                        error_msg.push_str("\n\n");
                        error_msg.push_str(&locs);
                    }
                    return json!({
                        "ok": false,
                        "action": "apply_diff",
                        "path": rel_path,
                        "error": error_msg,
                        "errorKind": EK_AMBIGUOUS_MATCH,
                    });
                }
                let tw_lines: Vec<&str> = tw_content.split('\n').collect();
                let search_lines: Vec<&str> = tw_search.split('\n').collect();
                let n_sl = search_lines.len();
                let matched_starts: Vec<usize> = if tw_lines.len() >= n_sl {
                    (0..=(tw_lines.len() - n_sl))
                        .filter(|&i| tw_lines[i..i + n_sl] == search_lines[..])
                        .collect()
                } else {
                    Vec::new()
                };
                if !matched_starts.is_empty() {
                    let replace_norm = normalize_crlf(replace);
                    content = splice_lines_into_string(
                        &norm_content_lines,
                        norm_content.len(),
                        &matched_starts,
                        n_sl,
                        &replace_norm,
                        replace_all,
                    );
                    search = (*norm_search).to_owned();
                    count = tw_count;
                    tw_replaced = true;
                } else {
                    tw_count = 0;
                }
            }

            if tw_count == 0 && has_escapes {
                let esc_content_lines: Vec<Cow<'_, str>> =
                    norm_content_lines.iter().map(|l| esc_line(l)).collect();
                let esc_search_lines: Vec<Cow<'_, str>> =
                    norm_search_lines.iter().map(|l| esc_line(l)).collect();
                let n_el = esc_search_lines.len();
                let esc_starts: Vec<usize> = if esc_content_lines.len() >= n_el {
                    (0..=(esc_content_lines.len() - n_el))
                        .filter(|&i| esc_content_lines[i..i + n_el] == esc_search_lines[..])
                        .collect()
                } else {
                    Vec::new()
                };
                if !esc_starts.is_empty() {
                    if esc_starts.len() > 1 && !replace_all {
                        let esc_content_text = esc_content_lines
                            .iter()
                            .map(|c| c.as_ref())
                            .collect::<Vec<&str>>()
                            .join("\n");
                        let esc_search_text = esc_search_lines
                            .iter()
                            .map(|c| c.as_ref())
                            .collect::<Vec<&str>>()
                            .join("\n");
                        let locs =
                            describe_duplicate_matches(&esc_content_text, &esc_search_text, 2, 5);
                        let mut error_msg = format!(
                            "Search text matches {} locations (after unicode-escape normalization). Make it more specific (add surrounding lines so it matches exactly once), or set replace_all=true to replace all occurrences.",
                            esc_starts.len()
                        );
                        if !locs.is_empty() {
                            error_msg.push_str("\n\n");
                            error_msg.push_str(&locs);
                        }
                        return json!({
                            "ok": false,
                            "action": "apply_diff",
                            "path": rel_path,
                            "error": error_msg,
                            "errorKind": EK_AMBIGUOUS_MATCH,
                        });
                    }
                    let replace_norm = normalize_crlf(replace);
                    content = splice_lines_into_string(
                        &norm_content_lines,
                        norm_content.len(),
                        &esc_starts,
                        n_el,
                        &replace_norm,
                        replace_all,
                    );
                    search = (*norm_search).to_owned();
                    count = esc_starts.len();
                    tw_replaced = true;
                }
            }

            if tw_count == 0 && !tw_replaced {
                let mut outcome = indent_tolerant_splice_lines(
                    &norm_content_lines,
                    norm_content.len(),
                    &norm_search_lines,
                    &norm_search,
                    replace,
                    replace_all,
                    false,
                    rel_path,
                );
                if outcome.get("ok").and_then(Value::as_bool) == Some(true) {
                    content = match outcome["new_content"].take() {
                        Value::String(s) => s,
                        _ => String::new(),
                    };
                    search = match outcome["matched_search"].take() {
                        Value::String(s) => s,
                        _ => String::new(),
                    };
                    count = outcome["count"].as_u64().unwrap_or(0) as usize;
                    tw_replaced = true;
                } else if outcome.get("errorKind").and_then(Value::as_str).is_some() {
                    return outcome;
                }
            }

            if tw_count == 0 && !tw_replaced && has_escapes {
                let mut outcome = indent_tolerant_splice_lines(
                    &norm_content_lines,
                    norm_content.len(),
                    &norm_search_lines,
                    &norm_search,
                    replace,
                    replace_all,
                    true,
                    rel_path,
                );
                if outcome.get("ok").and_then(Value::as_bool) == Some(true) {
                    content = match outcome["new_content"].take() {
                        Value::String(s) => s,
                        _ => String::new(),
                    };
                    search = match outcome["matched_search"].take() {
                        Value::String(s) => s,
                        _ => String::new(),
                    };
                    count = outcome["count"].as_u64().unwrap_or(0) as usize;
                    tw_replaced = true;
                } else if outcome.get("errorKind").and_then(Value::as_str).is_some() {
                    return outcome;
                }
            }

            if tw_count == 0 && !tw_replaced {
                let hint = find_closest_match(&norm_content, &norm_search, 0.35);
                let line_count = content_in.matches('\n').count() + 1;
                let mut error_msg = format!(
                    "Search text not found in {rel_path}. File has {line_count} lines. Use read_files to verify the exact content first."
                );
                if let Some(h) = hint {
                    let pct = (h.similarity * 100.0).round() as i64;
                    error_msg.push_str(&format!(
                        "\n\nMost similar block (line {}, {pct}% match):\n```\n{}\n```",
                        h.line, h.text
                    ));
                }
                return json!({
                    "ok": false,
                    "action": "apply_diff",
                    "path": rel_path,
                    "error": error_msg,
                    "searchLen": search_in.chars().count(),
                    "errorKind": EK_MATCH_NOT_FOUND,
                });
            }
            norm_content_opt = Some(norm_content.into_owned());
        } else {
            content = norm_content.into_owned();
            search = norm_search.into_owned();
        }
    } else {
        content = content_in.to_owned();
        search = search_in.to_owned();
    }

    if count > 1 && !replace_all {
        let locs = describe_duplicate_matches(&content, &search, 2, 5);
        let mut error_msg = format!(
            "Search text matches {count} locations. Make it more specific (add surrounding lines so it matches exactly once), or set replace_all=true to replace all occurrences."
        );
        if !locs.is_empty() {
            error_msg.push_str("\n\n");
            error_msg.push_str(&locs);
        }
        return json!({
            "ok": false,
            "action": "apply_diff",
            "path": rel_path,
            "error": error_msg,
            "errorKind": EK_AMBIGUOUS_MATCH,
        });
    }

    let (new_content, orig_line_count) = if tw_replaced {
        let orig = norm_content_opt
            .as_deref()
            .unwrap_or(&content)
            .matches('\n')
            .count()
            + 1;
        (std::mem::take(&mut content), orig)
    } else {
        let nc = if replace_all {
            content.replace(&search, replace)
        } else {
            content.replacen(&search, replace, 1)
        };
        (nc, content.matches('\n').count() + 1)
    };

    let mut reverse_patch = json!({"search": replace, "replace": search});
    if !reverse_roundtrip_matches(&new_content, replace, &search, pre_edit_text) {
        reverse_patch = json!({"search": new_content, "replace": pre_edit_text});
    }
    if replace_all && count > 1 {
        if let Some(obj) = reverse_patch.as_object_mut() {
            obj.insert("replace_all".into(), Value::Bool(true));
        }
    }

    json!({
        "ok": true,
        "new_content": new_content,
        "original_content": pre_edit_text,
        "pre_edit_text": pre_edit_text,
        "reverse_patch": reverse_patch,
        "search": search,
        "count": count,
        "replace_all": replace_all,
        "old_lines": orig_line_count,
    })
}

pub fn pure_addition_stats(search: &str, replace: &str) -> Option<Value> {
    let search_chars: Vec<char> = search.chars().collect();
    let replace_chars: Vec<char> = replace.chars().collect();
    if replace_chars.len() <= search_chars.len()
        || search_chars.len() + replace_chars.len() > 200_000
    {
        return None;
    }
    let matcher = SequenceMatcher::new(&search_chars, &replace_chars);
    let mut inserted = 0usize;
    let mut saw_insert = false;
    for op in matcher.get_opcodes() {
        match op.tag {
            OpTag::Insert => {
                inserted += op.j2 - op.j1;
                saw_insert = true;
            }
            OpTag::Equal => {}
            OpTag::Replace | OpTag::Delete => return None,
        }
    }
    if !saw_insert {
        return None;
    }
    Some(json!({
        "anchor_chars": search_chars.len(),
        "content_chars": inserted,
        "legacy_arg_chars": search_chars.len() + replace_chars.len(),
        "repeated_unchanged_chars": search_chars.len(),
    }))
}

pub fn invalid_edit_entry_msg(i: usize, is_str: bool, type_name: &str, expected: &str) -> String {
    if is_str {
        format!(
            "[{i}] FAIL [{EK_INVALID_EDIT}] Invalid edit entry: got a string, expected an object with {expected}. The \"edits\" array must be real JSON objects, not a single stringified-JSON blob — re-send each edit as its own object."
        )
    } else {
        format!(
            "[{i}] FAIL [{EK_INVALID_EDIT}] Invalid edit entry: expected an object with {expected}, got {type_name}."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_roundtrip_matches_replacen() {
        // (new_content, replace, search, pre_edit_text)
        let cases = [
            ("hello world", "world", "there", "hello there"),
            ("hello there", "there", "world", "hello world"),
            ("abc", "", "X", "Xabc"),
            ("abc", "z", "y", "abc"),
            ("aXbXc", "X", "Y", "aYbXc"),
            ("aaa", "aa", "b", "ba"),
            ("short", "longer-replace", "s", "short"),
        ];
        for (new_content, replace, search, pre) in cases {
            let expected = new_content.replacen(replace, search, 1) == pre;
            assert_eq!(
                reverse_roundtrip_matches(new_content, replace, search, pre),
                expected,
                "case new={new_content:?} replace={replace:?} search={search:?} pre={pre:?}"
            );
        }
        // False cases: round-trip does not reproduce the original.
        assert!(!reverse_roundtrip_matches(
            "hello world",
            "world",
            "there",
            "hello world"
        ));
        assert!(reverse_roundtrip_matches("abc", "b", "x", "axc"));
        assert!(!reverse_roundtrip_matches("abc", "b", "x", "axcc"));
        assert!(!reverse_roundtrip_matches("abc", "b", "x", "abc"));
    }

    #[test]
    fn decode_and_reindent() {
        assert_eq!(decode_unicode_escapes(r"a\u2014b\x21\n"), "a—b!\\n");
        let off = uniform_indent_offset(
            &["  foo".into(), "    bar".into()],
            &["    foo".into(), "      bar".into()],
            false,
        );
        assert_eq!(off, Some((String::new(), "  ".into())));
        assert_eq!(
            reindent_block(&["  foo".into(), "".into()], "  ", "    "),
            vec!["    foo".to_owned(), String::new()]
        );
    }
}
