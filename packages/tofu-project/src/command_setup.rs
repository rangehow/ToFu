//! Pure, bounded shell-source scanning shared by command analysis owners.
//!
//! Pure-Rust port of `lib/project_mod/command_setup.py`.

use regex::Regex;
use std::sync::OnceLock;

use crate::error::{ProjectError, ProjectResult};
use crate::shlex_compat::shlex_split;

const MAX_LOOP_CANDIDATES: usize = 8;

pub fn reference_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\$(?:([A-Za-z_][A-Za-z0-9_]*)|\{([A-Za-z_][A-Za-z0-9_]*)\})")
            .expect("reference_re")
    })
}

pub fn loop_head_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)\A\s*for\s+([A-Za-z_][A-Za-z0-9_]*)\s+in(?:\s+(.*))?\z")
            .expect("loop_head_re")
    })
}

fn plain_loop_value_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[A-Za-z0-9_./:@%+=~,-]+\z").expect("plain_loop_value_re"))
}

pub fn ordinary_loop_variable(name: &str) -> bool {
    let is_upper = name.chars().any(|c| c.is_alphabetic())
        && name
            .chars()
            .filter(|c| c.is_alphabetic())
            .all(|c| c.is_uppercase());
    name != "_"
        && !is_upper
        && !name.starts_with("BASH_")
        && !name.starts_with("GIT_")
        && !name.starts_with("ZSH_")
}

/// Returns byte index immediately after closing `)` of `$(...)` starting at byte `start`.
pub fn substitution_end(source: &str, start: usize) -> ProjectResult<usize> {
    let bytes = source.as_bytes();
    let mut depth = 1usize;
    let mut quote: u8 = 0;
    let mut index = start + 2;
    while index < bytes.len() {
        let ch = bytes[index];
        if ch == b'\\' && quote != b'\'' {
            index += 2;
            continue;
        }
        if (ch == b'\'' || ch == b'"') && (quote == 0 || quote == ch) {
            quote = if quote == 0 { ch } else { 0 };
        } else if quote == 0 {
            if ch == b'#' {
                let prev = source[..index].chars().next_back();
                if prev
                    .is_some_and(|c| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')'))
                {
                    match source[index..].find('\n') {
                        Some(rel) => {
                            index = index + rel + 1;
                            continue;
                        }
                        None => break,
                    }
                }
            }
            if ch == b'(' {
                depth += 1;
            } else if ch == b')' {
                depth -= 1;
                if depth == 0 {
                    return Ok(index + 1);
                }
            }
        }
        index += 1;
    }
    Err(ProjectError::value("Unclosed substitution"))
}

pub fn drop_continuations(text: &str) -> String {
    if !text.contains('\\') {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if matches!(ch, '\'' | '"') && (quote.is_none() || quote == Some(ch)) {
            quote = if quote.is_some() { None } else { Some(ch) };
        } else if ch == '\\'
            && quote != Some('\'')
            && matches!(chars.get(index + 1), Some('\n') | Some('\r'))
        {
            if chars.get(index + 1) == Some(&'\r') && chars.get(index + 2) == Some(&'\n') {
                index += 3;
            } else {
                index += 2;
            }
            continue;
        }
        out.push(ch);
        index += 1;
    }
    out
}

pub fn scan(source: &str, words: bool) -> ProjectResult<Vec<(String, String)>> {
    let mut result: Vec<(String, String)> = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    let mut quote: Option<char> = None;
    let n = source.len();
    while index < n {
        let ch = source[index..].chars().next().expect("valid utf8");
        let ch_len = ch.len_utf8();
        if ch == '\\' && quote != Some('\'') {
            if index + 1 == n {
                return Err(ProjectError::value("Unsupported trailing escape"));
            }
            let next_b = source.as_bytes()[index + 1];
            if next_b == b'\r' || next_b == b'\n' {
                if source[index + 1..].starts_with("\r\n") {
                    index += 3;
                } else {
                    index += 2;
                }
                continue;
            }
            let next_ch = source[index + 1..].chars().next().expect("char");
            index += 1 + next_ch.len_utf8();
            continue;
        }
        if matches!(ch, '\'' | '"') && (quote.is_none() || quote == Some(ch)) {
            quote = if quote.is_some() { None } else { Some(ch) };
        } else if quote != Some('\'') && source[index..].starts_with("$(") {
            index = substitution_end(source, index)?;
            continue;
        } else if quote.is_none() {
            let mut separator = String::new();
            if words && ch.is_whitespace() {
                separator.push(ch);
            } else if !words
                && ch == '&'
                && index > start
                && matches!(source.as_bytes()[index - 1], b'<' | b'>')
                && source
                    .as_bytes()
                    .get(index + 1)
                    .is_some_and(|&b| b.is_ascii_digit() || b == b'-')
            {
                index += 1;
                continue;
            } else if !words && matches!(ch, ';' | '\n' | '|' | '&') {
                if source[index..].starts_with("&&") {
                    separator.push_str("&&");
                } else if source[index..].starts_with("||") {
                    separator.push_str("||");
                } else {
                    separator.push(ch);
                }
            } else if matches!(ch, '(' | ')' | '\r' | '#') {
                return Err(ProjectError::value("Unsupported shell grouping/comment"));
            }
            if !separator.is_empty() {
                let sep_len = separator.len();
                result.push((drop_continuations(&source[start..index]), separator));
                index += sep_len;
                start = index;
                continue;
            }
        }
        index += ch_len;
    }
    if quote.is_some() {
        return Err(ProjectError::value("Unclosed quote"));
    }
    result.push((drop_continuations(&source[start..]), String::new()));
    Ok(result)
}

pub fn literal_loop_values(raw: &str) -> Option<Vec<String>> {
    let scanned = scan(raw, true).ok()?;
    let words: Vec<String> = scanned
        .into_iter()
        .map(|(w, _)| w)
        .filter(|w| !w.trim().is_empty())
        .collect();
    if words.is_empty() || words.len() > MAX_LOOP_CANDIDATES {
        return None;
    }
    let mut values = Vec::with_capacity(words.len());
    for word in words {
        let chars: Vec<char> = word.chars().collect();
        let mut quote: Option<char> = None;
        let mut idx = 0;
        while idx < chars.len() {
            let ch = chars[idx];
            if ch == '\\' && quote != Some('\'') {
                idx += 2;
                continue;
            }
            if matches!(ch, '\'' | '"') && (quote.is_none() || quote == Some(ch)) {
                quote = if quote.is_some() { None } else { Some(ch) };
            } else if (quote != Some('\'') && matches!(ch, '$' | '`'))
                || (quote.is_none()
                    && (matches!(
                        ch,
                        '*' | '?' | '[' | '<' | '>' | '|' | '&' | ';' | '(' | ')' | '{' | '}' | '#'
                    ) || (ch == '~' && idx == 0)))
            {
                return None;
            }
            idx += 1;
        }
        if quote.is_some() {
            return None;
        }
        let decoded = shlex_split(&word).ok()?;
        if decoded.len() != 1 || !plain_loop_value_re().is_match(&decoded[0]) {
            return None;
        }
        values.push(decoded[0].clone());
    }
    Some(values)
}

pub fn substitute_loop_reference<F>(
    token: &str,
    variable: &str,
    value: &str,
    lease_free_check: &F,
) -> Option<String>
where
    F: Fn(&str) -> bool,
{
    let mut output = String::with_capacity(token.len());
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    let mut braces = false;
    let mut substituted = false;
    let n = token.len();
    while index < n {
        let ch = token[index..].chars().next().expect("char");
        let ch_len = ch.len_utf8();
        if ch == '\\' && quote != Some('\'') {
            let end = if index + 1 < n {
                let nxt = token[index + 1..].chars().next().expect("char");
                index + 1 + nxt.len_utf8()
            } else {
                n
            };
            output.push_str(&token[index..end]);
            index = end;
            continue;
        }
        if matches!(ch, '\'' | '"') && (quote.is_none() || quote == Some(ch)) {
            quote = if quote.is_some() { None } else { Some(ch) };
        } else if quote != Some('\'') && ch == '`' {
            return None;
        } else if quote != Some('\'')
            && token[index..].starts_with("$(")
            && !token[index..].starts_with("$((")
        {
            let end = substitution_end(token, index).ok()?;
            let inner = &token[index + 2..end - 1];
            let sub = substitute_loop_reference(inner, variable, value, lease_free_check)?;
            if !lease_free_check(&sub) {
                return None;
            }
            output.push_str("$(");
            output.push_str(&sub);
            output.push(')');
            index = end;
            substituted = true;
            continue;
        } else if quote != Some('\'') && ch == '$' {
            let caps = reference_re().captures(&token[index..])?;
            let m = caps.get(0)?;
            if m.start() != 0 {
                return None;
            }
            let name = caps
                .get(1)
                .or_else(|| caps.get(2))
                .map(|g| g.as_str())
                .unwrap_or("");
            if name != variable {
                return None;
            }
            output.push_str(value);
            index += m.end();
            substituted = true;
            continue;
        } else if quote.is_none() && matches!(ch, '{' | '}') {
            braces = true;
        }
        output.push(ch);
        index += ch_len;
    }
    if quote.is_some() || (braces && substituted && value.contains(',')) {
        return None;
    }
    Some(output)
}
