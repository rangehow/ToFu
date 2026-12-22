//! Literature bibliometrics, discovery query diversification & corpus deduplication,
//! capability catalog ranking & validation, and manuscript LaTeX scaffolding & ZIP export
//! (ports `packages/tofu-research/src/research`, `packages/tofu-research/src/research`,
//! `packages/tofu-research/src/research`, `packages/tofu-research/src/research`).

use crate::error::ResearchResult;
use crate::json_util::{as_exact_i64, canonical_json_unsorted, sha256_hex, truncate_chars};
use crate::research::contracts::{
    normalize_arxiv_id, MAX_RESEARCH_DISCOVERY_QUERIES, MAX_RESEARCH_SEED_PAPERS,
};
use crate::research::decisions::value_to_str_or_empty;
use crate::research::program::normalize_program_fields;
use crate::zip_util::{build_deterministic_zip, ZipEntryOut};
use base64::Engine;
use percent_encoding::percent_decode_str;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

// ── Literature helpers (`packages/tofu-research/src/research`) ───────────────────────

fn re_doi_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:https?://(?:dx\.)?doi\.org/|doi:\s*)")
            .expect("valid static regex: doi_prefix")
    })
}

fn re_doi_valid() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^10\.\d{4,9}/\S+$").expect("valid static regex: doi_valid"))
}

fn re_iso_date() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d{4}-\d{2}-\d{2}(?:T.*)?$").expect("valid static regex: iso_date")
    })
}

fn re_word_hyphen() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\w-]+").expect("valid static regex: word_hyphen"))
}

fn re_s2_id() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9]{1,64}$").expect("valid static regex: s2_id"))
}

fn re_cap_token() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[a-z0-9_.-]+").expect("valid static regex: cap_token"))
}

pub fn normalize_doi(value: &Value) -> String {
    let Some(raw) = value.as_str() else {
        return String::new();
    };
    let unquoted = percent_decode_str(raw.trim())
        .decode_utf8_lossy()
        .to_lowercase();
    let cleaned = re_doi_prefix().replace(&unquoted, "").into_owned();
    if cleaned.chars().count() <= 256 && re_doi_valid().is_match(&cleaned) {
        cleaned
    } else {
        String::new()
    }
}

pub fn nonnegative_integer(value: &Value) -> Option<i64> {
    as_exact_i64(value).filter(|&v| v >= 0)
}

pub fn bibliometrics(item: &Value) -> Value {
    let empty = Map::new();
    let obj = item.as_object().unwrap_or(&empty);
    let mut year = obj.get("year").and_then(nonnegative_integer);
    if year.is_none() {
        if let Some(published) = obj.get("published").and_then(Value::as_str) {
            if re_iso_date().is_match(published) {
                year = published[..4].parse::<i64>().ok();
            }
        }
    }
    let valid_year = year.filter(|&y| y <= 9999);
    let count = obj.get("citation_count").and_then(nonnegative_integer);
    let source_raw = obj
        .get("metadata_source")
        .map(value_to_str_or_empty)
        .filter(|s| !s.is_empty())
        .or_else(|| obj.get("source").map(value_to_str_or_empty))
        .unwrap_or_default();
    let source = truncate_chars(&source_raw, 80);
    let venue = obj
        .get("venue")
        .and_then(Value::as_str)
        .map(|s| truncate_chars(s, 500))
        .unwrap_or_default();
    let cc_source = if count.is_some() {
        let cs = obj
            .get("citation_count_source")
            .map(value_to_str_or_empty)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| source.clone());
        truncate_chars(&cs, 80)
    } else {
        String::new()
    };
    json!({
        "year": valid_year,
        "venue": venue,
        "citation_count": count,
        "metadata_source": source,
        "citation_count_source": cc_source,
    })
}

pub fn semantic_record(item: &Value) -> Value {
    let empty = Map::new();
    let obj = item.as_object().unwrap_or(&empty);
    let ext = obj
        .get("externalIds")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let pv = obj
        .get("publicationVenue")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let venue = obj
        .get("venue")
        .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
        .cloned()
        .unwrap_or_else(|| {
            pv.get("name")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()))
        });
    json!({
        "arxiv_id": ext.get("ArXiv").cloned().unwrap_or_else(|| Value::String(String::new())),
        "doi": ext.get("DOI").cloned().unwrap_or_else(|| Value::String(String::new())),
        "semantic_scholar_id": obj.get("paperId").cloned().unwrap_or_else(|| Value::String(String::new())),
        "title": obj.get("title").cloned().unwrap_or_else(|| Value::String(String::new())),
        "abstract": obj.get("abstract").cloned().unwrap_or_else(|| Value::String(String::new())),
        "year": obj.get("year").cloned().unwrap_or(Value::Null),
        "source": "semantic_scholar",
        "venue": venue,
        "citation_count": obj.get("citationCount").and_then(nonnegative_integer),
    })
}

pub fn crossref_record(item: &Value) -> Value {
    let empty = Map::new();
    let obj = item.as_object().unwrap_or(&empty);
    let title = obj
        .get("title")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let date = obj
        .get("published")
        .filter(|v| v.is_object())
        .or_else(|| obj.get("issued").filter(|v| v.is_object()))
        .and_then(Value::as_object);
    let year = date
        .and_then(|d| d.get("date-parts"))
        .and_then(Value::as_array)
        .and_then(|parts| parts.first())
        .and_then(Value::as_array)
        .and_then(|first| first.first())
        .cloned()
        .unwrap_or(Value::Null);
    let venue = obj
        .get("container-title")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    json!({
        "doi": obj.get("DOI").cloned().unwrap_or_else(|| Value::String(String::new())),
        "title": title,
        "abstract": obj.get("abstract").cloned().unwrap_or_else(|| Value::String(String::new())),
        "source": "crossref",
        "year": year,
        "venue": venue,
        "citation_count": obj.get("is-referenced-by-count").and_then(nonnegative_integer),
    })
}

fn re_arxiv_in_url() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)arxiv(?:\.org/(?:abs|pdf)/|[./:])(\d{4}\.\d{4,5})")
            .expect("valid static regex: arxiv_in_url")
    })
}

/// Reconstruct an abstract string deterministically from an OpenAlex
/// `abstract_inverted_index` object (`{"word": [pos1, pos2, ...]}`).
pub fn reconstruct_openalex_abstract(inverted: &Value) -> String {
    let Some(map) = inverted.as_object() else {
        return String::new();
    };
    let mut positions: Vec<(usize, &str)> = Vec::new();
    for (word, idxs) in map {
        if let Some(arr) = idxs.as_array() {
            for pos in arr {
                if let Some(p) = pos.as_u64() {
                    positions.push((p as usize, word.as_str()));
                }
            }
        }
    }
    if positions.is_empty() {
        return String::new();
    }
    positions.sort_by_key(|(p, _)| *p);
    positions
        .into_iter()
        .map(|(_, w)| w)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Normalize one OpenAlex `/works` result object into the shared discovery hit schema.
pub fn openalex_record(item: &Value) -> Value {
    let empty = Map::new();
    let obj = item.as_object().unwrap_or(&empty);
    let mut arxiv_id = String::new();
    let mut check_str = |s: &str| {
        if arxiv_id.is_empty() {
            if let Some(caps) = re_arxiv_in_url().captures(s) {
                arxiv_id = caps[1].to_string();
            }
        }
    };
    if let Some(doi) = obj.get("doi").and_then(Value::as_str) {
        check_str(doi);
    }
    if let Some(primary) = obj.get("primary_location").and_then(Value::as_object) {
        if let Some(lp) = primary.get("landing_page_url").and_then(Value::as_str) {
            check_str(lp);
        }
        if let Some(pdf) = primary.get("pdf_url").and_then(Value::as_str) {
            check_str(pdf);
        }
    }
    if let Some(locs) = obj.get("locations").and_then(Value::as_array) {
        for loc in locs {
            if let Some(lo) = loc.as_object() {
                if let Some(lp) = lo.get("landing_page_url").and_then(Value::as_str) {
                    check_str(lp);
                }
                if let Some(pdf) = lo.get("pdf_url").and_then(Value::as_str) {
                    check_str(pdf);
                }
            }
        }
    }
    if let Some(ids) = obj.get("ids").and_then(Value::as_object) {
        for v in ids.values() {
            if let Some(s) = v.as_str() {
                check_str(s);
            }
        }
    }
    let venue = item
        .pointer("/primary_location/source/display_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let abstract_text = obj
        .get("abstract_inverted_index")
        .map(reconstruct_openalex_abstract)
        .unwrap_or_default();
    let doi_raw = obj.get("doi").and_then(Value::as_str).unwrap_or("");
    let doi = normalize_doi(&Value::String(doi_raw.to_string()));
    json!({
        "arxiv_id": arxiv_id,
        "doi": doi,
        "openalex_id": obj.get("id").and_then(Value::as_str).unwrap_or(""),
        "title": obj.get("title").and_then(Value::as_str).unwrap_or(""),
        "abstract": abstract_text,
        "year": obj.get("publication_year").cloned().unwrap_or(Value::Null),
        "source": "openalex",
        "venue": venue,
        "citation_count": obj.get("cited_by_count").and_then(nonnegative_integer),
    })
}

/// True when `venue` matches a CCF-A main conference (official 7th edition AI/ML/NLP/CV/DM/Systems/DB/SE/Security).
/// Current calendar year in UTC (derived from system clock, avoiding stale hardcoded years).
pub fn current_utc_year() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(1_767_225_600);
    1970 + (secs / 31_556_952)
}

fn frontier_arxiv_prefix(current_year: i64) -> String {
    let yy = (current_year - 1).clamp(2000, 2099) % 100;
    format!("{yy:02}01")
}

/// Build taxonomy-aware multi-angle literature survey queries covering core problem,
/// mechanism synonyms, competing baselines, negative/counterevidence studies, and recent surveys.
pub fn build_comprehensive_survey_queries(
    title: &str,
    method_terms: &[String],
    problem_terms: &[String],
) -> Vec<(String, String)> {
    // Academic paper titles often place a literary hook before `:` and the technical
    // descriptors after `:`. Prefer the technical subtitle when non-trivial.
    let technical_span = title
        .split_once(':')
        .map(|(_, rhs)| rhs.trim())
        .filter(|rhs| rhs.split_whitespace().count() >= 3)
        .unwrap_or(title);
    let sanitize_keywords = |raw: &str, max_terms: usize| -> String {
        const STOP: &[&str] = &[
            "the", "and", "for", "with", "from", "into", "under", "over", "via", "using",
            "without", "when", "what", "why", "how", "does", "can", "not", "all", "are", "its",
            "our", "their", "this", "that", "through", "toward", "towards", "beyond", "between",
            "across", "nothing", "paying",
        ];
        raw.chars()
            .map(|c| {
                if c.is_alphanumeric() || c.is_whitespace() || c == '-' {
                    c
                } else {
                    ' '
                }
            })
            .collect::<String>()
            .split_whitespace()
            .filter(|w| {
                let lc = w.to_ascii_lowercase();
                w.len() >= 2 && !STOP.contains(&lc.as_str())
            })
            .take(max_terms)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let core = sanitize_keywords(technical_span, 6);
    let fallback_core = sanitize_keywords(title, 6);
    let core = if core.is_empty() { fallback_core } else { core };
    let mut out = Vec::new();
    if !core.is_empty() {
        out.push(("direct".to_string(), core.clone()));
    }
    let method_str: String = method_terms
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .take(5)
        .collect::<Vec<_>>()
        .join(" ");
    let problem_str: String = problem_terms
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .take(5)
        .collect::<Vec<_>>()
        .join(" ");
    if !method_str.is_empty() {
        out.push(("mechanism".to_string(), method_str.clone()));
        out.push((
            "competing_baseline".to_string(),
            format!("{method_str} baseline comparison"),
        ));
    }
    if !problem_str.is_empty() {
        out.push((
            "problem_survey".to_string(),
            format!("{problem_str} survey benchmark"),
        ));
        out.push((
            "counterevidence".to_string(),
            format!("{problem_str} failure limitation analysis"),
        ));
    } else if !core.is_empty() {
        out.push(("problem_survey".to_string(), format!("{core} survey")));
        out.push((
            "counterevidence".to_string(),
            format!("{core} limitation failure"),
        ));
    }
    out
}

pub fn is_ccfa_venue(venue: &str) -> bool {
    let lc = venue.to_lowercase();
    if lc.is_empty() || lc.contains("workshop") || lc.contains("findings") {
        return false;
    }
    const MARKERS: &[&str] = &[
        "neurips",
        "neural information processing systems",
        "icml",
        "international conference on machine learning",
        "iclr",
        "international conference on learning representations",
        "cvpr",
        "computer vision and pattern recognition",
        "iccv",
        "international conference on computer vision",
        "annual meeting of the association for computational linguistics",
        "aaai conference on artificial intelligence",
        "sigkdd",
        "knowledge discovery and data mining",
        "sigir",
        "world wide web",
        "the web conference",
        "sigmod",
        "vldb",
        "sosp",
        "osdi",
        "sigcomm",
        "nsdi",
        "usenix security",
        "computer and communications security",
        "ieee symposium on security and privacy",
        "icse",
        "pldi",
        "popl",
        "siggraph",
        "acm multimedia",
    ];
    if MARKERS.iter().any(|m| lc.contains(m)) {
        return true;
    }
    // Exact acronym matches with word boundaries for short acronyms (ACL, KDD, AAAI, WWW, CCS).
    for token in re_word_hyphen().find_iter(&lc) {
        if matches!(token.as_str(), "acl" | "kdd" | "aaai" | "www" | "ccs") {
            return true;
        }
    }
    false
}

// ── Discovery (`packages/tofu-research/src/research`) ─────────────────────────────────

pub const MAX_CITATION_CALLS: usize = 8;
pub const CITATION_CALLS_PER_TARGET: f64 = 0.13;
pub const MAX_CITATION_DEPTH: i64 = 2;
pub const MAX_CORE_PAPERS: usize = 12;

pub fn query_families(direction: &str) -> Vec<Value> {
    let stop: HashSet<&str> = [
        "the", "a", "an", "of", "in", "on", "for", "to", "and", "or", "which", "what", "how",
        "can", "does", "without", "under", "with", "is", "are", "that", "this", "than", "do", "we",
        "it",
    ]
    .into_iter()
    .collect();
    let lower = direction.to_lowercase();
    let mut terms: Vec<String> = Vec::new();
    let mut seen_terms = HashSet::new();
    for m in re_word_hyphen().find_iter(&lower) {
        let w = m.as_str();
        if !stop.contains(w) && seen_terms.insert(w.to_string()) {
            terms.push(w.to_string());
            if terms.len() == 16 {
                break;
            }
        }
    }
    let topic = if terms.is_empty() {
        direction.to_string()
    } else {
        terms.join(" ")
    };
    let variants = [
        ("direct", direction.to_string()),
        ("mechanism", format!("{topic} mechanism analysis")),
        ("baseline", format!("{topic} benchmark comparison")),
        ("counterevidence", format!("{topic} failure limitations")),
        ("survey", format!("{topic} survey review")),
        ("robustness", format!("{topic} robustness generalization")),
    ];
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for (family, q_raw) in variants {
        let query = truncate_chars(&q_raw, 2000);
        let fold = query.to_lowercase();
        if seen.insert(fold) {
            result.push(json!({"family": family, "query": query}));
            if result.len() == MAX_RESEARCH_DISCOVERY_QUERIES {
                break;
            }
        }
    }
    result
}

/// Exact Python `round()` (banker's rounding to nearest even) for `target * 0.13`.
pub fn max_citation_calls(target: i64) -> i64 {
    let scaled = (target as f64) * CITATION_CALLS_PER_TARGET;
    let rounded = scaled.round_ties_even() as i64;
    rounded.max(MAX_CITATION_CALLS as i64)
}

/// Stateful pure-Rust corpus deduplication, alias unification, relevance scoring & graph manager.
#[derive(Debug, Clone)]
pub struct DiscoveryCorpusState {
    query_terms: HashSet<String>,
    pub target: usize,
    pub rows: Vec<(String, Map<String, Value>)>,
    pub aliases: HashMap<String, String>,
    pub edges: Vec<Map<String, Value>>,
    pub visited: HashSet<String>,
}

impl DiscoveryCorpusState {
    pub fn new(query: &str, target: i64) -> Self {
        let clamped = target.clamp(0, MAX_RESEARCH_SEED_PAPERS as i64) as usize;
        let q_lower = query.to_lowercase();
        let query_terms = re_word_hyphen()
            .find_iter(&q_lower)
            .map(|m| m.as_str().to_string())
            .collect();
        Self {
            query_terms,
            target: clamped,
            rows: Vec::new(),
            aliases: HashMap::new(),
            edges: Vec::new(),
            visited: HashSet::new(),
        }
    }

    fn find_row_idx(&self, key: &str) -> Option<usize> {
        self.rows.iter().position(|(k, _)| k == key)
    }

    pub fn count(&self) -> usize {
        self.rows.len()
    }

    fn merge_metadata(row: &mut Map<String, Value>, metadata: &Map<String, Value>) {
        for field in ["year", "venue", "metadata_source"] {
            let empty = match row.get(field) {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.is_empty(),
                _ => false,
            };
            let has_new = match metadata.get(field) {
                None | Some(Value::Null) => false,
                Some(Value::String(s)) => !s.is_empty(),
                _ => true,
            };
            if empty && has_new {
                row.insert(field.into(), metadata[field].clone());
            }
        }
        if row
            .get("citation_count")
            .map(Value::is_null)
            .unwrap_or(true)
            && metadata
                .get("citation_count")
                .map(|v| !v.is_null())
                .unwrap_or(false)
        {
            row.insert("citation_count".into(), metadata["citation_count"].clone());
            row.insert(
                "citation_count_source".into(),
                metadata
                    .get("citation_count_source")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
        }
    }

    pub fn accept(&mut self, hit: &Value, provenance: &Value) -> (Option<String>, bool) {
        let Some(hit_obj) = hit.as_object() else {
            return (None, false);
        };
        let aid = normalize_arxiv_id(hit_obj.get("arxiv_id").unwrap_or(&Value::Null));
        let doi = normalize_doi(hit_obj.get("doi").unwrap_or(&Value::Null));
        let sid = hit_obj
            .get("semantic_scholar_id")
            .and_then(Value::as_str)
            .filter(|s| re_s2_id().is_match(s))
            .unwrap_or("")
            .to_string();
        let mut ids: Vec<String> = Vec::new();
        if !doi.is_empty() {
            ids.push(format!("doi:{doi}"));
        }
        if !aid.is_empty() {
            ids.push(format!("arxiv:{aid}"));
        }
        if !sid.is_empty() {
            ids.push(format!("s2:{sid}"));
        }
        if ids.is_empty() {
            return (None, false);
        }
        let mut existing: Vec<String> = Vec::new();
        for id in &ids {
            if let Some(target_key) = self.aliases.get(id) {
                if !existing.contains(target_key) {
                    existing.push(target_key.clone());
                }
            }
        }
        let key = if !existing.is_empty() {
            existing[0].clone()
        } else {
            ids[0].clone()
        };
        let added = existing.is_empty();
        let prov_obj = provenance.as_object();
        let prov_depth = prov_obj
            .and_then(|p| p.get("depth"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if added {
            let mut row = Map::new();
            row.insert("paper_id".into(), Value::String(key.clone()));
            row.insert("arxiv_id".into(), Value::String(String::new()));
            row.insert("doi".into(), Value::String(String::new()));
            row.insert("semantic_scholar_id".into(), Value::String(String::new()));
            row.insert("title".into(), Value::String(String::new()));
            row.insert("abstract".into(), Value::String(String::new()));
            row.insert("query_families".into(), Value::Array(Vec::new()));
            row.insert("retrieval_provenance".into(), Value::Array(Vec::new()));
            row.insert(
                "reading_status".into(),
                Value::String("metadata_only".into()),
            );
            row.insert("depth".into(), json!(prov_depth));
            self.rows.push((key.clone(), row));
        }

        // Unify duplicate nodes bridged by shared identifiers
        for duplicate in existing.iter().skip(1) {
            if let Some(dup_idx) = self.find_row_idx(duplicate) {
                let (_, other) = self.rows.remove(dup_idx);
                let Some(main_idx) = self.find_row_idx(&key) else {
                    continue;
                };
                let row = &mut self.rows[main_idx].1;
                Self::merge_metadata(row, &other);
                for field in [
                    "arxiv_id",
                    "doi",
                    "semantic_scholar_id",
                    "title",
                    "abstract",
                ] {
                    if row
                        .get(field)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .is_empty()
                    {
                        if let Some(v) = other.get(field).and_then(Value::as_str) {
                            if !v.is_empty() {
                                row.insert(field.into(), Value::String(v.to_string()));
                            }
                        }
                    }
                }
                if let Some(other_prov) =
                    other.get("retrieval_provenance").and_then(Value::as_array)
                {
                    if let Some(rp) = row
                        .get_mut("retrieval_provenance")
                        .and_then(Value::as_array_mut)
                    {
                        rp.extend(other_prov.iter().cloned());
                    }
                }
                if let Some(other_qf) = other.get("query_families").and_then(Value::as_array) {
                    if let Some(qf) = row.get_mut("query_families").and_then(Value::as_array_mut) {
                        for item in other_qf {
                            if !qf.contains(item) {
                                qf.push(item.clone());
                            }
                        }
                    }
                }
                let cur_d = row.get("depth").and_then(Value::as_i64).unwrap_or(0);
                let oth_d = other.get("depth").and_then(Value::as_i64).unwrap_or(0);
                row.insert("depth".into(), json!(cur_d.min(oth_d)));
                for old in self.aliases.values_mut() {
                    if old == duplicate {
                        *old = key.clone();
                    }
                }
                for edge in &mut self.edges {
                    for field in ["from", "to"] {
                        if edge.get(field).and_then(Value::as_str) == Some(duplicate.as_str()) {
                            edge.insert(field.into(), Value::String(key.clone()));
                        }
                    }
                }
            }
        }

        for id in ids {
            self.aliases.insert(id, key.clone());
        }

        let Some(main_idx) = self.find_row_idx(&key) else {
            return (None, false);
        };
        let row = &mut self.rows[main_idx].1;
        let abstract_val = hit_obj
            .get("abstract")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| hit_obj.get("summary").and_then(Value::as_str));
        let field_values: [(&str, Option<&str>, usize); 5] = [
            ("arxiv_id", Some(aid.as_str()), 1000),
            ("doi", Some(doi.as_str()), 1000),
            ("semantic_scholar_id", Some(sid.as_str()), 1000),
            ("title", hit_obj.get("title").and_then(Value::as_str), 1000),
            ("abstract", abstract_val, 2000),
        ];
        for (field, val_opt, limit) in field_values {
            if row
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
            {
                if let Some(val) = val_opt {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        row.insert(field.into(), Value::String(truncate_chars(trimmed, limit)));
                    }
                }
            }
        }
        let bib = bibliometrics(hit);
        if let Some(bib_obj) = bib.as_object() {
            Self::merge_metadata(row, bib_obj);
        }
        for (field, default) in [
            ("year", Value::Null),
            ("venue", Value::String(String::new())),
            ("citation_count", Value::Null),
            ("metadata_source", Value::String(String::new())),
            ("citation_count_source", Value::String(String::new())),
        ] {
            row.entry(field.to_string()).or_insert(default);
        }
        let has_aid = !row
            .get("arxiv_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty();
        row.insert("ingest_supported".into(), Value::Bool(has_aid));

        let mut receipt = prov_obj.cloned().unwrap_or_default();
        let src_str = hit_obj
            .get("source")
            .map(value_to_str_or_empty)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "injected_search".to_string());
        receipt.insert("source".into(), Value::String(truncate_chars(&src_str, 80)));
        let receipt_val = Value::Object(receipt);
        if let Some(rp) = row
            .get_mut("retrieval_provenance")
            .and_then(Value::as_array_mut)
        {
            if !rp.contains(&receipt_val) {
                rp.push(receipt_val);
            }
        }
        if let Some(fam) = prov_obj
            .and_then(|p| p.get("family"))
            .filter(|v| !value_to_str_or_empty(v).is_empty())
        {
            if let Some(qf) = row.get_mut("query_families").and_then(Value::as_array_mut) {
                if !qf.contains(fam) {
                    qf.push(fam.clone());
                }
            }
        }

        (Some(key), added)
    }

    pub fn add_citation_edge(&mut self, parent_raw: &str, key: &str, direction: &str) {
        let parent = self
            .aliases
            .get(parent_raw)
            .cloned()
            .unwrap_or_else(|| parent_raw.to_string());
        if key.is_empty() || key == parent {
            return;
        }
        let mut edge = Map::new();
        if direction == "references" {
            edge.insert("from".into(), Value::String(parent));
            edge.insert("to".into(), Value::String(key.to_string()));
        } else {
            edge.insert("from".into(), Value::String(key.to_string()));
            edge.insert("to".into(), Value::String(parent));
        }
        edge.insert("relation".into(), Value::String("cites".into()));
        if !self.edges.contains(&edge) {
            self.edges.push(edge);
        }
    }

    fn relevance(&self, row: &Map<String, Value>) -> f64 {
        let title = row.get("title").and_then(Value::as_str).unwrap_or("");
        let abs = row.get("abstract").and_then(Value::as_str).unwrap_or("");
        let combined = format!("{title} {abs}").to_lowercase();
        let words: HashSet<&str> = re_word_hyphen()
            .find_iter(&combined)
            .map(|m| m.as_str())
            .collect();
        let overlap = self
            .query_terms
            .iter()
            .filter(|t| words.contains(t.as_str()))
            .count();
        (overlap as f64) / (self.query_terms.len().max(1) as f64)
    }

    /// Composite field-mastery score balancing topic relevance with scholarly
    /// citation impact (`ln(1 + cites)`), frontier recency (`current_year - 1..=current_year`),
    /// and CCF-A venue authority. Zero relevance stays near zero so off-topic
    /// high-citation papers never hijack the corpus.
    pub fn mastery_score(&self, row: &Map<String, Value>, current_year: i64) -> f64 {
        let rel = self.relevance(row);
        if rel <= 0.0 {
            return 0.0;
        }
        let cites = row
            .get("citation_count")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0) as f64;
        let impact = (1.0 + cites).ln() / 10.0; // ~0.69 at 1k cites, ~0.92 at 10k cites
        let year = row.get("year").and_then(Value::as_i64).unwrap_or(0);
        let aid = row.get("arxiv_id").and_then(Value::as_str).unwrap_or("");
        let recent_prefix = frontier_arxiv_prefix(current_year);
        let recent_arxiv = aid
            .as_bytes()
            .get(..4)
            .is_some_and(|p| p.iter().all(u8::is_ascii_digit) && p >= recent_prefix.as_bytes());
        let recency = if year >= current_year - 1 || recent_arxiv {
            0.20
        } else if year >= current_year - 2 {
            0.08
        } else {
            0.0
        };
        let venue = row.get("venue").and_then(Value::as_str).unwrap_or("");
        let venue_signal = if is_ccfa_venue(venue) { 0.15 } else { 0.0 };
        rel * (1.0 + impact + recency + venue_signal)
    }

    /// Select a balanced field-mastery corpus of arXiv-ingestible papers:
    /// 1) explicit user seeds,
    /// 2) top relevant high-citation / CCF-A landmarks (up to 1/3 of remaining slots),
    /// 3) top relevant recent frontier SOTA papers (up to 1/3 of remaining slots),
    /// 4) remaining slots by composite mastery score.
    pub fn select_balanced_corpus(
        &self,
        explicit_seeds: &[String],
        target: usize,
        current_year: i64,
    ) -> Vec<Value> {
        let mut selected: Vec<Value> = Vec::new();
        let mut chosen: HashSet<String> = HashSet::new();
        for seed in explicit_seeds {
            if chosen.insert(seed.clone()) {
                selected.push(json!({"arxiv_id": seed, "title": "", "selection_role": "seed"}));
            }
        }
        if selected.len() >= target {
            selected.truncate(target);
            return selected;
        }
        let remaining = target - selected.len();
        let candidates: Vec<(usize, &Map<String, Value>, f64, f64)> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(idx, (pid, row))| {
                let aid = row.get("arxiv_id").and_then(Value::as_str).unwrap_or("");
                let doi = row.get("doi").and_then(Value::as_str).unwrap_or("");
                let venue_str = row.get("venue").and_then(Value::as_str).unwrap_or("");
                let has_abstract = row
                    .get("abstract")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                let key = if !aid.is_empty() {
                    aid
                } else if !doi.is_empty() && (is_ccfa_venue(venue_str) || has_abstract) {
                    doi
                } else if !pid.is_empty() && is_ccfa_venue(venue_str) && has_abstract {
                    pid.as_str()
                } else {
                    return None;
                };
                if chosen.contains(key) {
                    return None;
                }
                Some((
                    idx,
                    row,
                    self.relevance(row),
                    self.mastery_score(row, current_year),
                ))
            })
            .collect();

        let push_row = |selected: &mut Vec<Value>,
                        chosen: &mut HashSet<String>,
                        row: &Map<String, Value>,
                        role: &str| {
            let aid = row.get("arxiv_id").and_then(Value::as_str).unwrap_or("");
            let doi = row.get("doi").and_then(Value::as_str).unwrap_or("");
            let pid = row.get("paper_id").and_then(Value::as_str).unwrap_or("");
            let dedup_key = if !aid.is_empty() {
                aid
            } else if !doi.is_empty() {
                doi
            } else {
                pid
            };
            if !dedup_key.is_empty() && chosen.insert(dedup_key.to_string()) {
                selected.push(json!({
                    "arxiv_id": aid,
                    "doi": doi,
                    "paper_id": pid,
                    "title": row.get("title").and_then(Value::as_str).unwrap_or(""),
                    "year": row.get("year").cloned().unwrap_or(Value::Null),
                    "venue": row.get("venue").and_then(Value::as_str).unwrap_or(""),
                    "citation_count": row.get("citation_count").cloned().unwrap_or(Value::Null),
                    "open_access_pdf": row.get("open_access_pdf").cloned().unwrap_or(Value::Null),
                    "abstract": row.get("abstract").cloned().unwrap_or(Value::Null),
                    "selection_role": role,
                }));
            }
        };

        let landmark_quota = remaining / 3;
        let frontier_quota = remaining / 3;

        // Pass 1: Seminal high-impact / CCF-A landmarks
        let mut landmarks: Vec<_> = candidates
            .iter()
            .filter(|(_, row, rel, _)| {
                *rel > 0.0
                    && (row
                        .get("citation_count")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        >= 50
                        || is_ccfa_venue(row.get("venue").and_then(Value::as_str).unwrap_or("")))
            })
            .collect();
        landmarks.sort_by(|a, b| {
            let ca =
                a.1.get("citation_count")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
            let cb =
                b.1.get("citation_count")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
            b.3.partial_cmp(&a.3)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| cb.cmp(&ca))
                .then_with(|| a.0.cmp(&b.0))
        });
        for (_, row, _, _) in landmarks.into_iter().take(landmark_quota) {
            if selected.len() >= target {
                break;
            }
            push_row(&mut selected, &mut chosen, row, "landmark");
        }

        // Pass 2: Frontier recent SOTA (current_year - 1 ..= current_year)
        let recent_prefix = frontier_arxiv_prefix(current_year);
        let mut frontier: Vec<_> = candidates
            .iter()
            .filter(|(_, row, rel, _)| {
                let yr = row.get("year").and_then(Value::as_i64).unwrap_or(0);
                let aid = row.get("arxiv_id").and_then(Value::as_str).unwrap_or("");
                let recent_aid = aid.as_bytes().get(..4).is_some_and(|p| {
                    p.iter().all(u8::is_ascii_digit) && p >= recent_prefix.as_bytes()
                });
                *rel > 0.0 && (yr >= current_year - 1 || recent_aid)
            })
            .collect();
        frontier.sort_by(|a, b| {
            b.2.partial_cmp(&a.2)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| a.0.cmp(&b.0))
        });
        for (_, row, _, _) in frontier.into_iter().take(frontier_quota) {
            if selected.len() >= target {
                break;
            }
            push_row(&mut selected, &mut chosen, row, "frontier");
        }

        // Pass 3: Remaining slots ranked by composite mastery score then relevance
        let mut rest = candidates;
        rest.sort_by(|a, b| {
            b.3.partial_cmp(&a.3)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| a.0.cmp(&b.0))
        });
        for (_, row, _, _) in rest {
            if selected.len() >= target {
                break;
            }
            push_row(&mut selected, &mut chosen, row, "relevance_mastery");
        }
        selected
    }

    pub fn next_graph_core(&mut self) -> Option<Value> {
        let mut candidates: Vec<(usize, f64, i64, String)> = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(idx, (pid, row))| {
                let depth = row.get("depth").and_then(Value::as_i64).unwrap_or(0);
                if depth < MAX_CITATION_DEPTH && !self.visited.contains(pid) {
                    Some((idx, self.relevance(row), depth, pid.clone()))
                } else {
                    None
                }
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        candidates.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.3.cmp(&b.3))
        });
        let (idx, _, _, pid) = candidates.remove(0);
        self.visited.insert(pid);
        Some(Value::Object(self.rows[idx].1.clone()))
    }

    pub fn finalize(
        &self,
        rounds: Vec<Value>,
        statuses: Vec<Value>,
        graph_calls: i64,
        graph_enabled: bool,
        stop_reason: &str,
    ) -> Value {
        let mut indexed: Vec<(usize, f64)> = self
            .rows
            .iter()
            .enumerate()
            .map(|(idx, (_, row))| (idx, self.relevance(row)))
            .collect();
        indexed.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });

        let mut papers = Vec::with_capacity(indexed.len());
        let mut core_ids = Vec::new();
        for (rank, (idx, rel)) in indexed.into_iter().enumerate() {
            let mut paper = self.rows[idx].1.clone();
            if let Some(rp) = paper
                .get_mut("retrieval_provenance")
                .and_then(Value::as_array_mut)
            {
                for receipt in rp.iter_mut() {
                    if let Some(robj) = receipt.as_object_mut() {
                        if let Some(pid) = robj.get("parent_id").and_then(Value::as_str) {
                            let resolved = self
                                .aliases
                                .get(pid)
                                .cloned()
                                .unwrap_or_else(|| pid.to_string());
                            robj.insert("parent_id".into(), Value::String(resolved));
                        }
                    }
                }
            }
            let venue_str = paper
                .get("venue")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mastery = self.mastery_score(&paper, current_utc_year());
            paper.insert("relevance_score".into(), json!(rel));
            paper.insert(
                "mastery_score".into(),
                json!((mastery * 1000.0).round() / 1000.0),
            );
            paper.insert(
                "is_ccfa_venue".into(),
                Value::Bool(is_ccfa_venue(&venue_str)),
            );
            paper.insert("selected_core".into(), Value::Bool(rank < MAX_CORE_PAPERS));
            if rank < MAX_CORE_PAPERS {
                if let Some(pid) = paper.get("paper_id").and_then(Value::as_str) {
                    core_ids.push(Value::String(pid.to_string()));
                }
            }
            papers.push(Value::Object(paper));
        }

        let mut canonical_edges: Vec<Value> = Vec::new();
        for edge in &self.edges {
            if edge.get("from") != edge.get("to") {
                let ev = Value::Object(edge.clone());
                if !canonical_edges.contains(&ev) {
                    canonical_edges.push(ev);
                }
            }
        }

        json!({
            "papers": papers,
            "rounds": rounds,
            "citation_edges": canonical_edges,
            "core_paper_ids": core_ids,
            "source_statuses": statuses,
            "graph_calls": graph_calls,
            "graph_status": if graph_enabled { "enabled" } else { "not_configured" },
            "discovered_count": self.rows.len(),
            "target_count": self.target,
            "stop_reason": stop_reason,
            "coverage_complete": false,
            "coverage_note": "Bounded academic metadata and citation discovery; absence is not evidence of novelty.",
        })
    }
}

// ── Capabilities (`packages/tofu-research/src/research`) ───────────────────────────

pub struct CapabilitySpec {
    pub id: &'static str,
    pub write: bool,
    pub terms: &'static [&'static str],
}

pub const CAPABILITIES: &[CapabilitySpec] = &[
    CapabilitySpec {
        id: "literature.search",
        write: false,
        terms: &["search", "query", "paper", "literature", "scholar", "arxiv"],
    },
    CapabilitySpec {
        id: "literature.read",
        write: false,
        terms: &["read", "fetch", "download", "paper", "pdf", "full text"],
    },
    CapabilitySpec {
        id: "literature.citations",
        write: false,
        terms: &[
            "citation",
            "reference",
            "bibliography",
            "bibtex",
            "cited by",
        ],
    },
    CapabilitySpec {
        id: "experiment.execute",
        write: true,
        terms: &[
            "execute",
            "run",
            "experiment",
            "train",
            "launch",
            "start job",
        ],
    },
    CapabilitySpec {
        id: "experiment.status",
        write: false,
        terms: &["status", "result", "metrics", "experiment", "job"],
    },
    CapabilitySpec {
        id: "experiment.artifacts",
        write: false,
        terms: &["artifact", "output", "result", "file", "download"],
    },
    CapabilitySpec {
        id: "compute.submit",
        write: true,
        terms: &["submit", "launch", "compute", "cluster", "gpu", "job"],
    },
    CapabilitySpec {
        id: "compute.status",
        write: false,
        terms: &["status", "job", "queue", "compute", "cluster"],
    },
    CapabilitySpec {
        id: "evaluation.run",
        write: true,
        terms: &["evaluate", "evaluation", "benchmark", "test", "score"],
    },
    CapabilitySpec {
        id: "figure.render",
        write: true,
        terms: &["figure", "plot", "chart", "visualize", "render"],
    },
    CapabilitySpec {
        id: "publication.push",
        write: true,
        terms: &[
            "publish",
            "upload",
            "sync",
            "project",
            "manuscript",
            "latex",
        ],
    },
];

fn parse_namespaced_mcp_name(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server, tool))
}

fn tool_text(row: &Value) -> String {
    let empty = Map::new();
    let obj = row.as_object().unwrap_or(&empty);
    let func = obj
        .get("openai_def")
        .and_then(Value::as_object)
        .and_then(|d| d.get("function"))
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let meta = obj.get("meta").and_then(Value::as_object).unwrap_or(&empty);
    let workflow = meta
        .get("workflow")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let desc = obj
        .get("description")
        .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
        .or_else(|| func.get("description"))
        .map(value_to_str_or_empty)
        .unwrap_or_default();
    let parts = [
        obj.get("tool_name")
            .map(value_to_str_or_empty)
            .unwrap_or_default(),
        obj.get("namespaced_name")
            .map(value_to_str_or_empty)
            .unwrap_or_default(),
        desc,
        meta.get("capability")
            .map(value_to_str_or_empty)
            .unwrap_or_default(),
        meta.get("capabilities")
            .map(value_to_str_or_empty)
            .unwrap_or_default(),
        workflow
            .get("stage")
            .map(value_to_str_or_empty)
            .unwrap_or_default(),
        workflow
            .get("tags")
            .map(value_to_str_or_empty)
            .unwrap_or_default(),
    ];
    parts.join(" ").to_lowercase()
}

pub fn suggest_capabilities(row: &Value) -> Vec<Value> {
    let text = tool_text(row);
    let tokens: HashSet<&str> = re_cap_token()
        .find_iter(&text)
        .map(|m| m.as_str())
        .collect();
    let mut suggested: Vec<(i64, &str, Vec<&str>)> = Vec::new();
    for cap in CAPABILITIES {
        let mut matched = Vec::new();
        let mut score = 0i64;
        for &term in cap.terms {
            if tokens.contains(term) {
                score += 3;
                matched.push(term);
            } else if term.contains(' ') && text.contains(term) {
                score += 4;
                matched.push(term);
            } else if term.len() >= 5 && text.contains(term) {
                score += 1;
                matched.push(term);
            }
        }
        if score > 0 {
            matched.truncate(5);
            suggested.push((score, cap.id, matched));
        }
    }
    suggested.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    suggested.truncate(5);
    suggested
        .into_iter()
        .map(|(score, id, matched)| {
            json!({
                "id": id,
                "score": score,
                "matched_terms": matched,
            })
        })
        .collect()
}

pub fn build_capability_catalog_from_rows(rows: &[Value]) -> Value {
    let mut tools: Vec<Value> = Vec::new();
    for row in rows.iter().take(500) {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let name = obj
            .get("namespaced_name")
            .map(value_to_str_or_empty)
            .unwrap_or_default();
        let Some((parsed_server, _)) = parse_namespaced_mcp_name(&name) else {
            continue;
        };
        let empty = Map::new();
        let func = obj
            .get("openai_def")
            .and_then(Value::as_object)
            .and_then(|d| d.get("function"))
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let server = obj
            .get("server_name")
            .map(value_to_str_or_empty)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| parsed_server.to_string());
        let desc = obj
            .get("description")
            .map(value_to_str_or_empty)
            .filter(|s| !s.is_empty())
            .or_else(|| func.get("description").map(value_to_str_or_empty))
            .unwrap_or_default();
        let input_schema = match func.get("parameters") {
            Some(v) if v.is_object() => v.clone(),
            _ => json!({"type": "object", "properties": {}}),
        };
        let read_only = obj
            .get("read_only_hint")
            .map(crate::research::program::truthy)
            .unwrap_or(false);
        let schema_hash = obj
            .get("schema_hash")
            .map(value_to_str_or_empty)
            .unwrap_or_default();
        tools.push(json!({
            "name": name,
            "server": server,
            "description": truncate_chars(&desc, 2_000),
            "input_schema": input_schema,
            "read_only": read_only,
            "schema_hash": schema_hash,
            "suggested_capabilities": suggest_capabilities(row),
        }));
    }
    tools.sort_by(|a, b| {
        let sa = a.get("server").and_then(Value::as_str).unwrap_or("");
        let sb = b.get("server").and_then(Value::as_str).unwrap_or("");
        let na = a.get("name").and_then(Value::as_str).unwrap_or("");
        let nb = b.get("name").and_then(Value::as_str).unwrap_or("");
        sa.cmp(sb).then_with(|| na.cmp(nb))
    });
    let fp_rows: Vec<Value> = tools
        .iter()
        .map(|row| json!([row["name"], row["schema_hash"], row["read_only"]]))
        .collect();
    let fingerprint = sha256_hex(canonical_json_unsorted(&Value::Array(fp_rows)).as_bytes());
    let caps: Vec<Value> = CAPABILITIES
        .iter()
        .map(|c| json!({"id": c.id, "write": c.write}))
        .collect();
    json!({
        "contract_version": "tofu.research-capabilities/v1",
        "capabilities": caps,
        "tools": tools,
        "fingerprint": fingerprint,
    })
}

pub fn validate_bindings(bindings: &[Value], catalog: &Value) -> Value {
    let mut live: HashMap<String, &Map<String, Value>> = HashMap::new();
    if let Some(tools) = catalog.get("tools").and_then(Value::as_array) {
        for row in tools {
            if let Some(obj) = row.as_object() {
                if let Some(name) = obj.get("name").and_then(Value::as_str) {
                    if !name.is_empty() {
                        live.insert(name.to_string(), obj);
                    }
                }
            }
        }
    }
    let mut resolved = Vec::new();
    let mut problems = Vec::new();
    for binding in bindings {
        let Some(bobj) = binding.as_object() else {
            continue;
        };
        let enabled = bobj
            .get("enabled")
            .map(crate::research::program::truthy)
            .unwrap_or(true);
        if !enabled {
            continue;
        }
        let capability = bobj
            .get("capability")
            .map(value_to_str_or_empty)
            .unwrap_or_default();
        let tool_name = bobj
            .get("tool")
            .map(value_to_str_or_empty)
            .unwrap_or_default();
        let spec = CAPABILITIES.iter().find(|c| c.id == capability);
        let Some(spec) = spec else {
            problems.push(json!({
                "capability": capability,
                "tool": tool_name,
                "code": "unknown_capability",
            }));
            continue;
        };
        let Some(&tool) = live.get(&tool_name) else {
            problems.push(json!({
                "capability": capability,
                "tool": tool_name,
                "code": "tool_unavailable",
            }));
            continue;
        };
        let saved_hash = bobj
            .get("schema_hash")
            .map(value_to_str_or_empty)
            .unwrap_or_default();
        let live_hash = tool
            .get("schema_hash")
            .map(value_to_str_or_empty)
            .unwrap_or_default();
        if !live_hash.is_empty() && saved_hash.is_empty() {
            problems.push(json!({
                "capability": capability,
                "tool": tool_name,
                "code": "binding_schema_hash_missing",
            }));
            continue;
        }
        if saved_hash != live_hash {
            problems.push(json!({
                "capability": capability,
                "tool": tool_name,
                "code": "tool_schema_changed",
            }));
            continue;
        }
        let read_only = tool
            .get("read_only")
            .map(crate::research::program::truthy)
            .unwrap_or(false);
        if !spec.write && !read_only {
            problems.push(json!({
                "capability": capability,
                "tool": tool_name,
                "code": "read_capability_requires_read_only_tool",
            }));
            continue;
        }
        let defaults = bobj
            .get("argument_defaults")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        resolved.push(json!({
            "capability": capability,
            "tool": tool_name,
            "write": spec.write,
            "read_only": read_only,
            "schema_hash": live_hash,
            "argument_defaults": Value::Object(defaults),
        }));
    }
    json!({"resolved": resolved, "problems": problems})
}

// ── Manuscript scaffolding & ZIP export (`packages/tofu-research/src/research`) ──────

pub fn latex_escape(value: &Value) -> String {
    let text = value_to_str_or_empty(value);
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str(r"\textbackslash{}"),
            '&' => out.push_str(r"\&"),
            '%' => out.push_str(r"\%"),
            '$' => out.push_str(r"\$"),
            '#' => out.push_str(r"\#"),
            '_' => out.push_str(r"\_"),
            '{' => out.push_str(r"\{"),
            '}' => out.push_str(r"\}"),
            '~' => out.push_str(r"\textasciitilde{}"),
            '^' => out.push_str(r"\textasciicircum{}"),
            c => out.push(c),
        }
    }
    out
}

fn section_body(text: Option<&Value>, fallback: &str) -> String {
    let cleaned = latex_escape(text.unwrap_or(&Value::Null));
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        format!("% {fallback}\n")
    } else {
        format!("{trimmed}\n")
    }
}

pub fn scaffold_source_files(program: &Value, now_ts: i64) -> ResearchResult<Vec<Value>> {
    let normalized = normalize_program_fields(program)?;
    let empty = Map::new();
    let manuscript = normalized
        .get("manuscript")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut existing: Vec<(String, Value)> = Vec::new();
    let mut existing_keys: HashSet<String> = HashSet::new();
    if let Some(arr) = normalized.get("source_files").and_then(Value::as_array) {
        for row in arr {
            if let Some(p) = row
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if existing_keys.insert(p.to_string()) {
                    existing.push((p.to_string(), row.clone()));
                }
            }
        }
    }
    let raw_title = manuscript
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled Research Project");
    let title = latex_escape(&Value::String(raw_title.to_string()));
    let main_tex = format!(
        "\\documentclass[11pt]{{article}}\n\
\\usepackage[margin=1in]{{geometry}}\n\
\\usepackage{{amsmath,amssymb,booktabs,graphicx,microtype}}\n\
\\usepackage[numbers,sort&compress]{{natbib}}\n\
\\usepackage[colorlinks=true,allcolors=blue]{{hyperref}}\n\
\\usepackage[nameinlink,noabbrev]{{cleveref}}\n\
\\title{{{title}}}\n\
\\author{{Anonymous Authors}}\n\
\\date{{}}\n\
\\begin{{document}}\n\
\\maketitle\n\
\\input{{sections/abstract}}\n\
\\input{{sections/introduction}}\n\
\\input{{sections/related_work}}\n\
\\input{{sections/method}}\n\
\\input{{sections/experiments}}\n\
\\input{{sections/results}}\n\
\\input{{sections/limitations}}\n\
\\input{{sections/conclusion}}\n\
\\input{{sections/ethics}}\n\
\\bibliographystyle{{plainnat}}\n\
\\bibliography{{references}}\n\
\\end{{document}}\n"
    );
    let templates: [(&str, String); 12] = [
        ("main.tex", main_tex),
        (
            "sections/abstract.tex",
            format!(
                "\\begin{{abstract}}\n{}\\end{{abstract}}\n",
                section_body(
                    manuscript.get("abstract"),
                    "State problem, method, evidence, and result."
                )
            ),
        ),
        (
            "sections/introduction.tex",
            format!(
                "\\section{{Introduction}}\n{}",
                section_body(
                    manuscript.get("introduction"),
                    "Motivation, gap, contributions."
                )
            ),
        ),
        (
            "sections/related_work.tex",
            format!(
                "\\section{{Related Work}}\n{}",
                section_body(
                    manuscript.get("related_work"),
                    "Position against the closest work."
                )
            ),
        ),
        (
            "sections/method.tex",
            format!(
                "\\section{{Method}}\n{}",
                section_body(
                    manuscript.get("method"),
                    "Define the method precisely and reproducibly."
                )
            ),
        ),
        (
            "sections/experiments.tex",
            format!(
                "\\section{{Experiments}}\n{}",
                section_body(
                    manuscript.get("experiments"),
                    "Datasets, baselines, metrics, seeds, resources."
                )
            ),
        ),
        (
            "sections/results.tex",
            format!(
                "\\section{{Results}}\n{}",
                section_body(
                    manuscript.get("results"),
                    "Report evidence with uncertainty and ablations."
                )
            ),
        ),
        (
            "sections/limitations.tex",
            format!(
                "\\section{{Limitations}}\n{}",
                section_body(
                    manuscript.get("limitations"),
                    "Scope, failure cases, external validity."
                )
            ),
        ),
        (
            "sections/conclusion.tex",
            format!(
                "\\section{{Conclusion}}\n{}",
                section_body(
                    manuscript.get("conclusion"),
                    "Conclusions supported by the evidence."
                )
            ),
        ),
        (
            "sections/ethics.tex",
            format!(
                "\\section*{{Ethics Statement}}\n{}",
                section_body(
                    manuscript.get("ethics"),
                    "Risks, consent, licenses, and broader impacts."
                )
            ),
        ),
        (
            "references.bib",
            "% Add verified BibTeX records. Do not cite unverified references.\n".to_string(),
        ),
        (
            "figures/README.md",
            "Generated figures belong here; retain data and script references in the workspace.\n"
                .to_string(),
        ),
    ];
    for (path, content) in templates {
        if existing_keys.insert(path.to_string()) {
            existing.push((
                path.to_string(),
                json!({
                    "path": path,
                    "content": content,
                    "updated_at": now_ts,
                }),
            ));
        }
    }
    let vals: Vec<Value> = existing.into_iter().map(|(_, v)| v).collect();
    let final_norm = normalize_program_fields(&json!({"source_files": vals}))?;
    Ok(final_norm
        .get("source_files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

pub fn export_source_zip_b64(program: &Value) -> ResearchResult<String> {
    let norm = normalize_program_fields(program)?;
    let mut files: Vec<(String, String)> = norm
        .get("source_files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    let p = r.get("path")?.as_str()?.to_string();
                    let c = r.get("content")?.as_str()?.to_string();
                    Some((p, c))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let entries: Vec<ZipEntryOut> = files
        .into_iter()
        .map(|(path, content)| ZipEntryOut {
            name: path,
            data: content.into_bytes(),
            compress_deflate: true,
            create_system: 3,
            external_attr: 0o600 << 16,
        })
        .collect();
    let zip_bytes = build_deterministic_zip(&entries)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(zip_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_doi() {
        assert_eq!(
            normalize_doi(&json!("https://doi.org/10.1234/ABC.56")),
            "10.1234/abc.56"
        );
        assert_eq!(normalize_doi(&json!("not-a-doi")), "");
    }

    #[test]
    fn test_query_families_and_max_citation_calls() {
        let fams = query_families("KV cache compression for long context");
        assert_eq!(fams.len(), 6);
        assert_eq!(fams[0]["family"], "direct");
        assert_eq!(max_citation_calls(60), 8);
        assert_eq!(max_citation_calls(200), 26);
    }

    #[test]
    fn test_latex_escape() {
        assert_eq!(latex_escape(&json!("50% of a_b & c")), r"50\% of a\_b \& c");
    }

    #[test]
    fn test_openalex_record_and_ccfa_balanced_selection() {
        let oa = json!({
            "id": "https://openalex.org/W123",
            "title": "FlashAttention: Fast and Memory-Efficient Exact Attention",
            "doi": "https://doi.org/10.48550/arXiv.2205.14135",
            "publication_year": 2022,
            "cited_by_count": 4200,
            "primary_location": {
                "source": {"display_name": "Advances in Neural Information Processing Systems"},
                "landing_page_url": "https://arxiv.org/abs/2205.14135"
            },
            "abstract_inverted_index": {"IO-aware": [0], "exact": [1], "attention": [2]}
        });
        let rec = openalex_record(&oa);
        assert_eq!(rec["arxiv_id"], "2205.14135");
        assert_eq!(rec["abstract"], "IO-aware exact attention");
        assert_eq!(rec["citation_count"], 4200);
        assert!(is_ccfa_venue(rec["venue"].as_str().unwrap()));
        assert!(!is_ccfa_venue("NeurIPS Workshop on Toy Models"));

        let mut state = DiscoveryCorpusState::new("exact attention memory efficient", 3);
        state.accept(&rec, &json!({"depth": 0, "family": "direct"}));
        state.accept(
            &json!({
                "arxiv_id": "2601.00123",
                "title": "Memory efficient exact attention with sparse kernels",
                "abstract": "Recent frontier exact attention method",
                "year": 2026,
                "citation_count": 3,
                "venue": "ICLR"
            }),
            &json!({"depth": 0, "family": "direct"}),
        );
        state.accept(
            &json!({
                "arxiv_id": "2301.99999",
                "title": "Random unrelated topic",
                "abstract": "Cooking recipes",
                "year": 2023,
                "citation_count": 9000,
                "venue": "NeurIPS"
            }),
            &json!({"depth": 0, "family": "direct"}),
        );
        let picked = state.select_balanced_corpus(&[], 2, 2026);
        assert_eq!(picked.len(), 2);
        let ids: Vec<&str> = picked
            .iter()
            .filter_map(|p| p["arxiv_id"].as_str())
            .collect();
        assert!(ids.contains(&"2205.14135"), "missed landmark: {ids:?}");
        assert!(ids.contains(&"2601.00123"), "missed frontier: {ids:?}");
    }

    #[test]
    fn test_semantic_crossref_records_capability_bindings_and_scaffold_zip_export() {
        let s2 = semantic_record(&json!({
            "paperId": "s2abc",
            "title": "Sparse Attention",
            "year": 2024,
            "citationCount": 120,
            "venue": "ICML",
            "externalIds": {"ArXiv": "2402.12345", "DOI": "10.1145/999"},
            "abstract": "Sub-quadratic attention."
        }));
        assert_eq!(s2["arxiv_id"], "2402.12345");
        assert_eq!(s2["doi"], "10.1145/999");
        assert_eq!(s2["citation_count"], 120);

        let cr = crossref_record(&json!({
            "DOI": "10.1000/XYZ",
            "title": ["CrossRef Title"],
            "is-referenced-by-count": 77,
            "container-title": ["NeurIPS"],
            "issued": {"date-parts": [[2025, 1, 1]]}
        }));
        assert_eq!(cr["doi"], "10.1000/XYZ");
        assert_eq!(normalize_doi(&cr["doi"]), "10.1000/xyz");
        assert_eq!(cr["title"], "CrossRef Title");
        assert_eq!(cr["year"], 2025);
        assert_eq!(cr["citation_count"], 77);

        // Capability catalog & binding validation (valid match, changed hash, unavailable tool)
        let slurm_hash = "1".repeat(64);
        let arxiv_hash = "2".repeat(64);
        let catalog = build_capability_catalog_from_rows(&[
            json!({
                "namespaced_name": "mcp__slurm__submit",
                "description": "Submit GPU compute job to Slurm cluster",
                "schema_hash": slurm_hash,
                "read_only_hint": false
            }),
            json!({
                "namespaced_name": "mcp__arxiv__search",
                "description": "Search academic literature papers on arXiv",
                "schema_hash": arxiv_hash,
                "read_only_hint": true
            }),
        ]);
        assert_eq!(catalog["tools"].as_array().unwrap().len(), 2);
        let valid_report = validate_bindings(
            &[
                json!({"capability": "compute.submit", "tool": "mcp__slurm__submit", "schema_hash": slurm_hash, "enabled": true}),
                json!({"capability": "literature.search", "tool": "mcp__arxiv__search", "schema_hash": "0".repeat(64), "enabled": true}),
                json!({"capability": "evaluation.run", "tool": "missing_tool", "schema_hash": arxiv_hash, "enabled": true}),
            ],
            &catalog,
        );
        assert_eq!(valid_report["resolved"].as_array().unwrap().len(), 1);
        assert_eq!(valid_report["resolved"][0]["tool"], "mcp__slurm__submit");
        let problems = valid_report["problems"].as_array().unwrap();
        assert_eq!(problems.len(), 2);
        assert!(problems.iter().any(|p| p["code"] == "tool_schema_changed"));
        assert!(problems
            .iter()
            .any(|p| p["code"] == "tool_unavailable" && p["tool"] == "missing_tool"));

        // Scaffold + deterministic ZIP export roundtrip
        let prog = json!({
            "direction": "KV Routing",
            "manuscript": {
                "title": "KV Routing & 50% Speedup",
                "abstract": "Fast attention.",
                "method": "Exact projection."
            }
        });
        let files = scaffold_source_files(&prog, 1_700_000_000).unwrap();
        let paths: Vec<&str> = files.iter().filter_map(|f| f["path"].as_str()).collect();
        assert!(paths.contains(&"main.tex"));
        assert!(paths.contains(&"references.bib"));
        assert!(paths.contains(&"sections/abstract.tex"));
        let main_tex = files.iter().find(|f| f["path"] == "main.tex").unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(main_tex.contains(r"KV Routing \& 50\% Speedup"));

        let zip_b64 = export_source_zip_b64(&json!({"source_files": files})).unwrap();
        let zip_bytes = base64::engine::general_purpose::STANDARD
            .decode(&zip_b64)
            .unwrap();
        assert!(zip_bytes.starts_with(b"PK\x03\x04"));
        // Deterministic: second export yields identical bytes
        let zip_b64_again = export_source_zip_b64(&json!({"source_files": files})).unwrap();
        assert_eq!(zip_b64, zip_b64_again);
    }
}
