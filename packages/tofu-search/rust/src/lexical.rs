//! Port of `tofu_search/lexical`: tokens, matching text and query subjects.
//!
//! Positions are code-point indices, as in the Python oracle.

use std::borrow::Cow;
use std::collections::HashSet;

use crate::chars::{casefold, is_alnum, is_alpha, is_digit, is_space, is_word, nfkc};

const COMPLEXITY_NOTATION_CHARS: usize = 128;

const STRUCTURED_OPERATORS: &[&str] = &[
    "site",
    "filetype",
    "ext",
    "inurl",
    "intitle",
    "intext",
    "allinurl",
    "allintitle",
    "allintext",
    "before",
    "after",
    "daterange",
    "related",
    "cache",
    "source",
    "language",
    "lang",
];

/// The lexical module's CJK class.
pub fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{3040}'..='\u{30ff}'
        | '\u{ac00}'..='\u{d7af}')
}

fn is_plain_word(c: char) -> bool {
    c != '_' && !is_cjk(c) && is_word(c)
}

#[inline]
fn is_stop_word_str(word: &str) -> bool {
    word.len() <= 5
        && matches!(
            word,
            "a" | "an"
                | "and"
                | "are"
                | "as"
                | "at"
                | "be"
                | "by"
                | "do"
                | "for"
                | "from"
                | "has"
                | "have"
                | "he"
                | "in"
                | "is"
                | "it"
                | "its"
                | "of"
                | "on"
                | "or"
                | "she"
                | "so"
                | "the"
                | "to"
                | "was"
                | "we"
                | "will"
                | "with"
                | "you"
                | "that"
                | "this"
                | "not"
                | "but"
                | "they"
                | "what"
                | "all"
                | "if"
                | "can"
                | "had"
                | "her"
                | "his"
                | "how"
                | "may"
                | "no"
                | "our"
                | "out"
                | "too"
                | "use"
                | "when"
                | "where"
                | "which"
                | "who"
                | "why"
                | "new"
                | "get"
                | "set"
                | "one"
                | "two"
                | "any"
                | "www"
                | "http"
                | "https"
                | "com"
                | "org"
                | "html"
        )
}

#[inline]
fn is_notation_operator(c: char) -> bool {
    matches!(c, '(' | ')' | '+' | '*' | '/' | '^' | '!' | ',' | '-')
}

/// `_canonical_lexeme`: spaces around notation operators are not identity.
fn canonical_lexeme_str(lexeme: &str) -> Cow<'_, str> {
    if !lexeme.contains('(') {
        return Cow::Borrowed(lexeme);
    }
    if lexeme.is_ascii() {
        let bytes = lexeme.as_bytes();
        let mut collapsed = Vec::with_capacity(bytes.len());
        let mut pending_space = false;
        for &b in bytes {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c | 0x1c..=0x1f) {
                pending_space = !collapsed.is_empty();
            } else {
                if pending_space {
                    collapsed.push(b' ');
                    pending_space = false;
                }
                collapsed.push(b);
            }
        }
        let mut out = Vec::with_capacity(collapsed.len());
        for (index, &b) in collapsed.iter().enumerate() {
            if b == b' ' {
                let after_op = index > 0 && is_notation_operator(collapsed[index - 1] as char);
                let before_op = collapsed
                    .get(index + 1)
                    .is_some_and(|&n| is_notation_operator(n as char));
                if after_op || before_op {
                    continue;
                }
            }
            out.push(b);
        }
        return Cow::Owned(String::from_utf8(out).expect("ascii"));
    }
    let mut collapsed = String::with_capacity(lexeme.len());
    let mut pending_space = false;
    for c in lexeme.chars() {
        if is_space(c) {
            pending_space = !collapsed.is_empty();
        } else {
            if pending_space {
                collapsed.push(' ');
                pending_space = false;
            }
            collapsed.push(c);
        }
    }
    let chars: Vec<char> = collapsed.chars().collect();
    let mut out = String::with_capacity(collapsed.len());
    for (index, &c) in chars.iter().enumerate() {
        if c == ' ' {
            let after_operator = index > 0 && is_notation_operator(chars[index - 1]);
            let before_operator = chars
                .get(index + 1)
                .is_some_and(|&n| is_notation_operator(n));
            if after_operator || before_operator {
                continue;
            }
        }
        out.push(c);
    }
    Cow::Owned(out)
}

/// Scan `[CJK]+|[^\W_CJK]+` byte spans in normalized `text`.
fn visit_word_spans_str(text: &str, mut f: impl FnMut(usize, usize, bool)) {
    let bytes = text.as_bytes();
    let mut i = 0;
    let n = bytes.len();
    while i < n {
        let b = bytes[i];
        if b < 0x80 {
            if b.is_ascii_alphanumeric() {
                let start = i;
                i += 1;
                while i < n {
                    let nb = bytes[i];
                    if nb < 0x80 {
                        if nb.is_ascii_alphanumeric() {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        let ch = text[i..].chars().next().expect("valid utf8");
                        if is_plain_word(ch) {
                            i += ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                }
                f(start, i, false);
            } else {
                i += 1;
            }
            continue;
        }
        let ch = text[i..].chars().next().expect("valid utf8");
        if is_cjk(ch) {
            let start = i;
            i += ch.len_utf8();
            while i < n {
                if bytes[i] < 0x80 {
                    break;
                }
                let next = text[i..].chars().next().expect("valid utf8");
                if is_cjk(next) {
                    i += next.len_utf8();
                } else {
                    break;
                }
            }
            f(start, i, true);
        } else if is_plain_word(ch) {
            let start = i;
            i += ch.len_utf8();
            while i < n {
                let nb = bytes[i];
                if nb < 0x80 {
                    if nb.is_ascii_alphanumeric() {
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    let next = text[i..].chars().next().expect("valid utf8");
                    if is_plain_word(next) {
                        i += next.len_utf8();
                    } else {
                        break;
                    }
                }
            }
            f(start, i, false);
        } else {
            i += ch.len_utf8();
        }
    }
}

/// Normalize `text` with `casefold(nfkc(text))`, borrowing when already lowercase ASCII
/// and processing pure-ASCII spans inline without invoking full Unicode NFKC on them.
fn normalize_folded(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        if !text.bytes().any(|b| b.is_ascii_uppercase()) {
            return Cow::Borrowed(text);
        }
        return Cow::Owned(text.to_ascii_lowercase());
    }
    // Mixed ASCII + Unicode: any ASCII byte followed by another ASCII byte (or EOF)
    // has canonical combining class 0 and cannot combine under NFKC, so we lower it
    // directly and only run `casefold(&nfkc(...))` on the minimal slice covering each
    // non-ASCII run (plus its immediately preceding ASCII base character, if any).
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0usize;
    while i < n {
        let ascii_start = i;
        while i < n && bytes[i] < 0x80 {
            i += 1;
        }
        if i == n {
            // Trailing pure-ASCII run up to EOF.
            let slice = &text[ascii_start..n];
            if !slice.bytes().any(|b| b.is_ascii_uppercase()) {
                out.push_str(slice);
            } else {
                for &b in slice.as_bytes() {
                    out.push(b.to_ascii_lowercase() as char);
                }
            }
            break;
        }
        // Keep the single ASCII byte immediately before a non-ASCII run in the NFKC
        // chunk in case a Unicode combining mark composes with that ASCII base.
        let safe_ascii_end = if i > ascii_start { i - 1 } else { ascii_start };
        if safe_ascii_end > ascii_start {
            let slice = &text[ascii_start..safe_ascii_end];
            if !slice.bytes().any(|b| b.is_ascii_uppercase()) {
                out.push_str(slice);
            } else {
                for &b in slice.as_bytes() {
                    out.push(b.to_ascii_lowercase() as char);
                }
            }
        }
        let non_ascii_start = safe_ascii_end;
        while i < n && bytes[i] >= 0x80 {
            i += 1;
        }
        out.push_str(&casefold(&nfkc(&text[non_ascii_start..i])));
    }
    Cow::Owned(out)
}

/// Stream normalized lexemes `(lexeme_slice, is_cjk, is_technical)` over `text`.
fn visit_lexemes_str<'a>(text: &'a str, mut f: impl FnMut(&'a str, bool, bool)) {
    let has_special = text.bytes().any(|b| matches!(b, b'+' | b'#' | b'('));
    if !has_special {
        visit_word_spans_str(text, |start, end, is_cjk| {
            f(&text[start..end], is_cjk, false);
        });
        return;
    }
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut consumed = 0usize;
    visit_word_spans_str(text, |start, end, is_cjk| {
        if start < consumed {
            return;
        }
        let word = &text[start..end];
        if word == "o" || word == "ω" || word == "θ" {
            let mut opening = end;
            while opening < n && matches!(bytes[opening], b' ' | b'\t') {
                opening += 1;
            }
            if opening < n && bytes[opening] == b'(' {
                let mut depth: i64 = 0;
                let mut value = false;
                for (char_count, (rel, c)) in text[opening..].char_indices().enumerate() {
                    if char_count >= COMPLEXITY_NOTATION_CHARS {
                        break;
                    }
                    if !(is_alnum(c) || "()_+-*/^!., \t".contains(c)) {
                        break;
                    }
                    value = value || is_alnum(c);
                    depth += i64::from(c == '(') - i64::from(c == ')');
                    if depth == 0 {
                        if value {
                            consumed = opening + rel + c.len_utf8();
                            f(&text[start..consumed], false, true);
                        }
                        break;
                    }
                }
                if consumed > end {
                    return;
                }
            }
        }
        let rest = &text[end..];
        let suffix_len = if rest.starts_with("++") {
            2
        } else if rest.starts_with('#') {
            1
        } else {
            0
        };
        if suffix_len > 0 {
            let following = text[end + suffix_len..].chars().next();
            let joins = !matches!(following, Some('+') | Some('#'))
                && !(suffix_len == 1 && following.is_some_and(|c| is_alpha(c) || c == '_'));
            if joins {
                consumed = end + suffix_len;
                f(&text[start..consumed], false, true);
                return;
            }
        }
        f(word, is_cjk, false);
    });
}

#[inline]
fn emit_word_tokens(word: &str, is_cjk_word: bool, f: &mut impl FnMut(&str)) {
    if is_cjk_word {
        let mut iter = word.char_indices();
        let Some((mut prev_start, _)) = iter.next() else {
            return;
        };
        let mut count = 1usize;
        let mut second_start = 0usize;
        for (idx, c) in iter {
            count += 1;
            if count == 2 {
                second_start = idx;
            }
            let end = idx + c.len_utf8();
            f(&word[prev_start..end]);
            prev_start = idx;
        }
        if count == 1 {
            f(word);
        } else if count == 2 {
            f(&word[..second_start]);
            f(&word[second_start..]);
        }
    } else if !is_stop_word_str(word) {
        if word.is_ascii() {
            if word.len() > 1 || (word.len() == 1 && word.as_bytes()[0].is_ascii_digit()) {
                f(word);
            }
        } else {
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                if chars.next().is_some() || is_digit(first) {
                    f(word);
                }
            }
        }
    }
}

/// Stream lexical tokens (`tokenize` output) without allocating a `Vec<String>` or
/// per-token heap strings.
pub fn visit_tokens(text: &str, mut f: impl FnMut(&str)) {
    // Pure ASCII fast path without technical notation symbols: single linear byte pass
    // using a stack buffer so zero heap allocations occur for typical English text.
    if text.is_ascii() && !text.bytes().any(|b| matches!(b, b'+' | b'#' | b'(')) {
        let bytes = text.as_bytes();
        let n = bytes.len();
        let mut i = 0usize;
        let mut stack_buf = [0u8; 64];
        let mut spill = String::new();
        while i < n {
            if !bytes[i].is_ascii_alphanumeric() {
                i += 1;
                continue;
            }
            let start = i;
            let mut has_upper = bytes[i].is_ascii_uppercase();
            i += 1;
            while i < n && bytes[i].is_ascii_alphanumeric() {
                has_upper |= bytes[i].is_ascii_uppercase();
                i += 1;
            }
            let len = i - start;
            if len == 1 && !bytes[start].is_ascii_digit() {
                continue;
            }
            let tok: &str = if !has_upper {
                &text[start..i]
            } else if len <= stack_buf.len() {
                for (dst, &src) in stack_buf[..len].iter_mut().zip(&bytes[start..i]) {
                    *dst = src.to_ascii_lowercase();
                }
                std::str::from_utf8(&stack_buf[..len]).expect("ascii")
            } else {
                spill.clear();
                spill.reserve(len);
                for &src in &bytes[start..i] {
                    spill.push(src.to_ascii_lowercase() as char);
                }
                spill.as_str()
            };
            if !is_stop_word_str(tok) {
                f(tok);
            }
        }
        return;
    }

    let folded = normalize_folded(text);
    visit_lexemes_str(&folded, |unit, is_cjk_word, technical| {
        if technical {
            let canon = canonical_lexeme_str(unit);
            f(&canon);
            visit_word_spans_str(unit, |s, e, cjk| {
                emit_word_tokens(&unit[s..e], cjk, &mut f);
            });
        } else {
            emit_word_tokens(unit, is_cjk_word, &mut f);
        }
    });
}

/// `matching_text`: boundary-preserving subject matching text.
pub fn matching_text(text: &str) -> String {
    let folded = normalize_folded(text);
    let mut out = String::with_capacity(folded.len());
    visit_lexemes_str(&folded, |unit, _is_cjk, technical| {
        if !out.is_empty() {
            out.push(' ');
        }
        if technical {
            out.push_str(&canonical_lexeme_str(unit));
        } else {
            out.push_str(unit);
        }
    });
    out
}

/// Fused single-pass computation of `(unique_tokens_set, matching_text)` sharing one
/// normalization and lexeme scan.
pub(crate) fn tokenize_and_matching_text(text: &str) -> (HashSet<String>, String) {
    let folded = normalize_folded(text);
    let mut terms: HashSet<String> = HashSet::new();
    let mut matched = String::with_capacity(folded.len());
    visit_lexemes_str(&folded, |unit, is_cjk_word, technical| {
        if !matched.is_empty() {
            matched.push(' ');
        }
        if technical {
            let canon = canonical_lexeme_str(unit);
            matched.push_str(&canon);
            if !terms.contains(canon.as_ref()) {
                terms.insert(canon.into_owned());
            }
            visit_word_spans_str(unit, |s, e, cjk| {
                emit_word_tokens(&unit[s..e], cjk, &mut |tok| {
                    if !terms.contains(tok) {
                        terms.insert(tok.to_owned());
                    }
                });
            });
        } else {
            matched.push_str(unit);
            emit_word_tokens(unit, is_cjk_word, &mut |tok| {
                if !terms.contains(tok) {
                    terms.insert(tok.to_owned());
                }
            });
        }
    });
    (terms, matched)
}

fn is_cjk_run(word: &[char]) -> bool {
    !word.is_empty() && word.iter().all(|&c| is_cjk(c))
}

/// `tokenize`: Unicode words and contiguous CJK bigrams.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    visit_tokens(text, |tok| tokens.push(tok.to_owned()));
    tokens
}

/// `subject_terms`: query-subject terms in the `tokenize` space.
pub fn subject_terms(query: &str) -> HashSet<String> {
    let terms: HashSet<String> = tokenize(&query_subject(query)).into_iter().collect();
    let bigram_chars: HashSet<String> = terms
        .iter()
        .filter(|term| {
            let chars: Vec<char> = term.chars().collect();
            chars.len() == 2 && is_cjk_run(&chars)
        })
        .flat_map(|term| term.chars().map(|c| c.to_string()).collect::<Vec<_>>())
        .collect();
    terms
        .into_iter()
        .filter(|term| !bigram_chars.contains(term))
        .collect()
}

/// `(?:[+-]?[A-Za-z]+:|[+-])?"[^"]*"` at `at`; returns the match end.
fn quoted_part_end(text: &[char], at: usize) -> Option<usize> {
    let closing = |open: usize| -> Option<usize> {
        if text.get(open) != Some(&'"') {
            return None;
        }
        text[open + 1..]
            .iter()
            .position(|&c| c == '"')
            .map(|p| open + 1 + p + 1)
    };
    let mut index = at;
    if matches!(text.get(index), Some('+') | Some('-')) {
        index += 1;
    }
    let letters = text[index.min(text.len())..]
        .iter()
        .take_while(|c| c.is_ascii_alphabetic())
        .count();
    if letters > 0 && text.get(index + letters) == Some(&':') {
        if let Some(end) = closing(index + letters + 1) {
            return Some(end);
        }
    }
    if matches!(text.get(at), Some('+') | Some('-')) {
        if let Some(end) = closing(at + 1) {
            return Some(end);
        }
    }
    closing(at)
}

/// `_QUERY_PART.finditer` match spans.
fn query_parts(text: &[char]) -> Vec<(usize, usize)> {
    let mut parts = Vec::new();
    let mut index = 0;
    while index < text.len() {
        if is_space(text[index]) {
            index += 1;
            continue;
        }
        let end = quoted_part_end(text, index)
            .unwrap_or_else(|| index + text[index..].iter().take_while(|&&c| !is_space(c)).count());
        parts.push((index, end));
        index = end;
    }
    parts
}

/// `re.I` equality against an ASCII-lowercase pattern letter.
fn ignorecase_eq(c: char, pattern: char) -> bool {
    c.to_ascii_lowercase() == pattern
        || (pattern == 's' && c == '\u{17F}')
        || (pattern == 'i' && matches!(c, '\u{130}' | '\u{131}'))
        || (pattern == 'k' && c == '\u{212A}')
}

fn is_structured_operator(part: &[char]) -> bool {
    let body = match part.first() {
        Some('+') | Some('-') => &part[1..],
        _ => part,
    };
    STRUCTURED_OPERATORS.iter().any(|name| {
        let length = name.chars().count();
        body.len() > length
            && body[length] == ':'
            && name.chars().zip(body).all(|(p, &c)| ignorecase_eq(c, p))
    })
}

/// `query_subject`: remove retrieval constraints, keep quoted literals.
pub fn query_subject(query: &str) -> String {
    let text: Vec<char> = query.chars().collect();
    let mut subjects: Vec<String> = Vec::new();
    for (start, end) in query_parts(&text) {
        let part = &text[start..end];
        if part[0] == '"' {
            // `part[1:-1]`; an unterminated `"word` reaches here through `\S+`.
            let inner = if part.len() >= 2 {
                &part[1..part.len() - 1]
            } else {
                &[][..]
            };
            subjects.push(inner.iter().collect());
            continue;
        }
        let stripped_both: String = {
            let s = part
                .iter()
                .position(|&c| c != '(' && c != ')')
                .unwrap_or(part.len());
            let e = part
                .iter()
                .rposition(|&c| c != '(' && c != ')')
                .map_or(s, |i| i + 1);
            part[s..e].iter().collect()
        };
        let lstripped = &part[part.iter().position(|&c| c != '(').unwrap_or(part.len())..];
        if !matches!(stripped_both.as_str(), "OR" | "AND" | "NOT")
            && !is_structured_operator(lstripped)
            && lstripped.first() != Some(&'-')
        {
            subjects.push(part.iter().collect());
        }
    }
    subjects.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_words_cjk_and_stop_words() {
        assert_eq!(tokenize("The Rust 2 book"), vec!["rust", "2", "book"]);
        assert_eq!(tokenize("中文搜索"), vec!["中文", "文搜", "搜索"]);
        assert_eq!(tokenize("中文"), vec!["中文", "中", "文"]);
    }

    #[test]
    fn tokenize_technical_notation() {
        assert_eq!(tokenize("C++ and C#"), vec!["c++", "c#"]);
        assert_eq!(tokenize("O(n log n)"), vec!["o(n log n)", "log"]);
        assert_eq!(tokenize("counter++"), vec!["counter++", "counter"]);
        assert_eq!(matching_text("O( n + 1 )"), "o(n+1)");
    }

    #[test]
    fn query_subject_drops_operators() {
        assert_eq!(
            query_subject("rust site:docs.rs \"async trait\" -tokio OR intitle:\"x y\""),
            "rust async trait"
        );
        assert_eq!(query_subject("(AND) foo:bar"), "foo:bar");
        assert_eq!(query_subject("\"unterminated x \""), "unterminated x ");
        assert_eq!(query_subject("a \""), "a ");
    }

    #[test]
    fn subject_terms_drop_chars_of_bigrams() {
        let terms = subject_terms("中文 文");
        assert!(terms.contains("中文"));
        assert!(!terms.contains("文"));
    }
}
