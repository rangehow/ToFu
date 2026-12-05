//! Coverage-driven evidence dossiers for web search results.
//!
//! Search ranking answers "which documents mention the query". A research
//! answer also needs to know *which part of the question is supported by which
//! exact passage*, and which parts remain unread. This module turns extracted
//! page text into:
//!
//! - query facets (quoted phrases, distinctive identifiers and subject terms);
//! - exact supporting passages with character offsets into the extracted text;
//! - per-facet coverage, explicit gaps and conservative value conflicts;
//! - independent-host corroboration when the output budget allows it.
//!
//! It is pure lexical logic. It makes no network or model call and does not
//! claim that a passage is true or that a missing passage disproves a fact.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::chars;
use crate::lexical;
use crate::pyurl;
use crate::quality::query_identifiers;

const LINKS_HEADER: &str = "\n--- Page Links ---";
const HEADER_RESERVE_CHARS: usize = 900;
const MAX_QUOTE_CHARS: usize = 700;
const MIN_QUOTE_CHARS: usize = 4;

/// Why a facet exists. Quoted phrases and identifiers are stronger evidence
/// anchors than ordinary subject terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FacetKind {
    Quoted,
    Identifier,
    Term,
}

/// One part of the information need checked against extracted passages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facet {
    pub label: String,
    pub kind: FacetKind,
    /// Tokenized terms that support this facet in ordinary text.
    pub terms: Vec<String>,
}

/// One page that was offered to the dossier. `text` is the extracted readable
/// text; `None` with a nonempty `failure` records an unreadable source.
#[derive(Debug, Clone, Default)]
pub struct EvidencePage {
    pub url: String,
    pub title: String,
    pub published: String,
    pub text: Option<String>,
    pub failure: String,
    /// Parent page for a followed source link (one-hop deepening).
    pub via: Option<String>,
    /// Where the text came from: search, deep link, archive, browser or an
    /// Internet Archive snapshot.
    pub source: String,
    /// Snapshot timestamp when this passage came from an archive.
    pub archived: String,
}

/// One exact passage with its provenance and source-text offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceUnit {
    pub url: String,
    pub title: String,
    pub published: String,
    pub quote: String,
    /// Character offsets into `EvidencePage::text`, excluding the Page Links
    /// inventory. The quote is exactly `text[start..end]`.
    pub start: usize,
    pub end: usize,
    pub facets: Vec<String>,
    pub via: Option<String>,
    pub source: String,
    pub archived: String,
}

/// Different values observed for one facet. This is a warning to verify, not a
/// judgment about which source is correct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueConflict {
    pub facet: String,
    pub values: Vec<String>,
    pub sources: Vec<String>,
}

/// The result of coverage analysis over the pages read for one query.
#[derive(Debug, Clone, Default)]
pub struct Dossier {
    pub query: String,
    pub facets: Vec<Facet>,
    pub units: Vec<EvidenceUnit>,
    /// `(facet label, supporting passage count)` for every facet.
    pub coverage: Vec<(String, usize)>,
    /// Facets with no exact supporting passage in the pages read.
    pub gaps: Vec<String>,
    pub conflicts: Vec<ValueConflict>,
    pub pages_read: usize,
    pub pages_failed: Vec<(String, String)>,
    pub hosts: usize,
}

/// Extract the facets of a question without calling a model.
///
/// Order is stable: quoted phrases, then distinctive identifiers, then the
/// remaining subject terms. Duplicate terms already covered by a phrase or
/// identifier are not repeated as independent facets.
pub fn build_facets(query: &str) -> Vec<Facet> {
    let mut facets: Vec<Facet> = Vec::new();
    let mut used_terms: HashSet<String> = HashSet::new();
    let mut used_labels: HashSet<String> = HashSet::new();

    for phrase in quoted_phrases(query) {
        let label = chars::strip(&phrase.chars().collect::<Vec<_>>())
            .iter()
            .collect::<String>();
        if label.chars().count() < 2 || !used_labels.insert(chars::lower(&label)) {
            continue;
        }
        let terms = ordered_terms(&label);
        if terms.is_empty() {
            continue;
        }
        for term in &terms {
            used_terms.insert(term.clone());
        }
        facets.push(Facet {
            label,
            kind: FacetKind::Quoted,
            terms,
        });
    }

    for identifier in query_identifiers(query)
        .into_iter()
        .chain(numeric_identifiers(query))
    {
        let label = identifier.trim().to_string();
        let key = chars::lower(&label);
        if label.is_empty() || !used_labels.insert(key) {
            continue;
        }
        let mut terms = ordered_terms(&label);
        if terms.is_empty() {
            terms.push(chars::lower(&label));
        }
        for term in &terms {
            used_terms.insert(term.clone());
        }
        facets.push(Facet {
            label,
            kind: FacetKind::Identifier,
            terms,
        });
    }

    for term in ordered_terms(&lexical::query_subject(query)) {
        if used_terms.contains(&term) || !used_labels.insert(term.clone()) {
            continue;
        }
        used_terms.insert(term.clone());
        facets.push(Facet {
            label: term.clone(),
            kind: FacetKind::Term,
            terms: vec![term],
        });
    }

    facets
}

fn quoted_phrases(query: &str) -> Vec<String> {
    let cs: Vec<char> = query.chars().collect();
    let mut out = Vec::new();
    let mut index = 0;
    while index < cs.len() {
        let close = match cs[index] {
            '"' => Some('"'),
            '“' => Some('”'),
            _ => None,
        };
        let Some(close) = close else {
            index += 1;
            continue;
        };
        let Some(offset) = cs[index + 1..].iter().position(|&c| c == close) else {
            index += 1;
            continue;
        };
        let phrase: String = cs[index + 1..index + 1 + offset].iter().collect();
        if phrase.trim().chars().count() >= 2 {
            out.push(phrase);
        }
        index += offset + 2;
    }
    out
}

/// Version, article, regulation and date identifiers such as `2.5.8`,
/// `39/2015`, `2023-2854` or `2025-09-12`. These are often the most
/// discriminating part of a question even when the general identifier
/// classifier treats them as ordinary numbers.
fn numeric_identifiers(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in query.split_whitespace() {
        let token = raw.trim_matches(|c: char| {
            !c.is_ascii_alphanumeric() && !matches!(c, '.' | '/' | '-') && c != '_'
        });
        if token.chars().count() < 3 || !token.chars().any(|c| c.is_ascii_digit()) {
            continue;
        }
        let dotted = token.split('.').count() >= 2
            && token
                .split('.')
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
        let slashed = token.split_once('/').is_some_and(|(left, right)| {
            !left.is_empty()
                && !right.is_empty()
                && left.chars().all(|c| c.is_ascii_digit())
                && right.chars().all(|c| c.is_ascii_digit())
        });
        let dashed = token.split_once('-').is_some_and(|(left, right)| {
            left.chars().all(|c| c.is_ascii_digit())
                && right.chars().all(|c| c.is_ascii_digit())
                && left.chars().count() >= 2
                && right.chars().count() >= 2
        });
        if (dotted || slashed || dashed) && !out.iter().any(|seen| seen == token) {
            out.push(token.to_string());
        }
    }
    out
}

fn ordered_terms(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    lexical::tokenize(text)
        .into_iter()
        .filter(|term| seen.insert(term.clone()))
        .collect()
}

/// Build a dossier from already extracted pages. `max_chars` bounds the
/// passages selected for the dossier; formatting overhead is reserved.
pub fn build_dossier(query: &str, pages: &[EvidencePage], max_chars: usize) -> Dossier {
    let facets = build_facets(query);
    let mut dossier = Dossier {
        query: query.to_string(),
        coverage: facets.iter().map(|f| (f.label.clone(), 0)).collect(),
        facets,
        ..Dossier::default()
    };
    if dossier.facets.is_empty() {
        dossier.pages_read = pages.iter().filter(|p| p.text.is_some()).count();
        dossier.pages_failed = failed_pages(pages);
        return dossier;
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    for page in pages {
        match page.text.as_deref() {
            Some(text) if !text.trim().is_empty() => {
                dossier.pages_read += 1;
                collect_candidates(page, text, &dossier.facets, &mut candidates);
            }
            _ => {}
        }
    }
    dossier.pages_failed = failed_pages(pages);

    let budget = max_chars.saturating_sub(HEADER_RESERVE_CHARS);
    let selected = select_units(&candidates, dossier.facets.len(), budget);
    let mut used_hosts: BTreeSet<String> = BTreeSet::new();
    for index in selected {
        let candidate = &candidates[index];
        used_hosts.insert(candidate.host.clone());
        dossier.units.push(candidate.unit.clone());
    }
    dossier.hosts = used_hosts.len();

    let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
    for candidate in &candidates {
        if !dossier.units.iter().any(|u| u == &candidate.unit) {
            continue;
        }
        for &facet in &candidate.facets {
            *counts.entry(facet).or_default() += 1;
        }
    }
    dossier.coverage = dossier
        .facets
        .iter()
        .enumerate()
        .map(|(index, facet)| {
            (
                facet.label.clone(),
                counts.get(&index).copied().unwrap_or(0),
            )
        })
        .collect();
    dossier.gaps = dossier
        .coverage
        .iter()
        .filter(|(_, count)| *count == 0)
        .map(|(label, _)| label.clone())
        .collect();
    dossier.conflicts = find_conflicts(&candidates, &dossier.units, &dossier.facets);
    dossier
}

fn failed_pages(pages: &[EvidencePage]) -> Vec<(String, String)> {
    pages
        .iter()
        .filter(|page| page.text.is_none())
        .map(|page| {
            let reason = if page.failure.is_empty() {
                "unreadable".to_string()
            } else {
                page.failure.clone()
            };
            (page.url.clone(), reason)
        })
        .collect()
}

#[derive(Debug, Clone)]
struct Candidate {
    unit: EvidenceUnit,
    facets: Vec<usize>,
    host: String,
    /// Number of facet-term occurrences in the passage; a tie-breaker only.
    density: usize,
    position: usize,
}

fn collect_candidates(page: &EvidencePage, text: &str, facets: &[Facet], out: &mut Vec<Candidate>) {
    let host = host_of(&page.url);
    let mut seen_blocks: HashSet<String> = HashSet::new();
    let mut position = 0;
    for block in text_blocks(text) {
        if block.text.trim_start().starts_with('#') {
            continue;
        }
        let key = chars::lower(&chars::collapse_whitespace(
            &block.text.chars().collect::<Vec<_>>(),
        ));
        if key.is_empty() || !seen_blocks.insert(key) {
            continue;
        }
        let block_terms: HashSet<String> = lexical::tokenize(&block.text).into_iter().collect();
        let block_match = lexical::matching_text(&block.text);
        let mut matches: Vec<usize> = Vec::new();
        let mut density = 0;
        for (index, facet) in facets.iter().enumerate() {
            if facet_supports(facet, &block_match, &block_terms) {
                matches.push(index);
                density += facet
                    .terms
                    .iter()
                    .filter(|term| block_terms.contains(*term))
                    .count();
            }
        }
        if matches.is_empty() {
            position += 1;
            continue;
        }
        let quote = block.text.trim().to_string();
        if quote.chars().count() < MIN_QUOTE_CHARS {
            position += 1;
            continue;
        }
        out.push(Candidate {
            unit: EvidenceUnit {
                url: page.url.clone(),
                title: page.title.clone(),
                published: page.published.clone(),
                quote,
                start: block.start,
                end: block.end,
                facets: matches
                    .iter()
                    .map(|&index| facets[index].label.clone())
                    .collect(),
                via: page.via.clone(),
                source: page.source.clone(),
                archived: page.archived.clone(),
            },
            facets: matches,
            host: host.clone(),
            density,
            position,
        });
        position += 1;
    }
}

fn facet_supports(facet: &Facet, block_match: &str, block_terms: &HashSet<String>) -> bool {
    match facet.kind {
        FacetKind::Term => facet.terms.iter().all(|term| block_terms.contains(term)),
        FacetKind::Quoted => {
            let label = lexical::matching_text(&facet.label);
            !label.is_empty() && block_match.contains(&label)
        }
        FacetKind::Identifier => {
            let label = lexical::matching_text(&facet.label);
            (!label.is_empty() && block_match.contains(&label))
                || facet.terms.iter().all(|term| block_terms.contains(term))
        }
    }
}

/// Greedy set cover over facets, then one corroborating passage from each
/// additional host while the passage budget remains. Independent sources get a
/// place only after the facet coverage is complete.
fn select_units(candidates: &[Candidate], facet_count: usize, budget: usize) -> Vec<usize> {
    let mut selected: Vec<usize> = Vec::new();
    let mut uncovered: BTreeSet<usize> = (0..facet_count).collect();
    let mut spent = 0usize;

    while !uncovered.is_empty() {
        let best = candidates
            .iter()
            .enumerate()
            .filter(|(index, _)| !selected.contains(index))
            .filter_map(|(index, candidate)| {
                let new_coverage = candidate
                    .facets
                    .iter()
                    .filter(|facet| uncovered.contains(facet))
                    .count();
                if new_coverage == 0 {
                    return None;
                }
                let cost = passage_cost(candidate);
                if spent + cost > budget {
                    return None;
                }
                Some((index, new_coverage, candidate.density, candidate.position))
            })
            .max_by_key(|&(_, coverage, density, position)| {
                (coverage, density, usize::MAX - position)
            });
        let Some((index, _, _, _)) = best else {
            break;
        };
        let candidate = &candidates[index];
        selected.push(index);
        spent += passage_cost(candidate);
        for facet in &candidate.facets {
            uncovered.remove(facet);
        }
    }

    let mut used_hosts: BTreeSet<String> = selected
        .iter()
        .map(|&index| candidates[index].host.clone())
        .collect();
    loop {
        let best = candidates
            .iter()
            .enumerate()
            .filter(|(index, candidate)| {
                !selected.contains(index)
                    && !candidate.facets.is_empty()
                    && !used_hosts.contains(&candidate.host)
            })
            .filter_map(|(index, candidate)| {
                let cost = passage_cost(candidate);
                if spent + cost > budget {
                    return None;
                }
                Some((
                    index,
                    candidate.facets.len(),
                    candidate.density,
                    candidate.position,
                ))
            })
            .max_by_key(|&(_, facets, density, position)| (facets, density, usize::MAX - position));
        let Some((index, _, _, _)) = best else {
            break;
        };
        let candidate = &candidates[index];
        selected.push(index);
        spent += passage_cost(candidate);
        used_hosts.insert(candidate.host.clone());
    }

    selected
}

fn passage_cost(candidate: &Candidate) -> usize {
    candidate.unit.quote.chars().count() + 160
}

fn find_conflicts(
    candidates: &[Candidate],
    units: &[EvidenceUnit],
    facets: &[Facet],
) -> Vec<ValueConflict> {
    let mut by_value_set: BTreeMap<(Vec<String>, Vec<String>), ValueConflict> = BTreeMap::new();
    for (index, facet) in facets.iter().enumerate() {
        let supporting: Vec<&Candidate> = candidates
            .iter()
            .filter(|candidate| {
                candidate.facets.contains(&index)
                    && units.iter().any(|unit| unit == &candidate.unit)
            })
            .collect();
        if supporting.len() < 2 {
            continue;
        }
        let mut values: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for candidate in &supporting {
            for year in years_in(&candidate.unit.quote) {
                values
                    .entry(year)
                    .or_default()
                    .insert(candidate.unit.url.clone());
            }
        }
        if values.len() < 2 {
            continue;
        }
        if supporting.iter().any(|candidate| {
            values
                .keys()
                .all(|year| candidate.unit.quote.contains(year))
        }) {
            continue;
        }
        let conflict = ValueConflict {
            facet: facet.label.clone(),
            values: values.keys().cloned().collect(),
            sources: values
                .values()
                .flat_map(|urls| urls.iter().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        };
        let key = (conflict.values.clone(), conflict.sources.clone());
        by_value_set
            .entry(key)
            .and_modify(|existing| {
                if conflict.facet.chars().count() > existing.facet.chars().count() {
                    existing.facet = conflict.facet.clone();
                }
            })
            .or_insert(conflict);
    }
    by_value_set.into_values().collect()
}

fn years_in(text: &str) -> Vec<String> {
    let digits: Vec<char> = text.chars().collect();
    let mut years = Vec::new();
    let mut index = 0;
    while index + 4 <= digits.len() {
        if digits[index..index + 4].iter().all(|c| c.is_ascii_digit()) {
            let year: String = digits[index..index + 4].iter().collect();
            let before_ok = index == 0 || !digits[index - 1].is_ascii_digit();
            let after_ok = index + 4 == digits.len() || !digits[index + 4].is_ascii_digit();
            if before_ok
                && after_ok
                && (year.starts_with("19") || year.starts_with("20"))
                && !years.contains(&year)
            {
                years.push(year);
            }
            index += 4;
            continue;
        }
        index += 1;
    }
    years
}

fn host_of(url: &str) -> String {
    pyurl::urlsplit(url, "http")
        .ok()
        .and_then(|parts| pyurl::hostname(&parts.netloc))
        .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
        .unwrap_or_default()
}

#[derive(Debug, Clone)]
struct TextBlock {
    text: String,
    start: usize,
    end: usize,
}

/// Split extracted text into paragraph/sentence blocks while retaining exact
/// character offsets. The Page Links inventory is never quoted as evidence.
fn text_blocks(text: &str) -> Vec<TextBlock> {
    let body = text.split(LINKS_HEADER).next().unwrap_or(text);
    let chars: Vec<char> = body.chars().collect();
    let mut out = Vec::new();
    let mut paragraph_start: Option<usize> = None;
    let mut paragraph_end = 0usize;
    let mut index = 0;
    while index <= chars.len() {
        let line_end = chars[index..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(chars.len(), |offset| index + offset);
        let line = &chars[index..line_end];
        if line.iter().all(|&c| chars::is_space(c)) {
            if let Some(start) = paragraph_start.take() {
                push_blocks(&chars, start, paragraph_end, &mut out);
            }
        } else {
            if paragraph_start.is_none() {
                paragraph_start = Some(index);
            }
            paragraph_end = line_end;
        }
        if line_end >= chars.len() {
            break;
        }
        index = line_end + 1;
    }
    if let Some(start) = paragraph_start {
        push_blocks(&chars, start, paragraph_end, &mut out);
    }
    out
}

fn push_blocks(chars: &[char], start: usize, end: usize, out: &mut Vec<TextBlock>) {
    let mut start = start;
    let mut end = end;
    while start < end && chars::is_space(chars[start]) {
        start += 1;
    }
    while end > start && chars::is_space(chars[end - 1]) {
        end -= 1;
    }
    if start >= end {
        return;
    }
    if end - start <= MAX_QUOTE_CHARS {
        out.push(TextBlock {
            text: chars[start..end].iter().collect(),
            start,
            end,
        });
        return;
    }
    for (chunk_start, chunk_end) in sentence_chunks(chars, start, end) {
        out.push(TextBlock {
            text: chars[chunk_start..chunk_end].iter().collect(),
            start: chunk_start,
            end: chunk_end,
        });
    }
}

fn sentence_chunks(chars: &[char], start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut sentences: Vec<(usize, usize)> = Vec::new();
    let mut sentence_start = start;
    let mut index = start;
    while index < end {
        let terminal = matches!(
            chars[index],
            '.' | '!' | '?' | ';' | '。' | '！' | '？' | '；'
        );
        let boundary = terminal && (index + 1 == end || chars::is_space(chars[index + 1]));
        if boundary {
            sentences.push((sentence_start, index + 1));
            sentence_start = index + 1;
            while sentence_start < end && chars::is_space(chars[sentence_start]) {
                sentence_start += 1;
            }
        }
        index += 1;
    }
    if sentence_start < end {
        sentences.push((sentence_start, end));
    }

    let mut chunks = Vec::new();
    let mut chunk_start = start;
    let mut chunk_end = start;
    for (sentence_start, sentence_end) in sentences {
        if sentence_start == sentence_end {
            continue;
        }
        if chunk_end > chunk_start && sentence_end - chunk_start > MAX_QUOTE_CHARS {
            chunks.push((chunk_start, chunk_end));
            chunk_start = sentence_start;
        }
        chunk_end = sentence_end;
    }
    if chunk_start < end {
        chunks.push((chunk_start, end));
    }
    chunks
}

/// Format the dossier as a compact model-facing block. It deliberately never
/// uses the word "verified" for a lexical match.
pub fn format_dossier(dossier: &Dossier) -> String {
    let mut out = String::new();
    out.push_str("## Evidence dossier\n");
    out.push_str(&format!("Query: {}\n", dossier.query));
    if dossier.pages_read > 0 {
        out.push_str(&format!(
            "Read {} source page(s); {} failed.\n",
            dossier.pages_read,
            dossier.pages_failed.len()
        ));
    } else {
        out.push_str("No source page could be read.\n");
    }

    let covered = dossier
        .coverage
        .iter()
        .filter(|(_, count)| *count > 0)
        .count();
    out.push_str(&format!(
        "Coverage: {}/{} query facets have exact supporting text",
        covered,
        dossier.facets.len()
    ));
    if dossier.hosts > 0 {
        out.push_str(&format!(" from {} host(s).", dossier.hosts));
    } else {
        out.push_str(".\n");
    }

    if !dossier.gaps.is_empty() {
        out.push_str(
            "\nNo exact supporting passage was selected for these facets \
             (coverage gap, not disproof):\n",
        );
        for gap in &dossier.gaps {
            out.push_str(&format!("- {gap}\n"));
        }
    }
    if !dossier.conflicts.is_empty() {
        out.push_str("\nDifferent values observed for the same facet; verify before answering:\n");
        for conflict in &dossier.conflicts {
            out.push_str(&format!(
                "- {}: {}\n",
                conflict.facet,
                conflict.values.join(" vs ")
            ));
            out.push_str(&format!("  Sources: {}\n", conflict.sources.join(", ")));
        }
    }
    if !dossier.pages_failed.is_empty() {
        out.push_str("\nUnreadable sources:\n");
        for (url, reason) in &dossier.pages_failed {
            out.push_str(&format!("- {url} ({reason})\n"));
        }
    }

    if dossier.units.is_empty() {
        out.push_str(
            "\nNo exact supporting passage was found in the pages read. \
             This is unknown coverage, not a disconfirmation. Use scan-mode discovery \
             links or a focused read for a different source.\n",
        );
        return out;
    }

    for (index, unit) in dossier.units.iter().enumerate() {
        out.push_str(&format!("\n### Evidence [{}]", index + 1));
        if !unit.title.is_empty() {
            out.push_str(&format!(" {}", unit.title));
        }
        out.push('\n');
        out.push_str(&format!("URL: {}\n", unit.url));
        if !unit.published.is_empty() {
            out.push_str(&format!("Published: {}\n", unit.published));
        }
        if let Some(via) = &unit.via {
            out.push_str(&format!("Via: {via}\n"));
        }
        if !unit.source.is_empty() {
            out.push_str(&format!("Source: {}\n", unit.source));
        }
        if !unit.archived.is_empty() {
            out.push_str(&format!("Archived: {}\n", unit.archived));
        }
        out.push_str(&format!("Matches: {}\n", unit.facets.join(", ")));
        out.push_str(&format!(
            "Excerpt: source chars {}..{}\n",
            unit.start, unit.end
        ));
        for line in unit.quote.lines() {
            out.push_str(&format!("> {line}\n"));
        }
    }
    out.push_str(
        "\nExcerpts are exact extracted text. Extraction and the output budget can omit \
         surrounding context; a missing facet is unknown coverage, not a denial.\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(url: &str, text: &str) -> EvidencePage {
        EvidencePage {
            url: url.into(),
            title: url.into(),
            text: Some(text.into()),
            ..EvidencePage::default()
        }
    }

    #[test]
    fn facets_keep_phrases_identifiers_and_terms() {
        let facets = build_facets("\"spacing exception\" WCAG 2.5.8 target size");
        assert!(facets
            .iter()
            .any(|f| f.label == "spacing exception" && f.kind == FacetKind::Quoted));
        assert!(facets
            .iter()
            .any(|f| f.label == "2.5.8" && f.kind == FacetKind::Identifier));
        assert!(facets
            .iter()
            .any(|f| f.label == "target" && f.kind == FacetKind::Term));
    }

    #[test]
    fn quotes_are_exact_and_offsets_round_trip() {
        let text = "Unrelated introduction.\n\nThe default target size is 24 by 24 CSS pixels.\n\nOther material.";
        let dossier = build_dossier(
            "\"24 by 24 CSS pixels\" target size",
            &[page("https://w3.org/a", text)],
            8_000,
        );
        assert!(!dossier.units.is_empty());
        for unit in &dossier.units {
            let start = unit.start;
            let end = unit.end;
            let quoted: String = text.chars().skip(start).take(end - start).collect();
            assert_eq!(quoted, unit.quote);
            assert!(unit.quote.contains("24 by 24 CSS pixels"));
        }
    }

    #[test]
    fn gaps_are_reported_without_inventing_text() {
        let text = "A page about cooking pasta and tomato sauce.";
        let dossier = build_dossier(
            "PostgreSQL repeatable read phantom",
            &[page("https://example.test/a", text)],
            8_000,
        );
        assert!(dossier.units.is_empty());
        assert!(!dossier.gaps.is_empty());
        let formatted = format_dossier(&dossier);
        assert!(formatted.contains("No exact supporting passage was selected"));
        assert!(!formatted.contains("postgresql"));
    }

    #[test]
    fn independent_hosts_are_added_after_coverage() {
        let text = "The official answer is 42 units for this measurement.";
        let pages = [
            page("https://a.example/doc", text),
            page("https://b.example/doc", text),
        ];
        let dossier = build_dossier("official answer measurement", &pages, 8_000);
        assert!(dossier.hosts >= 2, "{dossier:?}");
        assert!(dossier
            .units
            .iter()
            .any(|unit| unit.url.contains("b.example")));
    }

    #[test]
    fn different_years_are_flagged_as_a_conflict() {
        let pages = [
            page(
                "https://eur-lex.europa.eu/a",
                "The Data Act applies from 12 September 2025.",
            ),
            page(
                "https://example.test/b",
                "The Data Act applies from 12 September 2026.",
            ),
        ];
        let dossier = build_dossier("Data Act 12 September application", &pages, 8_000);
        assert_eq!(dossier.conflicts.len(), 1, "{dossier:?}");
        assert!(dossier.conflicts[0].values.contains(&"2025".to_string()));
        assert!(dossier.conflicts[0].values.contains(&"2026".to_string()));
    }

    #[test]
    fn cjk_passages_keep_character_offsets() {
        let text = "一號戒備信號代表熱帶氣旋接近。\n\n八號烈風或暴風信號按風向分為四個方向。";
        let dossier = build_dossier(
            "八號 烈風 方向",
            &[page("https://hko.gov.hk/tc/a", text)],
            8_000,
        );
        assert!(!dossier.units.is_empty(), "{dossier:?}");
        for unit in &dossier.units {
            let quoted: String = text
                .chars()
                .skip(unit.start)
                .take(unit.end - unit.start)
                .collect();
            assert_eq!(quoted, unit.quote);
        }
    }

    #[test]
    fn empty_pages_are_counted_as_failures() {
        let pages = [EvidencePage {
            url: "https://example.test/a".into(),
            failure: "http_403".into(),
            ..EvidencePage::default()
        }];
        let dossier = build_dossier("anything", &pages, 8_000);
        assert_eq!(dossier.pages_read, 0);
        assert_eq!(dossier.pages_failed.len(), 1);
        assert!(format_dossier(&dossier).contains("http_403"));
    }
}
