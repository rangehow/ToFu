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
    /// A named document section such as `Article 50` or `Artículo 14`.
    Article,
    /// An explicit calendar date such as `12 September 2025`.
    Date,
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
    /// Nearest preceding Markdown heading, when the extractor preserved one.
    pub heading: String,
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

    for label in article_labels(query) {
        let key = chars::lower(&label);
        if !used_labels.insert(key) {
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
            kind: FacetKind::Article,
            terms,
        });
    }

    for label in date_labels(query) {
        let key = chars::lower(&label);
        if !used_labels.insert(key) {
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
            kind: FacetKind::Date,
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

fn article_labels(query: &str) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    let words: Vec<&str> = query.split_whitespace().collect();
    for (index, word) in words.iter().enumerate() {
        let cleaned = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '.');
        let lower = chars::lower(cleaned);
        if !matches!(lower.as_str(), "article" | "artículo" | "articulo" | "art.") {
            continue;
        }
        let Some(next) = words.get(index + 1) else {
            continue;
        };
        let number: String = next
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if number.is_empty() {
            continue;
        }
        let label = format!("{cleaned} {number}");
        if !labels.iter().any(|seen| seen.eq_ignore_ascii_case(&label)) {
            labels.push(label);
        }
    }
    labels
}

fn date_labels(query: &str) -> Vec<String> {
    const MONTHS: &[&str] = &[
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
        "enero",
        "febrero",
        "marzo",
        "abril",
        "mayo",
        "junio",
        "julio",
        "agosto",
        "septiembre",
        "octubre",
        "noviembre",
        "diciembre",
    ];
    let words: Vec<&str> = query.split_whitespace().collect();
    let mut labels: Vec<String> = Vec::new();
    for (index, word) in words.iter().enumerate() {
        let month = word.trim_matches(|c: char| !c.is_alphabetic());
        if !MONTHS.iter().any(|known| month.eq_ignore_ascii_case(known)) {
            continue;
        }
        let Some(day) = words.get(index.wrapping_sub(1)) else {
            continue;
        };
        let day = day.trim_matches(|c: char| !c.is_ascii_digit());
        if day.is_empty() || day.len() > 2 {
            continue;
        }
        let mut year_index = index + 1;
        if let Some(de) = words.get(year_index) {
            if de.eq_ignore_ascii_case("de") {
                year_index += 1;
            }
        }
        let Some(year) = words.get(year_index) else {
            continue;
        };
        let year = year.trim_matches(|c: char| !c.is_ascii_digit());
        if year.len() != 4 {
            continue;
        }
        let mut years = vec![year.to_string()];
        for following in words.iter().skip(year_index + 1) {
            let value = following.trim_matches(|c: char| !c.is_ascii_digit());
            if value.len() == 4 && value.chars().all(|c| c.is_ascii_digit()) {
                years.push(value.to_string());
            } else {
                break;
            }
        }
        for year in years {
            let label = format!("{day} {month} {year}");
            if !labels.iter().any(|seen| seen.eq_ignore_ascii_case(&label)) {
                labels.push(label);
            }
        }
    }
    labels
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

    let query_match = lexical::matching_text(query);
    let compiled_facets: Vec<CompiledFacet<'_>> =
        dossier.facets.iter().map(CompiledFacet::new).collect();

    let mut candidates: Vec<Candidate> = Vec::new();
    for page in pages {
        match page.text.as_deref() {
            Some(text) if !text.trim().is_empty() => {
                dossier.pages_read += 1;
                collect_candidates(page, text, &compiled_facets, &query_match, &mut candidates);
            }
            _ => {}
        }
    }
    dossier.pages_failed = failed_pages(pages);

    let budget = max_chars.saturating_sub(HEADER_RESERVE_CHARS);
    let (selected, selected_mask) = select_units(&candidates, dossier.facets.len(), budget);
    let mut used_hosts: BTreeSet<String> = BTreeSet::new();
    for &index in &selected {
        let candidate = &candidates[index];
        used_hosts.insert(candidate.host.clone());
        dossier.units.push(candidate.unit.clone());
    }
    dossier.hosts = used_hosts.len();

    let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
    for (idx, candidate) in candidates.iter().enumerate() {
        if !selected_mask[idx] {
            continue;
        }
        for &facet in &candidate.facets {
            *counts.entry(facet).or_default() += 1;
        }
    }
    // A page title is exact source text and is displayed above its passages.
    // It can establish a document-level identifier even when the selected
    // body passage does not repeat it.
    let mut title_counts: BTreeMap<usize, usize> = BTreeMap::new();
    for page in pages.iter().filter(|page| page.text.is_some()) {
        let (title_terms, title_match) = lexical::tokenize_and_matching_text(&page.title);
        if title_match.trim().is_empty() {
            continue;
        }
        for (index, compiled) in compiled_facets.iter().enumerate() {
            if compiled.supports(&title_match, &title_terms) {
                *title_counts.entry(index).or_default() += 1;
            }
        }
    }
    dossier.coverage = dossier
        .facets
        .iter()
        .enumerate()
        .map(|(index, facet)| {
            (
                facet.label.clone(),
                counts
                    .get(&index)
                    .copied()
                    .unwrap_or(0)
                    .max(title_counts.get(&index).copied().unwrap_or(0)),
            )
        })
        .collect();
    dossier.gaps = dossier
        .coverage
        .iter()
        .filter(|(_, count)| *count == 0)
        .map(|(label, _)| label.clone())
        .collect();
    dossier.conflicts = find_conflicts(&candidates, &selected_mask, &dossier.facets);
    dossier
}

/// Whether every query facet already has at least one exact selected passage.
/// This is the shared stop condition for a content/highlight lane: a provider
/// that returns excerpts and a self-hosted page reader both feed the same
/// `EvidencePage` set, and neither needs to fetch more once this is true.
pub fn coverage_complete(query: &str, pages: &[EvidencePage], max_chars: usize) -> bool {
    let dossier = build_dossier(query, pages, max_chars);
    !dossier.facets.is_empty() && dossier.gaps.is_empty()
}

fn is_link_only_block(text: &str) -> bool {
    let trimmed = text.trim().trim_start_matches(['-', '*', ' ']);
    let Some(open) = trimmed.find('[') else {
        return false;
    };
    let Some(mid) = trimmed[open..].find("](") else {
        return false;
    };
    let Some(close) = trimmed[open + mid..].find(')') else {
        return false;
    };
    trimmed[..open].trim().is_empty() && trimmed[open + mid + close + 1..].trim().is_empty()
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

struct CompiledFacet<'a> {
    facet: &'a Facet,
    match_label: String,
    /// `(term, morphological_variants)` precomputed once per query for `FacetKind::Term`.
    term_variants: Vec<(&'a str, Vec<String>)>,
    is_section_id: bool,
}

impl<'a> CompiledFacet<'a> {
    fn new(facet: &'a Facet) -> Self {
        let match_label = match facet.kind {
            FacetKind::Term => String::new(),
            FacetKind::Quoted | FacetKind::Identifier | FacetKind::Article | FacetKind::Date => {
                lexical::matching_text(&facet.label)
            }
        };
        let term_variants = if facet.kind == FacetKind::Term {
            facet
                .terms
                .iter()
                .map(|term| {
                    let mut variants = Vec::new();
                    if term.chars().count() >= 3 {
                        if let Some(singular) = term.strip_suffix('s') {
                            if singular != term.as_str() {
                                variants.push(singular.to_owned());
                            }
                        }
                        variants.push(format!("{term}s"));
                        variants.push(format!("{term}es"));
                    }
                    (term.as_str(), variants)
                })
                .collect()
        } else {
            Vec::new()
        };
        let is_section_id =
            facet.kind == FacetKind::Identifier && is_section_identifier(&facet.label);
        Self {
            facet,
            match_label,
            term_variants,
            is_section_id,
        }
    }

    fn supports(&self, block_match: &str, block_terms: &HashSet<String>) -> bool {
        match self.facet.kind {
            FacetKind::Term => self.term_variants.iter().all(|(term, variants)| {
                block_terms.contains(*term)
                    || variants.iter().any(|variant| block_terms.contains(variant))
            }),
            FacetKind::Quoted | FacetKind::Identifier | FacetKind::Article | FacetKind::Date => {
                !self.match_label.is_empty() && block_match.contains(&self.match_label)
            }
        }
    }
}

#[derive(Debug, Clone)]
struct Candidate {
    unit: EvidenceUnit,
    facets: Vec<usize>,
    host: String,
    /// Number of facet-term occurrences in the passage; a tie-breaker only.
    density: usize,
    position: usize,
    heading_hits: usize,
    heading_is_locator: bool,
    /// A followed source link is more specific than its parent's link text.
    deeper: bool,
    quote_chars: usize,
}

fn collapse_whitespace_lower(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if chars::is_space(c) {
            pending_space = !collapsed.is_empty();
        } else {
            if pending_space {
                collapsed.push(' ');
                pending_space = false;
            }
            collapsed.push(c);
        }
    }
    chars::lower(&collapsed)
}

fn evaluate_heading(
    effective_heading: &str,
    facets: &[CompiledFacet<'_>],
    page_has_locator: bool,
    query_match: &str,
) -> (usize, bool) {
    if effective_heading.is_empty() {
        return (0, false);
    }
    let (heading_terms, heading_match) = lexical::tokenize_and_matching_text(effective_heading);
    let mut heading_hits = 0usize;
    let mut heading_is_locator = false;
    let mut heading_is_article = false;
    for compiled in facets {
        if compiled.supports(&heading_match, &heading_terms) {
            heading_hits += 1;
            if compiled.facet.kind == FacetKind::Article {
                heading_is_article = true;
                if page_has_locator {
                    heading_is_locator = true;
                }
            } else if compiled.is_section_id {
                heading_is_locator = true;
            }
        }
    }
    let heading_in_query =
        heading_match.split_whitespace().count() >= 2 && query_match.contains(&heading_match);
    if heading_in_query && !heading_is_article {
        heading_is_locator = true;
    }
    (heading_hits, heading_is_locator)
}

fn collect_candidates(
    page: &EvidencePage,
    text: &str,
    facets: &[CompiledFacet<'_>],
    query_match: &str,
    out: &mut Vec<Candidate>,
) {
    let host = host_of(&page.url);
    let mut seen_blocks: HashSet<String> = HashSet::new();
    let mut position = 0;
    let mut current_heading = String::new();
    let page_context = format!("{} {}", page.title, page.url);
    let (page_terms, page_match) = lexical::tokenize_and_matching_text(&page_context);
    let page_has_locator = facets.iter().any(|compiled| {
        matches!(
            compiled.facet.kind,
            FacetKind::Quoted | FacetKind::Identifier
        ) && compiled.supports(&page_match, &page_terms)
    });
    let mut cached_heading = String::new();
    let mut cached_heading_eval = (0usize, false);

    for block in text_blocks(text) {
        let key = collapse_whitespace_lower(&block.text);
        if key.is_empty() || !seen_blocks.insert(key) {
            continue;
        }
        // A standalone Markdown link is navigation, not a supporting
        // statement. Counting its anchor text as coverage lets a portal page
        // stop the reader before the linked document is fetched.
        if is_link_only_block(&block.text) {
            continue;
        }
        let (block_terms, block_match) = lexical::tokenize_and_matching_text(&block.text);
        if !block.heading.is_empty() {
            current_heading = block.heading.clone();
        }
        // The HTML-to-Markdown extractor does not always preserve an
        // `Article 50` heading. A block that is exactly an article label is a
        // section locator for the plain paragraphs that follow it.
        if page_has_locator && !block_match.is_empty() {
            if let Some(label) = facets.iter().find_map(|compiled| {
                (compiled.facet.kind == FacetKind::Article && compiled.match_label == block_match)
                    .then(|| compiled.facet.label.clone())
            }) {
                current_heading = label;
            }
        }
        let effective_heading = if current_heading.is_empty() {
            block.heading.as_str()
        } else {
            current_heading.as_str()
        };
        if effective_heading != cached_heading.as_str() {
            cached_heading.clear();
            cached_heading.push_str(effective_heading);
            cached_heading_eval =
                evaluate_heading(effective_heading, facets, page_has_locator, query_match);
        }
        let (heading_hits, heading_is_locator) = cached_heading_eval;

        let mut matches: Vec<usize> = Vec::new();
        let mut density = 0;
        for (index, compiled) in facets.iter().enumerate() {
            if compiled.supports(&block_match, &block_terms) {
                matches.push(index);
                density += compiled
                    .facet
                    .terms
                    .iter()
                    .filter(|term| block_terms.contains(*term))
                    .count();
            }
        }
        if matches.is_empty() && !heading_is_locator {
            position += 1;
            continue;
        }
        let quote = block.text.trim().to_string();
        let quote_chars = quote.chars().count();
        if quote_chars < MIN_QUOTE_CHARS {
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
                    .map(|&index| facets[index].facet.label.clone())
                    .collect(),
                via: page.via.clone(),
                source: page.source.clone(),
                archived: page.archived.clone(),
                heading: effective_heading.to_owned(),
            },
            facets: matches,
            host: host.clone(),
            density,
            position,
            heading_hits,
            heading_is_locator,
            deeper: page.via.is_some(),
            quote_chars,
        });
        position += 1;
    }
}

/// Section identifiers such as `2.5.8`, `39/2015` or `2023-2854` identify a
/// document section. A version such as `2.2` is too broad: its heading can
/// cover an entire overview page, so it is not used to pull a whole section.
fn is_section_identifier(label: &str) -> bool {
    label.matches('.').count() >= 2
}

/// Greedy set cover over facets, then one corroborating passage from each
/// additional host while the passage budget remains. Independent sources get a
/// place only after the facet coverage is complete.
fn select_units(
    candidates: &[Candidate],
    facet_count: usize,
    budget: usize,
) -> (Vec<usize>, Vec<bool>) {
    let mut selected: Vec<usize> = Vec::new();
    let mut selected_mask = vec![false; candidates.len()];
    let mut uncovered = vec![true; facet_count];
    let mut uncovered_count = facet_count;
    let mut spent = 0usize;

    while uncovered_count > 0 {
        let best = candidates
            .iter()
            .enumerate()
            .filter(|&(index, _)| !selected_mask[index])
            .filter_map(|(index, candidate)| {
                let new_coverage = candidate
                    .facets
                    .iter()
                    .filter(|&&facet| uncovered[facet])
                    .count();
                if new_coverage == 0 {
                    return None;
                }
                let cost = passage_cost(candidate);
                if spent + cost > budget {
                    return None;
                }
                Some((
                    index,
                    new_coverage,
                    candidate.deeper,
                    candidate.heading_hits,
                    candidate.density,
                    candidate.position,
                ))
            })
            .max_by_key(|&(_, coverage, deeper, heading_hits, density, position)| {
                (
                    coverage,
                    deeper,
                    heading_hits,
                    density,
                    usize::MAX - position,
                )
            });
        let Some((index, _, _, _, _, _)) = best else {
            break;
        };
        let candidate = &candidates[index];
        selected.push(index);
        selected_mask[index] = true;
        spent += passage_cost(candidate);
        for &facet in &candidate.facets {
            if uncovered[facet] {
                uncovered[facet] = false;
                uncovered_count -= 1;
            }
        }
    }

    // When the query names a section identifier, read the passages under that
    // heading even if their terms were already covered by another block. This
    // is what keeps a definition and its exception together.
    for (index, candidate) in candidates.iter().enumerate() {
        if selected_mask[index] || !candidate.heading_is_locator {
            continue;
        }
        let cost = passage_cost(candidate);
        if spent + cost > budget {
            continue;
        }
        selected.push(index);
        selected_mask[index] = true;
        spent += cost;
    }

    let mut used_hosts: HashSet<&str> = selected
        .iter()
        .map(|&index| candidates[index].host.as_str())
        .collect();
    loop {
        let best = candidates
            .iter()
            .enumerate()
            .filter(|&(index, candidate)| {
                !selected_mask[index]
                    && !candidate.facets.is_empty()
                    && !used_hosts.contains(candidate.host.as_str())
            })
            .filter_map(|(index, candidate)| {
                let cost = passage_cost(candidate);
                if spent + cost > budget {
                    return None;
                }
                Some((
                    index,
                    candidate.facets.len(),
                    candidate.deeper,
                    candidate.heading_hits,
                    candidate.density,
                    candidate.position,
                ))
            })
            .max_by_key(|&(_, facets, deeper, heading_hits, density, position)| {
                (facets, deeper, heading_hits, density, usize::MAX - position)
            });
        let Some((index, _, _, _, _, _)) = best else {
            break;
        };
        let candidate = &candidates[index];
        selected.push(index);
        selected_mask[index] = true;
        spent += passage_cost(candidate);
        used_hosts.insert(candidate.host.as_str());
    }

    (selected, selected_mask)
}

fn passage_cost(candidate: &Candidate) -> usize {
    candidate.quote_chars + 160
}

fn find_conflicts(
    candidates: &[Candidate],
    selected_mask: &[bool],
    facets: &[Facet],
) -> Vec<ValueConflict> {
    let mut by_value_set: BTreeMap<(Vec<String>, Vec<String>), ValueConflict> = BTreeMap::new();
    for (index, facet) in facets.iter().enumerate() {
        let supporting: Vec<&Candidate> = candidates
            .iter()
            .enumerate()
            .filter(|&(cand_idx, candidate)| {
                selected_mask[cand_idx] && candidate.facets.contains(&index)
            })
            .map(|(_, candidate)| candidate)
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
    heading: String,
}

/// Split extracted text into paragraph/sentence blocks while retaining exact
/// character offsets. The Page Links inventory is never quoted as evidence.
fn text_blocks(text: &str) -> Vec<TextBlock> {
    let body = text.split(LINKS_HEADER).next().unwrap_or(text);
    let chars: Vec<char> = body.chars().collect();
    let mut out = Vec::new();
    let mut paragraph_start: Option<usize> = None;
    let mut paragraph_end = 0usize;
    let mut heading = String::new();
    let mut index = 0;
    while index <= chars.len() {
        let line_end = chars[index..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(chars.len(), |offset| index + offset);
        let line = &chars[index..line_end];
        let trimmed = chars::strip(line);
        if trimmed.first() == Some(&'#') {
            if let Some(start) = paragraph_start.take() {
                push_blocks(&chars, start, paragraph_end, &heading, &mut out);
            }
            let mut start = index;
            while start < line_end && chars[start].is_whitespace() {
                start += 1;
            }
            while start < line_end && chars[start] == '#' {
                start += 1;
            }
            while start < line_end && chars[start].is_whitespace() {
                start += 1;
            }
            let mut end = line_end;
            while end > start && chars[end - 1].is_whitespace() {
                end -= 1;
            }
            if start < end {
                // A heading is exact source text, not just a location hint.
                // Keeping it as a block lets an identifier such as `2.5.8`
                // be covered by the heading that introduces the passage.
                let heading_text: String = chars[start..end].iter().collect();
                out.push(TextBlock {
                    text: heading_text.clone(),
                    start,
                    end,
                    heading: heading_text.clone(),
                });
                heading = heading_text;
            } else {
                heading.clear();
            }
        } else if line.iter().all(|&c| chars::is_space(c)) {
            if let Some(start) = paragraph_start.take() {
                push_blocks(&chars, start, paragraph_end, &heading, &mut out);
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
        push_blocks(&chars, start, paragraph_end, &heading, &mut out);
    }
    out
}

fn push_blocks(chars: &[char], start: usize, end: usize, heading: &str, out: &mut Vec<TextBlock>) {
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
            heading: heading.to_string(),
        });
        return;
    }
    for (chunk_start, chunk_end) in sentence_chunks(chars, start, end) {
        out.push(TextBlock {
            text: chars[chunk_start..chunk_end].iter().collect(),
            start: chunk_start,
            end: chunk_end,
            heading: heading.to_string(),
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

/// One addressable section of an extracted document. Offsets are character
/// indices into the page text without the Page Links inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentSection {
    /// 1-based section number used by the fetch tool.
    pub index: usize,
    pub heading: String,
    pub start: usize,
    pub end: usize,
    pub chars: usize,
    pub preview: String,
}

/// Split extracted Markdown/text into an addressable section map. The preamble
/// before the first heading is section 1; a document with no headings has one
/// `Document` section.
pub fn document_sections(text: &str) -> Vec<DocumentSection> {
    let body = text.split(LINKS_HEADER).next().unwrap_or(text);
    let chars: Vec<char> = body.chars().collect();
    let mut headings: Vec<(usize, usize, String)> = Vec::new();
    let mut index = 0;
    while index <= chars.len() {
        let line_end = chars[index..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(chars.len(), |offset| index + offset);
        let line = &chars[index..line_end];
        let trimmed = chars::strip(line);
        if trimmed.first() == Some(&'#') {
            let content: Vec<char> = trimmed.iter().skip_while(|&&c| c == '#').copied().collect();
            let heading = chars::strip(&content).iter().collect();
            headings.push((index, line_end, heading));
        }
        if line_end >= chars.len() {
            break;
        }
        index = line_end + 1;
    }

    if headings.is_empty() {
        let (start, end) = trim_section(&chars, 0, chars.len());
        return if start < end {
            vec![section(1, "Document".into(), &chars, start, end)]
        } else {
            Vec::new()
        };
    }

    let mut sections = Vec::new();
    let mut next_index = 1;
    let (first_start, _, _) = &headings[0];
    let (start, end) = trim_section(&chars, 0, *first_start);
    if start < end {
        sections.push(section(next_index, "Preamble".into(), &chars, start, end));
        next_index += 1;
    }
    for (position, (_, heading_end, heading)) in headings.iter().enumerate() {
        let body_start = if *heading_end < chars.len() {
            heading_end + 1
        } else {
            *heading_end
        };
        let body_end = headings
            .get(position + 1)
            .map_or(chars.len(), |(next_start, _, _)| *next_start);
        let (start, end) = trim_section(&chars, body_start, body_end);
        let label = if heading.is_empty() {
            format!("Section {next_index}")
        } else {
            heading.clone()
        };
        sections.push(section(next_index, label, &chars, start, end));
        next_index += 1;
    }
    sections
}

fn section(
    index: usize,
    heading: String,
    chars: &[char],
    start: usize,
    end: usize,
) -> DocumentSection {
    let body = &chars[start..end];
    let collapsed = chars::collapse_whitespace(body);
    let preview: String = collapsed.chars().take(160).collect();
    DocumentSection {
        index,
        heading,
        start,
        end,
        chars: end.saturating_sub(start),
        preview,
    }
}

fn trim_section(chars: &[char], start: usize, end: usize) -> (usize, usize) {
    let mut start = start.min(chars.len());
    let mut end = end.min(chars.len());
    while start < end && chars::is_space(chars[start]) {
        start += 1;
    }
    while end > start && chars::is_space(chars[end - 1]) {
        end -= 1;
    }
    (start, end)
}

/// Render only the requested sections, preserving their exact extracted text.
pub fn select_document_sections(text: &str, indices: &[usize]) -> Option<String> {
    if indices.is_empty() {
        return None;
    }
    let body = text.split(LINKS_HEADER).next().unwrap_or(text);
    let chars: Vec<char> = body.chars().collect();
    let sections = document_sections(text);
    let mut out = String::new();
    for section in &sections {
        if !indices.contains(&section.index) {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&format!("## [{}] {}\n\n", section.index, section.heading));
        out.extend(chars[section.start..section.end].iter());
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Format the dossier as a compact model-facing block. It deliberately never
/// uses the word "verified" for a lexical match.
pub fn format_dossier(dossier: &Dossier) -> String {
    format_dossier_bounded(dossier, usize::MAX)
}

/// Bounded form used by the tool path. Whole evidence units are added while
/// they fit; a partial quote is never emitted just to fill the budget.
pub fn format_dossier_bounded(dossier: &Dossier, max_chars: usize) -> String {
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

    let footer = "\nExcerpts are exact extracted text. Extraction and the output budget can omit \
                  surrounding context; a missing facet is unknown coverage, not a denial.\n";
    let mut used = out.chars().count();
    let mut included = 0;
    for (index, unit) in dossier.units.iter().enumerate() {
        let block = format_unit(index, unit);
        let needed = used
            .saturating_add(block.chars().count())
            .saturating_add(footer.chars().count());
        if needed > max_chars {
            break;
        }
        used += block.chars().count();
        out.push_str(&block);
        included += 1;
    }
    if included < dossier.units.len() {
        out.push_str(&format!(
            "\n[{} additional evidence passage(s) omitted by the output budget]\n",
            dossier.units.len() - included
        ));
    }
    out.push_str(footer);
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars).collect();
    }
    out
}

fn format_unit(index: usize, unit: &EvidenceUnit) -> String {
    let mut out = String::new();
    out.push_str(&format!("\n### Evidence [{}]", index + 1));
    if !unit.title.is_empty() {
        out.push_str(&format!(" {}", unit.title));
    }
    out.push('\n');
    out.push_str(&format!("URL: {}\n", unit.url));
    if !unit.published.is_empty() {
        out.push_str(&format!("Published: {}\n", unit.published));
    }
    if !unit.heading.is_empty() {
        out.push_str(&format!("Section: {}\n", unit.heading));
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
    fn coverage_complete_is_the_shared_stop_condition() {
        let pages = [page(
            "https://w3.org/a",
            "The target size is at least 24 by 24 CSS pixels. Spacing exceptions apply.",
        )];
        assert!(coverage_complete(
            "target size 24 by 24 CSS pixels spacing",
            &pages,
            8_000
        ));
        assert!(!coverage_complete(
            "target size phantom serialization",
            &pages,
            8_000
        ));
    }

    #[test]
    fn standalone_links_do_not_satisfy_coverage() {
        let pages = [page(
            "https://portal.test/",
            "# Portal\n\n[official target fact](https://portal.test/doc)\n\nThis portal links to the controlling text.",
        )];
        assert!(!coverage_complete("official target fact", &pages, 8_000));
        let linked = [page(
            "https://portal.test/doc",
            "The official target fact is 42 units.",
        )];
        assert!(coverage_complete("official target fact", &linked, 8_000));
    }

    #[test]
    fn heading_identifiers_are_exact_coverage() {
        let text = "# Understanding Success Criterion 2.5.8: Target Size (Minimum)\n\nThe target is at least 24 by 24 CSS pixels.";
        let dossier = build_dossier(
            "2.5.8 target size 24 by 24 CSS pixels",
            &[page(
                "https://www.w3.org/WAI/WCAG22/Understanding/target-size-minimum",
                text,
            )],
            8_000,
        );
        assert!(dossier.gaps.is_empty(), "{:?}", dossier.gaps);
        assert!(dossier
            .units
            .iter()
            .any(|unit| unit.quote.contains("2.5.8")));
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
    fn page_titles_cover_document_identifiers() {
        let pages = [EvidencePage {
            url: "https://www.w3.org/WAI/WCAG22/Understanding/target-size-minimum".into(),
            title: "Understanding Success Criterion 2.5.8: Target Size (Minimum)".into(),
            text: Some("The target is at least 24 by 24 CSS pixels.".into()),
            ..EvidencePage::default()
        }];
        assert!(coverage_complete(
            "2.5.8 target size 24 by 24 CSS pixels",
            &pages,
            8_000
        ));
    }

    #[test]
    fn plural_terms_cover_singular_facets() {
        let pages = [page(
            "https://www.boe.es/buscar/act.php?id=BOE-A-2015-10565",
            "Las Administraciones pondrán a disposición los canales de acceso electrónicos necesarios.",
        )];
        assert!(coverage_complete("canal electrónico", &pages, 8_000));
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
    fn identifier_heading_keeps_its_section_together() {
        let text = "# Change log\n\n- 2020-03-30: Added Target Size (Minimum) and Pointer Target Spacing.\n\n# 2.5.8 Target Size (Minimum)\n\nFor each target, the target size is at least 24 by 24 CSS pixels.\n\nThe spacing exception applies when undersized targets are far enough apart.";
        let dossier = build_dossier(
            "WCAG 2.2 2.5.8 target size minimum spacing exception",
            &[page("https://www.w3.org/TR/WCAG22/", text)],
            8_000,
        );
        let section_units: Vec<_> = dossier
            .units
            .iter()
            .filter(|unit| unit.heading.starts_with("2.5.8"))
            .collect();
        assert!(!section_units.is_empty(), "{dossier:?}");
        assert!(
            section_units
                .iter()
                .any(|unit| unit.quote.contains("24 by 24 CSS pixels")),
            "{dossier:?}"
        );
        assert!(
            section_units
                .iter()
                .any(|unit| unit.quote.contains("spacing exception")),
            "{dossier:?}"
        );
    }

    #[test]
    fn article_heading_keeps_the_requested_article_section() {
        let text = "# Article 49\n\nEarlier provision applies from 12 September 2025.\n\n# Article 50\n\nIt applies from 12 September 2025. Article 3(1) applies from 12 September 2026.";
        let dossier = build_dossier(
            "Regulation (EU) 2023/2854 Article 50 application date 12 September 2025 2026",
            &[page("https://eur-lex.europa.eu/eli/reg/2023/2854/oj", text)],
            8_000,
        );
        assert!(
            dossier.units.iter().any(|unit| {
                unit.heading.starts_with("Article 50")
                    && unit.quote.contains("12 September 2025")
                    && unit.quote.contains("12 September 2026")
            }),
            "{dossier:?}"
        );
    }

    #[test]
    fn document_sections_are_addressable_and_exact() {
        let text = "Lead paragraph.\n\n# Alpha\n\nAlpha body.\n\n## Beta\n\nBeta body.\n\n# Gamma\n\nGamma body.";
        let sections = document_sections(text);
        assert_eq!(sections.len(), 4, "{sections:?}");
        assert_eq!(sections[0].heading, "Preamble");
        assert_eq!(sections[1].heading, "Alpha");
        assert_eq!(sections[2].heading, "Beta");
        assert_eq!(sections[3].heading, "Gamma");
        for section in &sections {
            let quoted: String = text
                .chars()
                .skip(section.start)
                .take(section.end - section.start)
                .collect();
            assert!(!quoted.trim().is_empty());
        }
        let selected = select_document_sections(text, &[1, 4]).unwrap();
        assert!(selected.contains("Lead paragraph."), "{selected}");
        assert!(selected.contains("Gamma body."), "{selected}");
        assert!(!selected.contains("Beta body."), "{selected}");
    }

    #[test]
    fn explicit_dates_become_their_own_facets() {
        let facets = build_facets(
            "Regulation (EU) 2023/2854 applies 12 September 2025 and 12 September 2026",
        );
        assert!(facets
            .iter()
            .any(|f| f.label == "12 September 2025" && f.kind == FacetKind::Date));
        assert!(facets
            .iter()
            .any(|f| f.label == "12 September 2026" && f.kind == FacetKind::Date));
        let text =
            "It applies from 12 September 2025. Article 3(1) applies after 12 September 2026.";
        let dossier = build_dossier(
            "Regulation (EU) 2023/2854 applies 12 September 2025 and 12 September 2026",
            &[page("https://eur-lex.europa.eu/eli/reg/2023/2854/oj", text)],
            8_000,
        );
        assert!(
            dossier.units.iter().any(|unit| {
                unit.quote.contains("12 September 2025") && unit.quote.contains("12 September 2026")
            }),
            "{dossier:?}"
        );
    }

    #[test]
    fn plain_article_label_opens_its_section() {
        let text = "Article 49\n\nEarlier provision applies from 12 September 2025.\n\nArticle 50\n\nIt applies from 12 September 2025. Article 3(1) applies from 12 September 2026.\n\nArticle 51\n\nLater provision.";
        let dossier = build_dossier(
            "Regulation (EU) 2023/2854 Article 50 application date 12 September 2025 2026",
            &[page("https://eur-lex.europa.eu/eli/reg/2023/2854/oj", text)],
            8_000,
        );
        assert!(
            dossier.units.iter().any(|unit| {
                unit.heading == "Article 50"
                    && unit.quote.contains("12 September 2025")
                    && unit.quote.contains("12 September 2026")
            }),
            "{dossier:?}"
        );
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

    #[test]
    #[ignore = "perf benchmark"]
    fn bench_build_dossier_10x50kb() {
        use std::time::Instant;

        let mut pages = Vec::with_capacity(10);
        for p in 0..10usize {
            let mut text = String::with_capacity(55_000);
            for sec in 0..25usize {
                text.push_str(&format!(
                    "# Section 2.5.{sec} Criterion Overview (Page {p})\n\n"
                ));
                if sec == 8 && p == 2 {
                    text.push_str(
                        "# 2.5.8 Target Size (Minimum)\n\n\
                         For each interactive control, the target size is at least 24 by 24 CSS pixels \
                         unless the spacing exception applies as of 12 September 2025.\n\n",
                    );
                }
                for para in 0..6usize {
                    text.push_str(&format!(
                        "Paragraph {p}.{sec}.{para}: Specifications for accessibility compliance, \
                         pointer targets, CSS pixels, spacing exceptions, and browser layout engines \
                         require careful verification across independent documents (ref {p}-{sec}-{para}). \
                         Additional technical discussion on rendering pipelines, DOM structures, and \
                         layout heuristics fills out realistic page density for section {sec}.\n\n"
                    ));
                }
            }
            assert!(text.len() >= 48_000, "page len={}", text.len());
            pages.push(EvidencePage {
                url: format!("https://host{p}.example.org/spec/wcag-{p}"),
                title: format!("WCAG 2.2 Specification Guide Part {p}"),
                text: Some(text),
                ..EvidencePage::default()
            });
        }

        let query = "\"spacing exception\" WCAG 2.5.8 target size 24 CSS pixels 12 September 2025";
        let iters = 10usize;
        let start = Instant::now();
        let mut last = Dossier::default();
        for _ in 0..iters {
            last = build_dossier(query, &pages, 12_000);
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        let formatted = format_dossier(&last);
        let mut hash: u64 = 0xcbf29ce484222325;
        for &b in formatted.as_bytes() {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        eprintln!(
            "[BENCH] tofu-search::build_dossier (10 pages x ~50KB): {:.2} ms/call (units={}, gaps={}, hosts={}, fnv64={:016x})",
            elapsed_ms,
            last.units.len(),
            last.gaps.len(),
            last.hosts,
            hash
        );
    }
}
