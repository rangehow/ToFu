//! Pure text / fuzzy-match / indent-normalization helpers for `write_tools`.
//!
//! Pure-Rust port of `lib/project_mod/write_tools/_text.py`.

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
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

pub fn decode_unicode_escapes(s: &str) -> String {
    unicode_escape_re()
        .replace_all(s, |caps: &regex::Captures<'_>| {
            let full = caps.get(0).expect("full").as_str();
            u32::from_str_radix(&full[2..], 16)
                .ok()
                .and_then(char::from_u32)
                .map_or_else(|| full.to_owned(), |c| c.to_string())
        })
        .into_owned()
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
    for start in candidate_starts {
        let window = content_lines[start..start + n].join("\n");
        let window_chars: Vec<char> = window.chars().collect();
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
    let mut offset: Option<(String, String)> = None;
    for (search, content) in search_lines.iter().zip(content_lines.iter()) {
        let mut search_body = search.trim_start_matches([' ', '\t']).trim_end().to_owned();
        let mut content_body = content
            .trim_start_matches([' ', '\t'])
            .trim_end()
            .to_owned();
        if search_body.is_empty() && content_body.is_empty() {
            continue;
        }
        if search_body.is_empty() || content_body.is_empty() {
            return None;
        }
        if decode {
            search_body = decode_unicode_escapes(&search_body);
            content_body = decode_unicode_escapes(&content_body);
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
        if format!("{added}{rest}") != content_prefix {
            return None;
        }
    }
    offset
}

pub fn reindent_block(lines: &[String], from_prefix: &str, to_prefix: &str) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                line.clone()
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
    let form = |line: &str| -> String {
        if decode {
            decode_unicode_escapes(line).trim().to_owned()
        } else {
            line.trim().to_owned()
        }
    };
    let content_lines: Vec<String> = norm_content.split('\n').map(str::to_owned).collect();
    let search_lines: Vec<String> = norm_search.split('\n').map(str::to_owned).collect();
    let n = search_lines.len();
    if n == 0 || content_lines.len() < n {
        return json!({"ok": false});
    }
    let cmp_content: Vec<String> = content_lines.iter().map(|l| form(l)).collect();
    let cmp_search: Vec<String> = search_lines.iter().map(|l| form(l)).collect();
    let mut offsets: BTreeMap<usize, (String, String)> = BTreeMap::new();
    for i in 0..=(cmp_content.len() - n) {
        if cmp_content[i..i + n] != cmp_search[..] {
            continue;
        }
        if let Some(offset) = uniform_indent_offset(&search_lines, &content_lines[i..i + n], decode)
        {
            offsets.insert(i, offset);
        }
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
        let locs =
            describe_duplicate_matches(&cmp_content.join("\n"), &cmp_search.join("\n"), 2, 5);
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
    let replace_norm = replace.replace("\r\n", "\n");
    let replace_lines: Vec<String> = replace_norm.split('\n').map(str::to_owned).collect();
    for (removed, _added) in offsets.values() {
        if !removed.is_empty()
            && replace_lines
                .iter()
                .any(|line| !line.trim().is_empty() && !line.starts_with(removed.as_str()))
        {
            return json!({"ok": false});
        }
    }
    let mut work = content_lines.clone();
    let mut first_matched: Option<String> = None;
    for &start in starts.iter().rev() {
        if first_matched.is_none() {
            first_matched = Some(content_lines[start..start + n].join("\n"));
        }
        let (removed, added) = &offsets[&start];
        let reindented = reindent_block(&replace_lines, removed, added);
        work.splice(start..start + n, reindented);
        if !replace_all {
            break;
        }
    }
    let matched_search = if starts.len() == 1 {
        first_matched.unwrap_or_else(|| norm_search.to_owned())
    } else {
        norm_search.to_owned()
    };
    json!({
        "ok": true,
        "new_content": work.join("\n"),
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
    let mut content = content_in.to_owned();
    let mut search = search_in.to_owned();
    let mut tw_replaced = false;
    let mut norm_content_opt: Option<String> = None;
    let mut count = count_non_overlapping(&content, &search);

    if count == 0 {
        let norm_content = content.replace("\r\n", "\n");
        let norm_search = search.replace("\r\n", "\n");
        count = count_non_overlapping(&norm_content, &norm_search);
        if count == 0 {
            let tw_content = rstrip_lines(&norm_content);
            let tw_search = rstrip_lines(&norm_search);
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
                let mut content_lines: Vec<String> =
                    norm_content.split('\n').map(str::to_owned).collect();
                let matched_starts: Vec<usize> = if tw_lines.len() >= n_sl {
                    (0..=(tw_lines.len() - n_sl))
                        .filter(|&i| tw_lines[i..i + n_sl] == search_lines[..])
                        .collect()
                } else {
                    Vec::new()
                };
                if !matched_starts.is_empty() {
                    let replace_norm = replace.replace("\r\n", "\n");
                    let replace_lines: Vec<String> =
                        replace_norm.split('\n').map(str::to_owned).collect();
                    for &start_idx in matched_starts.iter().rev() {
                        content_lines.splice(start_idx..start_idx + n_sl, replace_lines.clone());
                        if !replace_all {
                            break;
                        }
                    }
                    content = content_lines.join("\n");
                    search = norm_search.clone();
                    count = tw_count;
                    tw_replaced = true;
                } else {
                    tw_count = 0;
                }
            }

            if tw_count == 0 {
                let esc_content_lines: Vec<String> = norm_content
                    .split('\n')
                    .map(|l| decode_unicode_escapes(l).trim_end().to_owned())
                    .collect();
                let esc_search_lines: Vec<String> = norm_search
                    .split('\n')
                    .map(|l| decode_unicode_escapes(l).trim_end().to_owned())
                    .collect();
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
                        let locs = describe_duplicate_matches(
                            &esc_content_lines.join("\n"),
                            &esc_search_lines.join("\n"),
                            2,
                            5,
                        );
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
                    let mut content_lines: Vec<String> =
                        norm_content.split('\n').map(str::to_owned).collect();
                    let replace_norm = replace.replace("\r\n", "\n");
                    let replace_lines: Vec<String> =
                        replace_norm.split('\n').map(str::to_owned).collect();
                    for &start_idx in esc_starts.iter().rev() {
                        content_lines.splice(start_idx..start_idx + n_el, replace_lines.clone());
                        if !replace_all {
                            break;
                        }
                    }
                    content = content_lines.join("\n");
                    search = norm_search.clone();
                    count = esc_starts.len();
                    tw_replaced = true;
                }
            }

            if tw_count == 0 && !tw_replaced {
                let outcome = indent_tolerant_splice(
                    &norm_content,
                    &norm_search,
                    replace,
                    replace_all,
                    false,
                    rel_path,
                );
                if outcome.get("ok").and_then(Value::as_bool) == Some(true) {
                    content = outcome["new_content"].as_str().unwrap_or("").to_owned();
                    search = outcome["matched_search"].as_str().unwrap_or("").to_owned();
                    count = outcome["count"].as_u64().unwrap_or(0) as usize;
                    tw_replaced = true;
                } else if outcome.get("errorKind").and_then(Value::as_str).is_some() {
                    return outcome;
                }
            }

            if tw_count == 0 && !tw_replaced {
                let outcome = indent_tolerant_splice(
                    &norm_content,
                    &norm_search,
                    replace,
                    replace_all,
                    true,
                    rel_path,
                );
                if outcome.get("ok").and_then(Value::as_bool) == Some(true) {
                    content = outcome["new_content"].as_str().unwrap_or("").to_owned();
                    search = outcome["matched_search"].as_str().unwrap_or("").to_owned();
                    count = outcome["count"].as_u64().unwrap_or(0) as usize;
                    tw_replaced = true;
                } else if outcome.get("errorKind").and_then(Value::as_str).is_some() {
                    return outcome;
                }
            }

            if tw_count == 0 && !tw_replaced {
                let hint = find_closest_match(&norm_content, &norm_search, 0.35);
                let line_count = content.matches('\n').count() + 1;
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
                    "searchLen": search.chars().count(),
                    "errorKind": EK_MATCH_NOT_FOUND,
                });
            }
            norm_content_opt = Some(norm_content);
        } else {
            content = norm_content;
            search = norm_search;
        }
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
        let norm_ref = norm_content_opt.as_deref().unwrap_or(&content);
        (content.clone(), norm_ref.matches('\n').count() + 1)
    } else {
        let nc = if replace_all {
            content.replace(&search, replace)
        } else {
            content.replacen(&search, replace, 1)
        };
        (nc, content.matches('\n').count() + 1)
    };

    let mut reverse_patch = json!({"search": replace, "replace": search});
    if new_content.replacen(replace, &search, 1) != pre_edit_text {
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
