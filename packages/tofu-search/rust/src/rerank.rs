//! Port of the pure helpers inside `search/rerank.py`.
//!
//! BM25 scoring lives in `bm25.rs`; priors, RRF fusion, logging and the final
//! result-list assembly stay in Python. These kernels own the text
//! representation (`_build_doc_text`, `build_scoring_texts`), the domain key
//! and the entity/domain diversity selection. They operate on already-sorted
//! `scored` rows: scores and URLs indexed like the Python tuples, returning
//! ranks into that list so the caller can map back to result dicts.
//!
//! `diversify_by_entity` reports `Deferred` when a positively scored URL has a
//! non-ASCII host: Python's `host_brand_labels` encodes it with the IDNA 2003
//! codec, which `authority.rs` does not reproduce. The caller keeps the Python
//! oracle for that pool.

use std::collections::HashSet;

use rustc_hash::FxHashMap as HashMap;

use crate::{authority, chars, passages, pyurl};

/// `rerank._MAX_RERANK_CHARS`: bound on the rankable representation.
const MAX_RERANK_CHARS: i64 = 8_000;
/// `passages.select_relevant_passages` defaults used by `_build_doc_text`.
const PASSAGE_CHUNK_CHARS: i64 = 1_200;

/// `str.strip()`.
fn strip(text: &str) -> &str {
    let start = text
        .char_indices()
        .find(|&(_, c)| !chars::is_space(c))
        .map_or(text.len(), |(i, _)| i);
    let end = text
        .char_indices()
        .rev()
        .find(|&(_, c)| !chars::is_space(c))
        .map_or(start, |(i, c)| i + c.len_utf8());
    &text[start..end]
}

fn stripped(value: Option<&str>) -> &str {
    strip(value.unwrap_or(""))
}

/// The metadata block plus query-focused body evidence.
fn evidence_text(full: &str, title: &str, snippet: &str, query: &str) -> String {
    let mut metadata = String::new();
    for _ in 0..3 {
        metadata.push_str(title);
        metadata.push('\n');
    }
    metadata.push_str(snippet);
    metadata.push('\n');
    metadata.push_str(snippet);
    let metadata: String = metadata.chars().take(2_000).collect();
    let max_chars = MAX_RERANK_CHARS - metadata.chars().count() as i64 - 1;
    let evidence = passages::select_relevant_passages(
        full,
        query,
        max_chars,
        PASSAGE_CHUNK_CHARS,
        false,
        false,
    );
    format!("{metadata}\n{evidence}")
}

/// `rerank._build_doc_text`.
pub fn build_doc_text(
    full_content: Option<&str>,
    title: Option<&str>,
    snippet: Option<&str>,
    query: &str,
) -> String {
    let full = stripped(full_content);
    let title = stripped(title);
    let snippet = stripped(snippet);
    if !full.is_empty() {
        evidence_text(full, title, snippet, query)
    } else if !title.is_empty() {
        format!("{title} {snippet}")
    } else {
        snippet.to_owned()
    }
}

/// `rerank.build_scoring_texts`; each row is `(full_content, title, snippet)`
/// with `full_content` already reduced to `None` when the Python code's `row.get`
/// was falsy.
pub fn build_scoring_texts(
    query: &str,
    rows: &[(Option<String>, Option<String>, Option<String>)],
) -> Vec<String> {
    rows.iter()
        .map(|(full, title, snippet)| {
            if let Some(full) = full.as_deref() {
                build_doc_text(Some(full), title.as_deref(), snippet.as_deref(), query)
            } else {
                let title = stripped(title.as_deref());
                let snippet = stripped(snippet.as_deref());
                format!("{title}\n{snippet}")
            }
        })
        .collect()
}

/// `rerank._domain_key`: registrable-domain approximation for diversification.
pub fn domain_key(url: &str) -> String {
    let Ok(split) = pyurl::urlsplit(url, "") else {
        return String::new();
    };
    let host = chars::lower(&pyurl::hostname(&split.netloc).unwrap_or_default());
    let labels: Vec<&str> = host.split('.').filter(|label| !label.is_empty()).collect();
    if labels.len() >= 3
        && ["co", "com", "org", "net", "gov", "edu", "ac"].contains(&labels[labels.len() - 2])
        && labels[labels.len() - 1].chars().count() == 2
    {
        return labels[labels.len() - 3..].join(".");
    }
    if labels.len() >= 2 {
        return labels[labels.len() - 2..].join(".");
    }
    host
}

/// One literal character under Python `re.IGNORECASE` for a `str` pattern.
fn site_char(c: char, expected: char) -> bool {
    match expected {
        's' => matches!(c, 's' | 'S' | '\u{017F}'),
        'i' => matches!(c, 'i' | 'I' | '\u{0130}' | '\u{0131}'),
        't' => matches!(c, 't' | 'T'),
        'e' => matches!(c, 'e' | 'E'),
        _ => c == expected,
    }
}

/// `re.search(r'(?i)(?:^|\s)site:', query or '')`.
pub fn site_constraint(query: &str) -> bool {
    let chars: Vec<char> = query.chars().collect();
    if chars.len() < 5 {
        return false;
    }
    for i in 0..=chars.len() - 5 {
        if (i == 0 || chars::is_space(chars[i - 1]))
            && site_char(chars[i], 's')
            && site_char(chars[i + 1], 'i')
            && site_char(chars[i + 2], 't')
            && site_char(chars[i + 3], 'e')
            && chars[i + 4] == ':'
        {
            return true;
        }
    }
    false
}

/// `rerank._diversify_by_domain` as ranks into `scores`/`urls`.
pub fn diversify_by_domain(
    query: &str,
    scores: &[f64],
    urls: &[String],
    top_k: i64,
    max_per_domain: i64,
) -> Vec<usize> {
    if site_constraint(query) {
        let keep = if top_k >= 0 {
            (top_k as usize).min(scores.len())
        } else {
            scores.len().saturating_sub(top_k.unsigned_abs() as usize)
        };
        return (0..keep).collect();
    }
    let mut chosen: Vec<usize> = Vec::new();
    let mut chosen_ids = vec![false; scores.len()];
    let mut counts: HashMap<String, i64> = HashMap::default();
    for (rank, &score) in scores.iter().enumerate() {
        if score <= 0.0 {
            continue;
        }
        let domain = domain_key(&urls[rank]);
        if !domain.is_empty() && counts.get(&domain).copied().unwrap_or(0) >= max_per_domain {
            continue;
        }
        chosen.push(rank);
        chosen_ids[rank] = true;
        if !domain.is_empty() {
            *counts.entry(domain).or_insert(0) += 1;
        }
        if chosen.len() as i64 >= top_k {
            return chosen;
        }
    }
    for (rank, chosen_flag) in chosen_ids.iter_mut().enumerate() {
        if !*chosen_flag {
            *chosen_flag = true;
            chosen.push(rank);
        }
        if chosen.len() as i64 >= top_k {
            break;
        }
    }
    chosen
}

/// Result of `diversify_by_entity`.
pub enum EntityOutcome {
    /// A non-ASCII host needs Python's IDNA codec; use the Python oracle.
    Deferred,
    /// Fewer than two named entities are present; use the plain global top-K.
    NoDiversify,
    /// Selected ranks into the caller's `scored` list, ascending.
    Ranks(Vec<usize>),
}

/// `rerank._diversify_by_entity`.
///
/// `present` insertion order follows the rank scan, so equal best scores
/// between entities first seen at different ranks keep that rank order. When a
/// tie is between entities first seen at the same rank, choosing either one
/// selects and covers that same rank, so the outcome is order-independent.
pub fn diversify_by_entity(
    query: &str,
    scores: &[f64],
    urls: &[String],
    top_k: i64,
) -> EntityOutcome {
    let entity_tokens = authority::brand_tokens(query);
    if entity_tokens.is_empty() {
        return EntityOutcome::NoDiversify;
    }

    let mut covered_at: Vec<Vec<String>> = Vec::with_capacity(scores.len());
    let mut present: Vec<(String, Vec<usize>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::default();
    for (rank, &score) in scores.iter().enumerate() {
        if score <= 0.0 {
            covered_at.push(Vec::new());
            continue;
        }
        let Some(labels) = authority::host_brand_labels(&urls[rank]) else {
            return EntityOutcome::Deferred;
        };
        let covered: Vec<String> = entity_tokens
            .iter()
            .filter(|token| labels.contains(*token))
            .cloned()
            .collect();
        for token in &covered {
            match index.get(token.as_str()) {
                Some(&entity) => present[entity].1.push(rank),
                None => {
                    index.insert(token.clone(), present.len());
                    present.push((token.clone(), vec![rank]));
                }
            }
        }
        covered_at.push(covered);
    }

    if present.len() < 2 {
        return EntityOutcome::NoDiversify;
    }

    // Stable ascending sort by the negative best score, like Python's key.
    let key = |entity: usize| -scores[present[entity].1[0]];
    let mut order: Vec<usize> = (0..present.len()).collect();
    for i in 1..order.len() {
        let mut j = i;
        while j > 0 && key(order[j]) < key(order[j - 1]) {
            order.swap(j - 1, j);
            j -= 1;
        }
    }

    let mut selected: Vec<usize> = Vec::new();
    let mut chosen = vec![false; scores.len()];
    let mut covered_entities: HashSet<&str> = HashSet::new();
    for &entity in &order {
        if selected.len() as i64 >= top_k {
            break;
        }
        let (token, ranks) = &present[entity];
        if covered_entities.contains(token.as_str()) {
            continue;
        }
        for &rank in ranks {
            if !chosen[rank] {
                selected.push(rank);
                chosen[rank] = true;
                for covered in &covered_at[rank] {
                    covered_entities.insert(covered.as_str());
                }
                break;
            }
        }
    }
    for (rank, chosen_flag) in chosen.iter_mut().enumerate() {
        if selected.len() as i64 >= top_k {
            break;
        }
        if !*chosen_flag {
            *chosen_flag = true;
            selected.push(rank);
        }
    }
    selected.sort_unstable();
    EntityOutcome::Ranks(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(items: &[(Option<&str>, Option<&str>, Option<&str>)]) -> Vec<String> {
        let rows: Vec<(Option<String>, Option<String>, Option<String>)> = items
            .iter()
            .map(|(full, title, snippet)| {
                (
                    full.map(str::to_owned),
                    title.map(str::to_owned),
                    snippet.map(str::to_owned),
                )
            })
            .collect();
        build_scoring_texts("rust", &rows)
    }

    #[test]
    fn scoring_texts_keep_metadata_newlines() {
        assert_eq!(
            rows(&[
                (Some("body rust"), Some(" title "), Some(" snippet ")),
                (None, Some("t"), None),
                (None, None, Some("s")),
            ])[1..],
            ["t\n".to_owned(), "\ns".to_owned()]
        );
        assert!(rows(&[(Some("rust body"), Some("t"), None)])[0].starts_with("t\nt\nt\n\n"));
    }

    #[test]
    fn domain_keys_follow_registrable_labels() {
        assert_eq!(
            domain_key("https://a.b.example.co.uk:8443/x"),
            "example.co.uk"
        );
        assert_eq!(domain_key("https://example.com./x"), "example.com");
        assert_eq!(domain_key("https://BÜCHER.de/x"), "bücher.de");
        assert_eq!(domain_key("https://1.2.3.4/x"), "3.4");
        assert_eq!(domain_key("not a url"), "");
        assert_eq!(domain_key("http://[::1/x"), "");
    }

    #[test]
    fn site_constraint_matches_python_ignorecase_literals() {
        // `re.IGNORECASE` folds: s/ſ, i/İ/ı, t/T, e/E; `^` or `\s` precedes.
        for query in ["site:x", "SITE:x", " x\tsite:y", "ſite:x", " ſİte:x"] {
            assert!(site_constraint(query), "{query:?}");
        }
        for query in ["inurl:site:x", "ſite :x", "\u{130}site:x", "", "site"] {
            assert!(!site_constraint(query), "{query:?}");
        }
    }

    #[test]
    fn domain_diversification_caps_and_fills() {
        let urls: Vec<String> = [
            "https://a.com/1",
            "https://a.com/2",
            "https://a.com/3",
            "https://b.com/1",
        ]
        .iter()
        .map(|u| u.to_string())
        .collect();
        assert_eq!(
            diversify_by_domain("q", &[3.0, 2.0, 1.0, 0.5], &urls, 3, 2),
            [0, 1, 3]
        );
        // Only one host: fill the remaining slots in score order.
        assert_eq!(
            diversify_by_domain("q", &[3.0, 2.0, 1.0], &urls[..3], 3, 1),
            [0, 1, 2]
        );
        assert_eq!(
            diversify_by_domain("q site:x", &[3.0, 2.0, 1.0], &urls, 2, 1),
            [0, 1]
        );
    }

    #[test]
    fn entity_diversification_covers_named_hosts() {
        let urls: Vec<String> = [
            "https://blog.cloudflare.com/a",
            "https://blog.cloudflare.com/b",
            "https://www.fastly.com/a",
            "https://aws.amazon.com/a",
        ]
        .iter()
        .map(|u| u.to_string())
        .collect();
        let scores = [4.0, 3.0, 1.0, 2.0];
        let EntityOutcome::Ranks(ranks) =
            diversify_by_entity("cloudflare fastly", &scores, &urls, 2)
        else {
            panic!("expected a selection");
        };
        assert_eq!(ranks, [0, 2]);
        assert!(matches!(
            diversify_by_entity("cloudflare", &scores, &urls, 2),
            EntityOutcome::NoDiversify
        ));
        let unicode = [String::from("https://bücher.de/a")];
        assert!(matches!(
            diversify_by_entity("bücher", &[1.0], &unicode, 1),
            EntityOutcome::Deferred
        ));
    }
}
