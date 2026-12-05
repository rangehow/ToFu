//! Search-result formatting with query-focused excerpt budgeting, plus
//! pure-Rust citation title similarity and verification verdict evaluation.
//!
//! Pure-Rust port of:
//! - `tofu_search/search/format.py` (`format_search_for_tool_response`)
//! - `tofu_search/verify/citations.py` (`_normalize_title`, `_title_similarity`,
//!   `_surnames`, Tier-1/Tier-2 response evaluators, `summarize`)

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::chars;
use crate::citations::Citation;
use crate::fusion::{authority_label, SearchCandidate, SimilarSnippet};
use crate::json_lite::{self, JsonValue};
use crate::passages;
use crate::pyre;
use crate::quality::round_py;
use crate::structured::decode_xml_entities;

const SIMILAR_HEADING: &str = "Similar search candidates for follow-up \
(not verified duplicates or independent corroboration):";

const UNAVAILABLE_REASONS: &[&str] = &[
    "circuit_open",
    "rate_limited",
    "unconfigured",
    "not_configured",
    "recovery_pending",
    "recovery_cancelled",
    "cancelled",
    "unrelated_serp",
];

/// Safe typed engine failure fact (`diagnostics.engine_error_fact`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineErrorFact {
    Timeout,
    HttpStatus(u16),
    Error,
}

impl EngineErrorFact {
    pub fn label(&self) -> String {
        match self {
            EngineErrorFact::Timeout => "timeout".to_string(),
            EngineErrorFact::HttpStatus(code) if (100..=599).contains(code) => {
                format!("HTTP {code}")
            }
            _ => "error".to_string(),
        }
    }
}

/// Preview entry for an unverified candidate in diagnostics.
#[derive(Debug, Clone, Default)]
pub struct UnverifiedCandidate {
    pub url: String,
    pub title: String,
    pub similar_snippets: Vec<SimilarSnippet>,
    pub similar_snippets_omitted: usize,
}

/// Coverage and diagnostic metadata attached to a search result set
/// (`format.py::format_search_for_tool_response`).
#[derive(Debug, Clone, Default)]
pub struct SearchDiagnostics {
    pub reason: String,
    pub reason_detail: String,
    pub engine_ok: Vec<String>,
    pub engine_empty: Vec<String>,
    pub engine_errors: BTreeMap<String, String>,
    pub engine_error_facts: BTreeMap<String, EngineErrorFact>,
    pub engine_unavailable: BTreeMap<String, String>,
    pub engine_warnings: BTreeMap<String, Vec<String>>,
    pub constraint_rejected: usize,
    pub weak_match_count: usize,
    pub fallback_attempts: Vec<String>,
    pub unverified_count: usize,
    pub unverified_candidates: Vec<UnverifiedCandidate>,
    pub deadline_hit: bool,
}

/// Formatting options for `format_search_for_tool_response`.
#[derive(Debug, Clone)]
pub struct FormatOptions {
    pub max_chars_per_result: Option<usize>,
    pub max_total_content_chars: Option<usize>,
    pub fetch_tool_name: String,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            max_chars_per_result: None,
            max_total_content_chars: None,
            fetch_tool_name: "fetch_url".to_string(),
        }
    }
}

/// Format an unsigned integer with ASCII thousands commas (`f"{n:,}"`).
pub fn format_commas(n: usize) -> String {
    let digits = n.to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn similar_identity(candidate: &SimilarSnippet) -> String {
    let mut text = format!("  Candidate URL: {}", candidate.url);
    if !candidate.title.is_empty() {
        text.push_str(&format!("\n    Title: {}", candidate.title));
    }
    if !candidate.relevance.is_empty() {
        text.push_str(&format!(
            "\n    Listing relevance: {} (not a factual verification).",
            candidate.relevance
        ));
    }
    text
}

fn similar_omission(count: usize) -> String {
    if count > 0 {
        format!("  {count} further similar listings omitted by the candidate budget.")
    } else {
        String::new()
    }
}

fn dedup_preserve_order(items: &[String]) -> Vec<&str> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.as_str()) {
            out.push(item.as_str());
        }
    }
    out
}

/// Format search results and diagnostics for a model or MCP client
/// (`search/format.py::format_search_for_tool_response`).
pub fn format_search_for_tool_response(
    results: &[SearchCandidate],
    search_diag: Option<&SearchDiagnostics>,
    query: &str,
    opts: &FormatOptions,
) -> String {
    let fetch_tool = if opts.fetch_tool_name.is_empty() {
        "fetch_url"
    } else {
        opts.fetch_tool_name.as_str()
    };

    let mut quality_lines: Vec<String> = Vec::new();
    let mut follow_up_lines = Vec::new();
    if let Some(diag) = search_diag {
        let failed: Vec<&str> = diag.engine_errors.keys().map(String::as_str).collect();
        let empty: Vec<&str> = diag.engine_empty.iter().map(String::as_str).collect();
        let active: Vec<&str> = diag.engine_ok.iter().map(String::as_str).collect();
        let unavailable: Vec<&str> = diag.engine_unavailable.keys().map(String::as_str).collect();

        if !failed.is_empty() || !empty.is_empty() || !unavailable.is_empty() {
            let active_s = if active.is_empty() {
                "none".to_string()
            } else {
                active.join(",")
            };
            let failed_s = if failed.is_empty() {
                "none".to_string()
            } else {
                failed.join(",")
            };
            let unavail_s = if unavailable.is_empty() {
                "none".to_string()
            } else {
                unavailable.join(",")
            };
            let empty_s = if empty.is_empty() {
                "none".to_string()
            } else {
                empty.join(",")
            };
            quality_lines.push(format!(
                "Search coverage: result-bearing engines={active_s}; \
failed={failed_s}; unavailable={unavail_s}; empty={empty_s}. \
Coverage is not exhaustive."
            ));
        }

        if !diag.engine_unavailable.is_empty() {
            let details: Vec<String> = diag
                .engine_unavailable
                .iter()
                .map(|(engine, reason)| {
                    let safe = if UNAVAILABLE_REASONS.contains(&reason.as_str()) {
                        reason.as_str()
                    } else {
                        "unavailable"
                    };
                    format!("{engine}={safe}")
                })
                .collect();
            if !details.is_empty() {
                quality_lines.push(format!(
                    "Unavailable engine reasons: {}.",
                    details.join("; ")
                ));
            }
            if diag
                .engine_unavailable
                .values()
                .any(|r| r == "recovery_pending")
            {
                quality_lines.push(
                    "A recovery attempt was not awaited; its eventual outcome is unknown \
and this does not mean the circuit is open."
                        .to_string(),
                );
            }
        }

        if !diag.engine_error_facts.is_empty() {
            let details: Vec<String> = diag
                .engine_error_facts
                .iter()
                .map(|(engine, fact)| format!("{engine}={}", fact.label()))
                .collect();
            quality_lines.push(format!("Engine failure facts: {}.", details.join("; ")));
        }

        if !diag.engine_warnings.is_empty() {
            let details: Vec<String> = diag
                .engine_warnings
                .iter()
                .map(|(engine, codes)| format!("{engine}={}", codes.join(",")))
                .collect();
            quality_lines.push(format!(
                "Partial engine coverage: {}. Coverage is not exhaustive.",
                details.join("; ")
            ));
        }

        if diag.constraint_rejected > 0 {
            quality_lines.push(format!(
                "Excluded {} candidates violating site constraints; this is not evidence of absence.",
                diag.constraint_rejected
            ));
        }
        if diag.weak_match_count > 0 {
            quality_lines.push(format!(
                "Weak-match candidates: {} (query relevance uncertain; not established evidence).",
                diag.weak_match_count
            ));
        }
        if !diag.fallback_attempts.is_empty() {
            quality_lines.push(format!(
                "Recovery attempted: {}; coverage remains non-exhaustive.",
                diag.fallback_attempts.join(", ")
            ));
        }
        if diag.unverified_count > 0 {
            quality_lines.push(format!(
                "Unverified candidates: {} (not evidence of relevance or absence).",
                diag.unverified_count
            ));
            for cand in &diag.unverified_candidates {
                follow_up_lines.push(format!("  Candidate for follow-up: {}", cand.url));
                if !cand.title.is_empty() {
                    follow_up_lines.push(format!("    Title: {}", cand.title));
                }
                if !cand.similar_snippets.is_empty() {
                    follow_up_lines.push(SIMILAR_HEADING.to_string());
                    for row in &cand.similar_snippets {
                        follow_up_lines.push(similar_identity(row));
                    }
                }
                let omit = similar_omission(cand.similar_snippets_omitted);
                if !omit.is_empty() {
                    follow_up_lines.push(omit);
                }
            }
        }
        if !diag.reason_detail.is_empty() {
            quality_lines.push(format!("Search diagnostic: {}", diag.reason_detail));
        }
    }

    let quality = if quality_lines.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", quality_lines.join("\n"))
    };

    let follow_up = if follow_up_lines.is_empty() {
        String::new()
    } else {
        format!(
            "Unverified follow-up candidates:\n{}\n\n",
            follow_up_lines.join("\n")
        )
    };

    if results.is_empty() {
        let quality = format!("{quality}{follow_up}");
        if let Some(diag) = search_diag {
            let reason = if diag.reason.is_empty() {
                "unknown"
            } else {
                diag.reason.as_str()
            };
            return match reason {
                "query_too_long" => format!(
                    "{quality}Shorten the query to its key search terms (keywords) and search again."
                ),
                "no_usable_evidence" => format!(
                    "{quality}Search found no usable evidence for this query. \
This does not establish that the subject does not exist. \
Try a narrower query or {fetch_tool} on an authoritative index or known URL."
                ),
                "network_error" => format!(
                    "{quality}Search failed: all search engines reported errors (network error or upstream refusal). \
These errors do not establish a general Internet connectivity failure. \
You can try using {fetch_tool} on a known URL."
                ),
                "partial_network_error" => format!(
                    "{quality}Search returned 0 results. {} \
Try rephrasing the query or using {fetch_tool} on a specific URL.",
                    diag.reason_detail
                ),
                _ => format!(
                    "{quality}Search returned 0 results from the available engines; this does not prove absence. \
Try rephrasing with different keywords, using fewer/broader terms, \
or searching in a different language."
                ),
            };
        }
        return format!("{quality}No search results found; search coverage is unknown.");
    }

    let mut parts: Vec<String> = Vec::with_capacity(results.len());
    let mut remaining = opts.max_total_content_chars;
    let mut content_left = results
        .iter()
        .filter(|r| !r.full_content.is_empty() || !r.snippet.is_empty())
        .count();
    let bounded = opts.max_total_content_chars.is_some() || opts.max_chars_per_result.is_some();

    for (idx0, r) in results.iter().enumerate() {
        let mut entry = format!(
            "[{}] {}\n    URL: {}\n    Source: {}",
            idx0 + 1,
            r.title,
            r.url,
            r.source
        );

        let auth = authority_label(&r.url, query);
        if !auth.is_empty() {
            entry.push_str(&format!("\n    Authority: {auth}"));
        }
        if let Some(sr) = r.source_rank {
            entry.push_str(&format!("\n    Source rank: {sr}"));
        }

        for (val, label) in [
            (&r.published_date, "Published"),
            (&r.publish_date, "Published"),
            (&r.modified_date, "Modified"),
            (&r.retrieved_at, "Retrieved at"),
            (&r.fetch_status, "Fetch status"),
        ] {
            if !val.is_empty() {
                entry.push_str(&format!("\n    {label}: {val}"));
            }
        }

        if !r.relevance.is_empty() {
            entry.push_str(&format!("\n    Relevance: {}.", r.relevance));
            if r.relevance == "weak_match" || r.relevance == "unverified" {
                entry.push_str(
                    " Query relevance is uncertain; do not treat this as established evidence.",
                );
            }
            if let Some(ref ev) = r.relevance_evidence {
                entry.push_str(&format!(
                    " Lexical overlap: {}/{} query terms.",
                    ev.matched_terms.len(),
                    ev.query_terms.len()
                ));
            }
        }

        let sources = dedup_preserve_order(&r.sources);
        if sources.len() > 1 {
            entry.push_str(&format!(
                "\n    Provider listings: {} (may share underlying engines).",
                sources.join(", ")
            ));
        }
        let upstream = dedup_preserve_order(&r.upstream_engines);
        if !upstream.is_empty() {
            entry.push_str(&format!(
                "\n    SearXNG upstream listings: {}",
                upstream.join(", ")
            ));
        }
        let duplicates = dedup_preserve_order(&r.duplicate_urls);
        if !duplicates.is_empty() {
            entry.push_str(&format!(
                "\n    Duplicate/mirror URLs: {} (not additional corroboration).",
                duplicates.join(", ")
            ));
        }

        let raw = if !r.full_content.is_empty() {
            r.full_content.as_str()
        } else {
            r.snippet.as_str()
        };
        let raw_len = raw.chars().count();
        let mut budget = raw_len;
        if let Some(rem) = remaining {
            budget = budget.min(rem / content_left.max(1));
        }
        if let Some(per) = opts.max_chars_per_result {
            budget = budget.min(per);
        }
        let shown = if bounded {
            passages::select_relevant_passages(raw, query, budget as i64, 1_200, false, false)
        } else {
            raw.to_string()
        };
        let shown_len = shown.chars().count();
        if let Some(ref mut rem) = remaining {
            *rem = rem.saturating_sub(shown_len);
        }
        if !raw.is_empty() {
            content_left = content_left.saturating_sub(1);
        }

        if !r.full_content.is_empty() {
            let excerpted = shown_len < raw_len;
            let label = if excerpted {
                "Query-Focused Excerpts"
            } else {
                "Full Page Content"
            };
            if excerpted {
                entry.push_str(&format!(
                    "\n\n    ──── {label} ({} of {} chars) ────\n{shown}",
                    format_commas(shown_len),
                    format_commas(raw_len)
                ));
                entry.push_str(
                    "\n    [... remaining page omitted to preserve tool context budget ...]",
                );
            } else {
                entry.push_str(&format!(
                    "\n\n    ──── {label} ({} chars) ────\n{shown}",
                    format_commas(shown_len)
                ));
            }
        } else {
            entry.push_str(&format!("\n    Summary: {shown}\n    Snippet-only"));
            if shown_len < raw_len {
                entry.push_str(
                    "\n    [... remaining summary omitted to preserve tool context budget ...]",
                );
            }
        }

        parts.push(entry);
    }

    let mut related_left: usize = results
        .iter()
        .flat_map(|r| r.similar_snippets.iter())
        .filter(|row| !row.snippet.is_empty())
        .count();

    for (idx, result) in results.iter().enumerate() {
        let mut lines: Vec<String> = if result.similar_snippets.is_empty() {
            Vec::new()
        } else {
            vec![SIMILAR_HEADING.to_string()]
        };
        for row in &result.similar_snippets {
            lines.push(similar_identity(row));
            let raw = row.snippet.as_str();
            let raw_len = raw.chars().count();
            let mut budget = raw_len;
            if let Some(rem) = remaining {
                budget = budget.min(rem / related_left.max(1));
            }
            if let Some(per) = opts.max_chars_per_result {
                budget = budget.min(per);
            }
            let shown = if bounded {
                passages::select_relevant_passages(raw, query, budget as i64, 1_200, false, false)
            } else {
                raw.to_string()
            };
            let shown_len = shown.chars().count();
            if !shown.is_empty() {
                lines.push(format!("    Search snippet: {shown}"));
            }
            if let Some(ref mut rem) = remaining {
                *rem = rem.saturating_sub(shown_len);
            }
            if !raw.is_empty() {
                related_left = related_left.saturating_sub(1);
            }
        }
        let omit = similar_omission(result.similar_snippets_omitted);
        if !omit.is_empty() {
            lines.push(omit);
        }
        if !lines.is_empty() {
            parts[idx].push_str("\n\n");
            parts[idx].push_str(&lines.join("\n"));
        }
    }

    let deadline_hit = search_diag.is_some_and(|d| d.deadline_hit);
    let header = if deadline_hit {
        "Search results (PARTIAL: the wall-clock deadline expired; do not treat source coverage as exhaustive):\n\n"
    } else {
        "Search results:\n\n"
    };
    let mut guidance = String::new();
    if results
        .iter()
        .any(|row| row.source_rank.is_some() || !row.relevance.is_empty())
    {
        guidance.push_str("Source rank is provider order. Relevance describes query matching. Verify facts on the source page.\n");
    }
    if results.iter().any(|row| row.full_content.is_empty()) {
        guidance.push_str(&format!("Use {fetch_tool} to read snippet-only results.\n"));
    }
    if !guidance.is_empty() {
        guidance.push('\n');
    }
    let tail = if follow_up.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", follow_up.trim_end())
    };
    format!(
        "{quality}{header}{guidance}{}{tail}",
        parts.join("\n\n────\n\n")
    )
}

// ═══════════════════════════════════════════════════════
//  Citation Verification & Grounding (`verify/citations.py`)
// ═══════════════════════════════════════════════════════

pub const VERIFIED: &str = "verified";
pub const SUSPICIOUS: &str = "suspicious";
pub const UNVERIFIABLE: &str = "unverifiable";

const STRONG_SIM: f64 = 0.90;
const WEAK_SIM: f64 = 0.55;
const CROSSREF_WORKS: &str = "https://api.crossref.org/works";
const ARXIV_API: &str = "http://export.arxiv.org/api/query";
const S2_SEARCH: &str = "https://api.semanticscholar.org/graph/v1/paper/search";

/// Lowercase, strip non-`[a-z0-9]` runs to single ASCII spaces, and trim
/// (`verify/citations.py::_normalize_title`).
pub fn normalize_title(title: &str) -> String {
    if title.is_empty() {
        return String::new();
    }
    let lowered = chars::lower(title);
    let mut out = String::with_capacity(lowered.len());
    let mut prev_space = true;
    for ch in lowered.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Exact CPython `difflib.SequenceMatcher(None, a, b).ratio()`.
pub fn sequence_matcher_ratio(a: &str, b: &str) -> f64 {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let la = ac.len();
    let lb = bc.len();
    if la + lb == 0 {
        return 1.0;
    }

    let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
    for (i, &ch) in bc.iter().enumerate() {
        b2j.entry(ch).or_default().push(i);
    }

    // CPython autojunk heuristic (`__chain_b`): popular elements in strings >= 200 chars.
    let mut popular: HashSet<char> = HashSet::new();
    if lb >= 200 {
        let ntest = lb / 100 + 1;
        b2j.retain(|&ch, idxs| {
            if idxs.len() > ntest {
                popular.insert(ch);
                false
            } else {
                true
            }
        });
    }

    let find_longest_match =
        |alo: usize, ahi: usize, blo: usize, bhi: usize| -> (usize, usize, usize) {
            let mut besti = alo;
            let mut bestj = blo;
            let mut bestsize = 0usize;
            let mut j2len: HashMap<usize, usize> = HashMap::new();

            for (i, &ch) in ac.iter().enumerate().take(ahi).skip(alo) {
                let mut newj2len: HashMap<usize, usize> = HashMap::new();
                if let Some(positions) = b2j.get(&ch) {
                    for &j in positions {
                        if j < blo {
                            continue;
                        }
                        if j >= bhi {
                            break;
                        }
                        let k = j2len.get(&j.wrapping_sub(1)).copied().unwrap_or(0) + 1;
                        newj2len.insert(j, k);
                        if k > bestsize {
                            besti = i + 1 - k;
                            bestj = j + 1 - k;
                            bestsize = k;
                        }
                    }
                }
                j2len = newj2len;
            }

            // Extend matching block over popular elements if present
            while besti > alo && bestj > blo && ac[besti - 1] == bc[bestj - 1] {
                besti -= 1;
                bestj -= 1;
                bestsize += 1;
            }
            while besti + bestsize < ahi
                && bestj + bestsize < bhi
                && ac[besti + bestsize] == bc[bestj + bestsize]
            {
                bestsize += 1;
            }
            (besti, bestj, bestsize)
        };

    let mut queue: Vec<(usize, usize, usize, usize)> = vec![(0, la, 0, lb)];
    let mut matches = 0usize;
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = find_longest_match(alo, ahi, blo, bhi);
        if k > 0 {
            matches += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }

    (2.0 * matches as f64) / (la + lb) as f64
}

/// Normalized title similarity in `[0, 1]` (`verify/citations.py::_title_similarity`).
pub fn title_similarity(a: &str, b: &str) -> f64 {
    let na = normalize_title(a);
    let nb = normalize_title(b);
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }
    sequence_matcher_ratio(&na, &nb)
}

/// Extract lowercased ASCII surname tokens (`verify/citations.py::_surnames`).
pub fn author_surnames(authors: &[String]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for raw in authors {
        let a = pyre::strip(raw);
        if a.is_empty() {
            continue;
        }
        let surname_raw = if let Some((left, _)) = a.split_once(',') {
            pyre::strip(left)
        } else {
            pyre::split_whitespace(a).last().unwrap_or("")
        };
        let surname: String = chars::lower(surname_raw)
            .chars()
            .filter(|c| c.is_ascii_lowercase())
            .collect();
        if surname.len() >= 2 {
            out.insert(surname);
        }
    }
    out
}

/// Three-state verification verdict (`verified` | `suspicious` | `unverifiable`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VerificationVerdict {
    pub state: String,
    pub tier: Option<u8>,
    pub method: String,
    pub citation: Citation,
    pub reason: String,
    pub http_status: Option<u16>,
    pub doi: String,
    pub arxiv_id: String,
    pub claimed_title: String,
    pub matched_title: String,
    pub matched_doi: String,
    pub title_similarity: Option<f64>,
    pub author_overlap: Option<bool>,
    pub year_match: Option<bool>,
    pub checked: String,
    pub source: String,
}

impl VerificationVerdict {
    fn base(state: &str, cit: &Citation, tier: Option<u8>, method: &str, reason: String) -> Self {
        Self {
            state: state.to_string(),
            tier,
            method: method.to_string(),
            citation: cit.clone(),
            reason,
            http_status: None,
            doi: String::new(),
            arxiv_id: String::new(),
            claimed_title: String::new(),
            matched_title: String::new(),
            matched_doi: String::new(),
            title_similarity: None,
            author_overlap: None,
            year_match: None,
            checked: String::new(),
            source: String::new(),
        }
    }
}

/// Aggregate verification summary (`verify/citations.py::summarize`).
#[derive(Debug, Clone, PartialEq)]
pub struct VerificationSummary {
    pub total: usize,
    pub verified: usize,
    pub suspicious: usize,
    pub unverifiable: usize,
    pub suspicious_items: Vec<VerificationVerdict>,
    pub has_suspicious: bool,
}

/// Evaluate a CrossRef `/works/{doi}` HTTP response (`citations._verify_doi`).
pub fn evaluate_doi_response(cit: &Citation, status: u16, body_json: &str) -> VerificationVerdict {
    let doi = cit.doi.as_str();
    let checked = format!("{CROSSREF_WORKS}/{doi}");
    if status == 404 || status == 410 {
        let mut v = VerificationVerdict::base(
            SUSPICIOUS,
            cit,
            Some(1),
            "doi",
            "DOI does not resolve on CrossRef".to_string(),
        );
        v.http_status = Some(status);
        v.doi = doi.to_string();
        v.checked = checked;
        return v;
    }
    if !(200..300).contains(&status) {
        let mut v = VerificationVerdict::base(
            UNVERIFIABLE,
            cit,
            Some(1),
            "doi",
            format!("CrossRef returned HTTP {status}"),
        );
        v.http_status = Some(status);
        v.doi = doi.to_string();
        return v;
    }
    let Ok(root) = json_lite::parse(body_json) else {
        let mut v = VerificationVerdict::base(
            UNVERIFIABLE,
            cit,
            Some(1),
            "doi",
            "CrossRef JSON parse failed".to_string(),
        );
        v.doi = doi.to_string();
        return v;
    };
    let found_title = root
        .get("message")
        .and_then(|m| m.get_array("title"))
        .and_then(|arr| arr.first())
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_string();

    if !cit.title.is_empty() && !found_title.is_empty() {
        let sim = title_similarity(&cit.title, &found_title);
        if sim < WEAK_SIM {
            let mut v = VerificationVerdict::base(
                SUSPICIOUS,
                cit,
                Some(1),
                "doi",
                "DOI resolves to an unrelated title".to_string(),
            );
            v.http_status = Some(status);
            v.doi = doi.to_string();
            v.claimed_title = cit.title.clone();
            v.matched_title = found_title;
            v.title_similarity = Some(round_py(sim, 3));
            v.checked = checked;
            return v;
        }
        let mut v = VerificationVerdict::base(
            VERIFIED,
            cit,
            Some(1),
            "doi",
            "DOI resolves and title matches".to_string(),
        );
        v.http_status = Some(status);
        v.doi = doi.to_string();
        v.matched_title = found_title;
        v.title_similarity = Some(round_py(sim, 3));
        v.checked = checked;
        return v;
    }

    let mut v =
        VerificationVerdict::base(VERIFIED, cit, Some(1), "doi", "DOI resolves".to_string());
    v.http_status = Some(status);
    v.doi = doi.to_string();
    v.matched_title = found_title;
    v.checked = checked;
    v
}

/// Evaluate an arXiv Atom API HTTP response (`citations._verify_arxiv`).
pub fn evaluate_arxiv_response(cit: &Citation, status: u16, xml_text: &str) -> VerificationVerdict {
    let aid = cit.arxiv_id.as_str();
    let checked = format!("{ARXIV_API}?id_list={aid}");
    if !(200..300).contains(&status) {
        let mut v = VerificationVerdict::base(
            UNVERIFIABLE,
            cit,
            Some(1),
            "arxiv",
            format!("arXiv returned HTTP {status}"),
        );
        v.arxiv_id = aid.to_string();
        return v;
    }
    let lower = xml_text.to_ascii_lowercase();
    if !lower.contains("<feed") {
        let mut v = VerificationVerdict::base(
            UNVERIFIABLE,
            cit,
            Some(1),
            "arxiv",
            "arXiv XML parse failed".to_string(),
        );
        v.arxiv_id = aid.to_string();
        return v;
    }
    let Some(entry_start) = lower.find("<entry") else {
        let mut v = VerificationVerdict::base(
            SUSPICIOUS,
            cit,
            Some(1),
            "arxiv",
            "arXiv id returns no record".to_string(),
        );
        v.arxiv_id = aid.to_string();
        v.checked = checked;
        return v;
    };
    let Some(entry_open_end) = lower[entry_start..].find('>') else {
        let mut v = VerificationVerdict::base(
            UNVERIFIABLE,
            cit,
            Some(1),
            "arxiv",
            "arXiv XML parse failed".to_string(),
        );
        v.arxiv_id = aid.to_string();
        return v;
    };
    let body_start = entry_start + entry_open_end + 1;
    let Some(entry_close) = lower[body_start..].find("</entry>") else {
        let mut v = VerificationVerdict::base(
            UNVERIFIABLE,
            cit,
            Some(1),
            "arxiv",
            "arXiv XML parse failed".to_string(),
        );
        v.arxiv_id = aid.to_string();
        return v;
    };
    let entry_block = &xml_text[body_start..body_start + entry_close];
    let entry_lower = &lower[body_start..body_start + entry_close];
    let found_title = if let Some(ts) = entry_lower.find("<title") {
        if let Some(to) = entry_lower[ts..].find('>') {
            let content_s = ts + to + 1;
            if let Some(tc) = entry_lower[content_s..].find("</title>") {
                decode_xml_entities(&entry_block[content_s..content_s + tc])
                    .trim()
                    .replace('\n', " ")
            } else {
                String::new()
            }
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    if !cit.title.is_empty() && !found_title.is_empty() {
        let sim = title_similarity(&cit.title, &found_title);
        if sim < WEAK_SIM {
            let mut v = VerificationVerdict::base(
                SUSPICIOUS,
                cit,
                Some(1),
                "arxiv",
                "arXiv id resolves to an unrelated title".to_string(),
            );
            v.arxiv_id = aid.to_string();
            v.claimed_title = cit.title.clone();
            v.matched_title = found_title;
            v.title_similarity = Some(round_py(sim, 3));
            v.checked = checked;
            return v;
        }
        let mut v = VerificationVerdict::base(
            VERIFIED,
            cit,
            Some(1),
            "arxiv",
            "arXiv id resolves and title matches".to_string(),
        );
        v.arxiv_id = aid.to_string();
        v.matched_title = found_title;
        v.title_similarity = Some(round_py(sim, 3));
        v.checked = checked;
        return v;
    }

    let mut v = VerificationVerdict::base(
        VERIFIED,
        cit,
        Some(1),
        "arxiv",
        "arXiv id resolves".to_string(),
    );
    v.arxiv_id = aid.to_string();
    v.matched_title = found_title;
    v.checked = checked;
    v
}

/// Evaluate a CrossRef title-search JSON response (`citations._verify_title_crossref`).
pub fn evaluate_crossref_title_response(
    cit: &Citation,
    status: u16,
    body_json: &str,
) -> VerificationVerdict {
    if !(200..300).contains(&status) {
        return VerificationVerdict::base(
            UNVERIFIABLE,
            cit,
            Some(2),
            "crossref_title",
            format!("CrossRef returned HTTP {status}"),
        );
    }
    let Ok(root) = json_lite::parse(body_json) else {
        return VerificationVerdict::base(
            UNVERIFIABLE,
            cit,
            Some(2),
            "crossref_title",
            "CrossRef JSON parse failed".to_string(),
        );
    };
    let items = root
        .get("message")
        .and_then(|m| m.get_array("items"))
        .unwrap_or(&[]);

    let mut best: Option<&JsonValue> = None;
    let mut best_sim = 0.0_f64;
    for it in items {
        let cand = it
            .get_array("title")
            .and_then(|arr| arr.first())
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let sim = title_similarity(&cit.title, cand);
        if sim > best_sim {
            best_sim = sim;
            best = Some(it);
        }
    }
    let Some(best_val) = best else {
        let mut v = VerificationVerdict::base(
            UNVERIFIABLE,
            cit,
            Some(2),
            "crossref_title",
            "no CrossRef candidates".to_string(),
        );
        v.checked = CROSSREF_WORKS.to_string();
        return v;
    };

    let best_title = best_val
        .get_array("title")
        .and_then(|arr| arr.first())
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_string();
    let mut cand_authors = Vec::new();
    if let Some(authors) = best_val.get_array("author") {
        for a in authors {
            let given = a.get_str("given").unwrap_or("");
            let family = a.get_str("family").unwrap_or("");
            let nm = format!("{given} {family}");
            let trimmed = pyre::strip(&nm);
            if !trimmed.is_empty() {
                cand_authors.push(trimmed.to_string());
            }
        }
    }
    let yr = best_val
        .get("issued")
        .and_then(|i| i.get_array("date-parts"))
        .and_then(|dp| dp.first())
        .and_then(JsonValue::as_array)
        .and_then(|row| row.first())
        .and_then(JsonValue::as_i64)
        .map(|y| y.to_string())
        .unwrap_or_default();

    let cit_surnames = author_surnames(&cit.authors);
    let cand_surnames = author_surnames(&cand_authors);
    let author_overlap = cit_surnames.intersection(&cand_surnames).next().is_some();
    let year_match = !cit.year.is_empty() && !yr.is_empty() && cit.year == yr;

    let (state, reason) = if best_sim >= STRONG_SIM {
        (VERIFIED, "strong title match")
    } else if best_sim >= WEAK_SIM && (author_overlap || year_match) {
        (VERIFIED, "title match corroborated by author/year")
    } else {
        (
            UNVERIFIABLE,
            "no strong title match (treated as coverage gap, not fabrication)",
        )
    };

    let mut v =
        VerificationVerdict::base(state, cit, Some(2), "crossref_title", reason.to_string());
    v.checked = CROSSREF_WORKS.to_string();
    v.matched_title = best_title;
    v.matched_doi = best_val.get_str("DOI").unwrap_or("").to_string();
    v.title_similarity = Some(round_py(best_sim, 3));
    v.author_overlap = Some(author_overlap);
    v.year_match = Some(year_match);
    v
}

/// Evaluate a Semantic Scholar title-search JSON response (`citations._verify_title_s2`).
pub fn evaluate_s2_title_response(
    cit: &Citation,
    status: u16,
    body_json: &str,
) -> Option<VerificationVerdict> {
    if status == 429 || !(200..300).contains(&status) {
        return None;
    }
    let root = json_lite::parse(body_json).ok()?;
    let items = root.get_array("data").unwrap_or(&[]);

    let mut best: Option<&JsonValue> = None;
    let mut best_sim = 0.0_f64;
    for it in items {
        let cand = it.get_str("title").unwrap_or("");
        let sim = title_similarity(&cit.title, cand);
        if sim > best_sim {
            best_sim = sim;
            best = Some(it);
        }
    }
    let Some(best_val) = best else {
        let mut v = VerificationVerdict::base(
            UNVERIFIABLE,
            cit,
            Some(2),
            "s2_title",
            "no Semantic Scholar candidates".to_string(),
        );
        v.checked = S2_SEARCH.to_string();
        return Some(v);
    };

    let best_title = best_val.get_str("title").unwrap_or("").to_string();
    let yr = best_val
        .get_i64("year")
        .map(|y| y.to_string())
        .unwrap_or_default();
    let year_match = !cit.year.is_empty() && !yr.is_empty() && cit.year == yr;

    let (state, reason) = if best_sim >= STRONG_SIM {
        (VERIFIED, "strong title match on Semantic Scholar")
    } else if best_sim >= WEAK_SIM && year_match {
        (
            VERIFIED,
            "title match on Semantic Scholar corroborated by year",
        )
    } else {
        (
            UNVERIFIABLE,
            "no strong Semantic Scholar match (coverage gap, not fabrication)",
        )
    };

    let mut v = VerificationVerdict::base(state, cit, Some(2), "s2_title", reason.to_string());
    v.checked = S2_SEARCH.to_string();
    v.matched_title = best_title;
    v.title_similarity = Some(round_py(best_sim, 3));
    v.year_match = Some(year_match);
    v.source = "Semantic Scholar".to_string();
    Some(v)
}

/// Aggregate verification verdicts into counts + suspicious list
/// (`verify/citations.py::summarize`).
pub fn summarize_verdicts(verdicts: &[VerificationVerdict]) -> VerificationSummary {
    let mut verified = 0;
    let mut suspicious = 0;
    let mut unverifiable = 0;
    let mut suspicious_items = Vec::new();
    for v in verdicts {
        match v.state.as_str() {
            VERIFIED => verified += 1,
            SUSPICIOUS => {
                suspicious += 1;
                suspicious_items.push(v.clone());
            }
            _ => unverifiable += 1,
        }
    }
    let has_suspicious = !suspicious_items.is_empty();
    VerificationSummary {
        total: verdicts.len(),
        verified,
        suspicious,
        unverifiable,
        suspicious_items,
        has_suspicious,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_results_with_budgets_and_diagnostics() {
        let mut diag = SearchDiagnostics::default();
        diag.engine_ok.push("Bing".into());
        diag.engine_errors.insert("Brave".into(), "timeout".into());
        diag.engine_error_facts
            .insert("Brave".into(), EngineErrorFact::Timeout);

        let res = vec![SearchCandidate {
            title: "Rust Async".into(),
            url: "https://docs.rs/tokio".into(),
            source: "Bing".into(),
            snippet: "Tokio is an async runtime for Rust.".into(),
            full_content: "Tokio is an async runtime for Rust. ".repeat(40),
            source_rank: Some(1),
            sources: vec!["Bing".into(), "Brave".into()],
            ..Default::default()
        }];
        let out = format_search_for_tool_response(
            &res,
            Some(&diag),
            "rust tokio",
            &FormatOptions {
                max_chars_per_result: Some(120),
                max_total_content_chars: Some(120),
                fetch_tool_name: "fetch_url".into(),
            },
        );
        assert!(out.contains("Search coverage: result-bearing engines=Bing; failed=Brave"));
        assert!(out.contains("Engine failure facts: Brave=timeout."));
        assert!(out.contains("Authority: Unverified — reference/documentation host heuristic"));
        assert!(out.contains("Query-Focused Excerpts"));
        assert!(out.contains("remaining page omitted"));
    }

    #[test]
    fn prints_search_results_before_unverified_leads_with_one_read_instruction() {
        let result = SearchCandidate {
            title: "Public source".into(),
            url: "https://example.org/report".into(),
            source: "Bing".into(),
            relevance: "lexical_match".into(),
            source_rank: Some(1),
            snippet: "An official listing lead".into(),
            ..Default::default()
        };
        let diagnostics = SearchDiagnostics {
            unverified_count: 1,
            unverified_candidates: vec![UnverifiedCandidate {
                title: "A weak lead".into(),
                url: "https://example.org/lead".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let text = format_search_for_tool_response(
            &[result.clone(), result],
            Some(&diagnostics),
            "public report",
            &FormatOptions {
                fetch_tool_name: "web_fetch".into(),
                ..Default::default()
            },
        );
        assert_eq!(text.matches("Use web_fetch").count(), 1);
        assert_eq!(text.matches("Snippet-only").count(), 2);
        assert!(
            text.find("URL: https://example.org/report").unwrap()
                < text
                    .find("Candidate for follow-up: https://example.org/lead")
                    .unwrap()
        );
    }

    #[test]
    fn sequence_matcher_and_citation_verdicts() {
        assert_eq!(
            title_similarity("Attention Is All You Need", "attention is all you need!"),
            1.0
        );
        let sim = title_similarity(
            "Attention Is All You Need",
            "Attention Is Nearly All You Need",
        );
        assert!(sim > 0.85 && sim < 1.0);

        let cit = Citation {
            key: "vaswani2017".into(),
            title: "Attention Is All You Need".into(),
            authors: vec!["Ashish Vaswani".into()],
            year: "2017".into(),
            doi: "10.5555/1234".into(),
            arxiv_id: "1706.03762".into(),
            entry_type: "article".into(),
            raw: String::new(),
        };
        let v404 = evaluate_doi_response(&cit, 404, "");
        assert_eq!(v404.state, SUSPICIOUS);
        let vok = evaluate_doi_response(
            &cit,
            200,
            r#"{"message":{"title":["Attention Is All You Need"]}}"#,
        );
        assert_eq!(vok.state, VERIFIED);
        let vbad = evaluate_doi_response(
            &cit,
            200,
            r#"{"message":{"title":["Completely Different Paper About Botany"]}}"#,
        );
        assert_eq!(vbad.state, SUSPICIOUS);

        let sum = summarize_verdicts(&[vok, vbad]);
        assert_eq!(sum.total, 2);
        assert_eq!(sum.verified, 1);
        assert_eq!(sum.suspicious, 1);
        assert!(sum.has_suspicious);
    }

    #[test]
    fn verifies_arxiv_and_s2_and_formats_empty_deadline_diagnostics() {
        let cit = Citation {
            key: "k1".into(),
            title: "Attention Is All You Need".into(),
            authors: vec!["Ashish Vaswani".into()],
            year: "2017".into(),
            doi: String::new(),
            arxiv_id: "1706.03762".into(),
            entry_type: "article".into(),
            raw: String::new(),
        };
        let empty_feed = r#"<feed xmlns="http://www.w3.org/2005/Atom"></feed>"#;
        assert_eq!(
            evaluate_arxiv_response(&cit, 200, empty_feed).state,
            SUSPICIOUS
        );
        let ok_feed = r#"<feed><entry><title>Attention Is All You Need</title></entry></feed>"#;
        assert_eq!(evaluate_arxiv_response(&cit, 200, ok_feed).state, VERIFIED);

        let s2_ok = r#"{"data":[{"title":"Attention Is All You Need","year":2017}]}"#;
        assert_eq!(
            evaluate_s2_title_response(&cit, 200, s2_ok).unwrap().state,
            VERIFIED
        );
        assert!(evaluate_s2_title_response(&cit, 429, "").is_none());

        let diag = SearchDiagnostics {
            reason: "query_too_long".into(),
            deadline_hit: true,
            ..Default::default()
        };
        let empty_msg =
            format_search_for_tool_response(&[], Some(&diag), "q", &FormatOptions::default());
        assert!(empty_msg.contains("Shorten the query"));

        let res = vec![SearchCandidate {
            title: "T".into(),
            url: "https://example.com".into(),
            source: "Bing".into(),
            snippet: "S".into(),
            ..Default::default()
        }];
        let partial_msg =
            format_search_for_tool_response(&res, Some(&diag), "q", &FormatOptions::default());
        assert!(partial_msg.contains("PARTIAL: the wall-clock deadline expired"));
    }
}
