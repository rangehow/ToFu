//! Pure text / fuzzy-match / indent-normalization helpers for `write_tools`.
//!
//! Pure-Rust port of `lib/project_mod/write_tools/_text.py`.

use regex::Regex;
use serde::Serialize;
use std::collections::BTreeSet;
use std::sync::OnceLock;

use crate::difflib_compat::SequenceMatcher;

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
