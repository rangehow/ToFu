//! Lexical relevance observation, unrelated-SERP detection, pre-fetch gating,
//! and one-hop deepen candidate scoring.
//!
//! Pure-Rust port of:
//! - `tofu_search/search/quality.py`
//! - `tofu_search/search/prefetch_gate.py`
//! - `tofu_search/search/deepen.py` (pure link harvesting & scoring)

use std::collections::{BTreeSet, HashSet};

use crate::chars;
use crate::lexical::{matching_text, query_subject, subject_terms, tokenize};
use crate::pyre;
use crate::pyurl;
use crate::query_plan::{mask_quoted_text, script_families};

pub const LINKS_HEADER: &str = "--- Page Links ---";

const GENERIC_TERMS: &[&str] = &[
    "github",
    "search",
    "results",
    "result",
    "server",
    "summary",
    "documentation",
    "docs",
    "homepage",
    "website",
    "official",
    "page",
    "mcp",
];

const EXTRA_GENERIC_IDENTIFIERS: &[&str] = &[
    "api", "cpu", "gpu", "http", "https", "sql", "json", "html", "css", "url", "sdk", "cli", "llm",
    "ai", "os", "ui", "ux", "id",
];

const COLLECTION_ACTIONS: &[&str] = &["watch", "browse", "explore", "discover", "search"];
const COLLECTION_KINDS: &[&str] = &[
    "reels", "videos", "posts", "photos", "images", "results", "clips",
];
const COLLECTION_EXTRA: &[&str] = &[
    "a", "an", "and", "about", "around", "for", "from", "in", "of", "on", "the", "to", "with",
    "people", "world", "related", "popular", "trending", "short", "more",
];

/// Minimal input row view for relevance classification and SERP checks.
#[derive(Debug, Clone, Default)]
pub struct RowFields<'a> {
    pub title: &'a str,
    pub snippet: &'a str,
    pub url: &'a str,
    pub full_content: &'a str,
    pub source: &'a str,
}

/// Lexical evidence for a single text source (SERP, body, or links).
#[derive(Debug, Clone, PartialEq)]
pub struct SourceEvidence {
    pub status: String,
    pub matched_terms: Vec<String>,
    pub query_terms: Vec<String>,
    pub coverage: f64,
    pub matched_subjects: Vec<String>,
    pub query_echo_only: bool,
}

/// Full explainable relevance observation for a search result row
/// (`quality.classify_relevance`).
#[derive(Debug, Clone, PartialEq)]
pub struct RelevanceEvidence {
    pub status: String,
    pub query_terms: Vec<String>,
    pub matched_terms: Vec<String>,
    pub coverage: f64,
    pub serp: SourceEvidence,
    pub body: SourceEvidence,
    pub links: SourceEvidence,
    pub body_present: bool,
    pub cross_language: bool,
    pub provider: String,
    pub query: String,
}

/// Evidence that an entire engine batch contains zero distinctive query identifiers
/// (`quality.unrelated_serp_evidence`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnrelatedSerpEvidence {
    pub reason: String,
    pub query: String,
    pub identifiers: Vec<String>,
    pub result_count: usize,
    pub titles: Vec<String>,
}

/// One outbound markdown link harvested from `--- Page Links ---` (`deepen._harvest_links`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarvestedLink {
    pub url: String,
    pub anchor: String,
    pub parent: String,
}

fn is_generic_term(t: &str) -> bool {
    GENERIC_TERMS.contains(&t)
}

fn is_generic_identifier(t: &str) -> bool {
    GENERIC_TERMS.contains(&t) || EXTRA_GENERIC_IDENTIFIERS.contains(&t)
}

fn is_collection_word(t: &str) -> bool {
    COLLECTION_ACTIONS.contains(&t)
        || COLLECTION_KINDS.contains(&t)
        || COLLECTION_EXTRA.contains(&t)
}

/// Round to `digits` decimal places using round-half-to-even (matching Python `round`).
pub fn round_py(val: f64, digits: u32) -> f64 {
    let factor = 10_f64.powi(digits as i32);
    let scaled = val * factor;
    let rounded = scaled.round_ties_even();
    rounded / factor
}

/// Full fetched body excluding the appended `--- Page Links ---` inventory
/// (`quality.fetched_body`).
pub fn fetched_body(full_content: &str) -> &str {
    let head = match full_content.split_once(LINKS_HEADER) {
        Some((before, _)) => before,
        None => full_content,
    };
    pyre::strip(head)
}

fn contains_subject(subject: &str, text: &str) -> bool {
    let norm = matching_text(subject);
    if norm.is_empty() {
        return false;
    }
    let hay = format!(" {} ", matching_text(text));
    let needle = format!(" {norm} ");
    hay.contains(&needle)
}

/// Find matches of `(?:[+-]?[A-Za-z]+:|[+-])?"[^"]*"` as `(char_start, char_end, raw_str)`.
fn find_quoted_parts(text: &str) -> Vec<(usize, usize, String)> {
    let cs: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        // Optional prefix: `[+-]?[A-Za-z]+:` or `[+-]` immediately before `"`
        let mut qpos = None;
        if cs[i] == '"' {
            qpos = Some(i);
        } else if (cs[i] == '+' || cs[i] == '-') && cs.get(i + 1) == Some(&'"') {
            qpos = Some(i + 1);
        } else {
            let mut j = i;
            if cs[j] == '+' || cs[j] == '-' {
                j += 1;
            }
            let alpha_start = j;
            while j < cs.len() && cs[j].is_ascii_alphabetic() {
                j += 1;
            }
            if j > alpha_start && cs.get(j) == Some(&':') && cs.get(j + 1) == Some(&'"') {
                qpos = Some(j + 1);
            }
        }
        if let Some(qp) = qpos {
            if let Some(rel_end) = cs[qp + 1..].iter().position(|&c| c == '"') {
                let end = qp + 1 + rel_end + 1;
                let raw: String = cs[i..end].iter().collect();
                out.push((i, end, raw));
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Unprefixed quoted strings in `query` (`quality._quoted_subjects`).
pub fn quoted_subjects(query: &str) -> Vec<String> {
    find_quoted_parts(query)
        .into_iter()
        .filter(|(_, _, raw)| raw.starts_with('"'))
        .map(|(_, _, raw)| raw[1..raw.len() - 1].to_string())
        .collect()
}

/// Match `_IDENTIFIER` or `_DISTINCTIVE_IDENTIFIER` at char index `pos`.
fn match_identifier_at(cs: &[char], pos: usize, include_camel: bool) -> Option<usize> {
    if !pyre::word_boundary(cs, pos) || pos >= cs.len() {
        return None;
    }
    // Branch 1: `[A-Za-z0-9]+[-_][A-Za-z0-9_-]+`
    {
        let mut j = pos;
        while j < cs.len() && cs[j].is_ascii_alphanumeric() {
            j += 1;
        }
        if j > pos && j < cs.len() && (cs[j] == '-' || cs[j] == '_') {
            let mut k = j + 1;
            while k < cs.len() && (cs[k].is_ascii_alphanumeric() || cs[k] == '_' || cs[k] == '-') {
                k += 1;
            }
            if k > j + 1 {
                // Backtrack to last position that satisfies `\b`
                let mut end = k;
                while end > j + 1 {
                    if pyre::word_boundary(cs, end) {
                        return Some(end);
                    }
                    end -= 1;
                }
            }
        }
    }
    // Branch 2: `[A-Za-z]+\d[A-Za-z0-9]*` (note Python `\d` matches Unicode decimals)
    {
        let mut j = pos;
        while j < cs.len() && cs[j].is_ascii_alphabetic() {
            j += 1;
        }
        if j > pos && j < cs.len() && pyre::is_decimal(cs[j]) {
            let mut k = j + 1;
            while k < cs.len() && cs[k].is_ascii_alphanumeric() {
                k += 1;
            }
            if pyre::word_boundary(cs, k) {
                return Some(k);
            }
        }
    }
    // Branch 3 (distinctive only): `[A-Za-z]+[A-Z][A-Za-z0-9]*`
    if include_camel {
        let mut j = pos;
        while j < cs.len() && cs[j].is_ascii_alphanumeric() {
            j += 1;
        }
        if j > pos + 1 && pyre::word_boundary(cs, j) {
            // Must have `[A-Za-z]+` prefix followed by `[A-Z]` then `[A-Za-z0-9]*`
            let mut alpha_end = pos;
            while alpha_end < j && cs[alpha_end].is_ascii_alphabetic() {
                alpha_end += 1;
            }
            // Need an index `u` in `pos+1..alpha_end` with `cs[u].is_ascii_uppercase()`
            if (pos + 1..alpha_end).any(|u| cs[u].is_ascii_uppercase()) {
                return Some(j);
            }
        }
    }
    // Branch 4: `[A-Z]{2,8}`
    {
        let mut j = pos;
        while j < cs.len() && j - pos < 8 && cs[j].is_ascii_uppercase() {
            j += 1;
        }
        if j - pos >= 2 && pyre::word_boundary(cs, j) {
            return Some(j);
        }
    }
    None
}

fn find_identifiers(text: &str, include_camel: bool) -> Vec<String> {
    let cs: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        if let Some(end) = match_identifier_at(&cs, i, include_camel) {
            out.push(cs[i..end].iter().collect());
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

fn fullmatch_identifier(text: &str, include_camel: bool) -> bool {
    let cs: Vec<char> = text.chars().collect();
    !cs.is_empty() && match_identifier_at(&cs, 0, include_camel) == Some(cs.len())
}

/// Match `(?<!\w)[A-Za-z][A-Za-z0-9]*(?:\+\+|#)[0-9]*(?![\w+#])`.
fn match_symbolic_at(cs: &[char], pos: usize) -> Option<usize> {
    if pos > 0 && pyre::is_word(cs[pos - 1]) {
        return None;
    }
    if pos >= cs.len() || !cs[pos].is_ascii_alphabetic() {
        return None;
    }
    let mut j = pos + 1;
    while j < cs.len() && cs[j].is_ascii_alphanumeric() {
        j += 1;
    }
    let after_sym = if cs.get(j) == Some(&'+') && cs.get(j + 1) == Some(&'+') {
        j + 2
    } else if cs.get(j) == Some(&'#') {
        j + 1
    } else {
        return None;
    };
    let mut end = after_sym;
    while end < cs.len() && cs[end].is_ascii_digit() {
        end += 1;
    }
    let next_bad = cs
        .get(end)
        .is_some_and(|&c| pyre::is_word(c) || c == '+' || c == '#');
    if next_bad {
        None
    } else {
        Some(end)
    }
}

fn find_symbolic_identifiers(text: &str) -> Vec<String> {
    let cs: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        if let Some(end) = match_symbolic_at(&cs, i) {
            out.push(cs[i..end].iter().collect());
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

fn fullmatch_symbolic(text: &str) -> bool {
    let cs: Vec<char> = text.chars().collect();
    !cs.is_empty() && match_symbolic_at(&cs, 0) == Some(cs.len())
}

/// Fullmatch `/(?:[^/\s]+/)*[^/\s]+/?`.
fn fullmatch_absolute_path(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('/') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let trimmed = rest.strip_suffix('/').unwrap_or(rest);
    if trimmed.is_empty() {
        return false;
    }
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg.chars().any(chars::is_space) {
            return false;
        }
    }
    true
}

fn is_distinctive_subject(subject: &str) -> bool {
    let value = pyre::strip(subject);
    if value.is_empty() {
        return false;
    }
    let lowered = chars::lower(value);
    if is_generic_identifier(&lowered) {
        return false;
    }
    if fullmatch_identifier(value, true)
        || fullmatch_symbolic(value)
        || fullmatch_absolute_path(value)
    {
        return true;
    }
    if let Ok(parsed) = pyurl::urlsplit(value, "") {
        let scheme = parsed.scheme.to_ascii_lowercase();
        let has_host = pyurl::hostname(&parsed.netloc).is_some_and(|h| !h.is_empty());
        if (scheme == "http" || scheme == "https")
            && has_host
            && !value.chars().any(chars::is_space)
        {
            return true;
        }
    }
    false
}

fn serp_identifier_query(query: &str) -> String {
    let cs: Vec<char> = query.chars().collect();
    let parts = find_quoted_parts(query);
    if parts.is_empty() {
        return query.to_string();
    }
    let mut out = String::with_capacity(query.len());
    let mut cursor = 0;
    for (start, end, raw) in parts {
        out.extend(&cs[cursor..start]);
        let inner = &raw[1..raw.len() - 1];
        if !raw.starts_with('"') || !inner.chars().any(chars::is_space) {
            out.push_str(&raw);
        } else {
            let words = find_identifiers(inner, true);
            let mut strong: Vec<String> = words
                .into_iter()
                .filter(|w| {
                    w.chars().any(chars::is_digit)
                        || w.contains('_')
                        || w.as_bytes()
                            .windows(2)
                            .any(|win| win[0].is_ascii_lowercase() && win[1].is_ascii_uppercase())
                })
                .collect();
            strong.extend(find_symbolic_identifiers(inner));
            out.push(' ');
            out.push_str(&strong.join(" "));
            out.push(' ');
        }
        cursor = end;
    }
    out.extend(&cs[cursor..]);
    out
}

/// Structured query identifiers whose total absence marks an entire SERP batch
/// unrelated (`quality.query_identifiers`).
/// CJK subject bigrams used only by the unrelated-SERP guard. The identifier
/// path deliberately keeps Latin product/version tokens; CJK queries have no
/// such tokens, so without this a poisoned Chinese SERP passes as "usable".
fn cjk_subject_terms(query: &str) -> Vec<String> {
    let subject = query_subject(query);
    let mut terms = Vec::new();
    for term in tokenize(&subject) {
        let chars: Vec<char> = term.chars().collect();
        if chars.len() >= 2
            && chars.iter().all(|&ch| crate::lexical::is_cjk(ch))
            && !terms.contains(&term)
        {
            terms.push(term);
        }
    }
    terms
}

pub fn query_identifiers(query: &str) -> Vec<String> {
    let gate_query = serp_identifier_query(query);
    let subject_query = query_subject(&gate_query);
    let mut subjects = find_identifiers(&subject_query, true);
    subjects.extend(find_symbolic_identifiers(&subject_query));
    for part in pyre::split_whitespace(&subject_query) {
        let lower = chars::lower(part);
        if fullmatch_absolute_path(part)
            || lower.starts_with("http://")
            || lower.starts_with("https://")
        {
            subjects.push(part.to_string());
        }
    }

    let mut identifiers = Vec::new();
    for subject in subjects {
        if is_distinctive_subject(&subject) && !identifiers.contains(&subject) {
            identifiers.push(subject);
        }
    }
    for subject in quoted_subjects(&gate_query) {
        if is_distinctive_subject(&subject) && !identifiers.contains(&subject) {
            identifiers.push(subject);
        }
    }
    identifiers
}

fn find_word_or_spans(text: &str) -> Vec<(usize, usize)> {
    // Byte spans of `\bOR\b` (case-sensitive).
    let cs: Vec<(usize, char)> = text.char_indices().collect();
    let plain: Vec<char> = cs.iter().map(|&(_, c)| c).collect();
    let mut spans = Vec::new();
    let mut i = 0;
    while i + 2 <= plain.len() {
        if plain[i] == 'O'
            && plain[i + 1] == 'R'
            && pyre::word_boundary(&plain, i)
            && pyre::word_boundary(&plain, i + 2)
        {
            spans.push((cs[i].0, cs[i + 1].0 + 'R'.len_utf8()));
            i += 2;
            continue;
        }
        i += 1;
    }
    spans
}

/// Check if an entire engine batch shares zero distinctive query identifiers
/// (`quality.unrelated_serp_evidence`).
pub fn unrelated_serp_evidence(
    query: &str,
    rows: &[RowFields<'_>],
) -> Option<UnrelatedSerpEvidence> {
    let mut identifiers = query_identifiers(query);
    for term in cjk_subject_terms(query) {
        if !identifiers.contains(&term) {
            identifiers.push(term);
        }
    }
    if rows.is_empty() || identifiers.is_empty() {
        return None;
    }
    let masked = mask_quoted_text(query);
    let ops = find_word_or_spans(&masked);
    if !ops.is_empty() {
        // Note: masked preserves character positions, so map char spans safely.
        let orig_chars: Vec<char> = query.chars().collect();
        let masked_chars: Vec<char> = masked.chars().collect();
        let mut char_ops = Vec::new();
        let mut i = 0;
        while i + 2 <= masked_chars.len() {
            if masked_chars[i] == 'O'
                && masked_chars[i + 1] == 'R'
                && pyre::word_boundary(&masked_chars, i)
                && pyre::word_boundary(&masked_chars, i + 2)
            {
                char_ops.push((i, i + 2));
                i += 2;
                continue;
            }
            i += 1;
        }
        let mut start = 0usize;
        for (op_s, op_e) in char_ops {
            let branch: String = orig_chars[start..op_s].iter().collect();
            if query_identifiers(&branch).is_empty() {
                return None;
            }
            start = op_e;
        }
        let last_branch: String = orig_chars[start..].iter().collect();
        if query_identifiers(&last_branch).is_empty() {
            return None;
        }
    }

    let normalized_rows: Vec<String> = rows
        .iter()
        .map(|row| {
            let combined = format!(
                "{} {} {} {}",
                row.title, row.snippet, row.url, row.full_content
            );
            format!(" {} ", matching_text(&combined))
        })
        .collect();
    let normalized_ids: Vec<String> = identifiers
        .iter()
        .map(|id| format!(" {} ", matching_text(id)))
        .collect();

    if normalized_ids.iter().any(|nid| {
        let id = nid.trim();
        // `matching_text` keeps a CJK run as one lexeme, so a bigram is a
        // substring of the row rather than a space-delimited word.
        let cjk = !id.is_empty() && id.chars().all(crate::lexical::is_cjk);
        normalized_rows.iter().any(|nr| {
            if cjk {
                nr.contains(id)
            } else {
                nr.contains(nid.as_str())
            }
        })
    }) {
        return None;
    }

    let titles = rows
        .iter()
        .take(5)
        .map(|r| r.title.chars().take(160).collect())
        .collect();
    Some(UnrelatedSerpEvidence {
        reason: "unrelated_serp".to_string(),
        query: query.to_string(),
        identifiers,
        result_count: rows.len(),
        titles,
    })
}

fn subject_anchors(query: &str) -> Vec<String> {
    let mut all = quoted_subjects(query);
    all.extend(find_identifiers(&query_subject(query), true));
    all.into_iter()
        .filter(|s| !subject_terms(&format!("\"{s}\"")).is_empty())
        .collect()
}

fn classify_text(query: &str, text: &str) -> SourceEvidence {
    let terms = subject_terms(query);
    let doc_tokens: HashSet<String> = tokenize(text).into_iter().collect();
    let matched: HashSet<String> = terms.intersection(&doc_tokens).cloned().collect();

    let subjects = subject_anchors(query);
    let anchors: Vec<String> = subjects
        .iter()
        .filter(|s| contains_subject(s, text))
        .cloned()
        .collect();
    let identifier_subjects: Vec<&String> = subjects
        .iter()
        .filter(|s| s.chars().any(chars::is_digit))
        .collect();
    let identifier_present =
        identifier_subjects.is_empty() || identifier_subjects.iter().any(|s| anchors.contains(s));

    let symbolic = find_symbolic_identifiers(&query_subject(&serp_identifier_query(query)));
    let symbolic_present =
        symbolic.is_empty() || symbolic.iter().any(|s| contains_subject(s, text));

    let quoted: HashSet<String> = quoted_subjects(query).into_iter().collect();

    let subject_present = anchors.iter().any(|s| {
        let s_terms = subject_terms(s);
        let has_non_generic = s_terms.iter().any(|t| !is_generic_term(t));
        has_non_generic
            && (quoted.contains(s)
                || s.chars().any(chars::is_digit)
                || s.contains('-')
                || s.contains('_')
                || terms.len() <= 2)
    });

    let coverage = if terms.is_empty() {
        0.0
    } else {
        matched.len() as f64 / terms.len() as f64
    };
    let quoted_present = quoted.iter().all(|s| contains_subject(s, text));
    let has_non_generic_matched = matched.iter().any(|t| !is_generic_term(t));
    let strong = identifier_present
        && symbolic_present
        && quoted_present
        && (subject_present
            || (!matched.is_empty()
                && ((terms.len() <= 2 && quoted.is_empty())
                    || (matched.len() >= 2
                        && coverage >= 0.4
                        && (terms.len() < 4 || has_non_generic_matched)))));

    let status = if strong {
        "lexical_match"
    } else if !matched.is_empty() {
        "weak_match"
    } else {
        "unverified"
    };

    let mut matched_terms: Vec<String> = matched.into_iter().collect();
    matched_terms.sort();
    let mut query_terms: Vec<String> = terms.into_iter().collect();
    query_terms.sort();
    let matched_subjects: Vec<String> = anchors
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    SourceEvidence {
        status: status.to_string(),
        matched_terms,
        query_terms,
        coverage: round_py(coverage, 4),
        matched_subjects,
        query_echo_only: false,
    }
}

/// Split `query` on `\s+OR\s+` outside double quotes (matches Python's lookahead split).
fn split_unquoted_or_branches(query: &str) -> Vec<String> {
    let cs: Vec<char> = query.chars().collect();
    let mut branches = Vec::new();
    let mut start = 0usize;
    let mut quotes_seen = 0usize;
    let mut i = 0usize;
    while i < cs.len() {
        if cs[i] == '"' {
            quotes_seen += 1;
            i += 1;
            continue;
        }
        if quotes_seen % 2 == 0 && chars::is_space(cs[i]) {
            let ws1_start = i;
            let mut j = i;
            while j < cs.len() && chars::is_space(cs[j]) {
                j += 1;
            }
            if j + 2 <= cs.len() && cs[j] == 'O' && cs[j + 1] == 'R' {
                let mut k = j + 2;
                while k < cs.len() && chars::is_space(cs[k]) {
                    k += 1;
                }
                if k > j + 2 {
                    // Check remaining quotes count is even (Python lookahead `(?=(?:[^"]*"[^"]*")*[^"]*$)`)
                    let rem_quotes = cs[k..].iter().filter(|&&c| c == '"').count();
                    if rem_quotes % 2 == 0 {
                        branches.push(cs[start..ws1_start].iter().collect());
                        start = k;
                        i = k;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    branches.push(cs[start..].iter().collect());
    branches
}

fn classify_source(query: &str, text: &str) -> SourceEvidence {
    let mut evidence = classify_text(query, text);
    if !query.contains('(') && !query.contains(')') {
        let branches = split_unquoted_or_branches(query);
        if branches.len() > 1
            && branches
                .iter()
                .any(|b| classify_text(b, text).status == "lexical_match")
        {
            evidence.status = "lexical_match".to_string();
        }
    }
    evidence
}

fn query_only_collection(title: &str, snippet: &str, query: &str) -> bool {
    let terms = subject_terms(query);
    if terms.len() < 3 {
        return false;
    }
    let title_toks: HashSet<String> = tokenize(title).into_iter().collect();
    let snippet_toks: HashSet<String> = tokenize(snippet).into_iter().collect();
    if !terms.is_subset(&title_toks) || !terms.is_subset(&snippet_toks) {
        return false;
    }
    let mut subject_words: HashSet<String> = terms;
    for w in pyre::split_whitespace(&matching_text(&query_subject(query))) {
        subject_words.insert(w.to_string());
    }
    let title_extra: HashSet<String> = pyre::split_whitespace(&matching_text(title))
        .map(str::to_string)
        .filter(|w| !subject_words.contains(w))
        .collect();
    let snippet_extra: HashSet<String> = pyre::split_whitespace(&matching_text(snippet))
        .map(str::to_string)
        .filter(|w| !subject_words.contains(w))
        .collect();

    let has_action = snippet_extra
        .iter()
        .any(|w| COLLECTION_ACTIONS.contains(&w.as_str()));
    let has_kind = snippet_extra
        .iter()
        .any(|w| COLLECTION_KINDS.contains(&w.as_str()));
    let all_boilerplate = title_extra
        .union(&snippet_extra)
        .all(|w| is_collection_word(w));
    has_action && has_kind && all_boilerplate
}

/// Explainable lexical relevance observation for one result row
/// (`quality.classify_relevance`).
pub fn classify_relevance(row: &RowFields<'_>, query: &str) -> RelevanceEvidence {
    let serp_text = format!("{}\n{}", row.title, row.snippet);
    let mut serp = classify_source(query, &serp_text);
    if query_only_collection(row.title, row.snippet, query) {
        serp.status = "unverified".to_string();
        serp.query_echo_only = true;
    }
    let body_text = fetched_body(row.full_content);
    let body = classify_source(query, body_text);
    let links_text = match row.full_content.split_once(LINKS_HEADER) {
        Some((_, after)) => after,
        None => "",
    };
    let links = classify_source(query, links_text);

    let status = if serp.status == "lexical_match" || body.status == "lexical_match" {
        "lexical_match"
    } else if serp.status == "weak_match" || body.status == "weak_match" {
        "weak_match"
    } else {
        "unverified"
    };

    let terms = subject_terms(query);
    let mut matched_set: BTreeSet<String> = BTreeSet::new();
    for t in &serp.matched_terms {
        matched_set.insert(t.clone());
    }
    for t in &body.matched_terms {
        matched_set.insert(t.clone());
    }
    let matched_terms: Vec<String> = matched_set.into_iter().collect();
    let mut query_terms: Vec<String> = terms.into_iter().collect();
    query_terms.sort();
    let coverage = if query_terms.is_empty() {
        0.0
    } else {
        round_py(matched_terms.len() as f64 / query_terms.len() as f64, 4)
    };

    let body_scripts = script_families(body_text);
    let query_scripts = script_families(&query_subject(query));
    let cross_language = !body_scripts.is_empty() && body_scripts != query_scripts;

    RelevanceEvidence {
        status: status.to_string(),
        query_terms,
        matched_terms,
        coverage,
        serp,
        body,
        links,
        body_present: !body_text.is_empty(),
        cross_language,
        provider: row.source.to_string(),
        query: query.to_string(),
    }
}

/// Whether an annotated result may be delivered as established evidence
/// (`quality.is_established_evidence`).
pub fn is_established_evidence(
    relevance: &str,
    query: &str,
    full_content: &str,
    cross_language: bool,
) -> bool {
    if relevance != "weak_match" && relevance != "unverified" {
        return true;
    }
    if !quoted_subjects(query).is_empty() {
        return false;
    }
    let identifiers = query_identifiers(query);
    if !identifiers.is_empty() {
        let body = fetched_body(full_content);
        return identifiers
            .iter()
            .any(|identifier| contains_subject(identifier, body));
    }
    !full_content.is_empty() && cross_language
}

/// Numeric ordering for SERP evidence comparison (`candidates._SERP_EVIDENCE_ORDER`).
pub fn serp_status_rank(status: &str) -> u8 {
    match status {
        "lexical_match" => 2,
        "weak_match" => 1,
        _ => 0,
    }
}

// ═══════════════════════════════════════════════════════
//  Pre-fetch relevance gate (`search/prefetch_gate.py`)
// ═══════════════════════════════════════════════════════

/// Fail-open lexical overlap check (`prefetch_gate.should_fetch_result`).
pub fn should_fetch_result(title: &str, snippet: &str, q_terms: &HashSet<String>) -> bool {
    if q_terms.is_empty() {
        return true;
    }
    let combined = format!("{title} {snippet}");
    tokenize(&combined)
        .into_iter()
        .any(|t| q_terms.contains(&t))
}

/// Partition candidate rows into `(to_fetch_indices, skipped_indices)`
/// (`prefetch_gate.partition_fetchable`).
pub fn partition_fetchable(
    query: &str,
    rows: &[(String, String)],
    min_query_terms: usize,
    min_fetch: usize,
) -> (Vec<usize>, Vec<usize>) {
    if rows.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let q_terms = subject_terms(query);
    if q_terms.len() < min_query_terms {
        return ((0..rows.len()).collect(), Vec::new());
    }
    let mut to_fetch = Vec::new();
    let mut skipped = Vec::new();
    for (idx, (title, snippet)) in rows.iter().enumerate() {
        if idx < min_fetch || should_fetch_result(title, snippet, &q_terms) {
            to_fetch.push(idx);
        } else {
            skipped.push(idx);
        }
    }
    (to_fetch, skipped)
}

// ═══════════════════════════════════════════════════════
//  One-hop deepen link harvesting & scoring (`search/deepen.py`)
// ═══════════════════════════════════════════════════════

/// Harvest `- [anchor](https://url)` lines from `--- Page Links ---` sections
/// of relevant results (`deepen._harvest_links`).
pub fn harvest_links(rows: &[(&str, &str, &str)]) -> Vec<HarvestedLink> {
    // Each tuple is `(url, relevance, full_content)`.
    let mut out = Vec::new();
    for &(parent_url, relevance, full_content) in rows {
        if relevance == "weak_match" || relevance == "unverified" {
            continue;
        }
        let Some((_, link_blob)) = full_content.split_once(LINKS_HEADER) else {
            continue;
        };
        for raw_line in pyre::splitlines(link_blob) {
            let trimmed = pyre::strip(raw_line);
            let Some(after_dash) = trimmed.strip_prefix('-') else {
                continue;
            };
            let rest = pyre::strip(after_dash);
            let Some(after_open) = rest.strip_prefix('[') else {
                continue;
            };
            let Some((anchor_raw, after_mid)) = after_open.split_once("](") else {
                continue;
            };
            let Some(url_raw) = after_mid.strip_suffix(')') else {
                continue;
            };
            if url_raw.contains(')') {
                continue;
            }
            if url_raw.starts_with("http://") || url_raw.starts_with("https://") {
                out.push(HarvestedLink {
                    url: pyre::strip(url_raw).to_string(),
                    anchor: pyre::strip(anchor_raw).to_string(),
                    parent: parent_url.to_string(),
                });
            }
        }
    }
    out
}

/// Score a harvested link against query terms (`deepen._score_candidate`).
pub fn score_deepen_candidate(q_terms: &HashSet<String>, anchor: &str, url: &str) -> f64 {
    if q_terms.is_empty() {
        return 0.0;
    }
    let anchor_tokens: HashSet<String> = tokenize(anchor).into_iter().collect();
    let slug = url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .replace(['-', '_'], " ");
    let slug_tokens: HashSet<String> = tokenize(&slug).into_iter().collect();
    let anchor_hits = q_terms.intersection(&anchor_tokens).count();
    let slug_hits = q_terms.intersection(&slug_tokens).count();
    anchor_hits as f64 * 2.0 + slug_hits as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_lexical_weak_and_unverified_results() {
        let row = RowFields {
            title: "Rust async runtime tokio tutorial",
            snippet: "Build fast network services with tokio in Rust.",
            url: "https://tokio.rs/tokio/tutorial",
            full_content: "",
            source: "Bing",
        };
        let ev = classify_relevance(&row, "rust tokio tutorial");
        assert_eq!(ev.status, "lexical_match");
        assert_eq!(ev.matched_terms, vec!["rust", "tokio", "tutorial"]);
        assert_eq!(ev.coverage, 1.0);

        let unrelated = RowFields {
            title: "Pasta recipe",
            snippet: "Boil water and add salt.",
            url: "https://food.example.com/pasta",
            full_content: "",
            source: "Bing",
        };
        let ev2 = classify_relevance(&unrelated, "rust tokio tutorial");
        assert_eq!(ev2.status, "unverified");
        assert!(ev2.matched_terms.is_empty());
    }

    #[test]
    fn detects_unrelated_serp_and_query_identifiers() {
        let ids = query_identifiers("GPT-4o C++ /etc/hosts release");
        assert!(ids.contains(&"GPT-4o".to_string()));
        assert!(ids.contains(&"C++".to_string()));
        assert!(ids.contains(&"/etc/hosts".to_string()));

        let rows = [RowFields {
            title: "Trending news today",
            snippet: "Top headlines from around the world",
            url: "https://news.example.com/",
            full_content: "",
            source: "Bing",
        }];
        let ev = unrelated_serp_evidence("GPT-4o benchmark", &rows).unwrap();
        assert_eq!(ev.reason, "unrelated_serp");
        assert_eq!(ev.identifiers, vec!["GPT-4o"]);

        // OR branch without identifier fails open
        assert!(unrelated_serp_evidence("GPT-4o OR generic news", &rows).is_none());
    }

    #[test]
    fn detects_unrelated_cjk_serp_by_subject_bigrams() {
        let query = "香港天文台 一號 八號 熱帶氣旋警告 信號 方向";
        let poisoned = [RowFields {
            title: "Understanding Friedel Crafts Halogenation - Unacademy",
            snippet: "Electrophilic aromatic substitution",
            url: "https://unacademy.com/content/upsc/study-material/chemistry/",
            full_content: "",
            source: "Bing",
        }];
        let ev = unrelated_serp_evidence(query, &poisoned).unwrap();
        assert_eq!(ev.reason, "unrelated_serp");

        let relevant = [RowFields {
            title: "香港熱帶氣旋警告信號 - 維基百科",
            snippet: "香港天文台發出的熱帶氣旋警告信號",
            url: "https://zh.wikipedia.org/wiki/香港熱帶氣旋警告信號",
            full_content: "",
            source: "Bing",
        }];
        assert!(unrelated_serp_evidence(query, &relevant).is_none());
    }

    #[test]
    fn prefetch_gate_respects_recall_floor_and_overlap() {
        let rows = vec![
            ("Unrelated 0".into(), "nothing".into()),
            ("Unrelated 1".into(), "nothing".into()),
            ("Unrelated 2".into(), "nothing".into()),
            ("Rust async guide".into(), "tokio runtime".into()),
            ("Completely off topic".into(), "cooking pasta".into()),
        ];
        let (fetch, skip) = partition_fetchable("rust tokio guide", &rows, 2, 3);
        assert_eq!(fetch, vec![0, 1, 2, 3]);
        assert_eq!(skip, vec![4]);
    }

    #[test]
    fn deepen_harvests_and_scores_links() {
        let body =
            "Body text\n--- Page Links ---\n- [Tokio Guide](https://tokio.rs/async-runtime)\n";
        let links = harvest_links(&[("https://tokio.rs/", "lexical_match", body)]);
        assert_eq!(links.len(), 1);
        let q = subject_terms("tokio async runtime");
        assert_eq!(
            score_deepen_candidate(&q, &links[0].anchor, &links[0].url),
            4.0
        );
    }
}
