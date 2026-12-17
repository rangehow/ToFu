//! Pure text / fuzzy-match / indent-normalization helpers for `write_tools`.
//!
//! Pure-Rust port of `packages/tofu-project/src`.

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use crate::difflib_compat::{OpTag, Opcode, SequenceMatcher};

/// Standard POSIX unified diff (`diff -u` / Git) hunk context line count.
pub const DIFF_CONTEXT_LINES: usize = 3;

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
    let mut starts: Vec<usize> = (0..=content_lines.len() - n)
        .filter(|&i| content_lines[i..i + n] == search_lines[..])
        .collect();
    if starts.is_empty() && !search.is_empty() {
        let mut seen = BTreeSet::new();
        for (byte_pos, _) in content.match_indices(search) {
            let ln = content[..byte_pos].bytes().filter(|&b| b == b'\n').count();
            if ln + n <= content_lines.len() {
                seen.insert(ln);
            }
        }
        starts = seen.into_iter().collect();
    }
    if starts.is_empty() {
        starts = (0..=content_lines.len() - n)
            .filter(|&i| {
                content_lines[i..i + n]
                    .iter()
                    .zip(search_lines.iter())
                    .all(|(a, b)| a.trim() == b.trim())
            })
            .collect();
    }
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
    compute_diff_inner::<true>(content_in, rel_path, search_in, replace, replace_all)
}

// The journal and in-memory editor share every matching and error path.
// Only the journal needs the original text, reverse patch and line totals.
fn compute_diff_inner<const JOURNAL: bool>(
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
    let exact = count != 0;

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
            if JOURNAL {
                norm_content_opt = Some(norm_content.into_owned());
            }
        } else {
            content = norm_content.into_owned();
            search = norm_search.into_owned();
        }
    }
    let (text, search) = if exact {
        (content_in, search_in)
    } else {
        (content.as_str(), search.as_str())
    };

    if count > 1 && !replace_all {
        let locs = describe_duplicate_matches(text, search, 2, 5);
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

    let orig_line_count = JOURNAL.then(|| {
        norm_content_opt
            .as_deref()
            .unwrap_or(text)
            .matches('\n')
            .count()
            + 1
    });
    let new_content = if tw_replaced {
        content
    } else if replace_all {
        text.replace(search, replace)
    } else {
        text.replacen(search, replace, 1)
    };
    if !JOURNAL {
        let mut result = json!({"ok": true, "count": count});
        result["new_content"] = Value::String(new_content);
        return result;
    }

    let mut reverse_patch = json!({"search": replace, "replace": search});
    if !reverse_roundtrip_matches(&new_content, replace, search, pre_edit_text) {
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

// ── Logical Line Helpers, Patience-Anchored Diff & Post-Edit Hunk Receipts ───

/// Split `s` into logical lines matching `str::lines()` (ignoring a single
/// trailing `\n` or `\r\n` and stripping per-line trailing `\r`).
pub fn split_logical_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let body = s
        .strip_suffix("\r\n")
        .or_else(|| s.strip_suffix('\n'))
        .unwrap_or(s);
    body.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

/// Return `(start_byte, end_byte)` ranges for every 1-based logical line in
/// `content`, where each slice includes its trailing `\n` / `\r\n` if present.
/// Concatenating all ranges reproduces `content` byte-for-byte.
pub fn line_byte_ranges(content: &str) -> Vec<(usize, usize)> {
    if content.is_empty() {
        return Vec::new();
    }
    let bytes = content.as_bytes();
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            ranges.push((start, i + 1));
            start = i + 1;
        }
        i += 1;
    }
    if start < bytes.len() {
        ranges.push((start, bytes.len()));
    }
    ranges
}

fn push_opcode_merged(out: &mut Vec<Opcode>, op: Opcode) {
    if op.i1 == op.i2 && op.j1 == op.j2 {
        return;
    }
    if op.tag == OpTag::Equal {
        if let Some(last) = out.last_mut() {
            if last.tag == OpTag::Equal && last.i2 == op.i1 && last.j2 == op.j1 {
                last.i2 = op.i2;
                last.j2 = op.j2;
                return;
            }
        }
    }
    out.push(op);
}

fn emit_gap_opcodes(a: &[&str], b: &[&str], i_off: usize, j_off: usize, out: &mut Vec<Opcode>) {
    if a.is_empty() && b.is_empty() {
        return;
    }
    if a.is_empty() {
        push_opcode_merged(
            out,
            Opcode {
                tag: OpTag::Insert,
                i1: i_off,
                i2: i_off,
                j1: j_off,
                j2: j_off + b.len(),
            },
        );
        return;
    }
    if b.is_empty() {
        push_opcode_merged(
            out,
            Opcode {
                tag: OpTag::Delete,
                i1: i_off,
                i2: i_off + a.len(),
                j1: j_off,
                j2: j_off,
            },
        );
        return;
    }
    for op in SequenceMatcher::new(a, b).get_opcodes() {
        push_opcode_merged(
            out,
            Opcode {
                tag: op.tag,
                i1: i_off + op.i1,
                i2: i_off + op.i2,
                j1: j_off + op.j1,
                j2: j_off + op.j2,
            },
        );
    }
}

/// Exact line-level diff opcodes between `before` and `after` using common
/// prefix/suffix trimming + Patience unique-line LIS anchoring + `SequenceMatcher`
/// gap fill (zero tuning knobs, fast on arbitrarily large files).
pub fn compute_line_opcodes(before: &[&str], after: &[&str]) -> Vec<Opcode> {
    let mut prefix = 0usize;
    let min_len = before.len().min(after.len());
    while prefix < min_len && before[prefix] == after[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    let rem_a = before.len() - prefix;
    let rem_b = after.len() - prefix;
    let max_suffix = rem_a.min(rem_b);
    while suffix < max_suffix
        && before[before.len() - 1 - suffix] == after[after.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut out = Vec::new();
    if prefix > 0 {
        push_opcode_merged(
            &mut out,
            Opcode {
                tag: OpTag::Equal,
                i1: 0,
                i2: prefix,
                j1: 0,
                j2: prefix,
            },
        );
    }

    let a_mid = &before[prefix..before.len() - suffix];
    let b_mid = &after[prefix..after.len() - suffix];

    if a_mid.is_empty() || b_mid.is_empty() {
        emit_gap_opcodes(a_mid, b_mid, prefix, prefix, &mut out);
    } else {
        // Patience unique-line LIS anchors keep worst-case runtime fast even on
        // very large files with distant hunks.
        let mut a_counts: std::collections::HashMap<&str, (usize, usize)> =
            std::collections::HashMap::with_capacity(a_mid.len());
        for (idx, &line) in a_mid.iter().enumerate() {
            let entry = a_counts.entry(line).or_insert((0, idx));
            entry.0 += 1;
        }
        let mut b_counts: std::collections::HashMap<&str, (usize, usize)> =
            std::collections::HashMap::with_capacity(b_mid.len());
        for (idx, &line) in b_mid.iter().enumerate() {
            let entry = b_counts.entry(line).or_insert((0, idx));
            entry.0 += 1;
        }
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        for (ai, &line) in a_mid.iter().enumerate() {
            if let (Some(&(1, _)), Some(&(1, bi))) = (a_counts.get(line), b_counts.get(line)) {
                pairs.push((ai, bi));
            }
        }

        let mut tails: Vec<usize> = Vec::new();
        let mut prev: Vec<Option<usize>> = vec![None; pairs.len()];
        for (k, &(_, bi)) in pairs.iter().enumerate() {
            let pos = tails.partition_point(|&t| pairs[t].1 < bi);
            if pos > 0 {
                prev[k] = Some(tails[pos - 1]);
            }
            if pos == tails.len() {
                tails.push(k);
            } else {
                tails[pos] = k;
            }
        }

        let mut lis_anchors: Vec<(usize, usize)> = Vec::with_capacity(tails.len());
        let mut cur = tails.last().copied();
        while let Some(idx) = cur {
            lis_anchors.push(pairs[idx]);
            cur = prev[idx];
        }
        lis_anchors.reverse();

        let mut cur_a = 0usize;
        let mut cur_b = 0usize;
        for (ai, bi) in lis_anchors {
            if ai < cur_a || bi < cur_b {
                continue;
            }
            let mut lo_a = ai;
            let mut lo_b = bi;
            while lo_a > cur_a && lo_b > cur_b && a_mid[lo_a - 1] == b_mid[lo_b - 1] {
                lo_a -= 1;
                lo_b -= 1;
            }
            let mut hi_a = ai + 1;
            let mut hi_b = bi + 1;
            while hi_a < a_mid.len() && hi_b < b_mid.len() && a_mid[hi_a] == b_mid[hi_b] {
                hi_a += 1;
                hi_b += 1;
            }
            emit_gap_opcodes(
                &a_mid[cur_a..lo_a],
                &b_mid[cur_b..lo_b],
                prefix + cur_a,
                prefix + cur_b,
                &mut out,
            );
            push_opcode_merged(
                &mut out,
                Opcode {
                    tag: OpTag::Equal,
                    i1: prefix + lo_a,
                    i2: prefix + hi_a,
                    j1: prefix + lo_b,
                    j2: prefix + hi_b,
                },
            );
            cur_a = hi_a;
            cur_b = hi_b;
        }
        emit_gap_opcodes(
            &a_mid[cur_a..],
            &b_mid[cur_b..],
            prefix + cur_a,
            prefix + cur_b,
            &mut out,
        );
    }

    if suffix > 0 {
        push_opcode_merged(
            &mut out,
            Opcode {
                tag: OpTag::Equal,
                i1: before.len() - suffix,
                i2: before.len(),
                j1: after.len() - suffix,
                j2: after.len(),
            },
        );
    }
    out
}

/// Structured post-edit hunk carrying exact shifted 1-based line coordinates
/// and surrounding context lines from the post-edit file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostEditHunk {
    /// 1-based start line in pre-edit text (0 when inserting at BOF).
    pub old_start: usize,
    /// Number of lines replaced/removed from pre-edit text.
    pub old_len: usize,
    /// 1-based start line in post-edit text (for pure deletion, the surviving
    /// line index where the deleted block sat, or 0 if file is now empty).
    pub new_start: usize,
    /// Number of lines in the post-edit changed span.
    pub new_len: usize,
    /// Shift of this hunk's start relative to its pre-edit start due to
    /// earlier hunks (`new_j1 - old_i1`).
    pub line_shift: isize,
    /// Net line delta introduced by this hunk (`new_len - old_len`).
    pub line_delta: isize,
    /// Numbered post-edit snippet lines `(1-based line_no, is_changed, text)`.
    pub lines: Vec<(usize, bool, String)>,
}

/// Compute grouped post-edit hunks with `context_lines` of surrounding context
/// in the final post-edit coordinate space.
pub fn compute_post_edit_hunks(
    before: &str,
    after: &str,
    context_lines: usize,
) -> Vec<PostEditHunk> {
    let before_lines = split_logical_lines(before);
    let after_lines = split_logical_lines(after);
    let opcodes = compute_line_opcodes(&before_lines, &after_lines);

    struct Group {
        i1: usize,
        i2: usize,
        j1: usize,
        j2: usize,
        ctx_lo: usize,
        ctx_hi: usize,
        changed: Vec<(usize, usize)>,
    }

    let mut groups: Vec<Group> = Vec::new();
    for op in opcodes {
        if op.tag == OpTag::Equal {
            continue;
        }
        let ctx_lo = op.j1.saturating_sub(context_lines);
        let ctx_hi = (op.j2 + context_lines).min(after_lines.len());
        if let Some(last) = groups.last_mut() {
            if last.ctx_hi >= ctx_lo {
                last.i2 = op.i2;
                last.j2 = op.j2;
                last.ctx_hi = last.ctx_hi.max(ctx_hi);
                if op.j1 < op.j2 {
                    last.changed.push((op.j1, op.j2));
                }
                continue;
            }
        }
        let changed = if op.j1 < op.j2 {
            vec![(op.j1, op.j2)]
        } else {
            Vec::new()
        };
        groups.push(Group {
            i1: op.i1,
            i2: op.i2,
            j1: op.j1,
            j2: op.j2,
            ctx_lo,
            ctx_hi,
            changed,
        });
    }

    groups
        .into_iter()
        .map(|g| {
            let old_len = g.i2.saturating_sub(g.i1);
            let new_len = g.j2.saturating_sub(g.j1);
            let old_start = if old_len == 0 { g.i1 } else { g.i1 + 1 };
            let new_start = if after_lines.is_empty() {
                0
            } else if new_len == 0 {
                (g.j1 + 1).min(after_lines.len())
            } else {
                g.j1 + 1
            };
            let line_shift = (g.j1 as isize) - (g.i1 as isize);
            let line_delta = (new_len as isize) - (old_len as isize);
            let mut lines = Vec::with_capacity(g.ctx_hi.saturating_sub(g.ctx_lo));
            for (offset, text) in after_lines[g.ctx_lo..g.ctx_hi].iter().enumerate() {
                let idx = g.ctx_lo + offset;
                let is_changed = g.changed.iter().any(|&(lo, hi)| idx >= lo && idx < hi);
                lines.push((idx + 1, is_changed, (*text).to_owned()));
            }
            PostEditHunk {
                old_start,
                old_len,
                new_start,
                new_len,
                line_shift,
                line_delta,
                lines,
            }
        })
        .collect()
}

/// Format a compact, LLM-readable post-edit receipt showing exact shifted
/// 1-based line numbers and a 3-line numbered context snippet around each
/// changed hunk.
pub fn format_post_edit_hunk_receipt(rel_path: &str, before: &str, after: &str) -> String {
    let hunks = compute_post_edit_hunks(before, after, DIFF_CONTEXT_LINES);
    if hunks.is_empty() {
        return String::new();
    }
    let after_total = split_logical_lines(after).len();
    let mut blocks = Vec::with_capacity(hunks.len());
    for hunk in hunks {
        let new_span = if hunk.new_len == 0 {
            format!("L{} (deleted {})", hunk.new_start, hunk.old_len)
        } else if hunk.new_len == 1 {
            format!("L{}", hunk.new_start)
        } else {
            format!("L{}-{}", hunk.new_start, hunk.new_start + hunk.new_len - 1)
        };
        let old_part = if hunk.old_len == 0 {
            if hunk.old_start == 0 {
                "inserted at BOF".to_owned()
            } else {
                format!("inserted after L{}", hunk.old_start)
            }
        } else if hunk.old_len == 1 {
            format!("was L{}", hunk.old_start)
        } else {
            format!(
                "was L{}-{}",
                hunk.old_start,
                hunk.old_start + hunk.old_len - 1
            )
        };
        let shift_part = if hunk.line_shift != 0 {
            format!(", shifted {:+}", hunk.line_shift)
        } else {
            String::new()
        };
        let delta_part = if hunk.line_delta != 0 {
            format!(", delta {:+}", hunk.line_delta)
        } else {
            String::new()
        };
        let mut block = format!(
            "@@ {rel_path}:{new_span} ({old_part}{shift_part}{delta_part}; {after_total} lines) @@"
        );
        if hunk.lines.is_empty() {
            block.push_str("\n  (file is now empty)");
        } else {
            for (line_no, is_changed, text) in hunk.lines {
                let marker = if is_changed { '+' } else { ' ' };
                block.push_str(&format!("\n{marker}{line_no:>4}\t{text}"));
            }
        }
        blocks.push(block);
    }
    blocks.join("\n")
}

/// Format a compact numbered boundary snippet for a newly created file
/// (reusing `DIFF_CONTEXT_LINES` for head/tail boundaries on longer files).
pub fn format_created_file_snippet(rel_path: &str, after: &str) -> String {
    let after_lines = split_logical_lines(after);
    let total = after_lines.len();
    if total == 0 {
        return format!("@@ {rel_path} (created; 0 lines) @@");
    }
    let span = if total == 1 {
        "L1".to_owned()
    } else {
        format!("L1-{total}")
    };
    let mut out = format!("@@ {rel_path}:{span} (created; {total} lines) @@");
    if total <= DIFF_CONTEXT_LINES * 2 + 1 {
        for (idx, line) in after_lines.iter().enumerate() {
            out.push_str(&format!("\n+{:>4}\t{line}", idx + 1));
        }
    } else {
        for (idx, line) in after_lines[..DIFF_CONTEXT_LINES].iter().enumerate() {
            out.push_str(&format!("\n+{:>4}\t{line}", idx + 1));
        }
        let omitted = total - DIFF_CONTEXT_LINES * 2;
        out.push_str(&format!("\n  ... ({omitted} line(s) omitted) ..."));
        let tail_start = total - DIFF_CONTEXT_LINES;
        for (offset, line) in after_lines[tail_start..].iter().enumerate() {
            out.push_str(&format!("\n+{:>4}\t{line}", tail_start + offset + 1));
        }
    }
    out
}

/// Format a compact shifted-line receipt for a moved/renamed file (with or
/// without concurrent content updates).
pub fn format_moved_file_receipt(
    old_rel: &str,
    new_rel: &str,
    before: &str,
    after: &str,
) -> String {
    let total = split_logical_lines(after).len();
    let hunks = format_post_edit_hunk_receipt(new_rel, before, after);
    if hunks.is_empty() {
        format!("@@ {old_rel} -> {new_rel} (moved; {total} lines) @@")
    } else {
        format!("@@ {old_rel} -> {new_rel} (moved + updated; {total} lines) @@\n{hunks}")
    }
}

// ── Line-Range Scoped Diff ───────────────────────────────────────────────────

fn describe_duplicate_matches_with_offset(
    content: &str,
    search: &str,
    context: usize,
    max_show: usize,
    line_offset: usize,
) -> String {
    let search_lines: Vec<&str> = search.split('\n').collect();
    let n = search_lines.len();
    let content_lines: Vec<&str> = content.split('\n').collect();
    if n == 0 || content_lines.len() < n {
        return String::new();
    }
    let mut starts: Vec<usize> = (0..=content_lines.len() - n)
        .filter(|&i| content_lines[i..i + n] == search_lines[..])
        .collect();
    if starts.is_empty() && !search.is_empty() {
        let mut seen = BTreeSet::new();
        for (byte_pos, _) in content.match_indices(search) {
            let ln = content[..byte_pos].bytes().filter(|&b| b == b'\n').count();
            if ln + n <= content_lines.len() {
                seen.insert(ln);
            }
        }
        starts = seen.into_iter().collect();
    }
    if starts.is_empty() {
        starts = (0..=content_lines.len() - n)
            .filter(|&i| {
                content_lines[i..i + n]
                    .iter()
                    .zip(search_lines.iter())
                    .all(|(a, b)| a.trim() == b.trim())
            })
            .collect();
    }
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
            block.push(format!("{marker} {}: {line}", line_offset + abs_ln + 1));
        }
        parts.push(format!(
            "Match {} (line {}):\n{}",
            idx + 1,
            line_offset + start + 1,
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

/// Run the 6-rung drift-tolerant `compute_diff` scoped strictly to the 1-based
/// inclusive `[start_line..=end_line]` slice of `content_in`, preserving bytes
/// and line endings outside the slice verbatim.
pub fn compute_diff_in_line_range(
    content_in: &str,
    rel_path: &str,
    search_in: &str,
    replace: &str,
    replace_all: bool,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Value {
    diff_in_line_range::<true>(
        content_in,
        rel_path,
        search_in,
        replace,
        replace_all,
        start_line,
        end_line,
    )
}

/// Compute the edited buffer and count for callers that own rollback.
/// Errors are identical to `compute_diff_in_line_range`.
pub fn edit_buffer_in_line_range(
    content_in: &str,
    rel_path: &str,
    search_in: &str,
    replace: &str,
    replace_all: bool,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Value {
    diff_in_line_range::<false>(
        content_in,
        rel_path,
        search_in,
        replace,
        replace_all,
        start_line,
        end_line,
    )
}

fn diff_in_line_range<const JOURNAL: bool>(
    content_in: &str,
    rel_path: &str,
    search_in: &str,
    replace: &str,
    replace_all: bool,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Value {
    if start_line.is_none() && end_line.is_none() {
        return compute_diff_inner::<JOURNAL>(
            content_in,
            rel_path,
            search_in,
            replace,
            replace_all,
        );
    }
    if start_line == Some(0) || end_line == Some(0) {
        return json!({
            "ok": false,
            "action": "apply_diff",
            "path": rel_path,
            "error": "start_line and end_line are 1-based and must be >= 1.",
            "errorKind": EK_INVALID_EDIT,
        });
    }
    if let (Some(s), Some(e)) = (start_line, end_line) {
        if s > e {
            return json!({
                "ok": false,
                "action": "apply_diff",
                "path": rel_path,
                "error": format!("start_line ({s}) must be <= end_line ({e})."),
                "errorKind": EK_INVALID_EDIT,
            });
        }
    }

    let ranges = line_byte_ranges(content_in);
    let total_lines = ranges.len();
    let s = start_line.unwrap_or(1);
    if total_lines == 0 || s > total_lines {
        return json!({
            "ok": false,
            "action": "apply_diff",
            "path": rel_path,
            "error": format!("start_line ({s}) exceeds file length ({total_lines} lines)."),
            "errorKind": EK_INVALID_EDIT,
        });
    }
    let e = end_line.unwrap_or(total_lines).min(total_lines);
    let byte_lo = ranges[s - 1].0;
    let byte_hi = ranges[e - 1].1;
    let slice = &content_in[byte_lo..byte_hi];
    let slice_uses_crlf = slice.contains("\r\n");

    let mut outcome =
        compute_diff_inner::<JOURNAL>(slice, rel_path, search_in, replace, replace_all);
    if outcome.get("ok").and_then(Value::as_bool) == Some(true) {
        let new_slice = outcome
            .get("new_content")
            .and_then(Value::as_str)
            .unwrap_or(slice);
        let restored_slice: Cow<'_, str> =
            if slice_uses_crlf && !new_slice.contains("\r\n") && new_slice.contains('\n') {
                Cow::Owned(new_slice.replace('\n', "\r\n"))
            } else {
                Cow::Borrowed(new_slice)
            };
        let mut full_new =
            String::with_capacity(byte_lo + restored_slice.len() + (content_in.len() - byte_hi));
        full_new.push_str(&content_in[..byte_lo]);
        full_new.push_str(&restored_slice);
        full_new.push_str(&content_in[byte_hi..]);

        if let Some(obj) = outcome.as_object_mut() {
            obj.insert("new_content".into(), Value::String(full_new));
            if !JOURNAL {
                return outcome;
            }
            obj.insert(
                "original_content".into(),
                Value::String(content_in.to_owned()),
            );
            obj.insert("pre_edit_text".into(), Value::String(content_in.to_owned()));
            obj.insert("old_lines".into(), json!(total_lines));
            obj.insert("scope_start_line".into(), json!(s));
            obj.insert("scope_end_line".into(), json!(e));
        }
        return outcome;
    }

    let err_kind = outcome
        .get("errorKind")
        .and_then(Value::as_str)
        .unwrap_or("");
    if err_kind == EK_AMBIGUOUS_MATCH {
        let norm_slice = normalize_crlf(slice);
        let norm_search = normalize_crlf(search_in);
        let locs = describe_duplicate_matches_with_offset(&norm_slice, &norm_search, 2, 5, s - 1);
        let mut msg = format!(
            "Search text matches multiple locations within lines {s}-{e} of {rel_path}. Narrow start_line/end_line, add surrounding lines, or set replace_all=true."
        );
        if !locs.is_empty() {
            msg.push_str("\n\n");
            msg.push_str(&locs);
        }
        return json!({
            "ok": false,
            "action": "apply_diff",
            "path": rel_path,
            "error": msg,
            "errorKind": EK_AMBIGUOUS_MATCH,
            "scope_start_line": s,
            "scope_end_line": e,
        });
    }

    if let Some(obj) = outcome.as_object_mut() {
        obj.insert("scope_start_line".into(), json!(s));
        obj.insert("scope_end_line".into(), json!(e));
    }
    outcome
}

// ── Dual-Format Patch Parser: Unified Diff + OpenAI/Codex V4A Grammar ────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchFormat {
    UnifiedDiff,
    CodexV4a,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilePatchAction {
    Add,
    Delete,
    Update { move_to: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPatchHunk {
    /// Optional 1-based `old_start` line number from `@@ -<old_start>,... @@`.
    pub old_start: Option<usize>,
    /// Optional semantic scope headers from Codex V4A `@@ <header>` lines.
    pub context_headers: Vec<String>,
    /// Expected pre-edit lines (context + removed).
    pub old_lines: Vec<String>,
    /// Replacement post-edit lines (context + added).
    pub new_lines: Vec<String>,
    /// True when terminated by Codex V4A `*** End of File`.
    pub is_eof: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFilePatch {
    pub rel_path: String,
    pub action: FilePatchAction,
    pub hunks: Vec<ParsedPatchHunk>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPatch {
    pub format: PatchFormat,
    pub files: Vec<ParsedFilePatch>,
}

/// Parse the 1-based `old_start` line number from a unified diff hunk header
/// (`@@ -old_start[,old_len] +new_start[,new_len] @@`). Returns `None` when
/// omitted or `0` (pure file creation).
pub fn parse_hunk_old_start(header: &str) -> Option<usize> {
    let rest = header.strip_prefix("@@ ")?;
    for token in rest.split_whitespace() {
        if let Some(old_spec) = token.strip_prefix('-') {
            let num_part = old_spec.split(',').next()?;
            let line = num_part.parse::<usize>().ok()?;
            return (line >= 1).then_some(line);
        }
    }
    None
}

fn is_numeric_unified_hunk_header(header: &str) -> bool {
    let Some(rest) = header.strip_prefix("@@ ") else {
        return false;
    };
    let mut saw_minus = false;
    let mut saw_plus = false;
    for token in rest.split_whitespace() {
        if token == "@@" {
            return saw_minus || saw_plus;
        }
        if let Some(s) = token.strip_prefix('-') {
            if s.split(',')
                .next()
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
            {
                saw_minus = true;
            }
        } else if let Some(s) = token.strip_prefix('+') {
            if s.split(',')
                .next()
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
            {
                saw_plus = true;
            }
        }
    }
    false
}

fn is_v4a_file_directive(line: &str) -> bool {
    line.trim() == "*** End Patch"
        || line.starts_with("*** Update File:")
        || line.starts_with("*** Add File:")
        || line.starts_with("*** Delete File:")
}

/// Parse either a standard unified diff (`--- `/`+++ `) or an OpenAI/Codex V4A
/// patch (`*** Begin Patch` ... `*** End Patch`) into a unified AST.
pub fn parse_patch(patch_text: &str) -> Result<ParsedPatch, String> {
    if patch_text.trim().is_empty() {
        return Err("apply_patch patch must not be empty".to_owned());
    }
    let lines: Vec<&str> = split_logical_lines(patch_text);
    if lines.iter().any(|l| l.trim() == "*** Begin Patch") {
        return parse_v4a_patch(&lines);
    }
    if lines.iter().any(|l| l.starts_with("--- ")) {
        return parse_unified_diff(&lines);
    }
    if lines.iter().any(|l| {
        l.starts_with("*** Update File:")
            || l.starts_with("*** Add File:")
            || l.starts_with("*** Delete File:")
    }) {
        return Err(
            "malformed V4A patch: expected '*** Begin Patch' header and '*** End Patch' trailer"
                .to_owned(),
        );
    }
    Err(
        "apply_patch found no file headers (`--- ` / `+++ ` or `*** Begin Patch` ... `*** End Patch`)"
            .to_owned(),
    )
}

/// Parse an OpenAI/Codex V4A patch (`*** Begin Patch` ... `*** End Patch`).
pub fn parse_v4a_patch(lines: &[&str]) -> Result<ParsedPatch, String> {
    let Some(begin_idx) = lines.iter().position(|l| l.trim() == "*** Begin Patch") else {
        return Err("malformed V4A patch: missing *** Begin Patch".to_owned());
    };
    let mut i = begin_idx + 1;
    let mut files: Vec<ParsedFilePatch> = Vec::new();
    let mut saw_end = false;

    while i < lines.len() {
        let line = lines[i];
        if line.trim() == "*** End Patch" {
            saw_end = true;
            break;
        }
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if let Some(raw_path) = line.strip_prefix("*** Add File:") {
            let rel_path = raw_path.trim().to_owned();
            if rel_path.is_empty() {
                return Err("malformed V4A patch: empty path in *** Add File:".to_owned());
            }
            i += 1;
            let mut new_lines = Vec::new();
            while i < lines.len() && !is_v4a_file_directive(lines[i]) {
                let l = lines[i];
                if let Some(rest) = l.strip_prefix('+') {
                    new_lines.push(rest.to_owned());
                } else if l.trim().is_empty()
                    && lines
                        .get(i + 1)
                        .is_some_and(|next| is_v4a_file_directive(next))
                {
                    // Tolerate a separator blank line right before the next file directive.
                } else {
                    return Err(format!(
                        "malformed V4A Add File line for {rel_path}: expected '+' prefix, got {l:?}"
                    ));
                }
                i += 1;
            }
            files.push(ParsedFilePatch {
                rel_path,
                action: FilePatchAction::Add,
                hunks: vec![ParsedPatchHunk {
                    old_start: None,
                    context_headers: Vec::new(),
                    old_lines: Vec::new(),
                    new_lines,
                    is_eof: false,
                }],
            });
            continue;
        }
        if let Some(raw_path) = line.strip_prefix("*** Delete File:") {
            let rel_path = raw_path.trim().to_owned();
            if rel_path.is_empty() {
                return Err("malformed V4A patch: empty path in *** Delete File:".to_owned());
            }
            i += 1;
            files.push(ParsedFilePatch {
                rel_path,
                action: FilePatchAction::Delete,
                hunks: Vec::new(),
            });
            continue;
        }
        if let Some(raw_path) = line.strip_prefix("*** Update File:") {
            let rel_path = raw_path.trim().to_owned();
            if rel_path.is_empty() {
                return Err("malformed V4A patch: empty path in *** Update File:".to_owned());
            }
            i += 1;
            let mut move_to: Option<String> = None;
            if let Some(raw_move) = lines.get(i).and_then(|l| l.strip_prefix("*** Move to:")) {
                let dest = raw_move.trim().to_owned();
                if dest.is_empty() {
                    return Err(format!(
                        "malformed V4A patch: empty path in *** Move to: for {rel_path}"
                    ));
                }
                move_to = Some(dest);
                i += 1;
            }
            let mut hunks: Vec<ParsedPatchHunk> = Vec::new();
            while i < lines.len() && !is_v4a_file_directive(lines[i]) {
                let cur = lines[i];
                if cur.trim().is_empty() {
                    i += 1;
                    continue;
                }
                let mut old_start: Option<usize> = None;
                let mut context_headers: Vec<String> = Vec::new();
                if cur.starts_with("@@") {
                    while i < lines.len() && lines[i].starts_with("@@") {
                        let hdr = lines[i];
                        if is_numeric_unified_hunk_header(hdr) {
                            old_start = parse_hunk_old_start(hdr);
                        } else if let Some(rest) = hdr.strip_prefix("@@") {
                            let cleaned = rest.trim().strip_suffix("@@").unwrap_or(rest).trim();
                            if !cleaned.is_empty() {
                                context_headers.push(cleaned.to_owned());
                            }
                        }
                        i += 1;
                    }
                } else if !cur.starts_with(' ') && !cur.starts_with('+') && !cur.starts_with('-') {
                    return Err(format!(
                        "malformed V4A Update File hunk for {rel_path}: unexpected line {cur:?}"
                    ));
                }

                let mut old_lines = Vec::new();
                let mut new_lines = Vec::new();
                let mut is_eof = false;
                while i < lines.len()
                    && !lines[i].starts_with("@@")
                    && !is_v4a_file_directive(lines[i])
                {
                    let l = lines[i];
                    if l.trim() == "*** End of File" {
                        is_eof = true;
                        i += 1;
                        break;
                    }
                    if let Some(rest) = l.strip_prefix(' ') {
                        old_lines.push(rest.to_owned());
                        new_lines.push(rest.to_owned());
                    } else if let Some(rest) = l.strip_prefix('-') {
                        old_lines.push(rest.to_owned());
                    } else if let Some(rest) = l.strip_prefix('+') {
                        new_lines.push(rest.to_owned());
                    } else if l.starts_with("\\ No newline") {
                        // Unified diff trailer; skip.
                    } else if l.is_empty() {
                        // Blank line inside a hunk is context unless it sits
                        // immediately before the next directive or `@@` header.
                        let next_is_boundary = lines.get(i + 1).is_none_or(|next| {
                            is_v4a_file_directive(next) || next.starts_with("@@")
                        });
                        if !next_is_boundary {
                            old_lines.push(String::new());
                            new_lines.push(String::new());
                        }
                    } else {
                        return Err(format!(
                            "malformed V4A hunk line for {rel_path}: expected ' ', '+', or '-' prefix, got {l:?}"
                        ));
                    }
                    i += 1;
                }
                if old_lines.is_empty() && new_lines.is_empty() {
                    return Err(format!(
                        "malformed V4A patch: empty hunk in Update File {rel_path}"
                    ));
                }
                hunks.push(ParsedPatchHunk {
                    old_start,
                    context_headers,
                    old_lines,
                    new_lines,
                    is_eof,
                });
            }
            if hunks.is_empty() && move_to.is_none() {
                return Err(format!(
                    "malformed V4A patch: Update File {rel_path} has no hunks and no Move to directive"
                ));
            }
            files.push(ParsedFilePatch {
                rel_path,
                action: FilePatchAction::Update { move_to },
                hunks,
            });
            continue;
        }
        return Err(format!(
            "malformed V4A patch: unexpected directive or line {line:?}"
        ));
    }

    if !saw_end {
        return Err("malformed V4A patch: missing *** End Patch".to_owned());
    }
    if files.is_empty() {
        return Err("malformed V4A patch: patch contains no file operations".to_owned());
    }
    Ok(ParsedPatch {
        format: PatchFormat::CodexV4a,
        files,
    })
}

/// Parse a standard `--- `/`+++ ` unified diff into `ParsedPatch`.
pub fn parse_unified_diff(lines: &[&str]) -> Result<ParsedPatch, String> {
    let mut files: Vec<ParsedFilePatch> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("--- ") {
            let old_header = line
                .trim_start_matches("--- ")
                .split('\t')
                .next()
                .unwrap_or("")
                .trim();
            i += 1;
            if i >= lines.len() || !lines[i].starts_with("+++ ") {
                return Err("malformed unified diff: expected +++ header after ---".to_owned());
            }
            let new_header = lines[i]
                .trim_start_matches("+++ ")
                .split('\t')
                .next()
                .unwrap_or("")
                .trim();
            i += 1;
            let is_create = old_header == "/dev/null";
            let is_delete = new_header == "/dev/null";
            let raw_rel = if is_delete { old_header } else { new_header };
            let rel_path = raw_rel
                .strip_prefix("a/")
                .or_else(|| raw_rel.strip_prefix("b/"))
                .unwrap_or(raw_rel)
                .to_owned();
            if rel_path.is_empty() || rel_path == "/dev/null" {
                return Err("malformed unified diff: empty target file path".to_owned());
            }
            let mut hunks = Vec::new();
            while i < lines.len() && !lines[i].starts_with("--- ") && !lines[i].starts_with("diff ")
            {
                if lines[i].starts_with("@@ ") || lines[i] == "@@" {
                    let hdr = lines[i];
                    let old_start = parse_hunk_old_start(hdr);
                    let mut context_headers = Vec::new();
                    if old_start.is_none() && !is_numeric_unified_hunk_header(hdr) {
                        if let Some(rest) = hdr.strip_prefix("@@") {
                            let cleaned = rest.trim().strip_suffix("@@").unwrap_or(rest).trim();
                            if !cleaned.is_empty() {
                                context_headers.push(cleaned.to_owned());
                            }
                        }
                    }
                    i += 1;
                    let mut old_lines = Vec::new();
                    let mut new_lines = Vec::new();
                    while i < lines.len()
                        && !lines[i].starts_with("@@ ")
                        && lines[i] != "@@"
                        && !lines[i].starts_with("--- ")
                        && !lines[i].starts_with("diff ")
                    {
                        let l = lines[i];
                        if let Some(rest) = l.strip_prefix(' ') {
                            old_lines.push(rest.to_owned());
                            new_lines.push(rest.to_owned());
                        } else if let Some(rest) = l.strip_prefix('-') {
                            old_lines.push(rest.to_owned());
                        } else if let Some(rest) = l.strip_prefix('+') {
                            new_lines.push(rest.to_owned());
                        } else if l.starts_with("\\ No newline") {
                            // Standard unified diff trailer; skip.
                        } else {
                            // Treat unprefixed blank context line safely as context.
                            old_lines.push(l.to_owned());
                            new_lines.push(l.to_owned());
                        }
                        i += 1;
                    }
                    hunks.push(ParsedPatchHunk {
                        old_start,
                        context_headers,
                        old_lines,
                        new_lines,
                        is_eof: false,
                    });
                } else {
                    i += 1;
                }
            }
            let action = if is_create {
                FilePatchAction::Add
            } else if is_delete {
                FilePatchAction::Delete
            } else {
                FilePatchAction::Update { move_to: None }
            };
            files.push(ParsedFilePatch {
                rel_path,
                action,
                hunks,
            });
        } else {
            i += 1;
        }
    }
    if files.is_empty() {
        return Err(
            "apply_patch found no file headers (`--- ` / `+++ ` or `*** Begin Patch` ... `*** End Patch`)"
                .to_owned(),
        );
    }
    Ok(ParsedPatch {
        format: PatchFormat::UnifiedDiff,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_edits_preserve_text_counts_and_every_failure_without_journal_copies() {
        for (source, target, replacement, all, lo, hi) in [
            ("éé\n尾", "é", "尾", true, None, None),
            ("a\r\nb\r\nc\r\n", "b", "x\ny", false, Some(2), Some(2)),
            ("a\r\nb\r\n", "a\nb", "x", false, None, None),
            ("    old  \n", "old", "new", false, None, None),
            ("x\nx\nx", "x", "", false, Some(2), None),
            ("x\nx\nx", "x", "", false, None, None),
            ("x\nx\nx", "x", "", false, Some(2), Some(2)),
            ("foo", "foo", "", false, None, None),
            ("abc", "absent", "def", false, None, None),
            ("abc", "abc", "def", false, None, Some(0)),
            ("abc", "abc", "def", false, Some(2), None),
        ] {
            let journal =
                compute_diff_in_line_range(source, "file", target, replacement, all, lo, hi);
            let buffer =
                edit_buffer_in_line_range(source, "file", target, replacement, all, lo, hi);
            if journal["ok"] == true {
                assert_eq!(journal["pre_edit_text"], source);
                assert_eq!(journal["original_content"], source);
                assert!(journal["reverse_patch"].is_object());
                assert_eq!(
                    buffer,
                    json!({"ok": true, "count": journal["count"], "new_content": journal["new_content"]})
                );
            } else {
                assert_eq!(buffer, journal);
            }
        }
    }

    #[test]
    #[ignore = "release measurement of buffer editing, no timing assertion"]
    fn bench_buffer_edit_and_journal() {
        let before = format!(
            "{}target\n{}",
            "unchanged\n".repeat(50_000),
            "unchanged\n".repeat(50_000)
        );
        for i in 0..12 {
            for j in 0..2 {
                let journal = (i + j) % 2 == 0;
                let edit = if journal {
                    compute_diff_in_line_range
                } else {
                    edit_buffer_in_line_range
                };
                let start = std::time::Instant::now();
                let outcome = edit(
                    std::hint::black_box(&before),
                    "f",
                    "target",
                    "after",
                    false,
                    None,
                    None,
                );
                let elapsed = start.elapsed();
                assert_eq!(outcome["count"], 1);
                assert!(outcome["new_content"].as_str().unwrap().contains("after\n"));
                eprintln!(
                    "edit sample={i} journal={journal} ns={}",
                    elapsed.as_nanos()
                );
            }
        }
    }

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

    #[test]
    fn post_edit_hunk_receipt_reports_exact_shifted_lines_and_3_line_context() {
        let mut before_lines: Vec<String> = (1..=25).map(|i| format!("line_{i:02}")).collect();
        let before = format!("{}\n", before_lines.join("\n"));

        // Hunk 1 replaces line_05 with 4 lines (+3 line shift for everything below).
        // Hunk 2 replaces original line_20 (now post-edit line 23!) with 1 line.
        before_lines[19] = "line_20_updated".to_owned();
        before_lines.splice(
            4..5,
            [
                "inserted_a".to_owned(),
                "inserted_b".to_owned(),
                "inserted_c".to_owned(),
                "inserted_d".to_owned(),
            ],
        );
        let after = format!("{}\n", before_lines.join("\n"));

        let hunks = compute_post_edit_hunks(&before, &after, DIFF_CONTEXT_LINES);
        assert_eq!(
            hunks.len(),
            2,
            "distant hunks must remain distinct: {hunks:?}"
        );
        assert_eq!(hunks[0].old_start, 5);
        assert_eq!(hunks[0].old_len, 1);
        assert_eq!(hunks[0].new_start, 5);
        assert_eq!(hunks[0].new_len, 4);
        assert_eq!(hunks[0].line_shift, 0);
        assert_eq!(hunks[0].line_delta, 3);
        // 3 lines before (L2-4) + 4 changed (L5-8) + 3 lines after (L9-11) = 10 lines.
        assert_eq!(hunks[0].lines.first().map(|l| l.0), Some(2));
        assert_eq!(hunks[0].lines.last().map(|l| l.0), Some(11));

        assert_eq!(hunks[1].old_start, 20);
        assert_eq!(hunks[1].new_start, 23);
        assert_eq!(hunks[1].line_shift, 3);
        assert_eq!(hunks[1].line_delta, 0);
        // 3 lines before (L20-22) + 1 changed (L23) + 3 lines after (L24-26) = 7 lines.
        assert_eq!(hunks[1].lines.first().map(|l| l.0), Some(20));
        assert_eq!(hunks[1].lines.last().map(|l| l.0), Some(26));

        let receipt = format_post_edit_hunk_receipt("src/demo.rs", &before, &after);
        assert!(
            receipt.contains("@@ src/demo.rs:L5-8 (was L5, delta +3; 28 lines) @@"),
            "{receipt}"
        );
        assert!(
            receipt.contains("@@ src/demo.rs:L23 (was L20, shifted +3; 28 lines) @@"),
            "{receipt}"
        );
        assert!(receipt.contains("+   5\tinserted_a"), "{receipt}");
        assert!(receipt.contains("+  23\tline_20_updated"), "{receipt}");
        assert!(receipt.contains("   20\tline_17"), "{receipt}");
        assert!(receipt.contains("   26\tline_23"), "{receipt}");
    }

    #[test]
    fn post_edit_hunk_receipt_merges_overlapping_context_and_handles_large_files() {
        // Two edits 2 lines apart must merge cleanly into one continuous snippet.
        let before = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n";
        let after = "l1\nL2\nl3\nl4\nL5\nl6\nl7\nl8\n";
        let hunks = compute_post_edit_hunks(before, after, DIFF_CONTEXT_LINES);
        assert_eq!(hunks.len(), 1, "overlapping 3-line windows must merge");
        assert_eq!(hunks[0].lines.len(), 8);

        // Large file (2,000 lines) with distant edits exercises Patience LIS anchoring.
        let mut big_before: Vec<String> = (1..=2_000).map(|i| format!("row_{i:04}")).collect();
        let before_str = format!("{}\n", big_before.join("\n"));
        big_before[9] = "row_0010_mod".to_owned();
        big_before[1_989] = "row_1990_mod".to_owned();
        let after_str = format!("{}\n", big_before.join("\n"));
        let big_hunks = compute_post_edit_hunks(&before_str, &after_str, DIFF_CONTEXT_LINES);
        assert_eq!(big_hunks.len(), 2);
        assert_eq!(big_hunks[0].new_start, 10);
        assert_eq!(big_hunks[1].new_start, 1990);
    }

    #[test]
    fn compute_diff_in_line_range_disambiguates_and_preserves_crlf() {
        let content = "fn a() {\r\n    x = 1;\r\n}\r\nfn b() {\r\n    x = 1;\r\n}\r\n";
        // Scoped to lines 4-6 resolves the second `x = 1;` unambiguously while keeping CRLF.
        let ok = compute_diff_in_line_range(
            content,
            "mod.rs",
            "x = 1;",
            "x = 99;",
            false,
            Some(4),
            Some(6),
        );
        assert_eq!(ok["ok"], true, "{ok}");
        assert_eq!(
            ok["new_content"],
            "fn a() {\r\n    x = 1;\r\n}\r\nfn b() {\r\n    x = 99;\r\n}\r\n"
        );

        // Still ambiguous when range covers both occurrences, reporting file-global line numbers.
        let amb = compute_diff_in_line_range(
            content,
            "mod.rs",
            "x = 1;",
            "x = 99;",
            false,
            Some(1),
            Some(6),
        );
        assert_eq!(amb["ok"], false);
        assert_eq!(amb["errorKind"], EK_AMBIGUOUS_MATCH);
        let err_msg = amb["error"].as_str().unwrap_or("");
        assert!(
            err_msg.contains("line 2") && err_msg.contains("line 5"),
            "ambiguous error must report global line numbers: {err_msg}"
        );

        // Invalid ranges fail closed.
        assert_eq!(
            compute_diff_in_line_range(content, "mod.rs", "x", "y", false, Some(0), Some(2))["ok"],
            false
        );
        assert_eq!(
            compute_diff_in_line_range(content, "mod.rs", "x", "y", false, Some(5), Some(2))["ok"],
            false
        );
        assert_eq!(
            compute_diff_in_line_range(content, "mod.rs", "x", "y", false, Some(99), None)["ok"],
            false
        );
    }

    #[test]
    fn parse_patch_handles_codex_v4a_and_unified_diff_and_rejects_malformed() {
        let v4a = "\
*** Begin Patch
*** Add File: src/new_mod.rs
+pub fn greet() -> &'static str {
+    \"hi\"
+}
*** Update File: src/old.rs
*** Move to: src/renamed.rs
@@ impl Engine
@@ fn run(&self)
     let a = 1;
-    let b = 2;
+    let b = 3;
*** End of File
*** Delete File: src/dead.rs
*** End Patch
";
        let parsed = parse_patch(v4a).expect("valid Codex V4A patch");
        assert_eq!(parsed.format, PatchFormat::CodexV4a);
        assert_eq!(parsed.files.len(), 3);
        assert_eq!(parsed.files[0].action, FilePatchAction::Add);
        assert_eq!(parsed.files[0].rel_path, "src/new_mod.rs");
        assert_eq!(parsed.files[0].hunks[0].new_lines.len(), 3);

        assert_eq!(
            parsed.files[1].action,
            FilePatchAction::Update {
                move_to: Some("src/renamed.rs".to_owned())
            }
        );
        assert_eq!(
            parsed.files[1].hunks[0].context_headers,
            vec!["impl Engine".to_owned(), "fn run(&self)".to_owned()]
        );
        assert!(parsed.files[1].hunks[0].is_eof);

        assert_eq!(parsed.files[2].action, FilePatchAction::Delete);
        assert_eq!(parsed.files[2].rel_path, "src/dead.rs");

        // Malformed V4A cases fail closed.
        for (bad, needle) in [
            (
                "*** Begin Patch\n*** Delete File: a.rs\n",
                "missing *** End Patch",
            ),
            (
                "*** Update File: a.rs\n@@ fn x\n-a\n+b\n",
                "expected '*** Begin Patch'",
            ),
            (
                "*** Begin Patch\n*** Add File: a.rs\nnot_prefixed\n*** End Patch\n",
                "expected '+' prefix",
            ),
            (
                "*** Begin Patch\n*** Update File: a.rs\n*** End Patch\n",
                "no hunks and no Move to",
            ),
            (
                "*** Begin Patch\n*** End Patch\n",
                "contains no file operations",
            ),
        ] {
            let err = parse_patch(bad).expect_err(&format!("expected error for {bad:?}"));
            assert!(err.contains(needle), "expected {needle:?} in {err:?}");
        }
    }
}
