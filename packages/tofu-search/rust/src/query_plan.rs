//! Query planning, intent classification, site-constraint parsing, and vertical
//! query builders.
//!
//! Pure-Rust port of:
//! - `tofu_search/search/quality.py` (`site_scopes`, `matches_site_constraints`)
//! - `tofu_search/search/engine_selection.py` (web-operator constraint checks)
//! - `tofu_search/search/vertical/` (`detect_vertical_intent`, domain planners,
//!   `arxiv.build_query` / `sanitize_terms`, `travel_slots.looks_like_*`)
//! - `tofu_search/search/engines/bing.py` (`_market_for_query`, `_accept_language`)

use std::collections::BTreeSet;
use std::net::IpAddr;

use crate::chars;
use crate::lexical::{query_subject, subject_terms};
use crate::pyre;
use crate::pyurl;

/// Longest trimmed query (in Unicode scalar values) admitted to web engines
/// (`orchestrator.MAX_QUERY_CHARS`).
pub const MAX_QUERY_CHARS: usize = 400;

/// One parsed `site:` or `-site:` constraint from a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteScope {
    pub excluded: bool,
    pub scope: String,
}

/// Detected structured vertical intent (`registry.detect_vertical_intent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerticalIntent {
    pub kind: String,
    pub domain: String,
    pub identifier: String,
    pub params: Vec<(String, String)>,
}

/// One planned vertical sub-handler invocation (`registry._DOMAIN_PLANNERS`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerticalPlan {
    pub kind: String,
    pub identifier: String,
    pub params: Vec<(String, String)>,
}

/// Consolidated pure-Rust query plan for orchestration and routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryPlan {
    pub raw_query: String,
    pub trimmed_query: String,
    pub subject: String,
    pub subject_terms: Vec<String>,
    pub site_scopes: Vec<SiteScope>,
    pub has_web_operators: bool,
    pub exceeds_max_chars: bool,
    pub is_cjk: bool,
    pub script_families: Vec<String>,
    pub bing_market: String,
    pub bing_setlang: String,
    pub vertical_intent: Option<VerticalIntent>,
    pub travel_flight_cue: bool,
    pub travel_hotel_cue: bool,
    pub inferred_category: String,
}

// ═══════════════════════════════════════════════════════
//  Site constraints (`search/quality.py`)
// ═══════════════════════════════════════════════════════

/// Hide quoted text while preserving character positions and quote boundaries
/// (`quality._mask_quoted_text`).
pub fn mask_quoted_text(text: &str) -> String {
    let chars_vec: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars_vec.len() {
        if chars_vec[i] == '"' {
            if let Some(rel_end) = chars_vec[i + 1..].iter().position(|&c| c == '"') {
                out.push('"');
                for _ in 0..rel_end {
                    out.push(' ');
                }
                out.push('"');
                i += rel_end + 2;
                continue;
            }
        }
        out.push(chars_vec[i]);
        i += 1;
    }
    out
}

fn find_site_matches(text: &str) -> Vec<(usize, bool, String)> {
    // Pattern: `(?<![\w:])(?P<excluded>-)?site:(?P<scope>[^\s()]+)` (re.I)
    let cs: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        let excluded = cs[i] == '-';
        let kw_start = if excluded { i + 1 } else { i };
        let prev_ok = i == 0 || (!pyre::is_word(cs[i - 1]) && cs[i - 1] != ':');
        if prev_ok && pyre::starts_with_ci(&cs, kw_start, "site:") {
            let scope_start = kw_start + 5;
            let mut scope_end = scope_start;
            while scope_end < cs.len()
                && !chars::is_space(cs[scope_end])
                && cs[scope_end] != '('
                && cs[scope_end] != ')'
            {
                scope_end += 1;
            }
            if scope_end > scope_start {
                let scope: String = cs[scope_start..scope_end].iter().collect();
                out.push((i, excluded, scope));
                i = scope_end;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn split_word_or(text: &str) -> Vec<&str> {
    // Matches `\bOR\b` (case-sensitive, matching Python `re.split(r'\bOR\b', operators)`).
    let cs: Vec<(usize, char)> = text.char_indices().collect();
    let plain: Vec<char> = cs.iter().map(|&(_, c)| c).collect();
    let mut parts = Vec::new();
    let mut last_byte = 0usize;
    let mut i = 0usize;
    while i + 2 <= plain.len() {
        if plain[i] == 'O'
            && plain[i + 1] == 'R'
            && pyre::word_boundary(&plain, i)
            && pyre::word_boundary(&plain, i + 2)
        {
            let start_byte = cs[i].0;
            let end_byte = cs[i + 1].0 + 'R'.len_utf8();
            parts.push(&text[last_byte..start_byte]);
            last_byte = end_byte;
            i += 2;
            continue;
        }
        i += 1;
    }
    parts.push(&text[last_byte..]);
    parts
}

/// Extract unambiguous standalone `site:` / `-site:` scopes from `query`
/// (`quality.site_scopes`).
pub fn site_scopes(query: &str) -> Vec<SiteScope> {
    if query.is_empty() {
        return Vec::new();
    }
    let cs: Vec<char> = query.chars().collect();
    let matches: Vec<(bool, String)> = find_site_matches(query)
        .into_iter()
        .filter(|(start_idx, _, _)| {
            let quotes_before = cs[..*start_idx].iter().filter(|&&c| c == '"').count();
            quotes_before % 2 == 0
        })
        .map(|(_, excluded, scope)| (excluded, scope))
        .collect();

    let operators = mask_quoted_text(query);
    let branches = split_word_or(&operators);
    if branches.len() > 1 {
        let prefix = operators.split_once('(').map_or("", |(p, _)| p);
        let global_scope = !find_site_matches(prefix).is_empty();
        if !global_scope && branches.iter().any(|b| find_site_matches(b).is_empty()) {
            return Vec::new();
        }
    }

    matches
        .into_iter()
        .map(|(excluded, scope)| SiteScope {
            excluded,
            scope: scope.trim_matches(|c| c == '"' || c == '\'').to_string(),
        })
        .collect()
}

/// Check whether `url` satisfies all positive/negative `site:` constraints
/// (`quality.matches_site_constraints`).
pub fn matches_site_constraints(url: &str, scopes: &[SiteScope]) -> bool {
    if scopes.is_empty() {
        return true;
    }
    let Ok(target) = pyurl::urlsplit(url, "") else {
        return false;
    };
    let host_raw = pyurl::hostname(&target.netloc).unwrap_or_default();
    let host = chars::lower(&host_raw);
    let host = host.trim_end_matches('.');

    let mut positive = Vec::new();
    let mut negative = Vec::new();

    for scope_item in scopes {
        let with_scheme = if scope_item.scope.contains("://") {
            scope_item.scope.clone()
        } else {
            format!("https://{}", scope_item.scope)
        };
        let Ok(parsed) = pyurl::urlsplit(&with_scheme, "") else {
            return false;
        };
        let dom_raw = pyurl::hostname(&parsed.netloc).unwrap_or_default();
        let domain = chars::lower(&dom_raw);
        let domain = domain.trim_end_matches('.');
        if domain.is_empty() {
            continue;
        }
        let mut matched = host == domain || host.ends_with(&format!(".{domain}"));
        let path = parsed.path.trim_end_matches('/');
        if !path.is_empty() {
            matched =
                matched && (target.path == path || target.path.starts_with(&format!("{path}/")));
        }
        if scope_item.excluded {
            negative.push(matched);
        } else {
            positive.push(matched);
        }
    }

    !negative.iter().any(|&b| b) && (positive.is_empty() || positive.iter().any(|&b| b))
}

// ═══════════════════════════════════════════════════════
//  Web operators, script families & Bing market
// ═══════════════════════════════════════════════════════

const NATIVE_BLOCKED_OPERATORS: &[&str] = &[
    "site:",
    "filetype:",
    "ext:",
    "inurl:",
    "allinurl:",
    "intitle:",
    "allintitle:",
    "intext:",
    "allintext:",
    "before:",
    "after:",
    "cache:",
    "related:",
    "source:",
];

/// True when `query` contains a Web search operator that native site search
/// engines cannot enforce (`engine_selection.select_engines`).
pub fn has_web_operators(query: &str) -> bool {
    let cs: Vec<char> = query.chars().collect();
    for i in 0..cs.len() {
        if i > 0 && pyre::is_word(cs[i - 1]) {
            continue;
        }
        for op in NATIVE_BLOCKED_OPERATORS {
            if pyre::starts_with_ci(&cs, i, op) {
                return true;
            }
        }
    }
    false
}

/// True when `query` contains at least two CJK unified ideographs
/// (`vertical/registry.py::_is_cjk_query`).
pub fn is_cjk_query(query: &str) -> bool {
    query
        .chars()
        .filter(|&ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
        .count()
        >= 2
}

/// Script families present in `text` (`quality._script_families`), sorted.
pub fn script_families(text: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    for ch in text.chars() {
        if ch.is_ascii_alphabetic() {
            set.insert("latin");
        } else if matches!(ch, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}') {
            set.insert("han");
        } else if matches!(ch, '\u{3040}'..='\u{309f}' | '\u{30a0}'..='\u{30ff}') {
            set.insert("kana");
        } else if ('\u{ac00}'..='\u{d7af}').contains(&ch) {
            set.insert("hangul");
        } else if ('\u{0400}'..='\u{052f}').contains(&ch) {
            set.insert("cyrillic");
        } else if ('\u{0600}'..='\u{06ff}').contains(&ch) {
            set.insert("arabic");
        } else if ('\u{0900}'..='\u{097f}').contains(&ch) {
            set.insert("devanagari");
        }
    }
    set.into_iter().map(str::to_string).collect()
}

/// Characters that are conventional in Traditional Chinese but rare in
/// Simplified Chinese or Japanese. Script, not the UI language, decides which
/// Bing market can actually read the query.
fn traditional_chinese_markers(query: &str) -> usize {
    query
        .chars()
        .filter(|ch| "號帶氣廣臺灣這說對麼樣".contains(*ch))
        .count()
}

fn simplified_chinese_markers(query: &str) -> usize {
    query
        .chars()
        .filter(|ch| "号带气广这说对么样".contains(*ch))
        .count()
}

fn is_kana(ch: char) -> bool {
    matches!(ch, '\u{3040}'..='\u{30ff}')
}

/// Map a user UI language code or query script to Bing `(mkt, setlang)`
/// (`engines/bing.py::_market_for_query`).
///
/// The query script wins over a generic `zh` UI language: a Traditional
/// Chinese query sent to Bing's `zh-CN` market is frequently answered with an
/// unrelated SERP, while the same query works in `zh-HK`. Text with kana is
/// Japanese even when the UI language says `zh`.
pub fn bing_market_for_query(query: &str, language: &str) -> (&'static str, &'static str) {
    let traditional = traditional_chinese_markers(query);
    let simplified = simplified_chinese_markers(query);
    let has_kana = query.chars().any(is_kana);
    let code = language.trim().to_ascii_lowercase().replace('_', "-");
    if !code.is_empty() {
        let base = code.split('-').next().unwrap_or("");
        match base {
            "zh" => {
                return if traditional > simplified {
                    ("zh-HK", "zh-hant")
                } else {
                    ("zh-CN", "zh-hans")
                };
            }
            "en" => return ("en-US", "en"),
            "ja" => return ("ja-JP", "ja"),
            "ko" => return ("ko-KR", "ko"),
            "fr" => return ("fr-FR", "fr"),
            "de" => return ("de-DE", "de"),
            "ru" => return ("ru-RU", "ru"),
            _ => {}
        }
    }
    let cjk = query
        .chars()
        .filter(|&ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
        .count();
    let letters = query.chars().filter(|&ch| chars::is_alpha(ch)).count();
    if has_kana {
        ("ja-JP", "ja")
    } else if cjk > 0 && (letters == 0 || (cjk as f64) / (letters as f64) >= 0.2) {
        if traditional > simplified {
            ("zh-HK", "zh-hant")
        } else {
            ("zh-CN", "zh-hans")
        }
    } else {
        ("en-US", "en")
    }
}

/// Build the `Accept-Language` header matching a selected Bing market
/// (`engines/bing.py::_accept_language`).
pub fn bing_accept_language(mkt: &str, setlang: &str) -> String {
    let mut parts = vec![mkt.to_string()];
    if !setlang.is_empty() && setlang != mkt {
        parts.push(format!("{setlang};q=0.9"));
    }
    parts.push("en;q=0.8".to_string());
    parts.join(", ")
}

// ═══════════════════════════════════════════════════════
//  arXiv query sanitization & builder (`vertical/arxiv.py`)
// ═══════════════════════════════════════════════════════

fn is_arxiv_unsafe(c: char) -> bool {
    matches!(
        c,
        '*' | '('
            | ')'
            | '['
            | ']'
            | '{'
            | '}'
            | '"'
            | '\''
            | '`'
            | ','
            | ';'
            | ':'
            | '!'
            | '?'
            | '/'
            | '\\'
            | '|'
            | '<'
            | '>'
            | '+'
            | '='
            | '~'
            | '^'
            | '$'
            | '#'
            | '@'
            | '&'
    )
}

/// Remove arXiv query-parser-breaking characters and return clean tokens
/// (`vertical/arxiv.py::sanitize_terms`).
pub fn arxiv_sanitize_terms(terms: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for term in terms {
        let cleaned: String = term
            .chars()
            .map(|c| if is_arxiv_unsafe(c) { ' ' } else { c })
            .collect();
        for word in pyre::split_whitespace(&cleaned) {
            if !word.is_empty() {
                out.push(word.to_string());
            }
        }
    }
    out
}

/// Build an arXiv `search_query` string and mode (`fielded` | `domain` | `terms` | `empty`)
/// (`vertical/arxiv.py::build_query`).
pub fn arxiv_build_query(
    identity_terms: &[String],
    domain_terms: &[String],
    field: &str,
) -> (String, &'static str) {
    let ident = arxiv_sanitize_terms(identity_terms);
    let dom = arxiv_sanitize_terms(domain_terms).join(" ");
    if !ident.is_empty() && !dom.is_empty() {
        let legs = ident
            .iter()
            .map(|t| format!("{field}:{t}"))
            .collect::<Vec<_>>()
            .join(" OR ");
        return (format!("({legs}) AND all:\"{dom}\""), "fielded");
    }
    if !dom.is_empty() {
        return (format!("all:\"{dom}\""), "domain");
    }
    if !ident.is_empty() {
        return (format!("all:{}", ident.join(" ")), "terms");
    }
    (String::new(), "empty")
}

// ═══════════════════════════════════════════════════════
//  Travel cues (`vertical/travel_slots.py`)
// ═══════════════════════════════════════════════════════

const FLIGHT_STRONG: &[&str] = &["机票", "航班", "flight", "flights", "airfare", "airline"];
const HOTEL_STRONG: &[&str] = &[
    "酒店",
    "住宿",
    "宾馆",
    "民宿",
    "客栈",
    "hotel",
    "hotels",
    "accommodation",
    "lodging",
];

fn is_cjk_ideograph(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

/// True when `q` asks about flights (`travel_slots.looks_like_flight`).
pub fn looks_like_flight(q: &str) -> bool {
    let low = chars::lower(q);
    if FLIGHT_STRONG.iter().any(|c| low.contains(c)) {
        return true;
    }
    // `[\u4e00-\u9fff]{2,}\s*飞\s*[\u4e00-\u9fff]{2,}`
    let cs: Vec<char> = q.chars().collect();
    for (i, &c) in cs.iter().enumerate() {
        if c != '飞' {
            continue;
        }
        let mut left = i;
        while left > 0 && chars::is_space(cs[left - 1]) {
            left -= 1;
        }
        let mut left_cjk = 0;
        let mut k = left;
        while k > 0 && is_cjk_ideograph(cs[k - 1]) {
            left_cjk += 1;
            k -= 1;
        }
        let mut right = i + 1;
        while right < cs.len() && chars::is_space(cs[right]) {
            right += 1;
        }
        let mut right_cjk = 0;
        let mut m = right;
        while m < cs.len() && is_cjk_ideograph(cs[m]) {
            right_cjk += 1;
            m += 1;
        }
        if left_cjk >= 2 && right_cjk >= 2 {
            return true;
        }
    }
    false
}

/// True when `q` asks about hotels / accommodation (`travel_slots.looks_like_hotel`).
pub fn looks_like_hotel(q: &str) -> bool {
    let low = chars::lower(q);
    if HOTEL_STRONG.iter().any(|c| low.contains(c)) {
        return true;
    }
    // `住\s*\d+\s*晚`
    let cs: Vec<char> = q.chars().collect();
    for (i, &c) in cs.iter().enumerate() {
        if c == '住' {
            let mut j = i + 1;
            while j < cs.len() && chars::is_space(cs[j]) {
                j += 1;
            }
            let d_start = j;
            while j < cs.len() && pyre::is_decimal(cs[j]) {
                j += 1;
            }
            if j > d_start {
                while j < cs.len() && chars::is_space(cs[j]) {
                    j += 1;
                }
                if j < cs.len() && cs[j] == '晚' {
                    return true;
                }
            }
        }
    }
    // `\bstay\b.*\bnights?\b` (re.I, single-line: `.` does not match `\n`)
    for line in q.split('\n') {
        let lcs: Vec<char> = line.chars().collect();
        let mut stay_end = None;
        for i in 0..lcs.len() {
            if pyre::word_boundary(&lcs, i)
                && pyre::starts_with_ci(&lcs, i, "stay")
                && pyre::word_boundary(&lcs, i + 4)
            {
                stay_end = Some(i + 4);
                break;
            }
        }
        if let Some(after_stay) = stay_end {
            for j in after_stay..lcs.len() {
                if pyre::word_boundary(&lcs, j) && pyre::starts_with_ci(&lcs, j, "night") {
                    let end = if lcs.get(j + 5).is_some_and(|&c| pyre::letter_ci(c, 's')) {
                        j + 6
                    } else {
                        j + 5
                    };
                    if pyre::word_boundary(&lcs, end) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

// ═══════════════════════════════════════════════════════
//  Vertical intent detection chain (`vertical/registry.py`)
// ═══════════════════════════════════════════════════════

/// Strip trailing sentence punctuation from a DOI (`vertical/doi.py::strip_doi`).
pub fn strip_doi(doi: &str) -> &str {
    doi.trim_end_matches(['.', ',', ';', ':', ')', '>', ']', '\'', '"'])
}

fn detect_cve(q: &str) -> Option<VerticalIntent> {
    // `(CVE-\d{4}-\d{4,7})` (re.I)
    let cs: Vec<char> = q.chars().collect();
    for i in 0..cs.len() {
        if !pyre::starts_with_ci(&cs, i, "cve-") {
            continue;
        }
        let d1_start = i + 4;
        if d1_start + 5 > cs.len() {
            continue;
        }
        if !cs[d1_start..d1_start + 4]
            .iter()
            .all(|&c| pyre::is_decimal(c))
        {
            continue;
        }
        if cs[d1_start + 4] != '-' {
            continue;
        }
        let d2_start = d1_start + 5;
        let mut d2_end = d2_start;
        while d2_end < cs.len() && d2_end - d2_start < 7 && pyre::is_decimal(cs[d2_end]) {
            d2_end += 1;
        }
        if d2_end - d2_start >= 4 {
            let matched: String = cs[i..d2_end].iter().collect();
            return Some(VerticalIntent {
                kind: "cve".into(),
                domain: "security".into(),
                identifier: matched.to_uppercase(),
                params: Vec::new(),
            });
        }
    }
    None
}

fn detect_doi(q: &str) -> Option<VerticalIntent> {
    // `(?:doi[:\s]+)?(10\.\d{4,}/\S+)` (re.I)
    let cs: Vec<char> = q.chars().collect();
    for i in 0..cs.len() {
        if cs.get(i) != Some(&'1') || cs.get(i + 1) != Some(&'0') || cs.get(i + 2) != Some(&'.') {
            continue;
        }
        let mut j = i + 3;
        while j < cs.len() && pyre::is_decimal(cs[j]) {
            j += 1;
        }
        if j - (i + 3) < 4 || cs.get(j) != Some(&'/') {
            continue;
        }
        let mut end = j + 1;
        while end < cs.len() && !chars::is_space(cs[end]) {
            end += 1;
        }
        if end > j + 1 {
            let raw: String = cs[i..end].iter().collect();
            return Some(VerticalIntent {
                kind: "doi".into(),
                domain: "academic".into(),
                identifier: strip_doi(&raw).to_string(),
                params: Vec::new(),
            });
        }
    }
    None
}

fn match_modern_arxiv_at(cs: &[char], pos: usize) -> Option<String> {
    if pos + 9 > cs.len() {
        return None;
    }
    if !cs[pos..pos + 4].iter().all(|&c| pyre::is_decimal(c)) || cs[pos + 4] != '.' {
        return None;
    }
    let mut j = pos + 5;
    while j < cs.len() && j - (pos + 5) < 5 && pyre::is_decimal(cs[j]) {
        j += 1;
    }
    if j - (pos + 5) < 4 {
        return None;
    }
    let mut end = j;
    if cs.get(end).is_some_and(|&c| pyre::letter_ci(c, 'v')) {
        let mut v = end + 1;
        while v < cs.len() && pyre::is_decimal(cs[v]) {
            v += 1;
        }
        if v > end + 1 {
            end = v;
        }
    }
    Some(cs[pos..end].iter().collect())
}

fn match_legacy_arxiv_at(cs: &[char], pos: usize) -> Option<String> {
    // `[a-z-]+(?:\.[A-Z]{2})?/\d{7}(?:v\d+)?` (re.I)
    let mut j = pos;
    while j < cs.len() && (cs[j].is_ascii_alphabetic() || cs[j] == '-') {
        j += 1;
    }
    if j == pos {
        return None;
    }
    if cs.get(j) == Some(&'.')
        && cs.get(j + 1).is_some_and(|c| c.is_ascii_alphabetic())
        && cs.get(j + 2).is_some_and(|c| c.is_ascii_alphabetic())
    {
        j += 3;
    }
    if cs.get(j) != Some(&'/') {
        return None;
    }
    let d_start = j + 1;
    if d_start + 7 > cs.len()
        || !cs[d_start..d_start + 7]
            .iter()
            .all(|&c| pyre::is_decimal(c))
    {
        return None;
    }
    let mut end = d_start + 7;
    if cs.get(end).is_some_and(|&c| pyre::letter_ci(c, 'v')) {
        let mut v = end + 1;
        while v < cs.len() && pyre::is_decimal(cs[v]) {
            v += 1;
        }
        if v > end + 1 {
            end = v;
        }
    }
    Some(cs[pos..end].iter().collect())
}

fn detect_arxiv(q: &str) -> Option<VerticalIntent> {
    let cs: Vec<char> = q.chars().collect();
    // 1. Modern: `(?:^|arxiv[:\s]+)(\d{4}\.\d{4,5}(?:v\d+)?)`
    if let Some(id) = match_modern_arxiv_at(&cs, 0) {
        return Some(VerticalIntent {
            kind: "arxiv".into(),
            domain: "academic".into(),
            identifier: id,
            params: Vec::new(),
        });
    }
    for i in 0..cs.len() {
        if pyre::starts_with_ci(&cs, i, "arxiv") {
            let mut j = i + 5;
            while j < cs.len() && (cs[j] == ':' || chars::is_space(cs[j])) {
                j += 1;
            }
            if j > i + 5 {
                if let Some(id) = match_modern_arxiv_at(&cs, j) {
                    return Some(VerticalIntent {
                        kind: "arxiv".into(),
                        domain: "academic".into(),
                        identifier: id,
                        params: Vec::new(),
                    });
                }
            }
        }
    }
    // 2. Legacy: `(?:^|arxiv[:\s]+)([a-z-]+(?:\.[A-Z]{2})?/\d{7}(?:v\d+)?)`
    if let Some(id) = match_legacy_arxiv_at(&cs, 0) {
        return Some(VerticalIntent {
            kind: "arxiv".into(),
            domain: "academic".into(),
            identifier: id,
            params: Vec::new(),
        });
    }
    for i in 0..cs.len() {
        if pyre::starts_with_ci(&cs, i, "arxiv") {
            let mut j = i + 5;
            while j < cs.len() && (cs[j] == ':' || chars::is_space(cs[j])) {
                j += 1;
            }
            if j > i + 5 {
                if let Some(id) = match_legacy_arxiv_at(&cs, j) {
                    return Some(VerticalIntent {
                        kind: "arxiv".into(),
                        domain: "academic".into(),
                        identifier: id,
                        params: Vec::new(),
                    });
                }
            }
        }
    }
    None
}

fn detect_pypi(q: &str) -> Option<VerticalIntent> {
    // `^(?:pypi[:\s]+|pip\s+install\s+)([a-zA-Z][a-zA-Z0-9._-]*)` (re.I)
    let cs: Vec<char> = q.chars().collect();
    let rest_idx = if pyre::starts_with_ci(&cs, 0, "pypi") {
        let mut j = 4;
        while j < cs.len() && (cs[j] == ':' || chars::is_space(cs[j])) {
            j += 1;
        }
        if j > 4 {
            Some(j)
        } else {
            None
        }
    } else if pyre::starts_with_ci(&cs, 0, "pip") {
        let mut j = 3;
        while j < cs.len() && chars::is_space(cs[j]) {
            j += 1;
        }
        if j > 3 && pyre::starts_with_ci(&cs, j, "install") {
            let k_start = j + 7;
            let mut k = k_start;
            while k < cs.len() && chars::is_space(cs[k]) {
                k += 1;
            }
            if k > k_start {
                Some(k)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    }?;
    let first = *cs.get(rest_idx)?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let mut end = rest_idx + 1;
    while end < cs.len() && (cs[end].is_ascii_alphanumeric() || matches!(cs[end], '.' | '_' | '-'))
    {
        end += 1;
    }
    let pkg: String = cs[rest_idx..end].iter().collect();
    Some(VerticalIntent {
        kind: "pypi".into(),
        domain: "code".into(),
        identifier: pkg.to_ascii_lowercase(),
        params: Vec::new(),
    })
}

fn detect_npm(q: &str) -> Option<VerticalIntent> {
    // `^(?:npm[:\s]+(?:install\s+|i\s+|info\s+)?|npx\s+)([a-zA-Z@][a-zA-Z0-9._@/-]*)` (re.I)
    let cs: Vec<char> = q.chars().collect();
    let rest_idx = if pyre::starts_with_ci(&cs, 0, "npx") {
        let mut j = 3;
        while j < cs.len() && chars::is_space(cs[j]) {
            j += 1;
        }
        if j > 3 {
            Some(j)
        } else {
            None
        }
    } else if pyre::starts_with_ci(&cs, 0, "npm") {
        let mut j = 3;
        while j < cs.len() && (cs[j] == ':' || chars::is_space(cs[j])) {
            j += 1;
        }
        if j == 3 {
            None
        } else {
            // Optional `install\s+|i\s+|info\s+`
            let mut after = j;
            for sub in ["install", "info", "i"] {
                if pyre::starts_with_ci(&cs, j, sub) {
                    let mut k = j + sub.len();
                    while k < cs.len() && chars::is_space(cs[k]) {
                        k += 1;
                    }
                    if k > j + sub.len() {
                        after = k;
                        break;
                    }
                }
            }
            Some(after)
        }
    } else {
        None
    }?;

    let first = *cs.get(rest_idx)?;
    if !(first.is_ascii_alphabetic() || first == '@') {
        return None;
    }
    let mut end = rest_idx + 1;
    while end < cs.len()
        && (cs[end].is_ascii_alphanumeric() || matches!(cs[end], '.' | '_' | '@' | '/' | '-'))
    {
        end += 1;
    }
    let pkg: String = cs[rest_idx..end].iter().collect();
    Some(VerticalIntent {
        kind: "npm".into(),
        domain: "code".into(),
        identifier: pkg,
        params: Vec::new(),
    })
}

const GITHUB_FILE_EXTS: &[&str] = &[
    ".py", ".js", ".ts", ".go", ".rs", ".rb", ".java", ".c", ".h", ".txt", ".md", ".yml", ".yaml",
    ".toml", ".cfg", ".sh", ".css", ".html",
];

fn detect_github(q: &str) -> Option<VerticalIntent> {
    let cs: Vec<char> = q.chars().collect();
    // 1. `^(?:github[:\s]+|gh[:\s]+)([a-zA-Z0-9_.-]+/[a-zA-Z0-9_.-]+)`
    let explicit_start = if pyre::starts_with_ci(&cs, 0, "github") {
        let mut j = 6;
        while j < cs.len() && (cs[j] == ':' || chars::is_space(cs[j])) {
            j += 1;
        }
        if j > 6 {
            Some(j)
        } else {
            None
        }
    } else if pyre::starts_with_ci(&cs, 0, "gh") {
        let mut j = 2;
        while j < cs.len() && (cs[j] == ':' || chars::is_space(cs[j])) {
            j += 1;
        }
        if j > 2 {
            Some(j)
        } else {
            None
        }
    } else {
        None
    };
    if let Some(start) = explicit_start {
        let is_seg = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
        let mut s1 = start;
        while s1 < cs.len() && is_seg(cs[s1]) {
            s1 += 1;
        }
        if s1 > start && cs.get(s1) == Some(&'/') {
            let mut s2 = s1 + 1;
            while s2 < cs.len() && is_seg(cs[s2]) {
                s2 += 1;
            }
            if s2 > s1 + 1 {
                let ident: String = cs[start..s2].iter().collect();
                return Some(VerticalIntent {
                    kind: "github".into(),
                    domain: "code".into(),
                    identifier: ident,
                    params: Vec::new(),
                });
            }
        }
    }

    // 2. `^(?:crates?|cargo)[:\s]+([a-zA-Z0-9_-]+)$`
    let crate_start = if pyre::starts_with_ci(&cs, 0, "crates") {
        let mut j = 6;
        while j < cs.len() && (cs[j] == ':' || chars::is_space(cs[j])) {
            j += 1;
        }
        if j > 6 {
            Some(j)
        } else {
            None
        }
    } else if pyre::starts_with_ci(&cs, 0, "crate") || pyre::starts_with_ci(&cs, 0, "cargo") {
        let mut j = 5;
        while j < cs.len() && (cs[j] == ':' || chars::is_space(cs[j])) {
            j += 1;
        }
        if j > 5 {
            Some(j)
        } else {
            None
        }
    } else {
        None
    };
    if let Some(start) = crate_start {
        if start < cs.len()
            && cs[start..]
                .iter()
                .all(|&c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            let ident: String = cs[start..].iter().collect();
            return Some(VerticalIntent {
                kind: "github".into(),
                domain: "code".into(),
                identifier: ident,
                params: vec![("registry".into(), "crates".into())],
            });
        }
    }

    // 3. Bare `^([a-zA-Z][a-zA-Z0-9_-]+)/([a-zA-Z][a-zA-Z0-9_.-]+)$` excluding file exts
    if let Some((owner, repo)) = q.split_once('/') {
        if !repo.contains('/') {
            let owner_ok = !owner.is_empty()
                && owner.as_bytes()[0].is_ascii_alphabetic()
                && owner
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            let repo_ok = !repo.is_empty()
                && repo.as_bytes()[0].is_ascii_alphabetic()
                && repo
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
            if owner_ok && repo_ok && !GITHUB_FILE_EXTS.iter().any(|ext| repo.ends_with(ext)) {
                return Some(VerticalIntent {
                    kind: "github".into(),
                    domain: "code".into(),
                    identifier: q.to_string(),
                    params: Vec::new(),
                });
            }
        }
    }
    None
}

fn detect_ip(q: &str) -> Option<VerticalIntent> {
    if q.parse::<IpAddr>().is_ok() {
        return Some(VerticalIntent {
            kind: "ip".into(),
            domain: "network".into(),
            identifier: q.to_string(),
            params: Vec::new(),
        });
    }
    None
}

const HF_STOPWORDS: &[&str] = &[
    "hf", "daily", "trending", "hot", "latest", "recent", "weekly", "monthly", "this", "past",
    "week", "month", "day", "days", "paper", "papers", "on", "about", "for", "the", "in", "ai",
    "ml", "research",
];

fn has_word_seq_ci(words: &[String], seq: &[&str]) -> bool {
    if seq.is_empty() || words.len() < seq.len() {
        return false;
    }
    words
        .windows(seq.len())
        .any(|w| w.iter().zip(seq.iter()).all(|(a, b)| a == b))
}

fn detect_hf_papers(q: &str) -> Option<VerticalIntent> {
    // Check trigger:
    // `\b(?:hugging\s*face|hf)\s+(?:daily\s+)?papers?\b`
    // `|\b(?:daily|trending|hot|latest|recent)\s+(?:ai\s+|ml\s+|research\s+)?papers?\b`
    let cs: Vec<char> = q.chars().collect();
    let lower_words: Vec<String> = {
        let mut out = Vec::new();
        let mut i = 0;
        while i < cs.len() {
            if pyre::is_word(cs[i]) {
                let start = i;
                while i < cs.len() && pyre::is_word(cs[i]) {
                    i += 1;
                }
                let tok: String = cs[start..i].iter().collect();
                out.push(chars::lower(&tok));
            } else {
                i += 1;
            }
        }
        out
    };

    let triggered = {
        let mut hit = false;
        for w in 0..lower_words.len() {
            let is_paper = |idx: usize| {
                lower_words
                    .get(idx)
                    .is_some_and(|s| s == "paper" || s == "papers")
            };
            if (lower_words[w] == "hf" || lower_words[w] == "huggingface")
                && (is_paper(w + 1)
                    || (lower_words.get(w + 1).is_some_and(|s| s == "daily") && is_paper(w + 2)))
            {
                hit = true;
                break;
            }
            if lower_words[w] == "hugging"
                && lower_words.get(w + 1).is_some_and(|s| s == "face")
                && (is_paper(w + 2)
                    || (lower_words.get(w + 2).is_some_and(|s| s == "daily") && is_paper(w + 3)))
            {
                hit = true;
                break;
            }
            if matches!(
                lower_words[w].as_str(),
                "daily" | "trending" | "hot" | "latest" | "recent"
            ) && (is_paper(w + 1)
                || (lower_words
                    .get(w + 1)
                    .is_some_and(|s| matches!(s.as_str(), "ai" | "ml" | "research"))
                    && is_paper(w + 2)))
            {
                hit = true;
                break;
            }
        }
        hit
    };
    if !triggered {
        return None;
    }

    let period = if lower_words.iter().any(|w| w == "week" || w == "weekly")
        || has_word_seq_ci(&lower_words, &["past", "7", "day"])
        || has_word_seq_ci(&lower_words, &["past", "7", "days"])
    {
        "week"
    } else if lower_words.iter().any(|w| w == "month" || w == "monthly")
        || has_word_seq_ci(&lower_words, &["past", "30", "day"])
        || has_word_seq_ci(&lower_words, &["past", "30", "days"])
    {
        "month"
    } else {
        "day"
    };

    // Strip stopwords from `q` (preserving punctuation/casing on surviving text like `_STOPWORDS_RE.sub(' ', q)`).
    let mut cleaned = String::with_capacity(q.len());
    let mut i = 0;
    while i < cs.len() {
        // Check `hugging\s*face` first
        if pyre::word_boundary(&cs, i) && pyre::starts_with_ci(&cs, i, "hugging") {
            let mut j = i + 7;
            while j < cs.len() && chars::is_space(cs[j]) {
                j += 1;
            }
            if pyre::starts_with_ci(&cs, j, "face") && pyre::word_boundary(&cs, j + 4) {
                cleaned.push(' ');
                i = j + 4;
                continue;
            }
        }
        if pyre::is_word(cs[i]) {
            let start = i;
            while i < cs.len() && pyre::is_word(cs[i]) {
                i += 1;
            }
            let tok: String = cs[start..i].iter().collect();
            let low = chars::lower(&tok);
            let all_digits = tok.chars().all(pyre::is_decimal);
            if all_digits || HF_STOPWORDS.contains(&low.as_str()) {
                cleaned.push(' ');
            } else {
                cleaned.push_str(&tok);
            }
        } else {
            cleaned.push(cs[i]);
            i += 1;
        }
    }
    let topic = pyre::split_whitespace(&cleaned)
        .collect::<Vec<_>>()
        .join(" ");

    Some(VerticalIntent {
        kind: "hf_papers".into(),
        domain: "academic".into(),
        identifier: topic,
        params: vec![("period".into(), period.into())],
    })
}

fn detect_semantic_scholar(q: &str) -> Option<VerticalIntent> {
    // Pattern 1: `\b(?:papers?|works?|research|studies)\s+(?:that\s+)?(related\s+to|similar\s+to|citing|that\s+cite|building\s+on)\s+(.+)`
    // Pattern 2: `\b(?:what|which\s+papers?)\s+(cite[sd]?)\s+(.+)`
    let cs: Vec<char> = q.chars().collect();
    let skip_ws = |mut idx: usize| -> usize {
        while idx < cs.len() && chars::is_space(cs[idx]) {
            idx += 1;
        }
        idx
    };
    let match_word = |idx: usize, word: &str| -> Option<usize> {
        if pyre::word_boundary(&cs, idx)
            && pyre::starts_with_ci(&cs, idx, word)
            && pyre::word_boundary(&cs, idx + word.len())
        {
            Some(idx + word.len())
        } else {
            None
        }
    };

    for i in 0..cs.len() {
        // Pattern 1
        let head_end = ["papers", "paper", "works", "work", "research", "studies"]
            .iter()
            .find_map(|w| match_word(i, w));
        if let Some(he) = head_end {
            let mut pos = skip_ws(he);
            if pos > he {
                if let Some(after_that) = match_word(pos, "that") {
                    let ws_after = skip_ws(after_that);
                    // Only consume optional `that ` if followed by non-`cite` verb,
                    // because `that cite` is itself one of the verbs.
                    let is_that_cite = match_word(ws_after, "cite").is_some();
                    if !is_that_cite && ws_after > after_that {
                        pos = ws_after;
                    }
                }
                let verb_hit = if let Some(a) = match_word(pos, "related") {
                    let b = skip_ws(a);
                    (b > a)
                        .then(|| match_word(b, "to").map(|end| ("related", end)))
                        .flatten()
                } else if let Some(a) = match_word(pos, "similar") {
                    let b = skip_ws(a);
                    (b > a)
                        .then(|| match_word(b, "to").map(|end| ("related", end)))
                        .flatten()
                } else if let Some(end) = match_word(pos, "citing") {
                    // Matches Python `semantic_scholar.py`: `'cite' in verb` is False for `"citing"`.
                    Some(("related", end))
                } else if let Some(a) = match_word(pos, "that") {
                    let b = skip_ws(a);
                    (b > a)
                        .then(|| match_word(b, "cite").map(|end| ("citations", end)))
                        .flatten()
                } else if let Some(a) = match_word(pos, "building") {
                    let b = skip_ws(a);
                    (b > a)
                        .then(|| match_word(b, "on").map(|end| ("related", end)))
                        .flatten()
                } else {
                    None
                };
                if let Some((mode, vend)) = verb_hit {
                    let t_start = skip_ws(vend);
                    if t_start > vend && t_start < cs.len() {
                        // Single-line `.+` stops at `\n`
                        let mut t_end = t_start;
                        while t_end < cs.len() && cs[t_end] != '\n' {
                            t_end += 1;
                        }
                        let raw: String = cs[t_start..t_end].iter().collect();
                        let target = raw
                            .trim()
                            .trim_end_matches(['?', '.', '!'])
                            .trim()
                            .to_string();
                        if target.chars().count() >= 3 {
                            return Some(VerticalIntent {
                                kind: "semantic_scholar".into(),
                                domain: "academic".into(),
                                identifier: target,
                                params: vec![("mode".into(), mode.into())],
                            });
                        }
                    }
                }
            }
        }
    }

    // Pattern 2: `\b(?:what|which\s+papers?)\s+(cite[sd]?)\s+(.+)`
    for i in 0..cs.len() {
        let head_end = if let Some(e) = match_word(i, "what") {
            Some(e)
        } else if let Some(e) = match_word(i, "which") {
            let p = skip_ws(e);
            if p > e {
                match_word(p, "papers").or_else(|| match_word(p, "paper"))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(he) = head_end {
            let pos = skip_ws(he);
            if pos > he {
                let verb_end = match_word(pos, "cites")
                    .or_else(|| match_word(pos, "cited"))
                    .or_else(|| match_word(pos, "cite"));
                if let Some(ve) = verb_end {
                    let t_start = skip_ws(ve);
                    if t_start > ve && t_start < cs.len() {
                        let mut t_end = t_start;
                        while t_end < cs.len() && cs[t_end] != '\n' {
                            t_end += 1;
                        }
                        let raw: String = cs[t_start..t_end].iter().collect();
                        let target = raw
                            .trim()
                            .trim_end_matches(['?', '.', '!'])
                            .trim()
                            .to_string();
                        if target.chars().count() >= 3 {
                            return Some(VerticalIntent {
                                kind: "semantic_scholar".into(),
                                domain: "academic".into(),
                                identifier: target,
                                params: vec![("mode".into(), "citations".into())],
                            });
                        }
                    }
                }
            }
        }
    }
    None
}

const TICKER_BLOCKLIST: &[&str] = &[
    "AM", "AN", "AS", "AT", "BE", "BY", "DO", "GO", "IF", "IN", "IS", "IT", "ME", "MY", "NO", "OF",
    "OK", "ON", "OR", "SO", "TO", "UP", "US", "WE", "ALL", "AND", "ANY", "ARE", "ASK", "BAD",
    "BIG", "BUT", "BUY", "CAN", "DID", "END", "FAR", "FEW", "FOR", "GET", "GOD", "GOT", "HAD",
    "HAS", "HER", "HIM", "HIS", "HOT", "HOW", "ITS", "LET", "MAY", "MEN", "NEW", "NOR", "NOT",
    "NOW", "OFF", "OLD", "ONE", "OUR", "OUT", "OWN", "PUT", "RAN", "RUN", "SAD", "SAY", "SET",
    "SHE", "THE", "TOO", "TRY", "TWO", "USE", "WAY", "WHO", "WHY", "WON", "YET", "YOU", "API",
    "APP", "CPU", "CSS", "DNS", "GPU", "GUI", "URL", "USB", "HTML", "HTTP", "HTTPS", "JSON",
    "REST", "SQL", "SSH", "SSL", "TCP", "TLS", "NULL", "VOID", "YAML", "TODO", "WIFI", "RGBA",
    "SMTP", "IMAP", "CRUD", "GREP", "BASH", "CURL", "WGET", "MAKE", "DIFF", "EXEC", "EVAL", "ENUM",
    "BOOL", "CHAR", "SELF", "INIT", "MAIN", "TEST", "SPEC", "MOCK", "STUB", "SEED", "HASH", "TREE",
    "NODE", "LIST", "PUSH", "PULL", "READ", "SEND", "LOAD", "SAVE", "COPY", "SORT", "EDIT", "FILE",
    "CODE", "TEXT", "PAGE", "LINK", "PATH", "PIPE", "LOCK", "LOOP", "REPO", "TASK", "ITEM", "MENU",
    "CHAT", "MAIL", "TOOL", "RATE", "SIZE", "DATA", "TYPE", "ROLE", "GAME", "SITE", "RISK", "BILL",
    "DEAL", "LOSS", "CARE", "WALL", "PLAN", "TEAM", "TERM", "FOOD", "HALF", "CITY", "ROAD", "TRUE",
    "WORD", "BODY", "AREA", "BOOK", "HEAD", "IDEA", "LINE", "FORM", "FACE", "CASE", "NAME", "FACT",
    "SIDE", "PART", "HIGH", "HAND", "MANY", "SOME", "EVEN", "ALSO", "BACK", "LONG", "LAST", "MUCH",
    "JUST", "NEXT", "EACH", "SAME", "DONE", "PLAY", "NEED", "SHOW", "SEEM", "WANT", "LIVE", "MOVE",
    "TURN", "KEEP", "LOOK", "CALL", "TELL", "GIVE", "FIND", "COME", "TAKE", "KNOW", "YEAR", "TIME",
    "LIFE", "WORK", "GOOD", "BEST", "FREE", "STOP", "HOME", "HELP", "LOVE", "WHAT", "THAT", "THIS",
    "WILL", "FROM", "THEM", "THEN", "THAN", "WITH", "YOUR", "BEEN", "HAVE", "WERE", "DOES", "THEY",
    "SAID", "VERY", "WHEN", "ONLY", "OVER", "LIKE", "INTO", "MOST", "MORE",
];

fn is_ascii_upper_ticker(s: &str, min_len: usize, max_len: usize) -> bool {
    let n = s.len();
    n >= min_len && n <= max_len && s.bytes().all(|b| b.is_ascii_uppercase())
}

fn is_ascii_alpha_ticker(s: &str, min_len: usize, max_len: usize) -> bool {
    let n = s.len();
    n >= min_len && n <= max_len && s.bytes().all(|b| b.is_ascii_alphabetic())
}

fn detect_stock(q: &str) -> Option<VerticalIntent> {
    // 1. `^\$([A-Z]{1,5})$`
    if let Some(rest) = q.strip_prefix('$') {
        if is_ascii_upper_ticker(rest, 1, 5) {
            return Some(VerticalIntent {
                kind: "stock".into(),
                domain: "finance".into(),
                identifier: rest.to_string(),
                params: Vec::new(),
            });
        }
    }
    // 2. `^(?:stock|ticker|price|quote|shares?)[:\s]+([A-Z]{1,5})$` (re.I)
    let cs: Vec<char> = q.chars().collect();
    for prefix in ["shares", "share", "stock", "ticker", "price", "quote"] {
        if pyre::starts_with_ci(&cs, 0, prefix) {
            let mut j = prefix.len();
            while j < cs.len() && (cs[j] == ':' || chars::is_space(cs[j])) {
                j += 1;
            }
            if j > prefix.len() {
                let rest: String = cs[j..].iter().collect();
                if is_ascii_alpha_ticker(&rest, 1, 5) {
                    return Some(VerticalIntent {
                        kind: "stock".into(),
                        domain: "finance".into(),
                        identifier: rest.to_ascii_uppercase(),
                        params: Vec::new(),
                    });
                }
            }
        }
    }
    // 3. `^([A-Z]{1,5})\s+(?:stock|price|quote|chart|shares?)$` (re.I)
    let toks: Vec<&str> = pyre::split_whitespace(q).collect();
    if toks.len() == 2 && is_ascii_alpha_ticker(toks[0], 1, 5) {
        let second = toks[1].to_ascii_lowercase();
        if matches!(
            second.as_str(),
            "stock" | "price" | "quote" | "chart" | "share" | "shares"
        ) {
            return Some(VerticalIntent {
                kind: "stock".into(),
                domain: "finance".into(),
                identifier: toks[0].to_ascii_uppercase(),
                params: Vec::new(),
            });
        }
    }
    // 4. Plain 2-5 uppercase ASCII chars not in blocklist.
    if is_ascii_upper_ticker(q, 2, 5) && !TICKER_BLOCKLIST.contains(&q) {
        return Some(VerticalIntent {
            kind: "stock".into(),
            domain: "finance".into(),
            identifier: q.to_string(),
            params: Vec::new(),
        });
    }
    None
}

/// Detect a single named vertical type on `query` without calling other detectors.
pub fn detect_vertical_by_type(kind: &str, query: &str) -> Option<VerticalIntent> {
    match kind {
        "cve" => detect_cve(query),
        "doi" => detect_doi(query),
        "arxiv" => detect_arxiv(query),
        "pypi" => detect_pypi(query),
        "npm" => detect_npm(query),
        "github" => detect_github(query),
        "ip" => detect_ip(query),
        "hf_papers" => detect_hf_papers(query),
        "semantic_scholar" => detect_semantic_scholar(query),
        "stock" => detect_stock(query),
        _ => None,
    }
}

/// Ordered vertical intent detection chain (`vertical/registry.py::detect_vertical_intent`),
/// excluding clock-dependent travel date slot resolution (reported separately via
/// `looks_like_flight` / `looks_like_hotel`).
pub fn detect_vertical_intent(query: &str) -> Option<VerticalIntent> {
    let q = pyre::strip(query);
    if q.is_empty() || q.chars().count() > 200 {
        return None;
    }
    detect_cve(q)
        .or_else(|| detect_doi(q))
        .or_else(|| detect_arxiv(q))
        .or_else(|| detect_pypi(q))
        .or_else(|| detect_npm(q))
        .or_else(|| detect_github(q))
        .or_else(|| detect_ip(q))
        .or_else(|| detect_hf_papers(q))
        .or_else(|| detect_semantic_scholar(q))
        .or_else(|| detect_stock(q))
}

/// Explicit domain fan-out planner (`vertical/registry.py::_DOMAIN_PLANNERS`).
pub fn plan_domain_subtypes(domain: &str, query: &str) -> Vec<VerticalPlan> {
    match domain {
        "academic" => {
            // Check bare modern arXiv ID `\b(\d{4}\.\d{4,5}(?:v\d+)?)\b`
            let cs: Vec<char> = query.chars().collect();
            for i in 0..cs.len() {
                if pyre::word_boundary(&cs, i) {
                    if let Some(id) = match_modern_arxiv_at(&cs, i) {
                        if pyre::word_boundary(&cs, i + id.chars().count()) {
                            return vec![
                                VerticalPlan {
                                    kind: "arxiv".into(),
                                    identifier: id.clone(),
                                    params: Vec::new(),
                                },
                                VerticalPlan {
                                    kind: "semantic_scholar".into(),
                                    identifier: id,
                                    params: vec![("mode".into(), "citations".into())],
                                },
                            ];
                        }
                    }
                }
            }
            if let Some(doi) = detect_doi(query) {
                return vec![VerticalPlan {
                    kind: "doi".into(),
                    identifier: doi.identifier,
                    params: Vec::new(),
                }];
            }
            let mut plans = Vec::new();
            if let Some(ss) = detect_semantic_scholar(query) {
                plans.push(VerticalPlan {
                    kind: ss.kind,
                    identifier: ss.identifier,
                    params: ss.params,
                });
            }
            if let Some(hf) = detect_hf_papers(query) {
                plans.push(VerticalPlan {
                    kind: hf.kind,
                    identifier: hf.identifier,
                    params: hf.params,
                });
            }
            if plans.is_empty() {
                plans.push(VerticalPlan {
                    kind: "hf_papers".into(),
                    identifier: query.to_string(),
                    params: vec![("period".into(), "day".into())],
                });
                plans.push(VerticalPlan {
                    kind: "semantic_scholar".into(),
                    identifier: query.to_string(),
                    params: vec![("mode".into(), "related".into())],
                });
            }
            plans
        }
        "code" => {
            let q = pyre::strip(query);
            if let Some(hit) = detect_pypi(q)
                .or_else(|| detect_npm(q))
                .or_else(|| detect_github(q))
            {
                return vec![VerticalPlan {
                    kind: hit.kind,
                    identifier: hit.identifier,
                    params: hit.params,
                }];
            }
            if !q.contains(' ') && !q.contains('/') {
                return vec![
                    VerticalPlan {
                        kind: "pypi".into(),
                        identifier: q.to_string(),
                        params: Vec::new(),
                    },
                    VerticalPlan {
                        kind: "npm".into(),
                        identifier: q.to_string(),
                        params: Vec::new(),
                    },
                    VerticalPlan {
                        kind: "github".into(),
                        identifier: q.to_string(),
                        params: vec![("registry".into(), "crates".into())],
                    },
                ];
            }
            vec![VerticalPlan {
                kind: "github".into(),
                identifier: q.to_string(),
                params: vec![("mode".into(), "search".into())],
            }]
        }
        "travel" => {
            let mut wants_flight = looks_like_flight(query);
            let mut wants_hotel = looks_like_hotel(query);
            if !wants_flight && !wants_hotel {
                wants_flight = true;
                wants_hotel = true;
            }
            let mut plans = Vec::new();
            if wants_flight {
                plans.push(VerticalPlan {
                    kind: "flight".into(),
                    identifier: query.to_string(),
                    params: Vec::new(),
                });
            }
            if wants_hotel {
                plans.push(VerticalPlan {
                    kind: "hotel".into(),
                    identifier: query.to_string(),
                    params: Vec::new(),
                });
            }
            plans
        }
        "news" => vec![VerticalPlan {
            kind: "news".into(),
            identifier: query.to_string(),
            params: Vec::new(),
        }],
        "reference" => vec![VerticalPlan {
            kind: "wikipedia".into(),
            identifier: query.to_string(),
            params: Vec::new(),
        }],
        "finance" => vec![VerticalPlan {
            kind: "stock".into(),
            identifier: query.to_string(),
            params: Vec::new(),
        }],
        "security" => vec![VerticalPlan {
            kind: "cve".into(),
            identifier: query.to_string(),
            params: Vec::new(),
        }],
        "network" => vec![VerticalPlan {
            kind: "ip".into(),
            identifier: query.to_string(),
            params: Vec::new(),
        }],
        _ => Vec::new(),
    }
}

/// Produce a full pure-Rust query plan for routing, validation, and retrieval.
pub fn plan_query(query: &str, language: &str) -> QueryPlan {
    let trimmed = pyre::strip(query).to_string();
    let subject = query_subject(&trimmed);
    let mut terms: Vec<String> = subject_terms(&trimmed).into_iter().collect();
    terms.sort();
    let scopes = site_scopes(&trimmed);
    let web_ops = has_web_operators(&trimmed);
    let exceeds = trimmed.chars().count() > MAX_QUERY_CHARS;
    let cjk = is_cjk_query(&trimmed);
    let scripts = script_families(&subject);
    let (mkt, setlang) = bing_market_for_query(&trimmed, language);
    let intent = detect_vertical_intent(&trimmed);
    let flight_cue = looks_like_flight(&trimmed);
    let hotel_cue = looks_like_hotel(&trimmed);

    let inferred_category = if let Some(ref v) = intent {
        v.domain.clone()
    } else if flight_cue || hotel_cue {
        "travel".to_string()
    } else {
        "general".to_string()
    };

    QueryPlan {
        raw_query: query.to_string(),
        trimmed_query: trimmed,
        subject,
        subject_terms: terms,
        site_scopes: scopes,
        has_web_operators: web_ops,
        exceeds_max_chars: exceeds,
        is_cjk: cjk,
        script_families: scripts,
        bing_market: mkt.to_string(),
        bing_setlang: setlang.to_string(),
        vertical_intent: intent,
        travel_flight_cue: flight_cue,
        travel_hotel_cue: hotel_cue,
        inferred_category,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_scopes_handle_quotes_exclusions_and_ambiguous_or() {
        let s = site_scopes("rust site:docs.rs -site:crates.io/old \"site:ignored.com\"");
        assert_eq!(
            s,
            vec![
                SiteScope {
                    excluded: false,
                    scope: "docs.rs".into()
                },
                SiteScope {
                    excluded: true,
                    scope: "crates.io/old".into()
                },
            ]
        );
        assert!(matches_site_constraints("https://docs.rs/tokio/latest", &s));
        assert!(!matches_site_constraints("https://crates.io/old/pkg", &s));
        assert!(!matches_site_constraints("https://example.com/", &s));

        // Ambiguous branch-local OR returns empty scopes (engine-owned)
        assert!(site_scopes("site:docs.rs rust OR python").is_empty());
        // Both OR branches scoped -> union allowed
        let both = site_scopes("site:docs.rs OR site:rust-lang.org");
        assert_eq!(both.len(), 2);
        assert!(matches_site_constraints(
            "https://www.rust-lang.org/",
            &both
        ));
    }

    #[test]
    fn detects_vertical_intents_in_priority_order() {
        assert_eq!(
            detect_vertical_intent("CVE-2021-44228").unwrap().kind,
            "cve"
        );
        assert_eq!(
            detect_vertical_intent("see 10.1038/s41586-023-06221-2.")
                .unwrap()
                .identifier,
            "10.1038/s41586-023-06221-2"
        );
        assert_eq!(
            detect_vertical_intent("arxiv:2301.07041v2")
                .unwrap()
                .identifier,
            "2301.07041v2"
        );
        assert_eq!(
            detect_vertical_intent("hep-th/9901001").unwrap().kind,
            "arxiv"
        );
        assert_eq!(
            detect_vertical_intent("pip install Requests")
                .unwrap()
                .identifier,
            "requests"
        );
        assert_eq!(
            detect_vertical_intent("npm:express").unwrap().identifier,
            "express"
        );
        assert_eq!(
            detect_vertical_intent("crates:tokio").unwrap().params,
            vec![("registry".into(), "crates".into())]
        );
        assert_eq!(
            detect_vertical_intent("torvalds/linux").unwrap().kind,
            "github"
        );
        assert!(detect_vertical_intent("src/main.py").is_none());
        assert_eq!(detect_vertical_intent("8.8.8.8").unwrap().kind, "ip");
        assert_eq!(
            detect_vertical_intent("2606:4700:4700::1111").unwrap().kind,
            "ip"
        );
        assert!(detect_vertical_intent("999.999.999.999").is_none());

        let hf = detect_vertical_intent("hf daily papers on kv cache this week").unwrap();
        assert_eq!(hf.kind, "hf_papers");
        assert_eq!(hf.identifier, "kv cache");
        assert_eq!(hf.params, vec![("period".into(), "week".into())]);

        let ss = detect_vertical_intent("papers that cite Attention Is All You Need?").unwrap();
        assert_eq!(ss.kind, "semantic_scholar");
        assert_eq!(ss.identifier, "Attention Is All You Need");
        assert_eq!(ss.params, vec![("mode".into(), "citations".into())]);
        let ss_citing = detect_vertical_intent("papers citing Attention Is All You Need?").unwrap();
        assert_eq!(ss_citing.params, vec![("mode".into(), "related".into())]);

        assert_eq!(detect_vertical_intent("$AAPL").unwrap().identifier, "AAPL");
        assert!(detect_vertical_intent("API").is_none());
        assert!(detect_vertical_intent(&"x".repeat(205)).is_none());
    }

    #[test]
    fn arxiv_query_builder_and_domain_planners() {
        let (q, mode) = arxiv_build_query(
            &["predictive*".into(), "delta?".into()],
            &["KV cache".into()],
            "ti",
        );
        assert_eq!(q, "(ti:predictive OR ti:delta) AND all:\"KV cache\"");
        assert_eq!(mode, "fielded");

        let acad = plan_domain_subtypes("academic", "2301.07041");
        assert_eq!(acad.len(), 2);
        assert_eq!(acad[0].kind, "arxiv");
        assert_eq!(acad[1].kind, "semantic_scholar");

        let code_pkg = plan_domain_subtypes("code", "tokio");
        assert_eq!(code_pkg.len(), 3);
        let code_free = plan_domain_subtypes("code", "async runtime rust");
        assert_eq!(code_free.len(), 1);
        assert_eq!(code_free[0].kind, "github");
    }

    #[test]
    fn bing_market_and_web_operators() {
        assert_eq!(bing_market_for_query("rust async", ""), ("en-US", "en"));
        assert_eq!(
            bing_market_for_query("大模型推理框架", ""),
            ("zh-CN", "zh-hans")
        );
        assert_eq!(
            bing_market_for_query("香港天文台 一號 八號 熱帶氣旋警告 信號 方向", ""),
            ("zh-HK", "zh-hant")
        );
        assert_eq!(
            bing_market_for_query("香港天文台 一號 八號 熱帶氣旋警告 信號 方向", "zh-CN"),
            ("zh-HK", "zh-hant")
        );
        assert_eq!(bing_market_for_query("rust", "ja"), ("ja-JP", "ja"));
        assert_eq!(bing_market_for_query("東京の天気", ""), ("ja-JP", "ja"));
        assert_eq!(
            bing_accept_language("zh-CN", "zh-hans"),
            "zh-CN, zh-hans;q=0.9, en;q=0.8"
        );
        assert!(has_web_operators("rust site:docs.rs"));
        assert!(!has_web_operators("rust website:docs.rs"));
    }
}
