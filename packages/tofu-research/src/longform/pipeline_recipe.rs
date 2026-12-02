//! Pure domain logic for `lib/longform/documents/pipeline.py` and `lib/longform/recipe.py`:
//! JSON/LaTeX reply extraction, bibliography key/entry formatting, source excerpting,
//! all deterministic stage gates (intake, dossier, evidence, novelty, outline, draft,
//! revise, render, blind, deliver), prompt builders, edit-safety checkers, markdown
//! renderers, and longform report recipe checkpoint/prompt/assembly logic.

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{
    as_exact_i64, canonical_json_sorted, canonical_json_unsorted, py_repr_str, py_repr_str_list,
    py_repr_value, sha256_hex, truncate_chars,
};
use crate::longform::appendix::{
    plan_errors as appendix_plan_errors, PLAN_FILE as APPENDIX_PLAN_FILE,
};
use crate::longform::latex_scan::py_casefold;
use crate::longform::provenance::{check_with_pool, describe as describe_provenance, SourcePool};
use crate::longform::types_rules::{
    get_document_type, latex_syntax_errors, lint_text, numbers_in, outline_guidance_from_data,
    reported_numbers, rules_for_type, stated_numbers, strip_latex_arguments,
};
use crate::research::discovery_lit::bibliometrics;
use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

// ── Shared regexes ──────────────────────────────────────────────────────────

fn re_fenced_json() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)```(?:json)?\s*([\[{].*?[\]}])\s*```").unwrap())
}

fn re_invalid_json_escape() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r#"(?<!\\)\\(?!["\\/bfnrtu])"#).unwrap())
}

fn re_json_block() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)[\[{].*[\]}]").unwrap())
}

fn re_latex_block() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?s)<latex(?:\s+id="([^"]+)")?>\s*(.*?)\s*</latex>"#).unwrap())
}

fn re_fenced_latex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?is)```(?:latex|tex)\s*\n(.*?)\n```").unwrap())
}

fn re_leading_section() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)^\s*\\(?:section|chapter)\*?\{[^{}]*\}\s*(?:\\label\{[^{}]*\}\s*)?")
            .unwrap()
    })
}

fn re_outer_abstract() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)^\s*\\begin\{abstract\}\s*(.*?)\s*\\end\{abstract\}\s*$").unwrap()
    })
}

fn re_ref() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\\(?:ref|eqref|autoref|cref|Cref|vref|pageref|nameref|cpageref|Cpageref|labelcref)\*?\{([^}]*)\}",
        )
        .unwrap()
    })
}

fn re_cite() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\cite[a-z]*\*?(?:\[[^\]]*\])*\{([^}]*)\}").unwrap())
}

fn re_label() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\label\{([^}]*)\}").unwrap())
}

fn re_bib_env() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)\\begin\s*\{thebibliography\}.*?\\end\s*\{thebibliography\}").unwrap()
    })
}

fn re_line_range() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(\d+)\s*(?:-\s*(\d+))?\s*$").unwrap())
}

fn re_author_split() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+and\s+|,").unwrap())
}

fn re_ascii_words() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z]+").unwrap())
}

fn re_year_20xx() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(20\d\d)").unwrap())
}

fn re_section_open() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\(?:section|chapter)\*?\{").unwrap())
}

fn re_placeholder() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bTODO\b|\bTBD\b|\?\?\?").unwrap())
}

fn re_ws() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn re_cmd_opt_arg() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\\(?:[A-Za-z@]+\*?(?:\{[^{}]*\})?|\\))\s*\[[^\]]*\]").unwrap())
}

fn re_latex_cmd_at() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\[A-Za-z@]+\*?").unwrap())
}

fn re_latex_sym() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\[^A-Za-z@]").unwrap())
}

fn re_word_token() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^\W_]+").unwrap())
}

fn re_sent_end() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"[.!?](?=\s|$)").unwrap())
}

fn re_num_plain() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+(?:\.\d+)?").unwrap())
}

fn re_overfull_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"([\d.]+)pt (?:in paragraph at lines (\d+)--(\d+)|detected at line (\d+))")
            .unwrap()
    })
}

fn re_sec_label_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\\label\{sec:([^}]+)\}").unwrap())
}

fn re_refs_heading() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n\s*References\s*\n").unwrap())
}

fn re_slug_dash() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9]+").unwrap())
}

fn re_bib_keys() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"@\w+\s*\{\s*([^,\s]+)\s*,").unwrap())
}

const TEXT_SOURCE_SUFFIXES: [&str; 11] = [
    ".csv", ".json", ".jsonl", ".md", ".txt", ".tex", ".log", ".tsv", ".yaml", ".yml", "",
];
const PIPELINE_VOCABULARY: [&str; 7] = [
    "dossier",
    "project lead",
    "experiment request",
    "fact id",
    "source fact",
    "positioning record",
    "evidence_strength",
];
const BRIEF_FIELDS: [&str; 8] = [
    "type",
    "title",
    "audience",
    "goal",
    "voice",
    "lang",
    "judge_model",
    "output_dir",
];
const PAPER_FIELDS: [&str; 3] = ["venue", "project_lead", "topic"];
const BRIEF_OPTIONAL: [&str; 18] = [
    "writer_model",
    "page_limit",
    "previous_pdf",
    "template_dir",
    "main_template",
    "engine",
    "variant",
    "novelty_queries",
    "authors",
    "draft",
    "role",
    "source",
    "venue_year",
    "paper_type",
    "track",
    "template_draft_on",
    "commitment_venue",
    // dummy slot omitted below via slice len 17
    "",
];
const ROLES: [&str; 4] = ["revise", "final", "rebuttal", "camera_ready"];
const COPY_EDIT_ROLES: [&str; 2] = ["final", "camera_ready"];
const FACT_STATUSES: [&str; 3] = ["confirmed", "sourced", "unconfirmed"];
const STRENGTHS: [&str; 4] = ["strong", "moderate", "weak", "none"];
const TITLE_STOPWORDS: [&str; 19] = [
    "a", "an", "the", "on", "of", "for", "in", "to", "with", "and", "or", "towards", "toward",
    "via", "by", "from", "using", "into", "under",
];
const REFERENCE_WORDS: [&str; 18] = [
    "see",
    "figure",
    "figures",
    "fig",
    "figs",
    "table",
    "tables",
    "tab",
    "section",
    "sections",
    "sec",
    "appendix",
    "appendices",
    "app",
    "eq",
    "equation",
    "equations",
    "algorithm",
];

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

// ── Reply parsing & LaTeX block helpers ─────────────────────────────────────

fn decode_json_prefix(raw: &str) -> Option<Value> {
    let trimmed = raw.trim_start();
    let repaired = re_invalid_json_escape()
        .replace_all(trimmed, r"\\")
        .into_owned();
    for candidate in [trimmed, repaired.as_str()] {
        let mut de = serde_json::Deserializer::from_str(candidate).into_iter::<Value>();
        if let Some(Ok(val)) = de.next() {
            return Some(val);
        }
    }
    None
}

pub fn json_reply(content: &str) -> ResearchResult<Value> {
    for caps in re_fenced_json().captures_iter(content) {
        if let Some(m) = caps.get(1) {
            if let Some(parsed) = decode_json_prefix(m.as_str()) {
                return Ok(parsed);
            }
        }
    }
    for (idx, ch) in content.char_indices() {
        if ch == '[' || ch == '{' {
            if let Some(parsed) = decode_json_prefix(&content[idx..]) {
                return Ok(parsed);
            }
        }
    }
    let Some(m) = re_json_block().find(content) else {
        return Err(ResearchError::value_error("model reply has no JSON"));
    };
    serde_json::from_str(m.as_str())
        .map_err(|e| ResearchError::value_error(format!("invalid JSON in model reply: {e}")))
}

pub fn latex_blocks(content: &str) -> Vec<(String, String)> {
    let found: Vec<(String, String)> = re_latex_block()
        .captures_iter(content)
        .map(|c| {
            (
                c.get(1).map(|m| m.as_str()).unwrap_or("").to_string(),
                c[2].to_string(),
            )
        })
        .collect();
    if !found.is_empty() {
        return found;
    }
    re_fenced_latex()
        .captures_iter(content)
        .filter_map(|c| {
            let b = c[1].trim();
            if b.is_empty() {
                None
            } else {
                Some((String::new(), b.to_string()))
            }
        })
        .collect()
}

pub fn strip_leading_section_heading(text: &str) -> String {
    let cleaned = re_leading_section().replace(text, "").trim().to_string();
    if let Some(caps) = re_outer_abstract().captures(&cleaned) {
        return caps[1].trim().to_string();
    }
    cleaned
}

// ── Source excerpting ───────────────────────────────────────────────────────

pub fn source_paths(fact: &Value) -> Vec<String> {
    let path = fact.pointer("/source/path");
    match path {
        Some(Value::Array(a)) => a.iter().map(|v| val_str(Some(v))).collect(),
        Some(v) if is_truthy(Some(v)) => vec![val_str(Some(v))],
        _ => Vec::new(),
    }
}

pub fn cited_lines(fact: &Value, rel: &str) -> Option<(i64, i64)> {
    let mut lines = fact.pointer("/source/lines");
    if let Some(m) = lines.and_then(Value::as_object) {
        lines = m.get(rel);
    }
    if let Some(s) = lines.and_then(Value::as_str) {
        let caps = re_line_range().captures(s)?;
        let a = caps[1].parse::<i64>().ok()?;
        let b = caps
            .get(2)
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(a);
        return Some((a, b));
    }
    if let Some(arr) = lines.and_then(Value::as_array) {
        if arr.len() == 2 {
            let a = as_exact_i64(&arr[0])?;
            let b = as_exact_i64(&arr[1])?;
            return Some((a, b));
        }
    }
    None
}

fn collect_json_leaves<'a>(value: &'a Value, path: &str, out: &mut Vec<(String, &'a Value)>) {
    match value {
        Value::Object(m) => {
            for (k, v) in m {
                let next = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                collect_json_leaves(v, &next, out);
            }
        }
        Value::Array(a) => {
            for (idx, v) in a.iter().enumerate() {
                collect_json_leaves(v, &format!("{path}[{idx}]"), out);
            }
        }
        leaf => out.push((path.to_string(), leaf)),
    }
}

fn is_text_source_suffix(path: &Path) -> bool {
    let suf = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    !suf.is_empty() && TEXT_SOURCE_SUFFIXES[..10].contains(&suf.as_str())
}

pub fn source_excerpt(paper_dir: &Path, fact: &Value) -> String {
    let text = fact.get("text").and_then(Value::as_str).unwrap_or("");
    let rep = reported_numbers(text);
    let wanted: HashSet<String> = if !rep.is_empty() {
        rep.into_iter().collect()
    } else {
        stated_numbers(text).into_iter().collect()
    };
    let mut parts = Vec::new();
    for rel in source_paths(fact) {
        let path = paper_dir.join(&rel);
        if !path.is_file() || !is_text_source_suffix(&path) {
            continue;
        }
        let Ok(raw_bytes) = std::fs::read(&path) else {
            continue;
        };
        let content = String::from_utf8_lossy(&raw_bytes);
        let lines: Vec<&str> = content.lines().collect();
        let suffix = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        let mut rows: Vec<String> = Vec::new();
        if let Some((lo, hi)) = cited_lines(fact, &rel) {
            for (idx, line) in lines.iter().enumerate() {
                let n = (idx + 1) as i64;
                if n >= lo && n <= hi {
                    rows.push(format!("L{n}: {line}"));
                }
            }
        } else if suffix == ".json" || suffix == ".jsonl" {
            let docs: Vec<(usize, &str)> = if suffix == ".json" {
                vec![(0, content.as_ref())]
            } else {
                lines.iter().enumerate().map(|(i, l)| (i + 1, *l)).collect()
            };
            for (line_no, doc) in docs {
                if doc.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(doc) {
                    Err(_) => {
                        if numbers_in(doc).iter().any(|n| wanted.contains(n)) {
                            rows.push(format!("L{line_no}: {doc}"));
                        }
                    }
                    Ok(parsed) => {
                        let prefix = if line_no > 0 {
                            format!("L{line_no} ")
                        } else {
                            String::new()
                        };
                        let mut leaves = Vec::new();
                        collect_json_leaves(&parsed, "", &mut leaves);
                        for (k, v) in leaves {
                            let vjson = serde_json::to_string(v).unwrap_or_default();
                            if numbers_in(&vjson).iter().any(|n| wanted.contains(n)) {
                                rows.push(format!("{prefix}{k} = {vjson}"));
                            }
                        }
                    }
                }
            }
        } else {
            for (idx, line) in lines.iter().enumerate() {
                let n = idx + 1;
                if numbers_in(line).iter().any(|x| wanted.contains(x))
                    || (n == 1 && (suffix == ".csv" || suffix == ".tsv"))
                {
                    rows.push(format!("L{n}: {line}"));
                }
            }
        }
        if rows.is_empty() {
            parts.push(format!(
                "{rel}: no cited span (the fact states no number found in this file and names no source.lines)"
            ));
        } else {
            parts.push(format!("{rel}:\n{}", rows.join("\n")));
        }
    }
    parts.join("\n")
}

// ── BibTeX helpers ──────────────────────────────────────────────────────────

pub fn record_authors_list(record: &Value) -> Vec<String> {
    let Some(authors) = record.get("authors") else {
        return Vec::new();
    };
    if let Some(s) = authors.as_str() {
        return re_author_split()
            .split(s)
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(ToString::to_string)
            .collect();
    }
    if let Some(arr) = authors.as_array() {
        return arr
            .iter()
            .filter_map(|a| {
                let s = if let Some(m) = a.as_object() {
                    val_str(m.get("name"))
                } else {
                    val_str(Some(a))
                };
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            })
            .collect();
    }
    Vec::new()
}

pub fn canonical_bib_key(
    record: Option<&Value>,
    used: &mut HashSet<String>,
    fallback_cid: &str,
) -> String {
    let base = match record.filter(|v| v.is_object()) {
        None => format!("related{fallback_cid}"),
        Some(rec) => {
            let authors = record_authors_list(rec);
            let surname = if let Some(first) = authors.first() {
                let part = if let Some((before, _)) = first.split_once(',') {
                    before.trim()
                } else {
                    first.split_whitespace().last().unwrap_or("")
                };
                part.to_lowercase()
                    .chars()
                    .filter(|c| c.is_ascii_lowercase())
                    .collect::<String>()
            } else {
                String::new()
            };
            let year = val_str(rec.get("year"));
            let title = val_str(rec.get("title"));
            let words: Vec<String> = re_ascii_words()
                .find_iter(&title)
                .map(|m| m.as_str().to_lowercase())
                .collect();
            let sig = words
                .iter()
                .find(|w| {
                    w.len() >= 3 && !TITLE_STOPWORDS.contains(&w.as_str()) && w.as_str() != "over"
                })
                .or_else(|| words.first())
                .cloned()
                .unwrap_or_default();
            if !surname.is_empty() {
                format!("{surname}{year}{sig}")
            } else if !sig.is_empty() {
                format!("{sig}{year}")
            } else {
                format!("related{fallback_cid}")
            }
        }
    };
    let base = if base.is_empty() {
        format!("related{fallback_cid}")
    } else {
        base
    };
    let mut candidate = base.clone();
    let mut suffix = 0usize;
    while used.contains(&candidate) {
        suffix += 1;
        if suffix <= 26 {
            let letter = (b'a' + ((suffix - 1) as u8)) as char;
            candidate = format!("{base}{letter}");
        } else {
            candidate = format!("{base}{suffix}");
        }
    }
    used.insert(candidate.clone());
    candidate
}

pub fn bib_entry(key: &str, record: &Value) -> String {
    let authors_str = match record.get("authors") {
        Some(Value::Array(arr)) => {
            let joined = arr
                .iter()
                .map(|a| {
                    if let Some(m) = a.as_object() {
                        val_str(m.get("name"))
                    } else {
                        val_str(Some(a))
                    }
                })
                .collect::<Vec<_>>()
                .join(" and ");
            if joined.is_empty() {
                "Anonymous".to_string()
            } else {
                joined
            }
        }
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => "Anonymous".to_string(),
    };
    let title_clean = val_str(record.get("title")).replace(['{', '}'], "");
    let mut fields: Vec<(&str, String)> = vec![
        ("title", format!("{{{title_clean}}}")),
        ("author", authors_str),
        ("year", val_str(record.get("year"))),
    ];
    let arxiv = val_str(record.get("arxiv_id"));
    let venue = val_str(record.get("venue"));
    if !arxiv.is_empty() {
        fields.push(("journal", format!("arXiv preprint arXiv:{arxiv}")));
    } else if !venue.is_empty() {
        fields.push(("journal", venue));
    }
    let body = fields
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("  {k} = {{{v}}}"))
        .collect::<Vec<_>>()
        .join(",\n");
    format!("@article{{{key},\n{body}\n}}\n")
}

pub fn record_year(record: &Value) -> Option<i64> {
    let bm = bibliometrics(record);
    if let Some(y) = bm.get("year").and_then(Value::as_i64) {
        return Some(y);
    }
    let raw = record
        .get("published")
        .or_else(|| record.get("date"))
        .and_then(Value::as_str)
        .unwrap_or("");
    re_year_20xx()
        .captures(raw)
        .and_then(|c| c[1].parse::<i64>().ok())
}

pub fn bib_keys_in_text(bib: &str) -> Vec<String> {
    let keys: BTreeSet<String> = re_bib_keys()
        .captures_iter(bib)
        .map(|c| c[1].to_string())
        .collect();
    keys.into_iter().collect()
}

// ── Pipeline gates & deterministic checks ───────────────────────────────────

pub fn freshness_errors(kit: &Value) -> Vec<String> {
    let Some(report) = kit
        .get("freshness")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
    else {
        return vec![
            "paper.template-freshness: the pinned edition was not re-checked against the venue's pages"
                .to_string(),
        ];
    };
    if report.get("verdict").and_then(Value::as_str) == Some("current") {
        return Vec::new();
    }
    let archive = report.get("archive").and_then(Value::as_object);
    let head = report.get("upstream_head").and_then(Value::as_object);
    let mut changes: Vec<String> = Vec::new();
    if archive
        .and_then(|a| a.get("changed"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let now = val_str(archive.and_then(|a| a.get("now")));
        changes.push(format!("archive sha256 now {now}"));
    }
    if let Some(rules) = report.get("rules").and_then(Value::as_array) {
        for r in rules {
            if r.get("present") == Some(&Value::Bool(false)) {
                changes.push(format!(
                    "{}: quoted text no longer on {}",
                    val_str(r.get("rule")),
                    val_str(r.get("url"))
                ));
            }
        }
    }
    if let Some(newer) = report.get("newer").and_then(Value::as_array) {
        for r in newer {
            if is_truthy(r.get("answers")) {
                changes.push(format!(
                    "a newer edition page answers: {}",
                    val_str(r.get("url"))
                ));
            }
        }
    }
    if head
        .and_then(|h| h.get("changed"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        changes.push(format!(
            "upstream branch moved to {}",
            val_str(head.and_then(|h| h.get("now")))
        ));
    }
    let mut errs: Vec<String> = Vec::new();
    if let Some(rules) = report.get("rules").and_then(Value::as_array) {
        for r in rules {
            if is_truthy(r.get("error")) {
                errs.push(format!(
                    "{}: {}: {}",
                    val_str(r.get("rule")),
                    val_str(r.get("url")),
                    val_str(r.get("error"))
                ));
            }
        }
    }
    for e in [
        archive.and_then(|a| a.get("error")),
        head.and_then(|h| h.get("error")),
    ] {
        if is_truthy(e) {
            errs.push(val_str(e));
        }
    }
    let what = if report.get("verdict").and_then(Value::as_str) == Some("changed") {
        format!(
            "the venue changed its template or rules since pinning: {}",
            changes.join("; ")
        )
    } else {
        format!(
            "could not verify the pinned edition is current: {}",
            errs.join("; ")
        )
    };
    let conf = report
        .get("conference")
        .and_then(Value::as_str)
        .unwrap_or("None");
    vec![format!(
        "paper.template-freshness: {conf}: {what}. Re-pin by docs/DOCUMENT_PIPELINE.md, \"Updating a venue template\"."
    )]
}

pub fn brief_schema_errors(paper_dir: &Path, brief: &Value, draft: Option<&Value>) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(bo) = brief.as_object() else {
        return errors;
    };
    let mut allowed: HashSet<&str> = HashSet::new();
    for k in BRIEF_FIELDS {
        allowed.insert(k);
    }
    for k in PAPER_FIELDS {
        allowed.insert(k);
    }
    for k in &BRIEF_OPTIONAL[..17] {
        allowed.insert(k);
    }
    let mut unknown: Vec<String> = bo
        .keys()
        .filter(|k| !allowed.contains(k.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        errors.push(format!(
            "brief fields {} are not part of the brief schema (docs/DOCUMENT_PIPELINE.md, \"Brief fields\") and would be ignored; remove them or use a documented field",
            py_repr_str_list(&unknown)
        ));
    }
    let role_val = bo.get("role");
    let role = role_val.and_then(Value::as_str).unwrap_or("revise");
    let has_draft = draft.is_some_and(Value::is_object);
    if let Some(rv) = role_val {
        if !ROLES.contains(&role) {
            let rl: Vec<String> = ROLES.iter().map(|s| s.to_string()).collect();
            errors.push(format!(
                "brief role {} must be one of {}",
                py_repr_value(rv),
                py_repr_str_list(&rl)
            ));
        }
    }
    if COPY_EDIT_ROLES.contains(&role) && !has_draft {
        errors.push(format!(
            "role={role} copy-edits an existing draft; name it with draft.main (or --draft)"
        ));
    }
    if let Some(src) = bo.get("source").filter(|v| is_truthy(Some(v))) {
        let src_s = val_str(Some(src));
        if !has_draft {
            errors.push(
                "brief source names the draft under revision; set draft.main too".to_string(),
            );
        } else {
            let main = draft
                .and_then(|d| d.get("main"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let p1 = std::fs::canonicalize(paper_dir.join(&src_s))
                .unwrap_or_else(|_| paper_dir.join(&src_s));
            let p2 = std::fs::canonicalize(paper_dir.join(main))
                .unwrap_or_else(|_| paper_dir.join(main));
            if p1 != p2 {
                errors.push(format!(
                    "brief source {} is not the draft main file {} of this paper directory",
                    py_repr_value(src),
                    py_repr_str(main)
                ));
            }
        }
    }
    errors
}

pub fn gate_dossier_core(
    paper_dir: &Path,
    brief_type: &str,
    draft_mode: bool,
    art: &Value,
) -> Vec<String> {
    let mut errors = Vec::new();
    let facts = art
        .get("facts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ids: Vec<Option<&str>> = facts
        .iter()
        .map(|f| {
            f.get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .collect();
    let valid_ids: HashSet<&str> = ids.iter().filter_map(|x| *x).collect();
    if ids.iter().any(Option::is_none) || valid_ids.len() != ids.len() {
        errors.push("fact ids must be present and unique".to_string());
    }
    for fact in facts {
        let fid_disp = fact.get("id").and_then(Value::as_str).unwrap_or("None");
        let source = fact.get("source").and_then(Value::as_object);
        let status = fact.get("status").and_then(Value::as_str).unwrap_or("");
        if !FACT_STATUSES.contains(&status) {
            errors.push(format!(
                "fact {fid_disp}: status must be one of ('confirmed', 'sourced', 'unconfirmed')"
            ));
        }
        let has_src = source.is_some_and(|s| {
            is_truthy(s.get("path")) || is_truthy(s.get("url")) || is_truthy(s.get("owner"))
        });
        if !has_src {
            errors.push(format!("dossier.sourced: fact {fid_disp} names no source"));
        }
        for rel in source_paths(fact) {
            if !paper_dir.join(&rel).is_file() {
                errors.push(format!(
                    "dossier.sourced: fact {fid_disp} source {} does not exist",
                    py_repr_str(&rel)
                ));
            }
        }
        if status == "confirmed" && !source.is_some_and(|s| is_truthy(s.get("owner"))) {
            errors.push(format!(
                "fact {fid_disp}: confirmed facts name the owner statement that confirmed them"
            ));
        }
    }
    if let Some(gaps) = art.get("number_gaps").and_then(Value::as_object) {
        for (fid, missing) in gaps {
            let mlist: Vec<String> = missing
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            errors.push(format!(
                "dossier.sourced: fact {fid} states {}, which its source file does not contain",
                py_repr_str_list(&mlist)
            ));
        }
    }
    if !draft_mode {
        if let Some(figs) = art.get("figures").and_then(Value::as_array) {
            for fig in figs {
                let lbl = val_str(fig.get("label"));
                if !lbl.starts_with("fig:") {
                    let fval = fig.get("file").cloned().unwrap_or(Value::Null);
                    errors.push(format!(
                        "figure {} needs a fig: label",
                        py_repr_value(&fval)
                    ));
                }
                if !is_truthy(fig.get("caption")) {
                    let ldisp = fig.get("label").and_then(Value::as_str).unwrap_or("None");
                    errors.push(format!("figure {ldisp} has no caption"));
                }
                let fpath = val_str(fig.get("file"));
                if !paper_dir.join(&fpath).is_file() {
                    let fval = fig.get("file").cloned().unwrap_or(Value::Null);
                    errors.push(format!(
                        "figure file {} does not exist",
                        py_repr_value(&fval)
                    ));
                }
                if let Some(sup) = fig.get("supports").and_then(Value::as_array) {
                    let stray: Vec<String> = sup
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|r| !valid_ids.contains(r))
                        .map(ToString::to_string)
                        .collect();
                    if !stray.is_empty() {
                        let ldisp = fig.get("label").and_then(Value::as_str).unwrap_or("None");
                        errors.push(format!(
                            "figure {ldisp} supports unknown facts {}",
                            py_repr_str_list(&stray)
                        ));
                    }
                }
            }
        }
    }
    if brief_type == "resume" {
        let accepted_first: i64 = facts
            .iter()
            .filter(|f| {
                f.get("kind").and_then(Value::as_str) == Some("publication")
                    && matches!(
                        f.get("venue_status").and_then(Value::as_str),
                        Some("accepted" | "published")
                    )
                    && matches!(
                        f.get("author_role").and_then(Value::as_str),
                        Some("first" | "co-first")
                    )
            })
            .count() as i64;
        for fact in facts {
            let fid = fact.get("id").and_then(Value::as_str).unwrap_or("None");
            if fact.get("kind").and_then(Value::as_str) == Some("publication")
                && !matches!(
                    fact.get("venue_status").and_then(Value::as_str),
                    Some("accepted" | "published" | "preprint" | "under_review")
                )
            {
                errors.push(format!(
                    "resume.accepted-first-author: publication {fid} needs venue_status"
                ));
            }
            if fact.get("counts").and_then(Value::as_str) == Some("first_author_accepted")
                && fact.get("value").and_then(Value::as_i64) != Some(accepted_first)
            {
                let v = fact
                    .get("value")
                    .map(|x| x.to_string())
                    .unwrap_or_else(|| "None".to_string());
                errors.push(format!(
                    "resume.accepted-first-author: fact {fid} counts {v} first-author papers; only {accepted_first} are accepted"
                ));
            }
        }
    }
    if brief_type == "paper" {
        if let Some(plan) = art.get("appendix").filter(|v| !v.is_null()) {
            if !plan.is_object() {
                errors.push(format!(
                    "paper.appendix-evidence: {APPENDIX_PLAN_FILE} must be a JSON object"
                ));
            } else if let Some(err) = plan.get("_error").filter(|v| is_truthy(Some(v))) {
                errors.push(format!("paper.appendix-evidence: {}", val_str(Some(err))));
            } else {
                for item in appendix_plan_errors(plan, paper_dir) {
                    errors.push(format!("paper.appendix-evidence: {item}"));
                }
                if plan
                    .get("sections")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
                    && !draft_mode
                {
                    errors.push(
                        "paper.appendix-evidence: appendix sections need an existing draft (brief.draft); fresh mode writes only the fixed body sections"
                            .to_string(),
                    );
                }
            }
        }
    }
    errors
}

fn normalized_ws(text: &str) -> String {
    re_ws().replace_all(text, " ").trim().to_string()
}

pub fn gate_evidence_core(
    usable_claim_ids: &[String],
    draft_mode: bool,
    draft_views: &[String],
    art: &Value,
) -> Vec<String> {
    if !is_truthy(art.get("applies")) {
        return Vec::new();
    }
    let mut errors = Vec::new();
    let rows = art
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let seen: HashSet<&str> = rows
        .iter()
        .filter_map(|r| r.get("claim_id").and_then(Value::as_str))
        .collect();
    let mut missing: Vec<String> = usable_claim_ids
        .iter()
        .filter(|id| !seen.contains(id.as_str()))
        .cloned()
        .collect();
    missing.sort();
    if !missing.is_empty() {
        errors.push(format!(
            "evidence rows missing for claims {}",
            py_repr_str_list(&missing)
        ));
    }
    for row in rows {
        let cid = row.get("claim_id").and_then(Value::as_str).unwrap_or("");
        let st_val = row.get("strength");
        let st = st_val.and_then(Value::as_str).unwrap_or("");
        if !STRENGTHS.contains(&st) {
            let repr = st_val
                .map(py_repr_value)
                .unwrap_or_else(|| "None".to_string());
            errors.push(format!(
                "claim {cid}: strength {repr} is not one of ('strong', 'moderate', 'weak', 'none')"
            ));
        }
        let has_ev = row
            .get("evidence")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if !has_ev && st != "none" {
            errors.push(format!("claim {cid} cites no evidence but is rated {st}"));
        }
    }
    if draft_mode {
        let norm_views: Vec<String> = draft_views
            .iter()
            .map(|t| normalized_ws(&strip_latex_arguments(t)))
            .collect();
        let draft_rows: Vec<&Value> = rows
            .iter()
            .filter(|r| r.get("source").and_then(Value::as_str) == Some("draft"))
            .collect();
        if draft_rows.is_empty() {
            errors.push("no claim was extracted from the existing draft".to_string());
        }
        for row in draft_rows {
            let cid = row.get("claim_id").and_then(Value::as_str).unwrap_or("");
            let claim = row.get("claim").and_then(Value::as_str).unwrap_or("");
            let quote = normalized_ws(&strip_latex_arguments(claim));
            if quote.is_empty() || !norm_views.iter().any(|v| v.contains(&quote)) {
                errors.push(format!(
                    "claim {cid} is not a verbatim quote of the draft: {}",
                    py_repr_str(&truncate_chars(claim, 120))
                ));
            }
        }
    }
    let reqs = art
        .get("requests")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let requested: HashSet<&str> = reqs
        .iter()
        .filter_map(|r| r.get("claim_id").and_then(Value::as_str))
        .collect();
    let mut unreq: Vec<String> = rows
        .iter()
        .filter(|r| {
            matches!(
                r.get("strength").and_then(Value::as_str),
                Some("weak" | "none")
            )
        })
        .filter_map(|r| r.get("claim_id").and_then(Value::as_str))
        .filter(|cid| !requested.contains(*cid))
        .map(ToString::to_string)
        .collect();
    unreq.sort();
    unreq.dedup();
    if !unreq.is_empty() {
        errors.push(format!(
            "gaps without experiment requests: {}",
            py_repr_str_list(&unreq)
        ));
    }
    if reqs.iter().any(|r| !is_truthy(r.get("to"))) {
        errors.push("experiment requests must be addressed to the project lead".to_string());
    }
    if !rows.iter().any(|r| {
        matches!(
            r.get("strength").and_then(Value::as_str),
            Some("strong" | "moderate")
        )
    }) {
        errors.push(
            "paper.solid-experiments: no claim is supported by its evidence; the experiment requests must be answered first"
                .to_string(),
        );
    }
    errors
}

pub fn gate_novelty_core(strengths: &Map<String, Value>, art: &Value) -> Vec<String> {
    if !is_truthy(art.get("applies")) {
        return Vec::new();
    }
    let mut errors = Vec::new();
    let answered = art
        .get("queries")
        .and_then(Value::as_array)
        .is_some_and(|qs| {
            qs.iter().any(|q| {
                q.get("sources")
                    .and_then(Value::as_array)
                    .is_some_and(|ss| {
                        ss.iter()
                            .any(|s| s.get("status").and_then(Value::as_str) == Some("available"))
                    })
            })
        });
    if !answered {
        errors.push("paper.novelty: no literature source answered the search".to_string());
    }
    let rows = art
        .get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if rows.is_empty() {
        errors.push(
            "paper.novelty: no 2025-2026 work was positioned; the delta against closest work is unclear"
                .to_string(),
        );
    }
    let known: HashSet<&str> = art
        .get("candidates")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|c| c.get("cid").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    for row in rows {
        let cid_v = row.get("cid");
        let cid = cid_v.and_then(Value::as_str).unwrap_or("");
        if !known.contains(cid) {
            let repr = cid_v
                .map(py_repr_value)
                .unwrap_or_else(|| "None".to_string());
            errors.push(format!("positioning row {repr} is not a retrieved work"));
            continue;
        }
        let title_v = row.get("title").cloned().unwrap_or(Value::Null);
        let title_repr = py_repr_value(&title_v);
        if val_str(row.get("what_they_do")).trim().is_empty()
            || val_str(row.get("what_we_add")).trim().is_empty()
        {
            errors.push(format!(
                "paper.novelty: {title_repr} lacks what they do / what we add"
            ));
        }
        if row.get("delta_clear") != Some(&Value::Bool(true)) {
            errors.push(format!(
                "paper.novelty: the delta against {title_repr} is unclear"
            ));
        }
        let backed = row
            .get("evidence")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|r| {
                    r.as_str().is_some_and(|rid| {
                        matches!(
                            strengths.get(rid).and_then(Value::as_str),
                            Some("strong" | "moderate")
                        )
                    })
                })
            });
        if !backed {
            errors.push(format!(
                "paper.novelty: the delta against {title_repr} cites no supported contribution"
            ));
        }
    }
    errors
}

pub fn gate_outline_core(
    doc_type_name: &str,
    dossier: &Value,
    strengths: &Map<String, Value>,
    art: &Value,
) -> ResearchResult<Vec<String>> {
    let dt = get_document_type(doc_type_name)?;
    let mut errors = Vec::new();
    let sections = art
        .get("sections")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if is_truthy(art.get("existing")) {
        if sections.is_empty() {
            errors.push(
                "the existing draft has no \\section{...} before its bibliography".to_string(),
            );
        }
        let missing: Vec<String> = sections
            .iter()
            .filter(|r| val_str(r.get("takeaway")).trim().is_empty())
            .filter_map(|r| r.get("id").and_then(Value::as_str).map(ToString::to_string))
            .collect();
        if !missing.is_empty() {
            errors.push(format!(
                "sections without a reader takeaway: {}",
                py_repr_str_list(&missing)
            ));
        }
        return Ok(errors);
    }
    let ids: Vec<String> = sections.iter().map(|r| val_str(r.get("id"))).collect();
    let expected: Vec<String> = dt["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p[0].as_str().unwrap().to_string())
        .collect();
    if ids != expected {
        errors.push(format!(
            "outline sections {} must be exactly {}, in order",
            py_repr_str_list(&ids),
            py_repr_str_list(&expected)
        ));
    }
    let takeaways: Vec<String> = sections
        .iter()
        .map(|r| val_str(r.get("takeaway")).trim().to_string())
        .collect();
    if takeaways.iter().any(String::is_empty) {
        errors.push("every section needs a reader takeaway".to_string());
    }
    let uniq_t: HashSet<String> = takeaways.iter().map(|t| py_casefold(t)).collect();
    if uniq_t.len() != takeaways.len() {
        errors.push("section takeaways must be distinct".to_string());
    }
    if sections
        .iter()
        .any(|r| val_str(r.get("title")).trim().is_empty())
    {
        errors.push("every section needs a title".to_string());
    }
    let mut facts_map: HashMap<String, &Value> = HashMap::new();
    if let Some(farr) = dossier.get("facts").and_then(Value::as_array) {
        for f in farr {
            if let Some(id) = f.get("id").and_then(Value::as_str) {
                facts_map.insert(id.to_string(), f);
            }
        }
    }
    let mut used: Vec<String> = Vec::new();
    for row in sections {
        if let Some(fids) = row.get("facts").and_then(Value::as_array) {
            for f in fids {
                if let Some(s) = f.as_str() {
                    used.push(s.to_string());
                }
            }
        }
    }
    let used_set: HashSet<&str> = used.iter().map(String::as_str).collect();
    let mut unknown: Vec<String> = used_set
        .iter()
        .filter(|fid| !facts_map.contains_key(**fid))
        .map(|s| s.to_string())
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        errors.push(format!(
            "outline uses unknown facts {}",
            py_repr_str_list(&unknown)
        ));
    }
    let mut awaiting: Vec<String> = used_set
        .iter()
        .filter(|fid| {
            facts_map.get(**fid).is_some_and(|f| {
                !matches!(
                    f.get("status").and_then(Value::as_str),
                    Some("confirmed" | "sourced")
                )
            })
        })
        .map(|s| s.to_string())
        .collect();
    awaiting.sort();
    if !awaiting.is_empty() {
        errors.push(format!(
            "dossier.confirmed-only: outline uses unconfirmed facts {}",
            py_repr_str_list(&awaiting)
        ));
    }
    let mut weak: Vec<String> = used_set
        .iter()
        .filter(|fid| {
            matches!(
                strengths.get(**fid).and_then(Value::as_str),
                Some("weak" | "none")
            )
        })
        .map(|s| s.to_string())
        .collect();
    weak.sort();
    if !weak.is_empty() {
        errors.push(format!(
            "paper.solid-experiments: outline states unsupported claims {}",
            py_repr_str_list(&weak)
        ));
    }
    let mut missing_sup: Vec<String> = strengths
        .iter()
        .filter(|(_, s)| matches!(s.as_str(), Some("strong" | "moderate")))
        .map(|(k, _)| k.clone())
        .filter(|k| !used_set.contains(k.as_str()))
        .collect();
    missing_sup.sort();
    if !missing_sup.is_empty() {
        errors.push(format!(
            "supported claims left out of the outline: {}",
            py_repr_str_list(&missing_sup)
        ));
    }
    let mut placed: Vec<String> = sections
        .iter()
        .flat_map(|row| {
            row.get("figures")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .collect();
    let mut labels: Vec<String> = dossier
        .get("figures")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|f| {
                    f.get("label")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    placed.sort();
    labels.sort();
    if placed != labels {
        errors.push(format!(
            "figures {} must each be placed exactly once (placed: {})",
            py_repr_str_list(&labels),
            py_repr_str_list(&placed)
        ));
    }
    if doc_type_name == "resume" {
        let mut req_dropped: Vec<String> = dossier
            .get("facts")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|f| {
                        matches!(
                            f.get("kind").and_then(Value::as_str),
                            Some("role" | "project")
                        ) && is_truthy(f.get("include"))
                    })
                    .filter_map(|f| f.get("id").and_then(Value::as_str).map(ToString::to_string))
                    .filter(|id| !used_set.contains(id.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        req_dropped.sort();
        if !req_dropped.is_empty() {
            errors.push(format!(
                "resume.complete-coverage: the outline drops {}",
                py_repr_str_list(&req_dropped)
            ));
        }
        let mut unconf_roles: Vec<String> = used_set
            .iter()
            .filter(|fid| {
                facts_map.get(**fid).is_some_and(|f| {
                    f.get("kind").and_then(Value::as_str) == Some("role")
                        && f.get("status").and_then(Value::as_str) != Some("confirmed")
                })
            })
            .map(|s| s.to_string())
            .collect();
        unconf_roles.sort();
        if !unconf_roles.is_empty() {
            errors.push(format!(
                "resume.org-timeline: roles must come from owner-confirmed timeline facts: {}",
                py_repr_str_list(&unconf_roles)
            ));
        }
    }
    Ok(errors)
}

// ── Section checks, references, prose/copy-edit anchors ─────────────────────

pub fn without_bibliography(text: &str) -> String {
    re_bib_env().replace_all(text, " ").into_owned()
}

pub fn refs_in_text(text: &str) -> Vec<String> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    for caps in re_ref().captures_iter(text) {
        for lbl in caps[1].split(',') {
            let l = lbl.trim();
            if !l.is_empty() {
                set.insert(l.to_string());
            }
        }
    }
    set.into_iter().collect()
}

pub fn labels_in_text(text: &str) -> Vec<String> {
    re_label()
        .captures_iter(text)
        .map(|c| c[1].to_string())
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn section_check(
    doc_type_name: &str,
    data_rules: Option<&Value>,
    section_id: &str,
    text: &str,
    pool: &SourcePool,
    bib_keys: &[String],
    dossier_fact_ids: &[String],
    fragment: bool,
) -> ResearchResult<Vec<String>> {
    let rules = rules_for_type(doc_type_name, data_rules)?;
    let mut errors = lint_text(&rules, section_id, text)?;
    errors.extend(latex_syntax_errors(section_id, text, !fragment));
    let mut outs = Map::new();
    outs.insert(section_id.to_string(), Value::String(text.to_string()));
    let found = check_with_pool(&outs, pool, true);
    let invented: Vec<String> = found
        .get("unsourced")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|r| r.get("kind").and_then(Value::as_str) == Some("number"))
                .filter_map(|r| {
                    r.get("value")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    if !invented.is_empty() {
        errors.push(format!(
            "draft.no-invented-numbers: section {} states {}, which neither the draft, a usable fact nor its result file states",
            py_repr_str(section_id),
            py_repr_str_list(&invented)
        ));
    }
    let key_set: HashSet<&str> = bib_keys.iter().map(String::as_str).collect();
    let mut unknown_cites: BTreeSet<String> = BTreeSet::new();
    for caps in re_cite().captures_iter(text) {
        for k in caps[1].split(',') {
            let kt = k.trim();
            if !kt.is_empty() && !key_set.contains(kt) {
                unknown_cites.insert(kt.to_string());
            }
        }
    }
    if !unknown_cites.is_empty() {
        let uvec: Vec<String> = unknown_cites.into_iter().collect();
        errors.push(format!(
            "section {} cites unknown keys {}",
            py_repr_str(section_id),
            py_repr_str_list(&uvec)
        ));
    }
    if re_section_open().is_match(text) {
        errors.push(format!(
            "section {} must not open new \\section headings",
            py_repr_str(section_id)
        ));
    }
    if re_placeholder().is_match(text) {
        errors.push(format!(
            "section {} contains a placeholder",
            py_repr_str(section_id)
        ));
    }
    let prose = strip_latex_arguments(text);
    let mut leaks_vocab: BTreeSet<String> = BTreeSet::new();
    for phrase in PIPELINE_VOCABULARY {
        let pat = format!(r"(?i)\b{}\b", regex::escape(phrase));
        if Regex::new(&pat).is_ok_and(|re| re.is_match(&prose)) {
            leaks_vocab.insert(phrase.to_string());
        }
    }
    let mut leaks: Vec<String> = leaks_vocab.into_iter().collect();
    let mut leaks_ids: BTreeSet<String> = BTreeSet::new();
    for fid in dossier_fact_ids {
        if fid.chars().any(|c| c == '_' || c.is_ascii_digit()) {
            let pat = format!(r"(?<![\w\-]){}(?![\w\-])", regex::escape(fid));
            if FancyRegex::new(&pat)
                .ok()
                .and_then(|re| re.is_match(&prose).ok())
                .unwrap_or(false)
            {
                leaks_ids.insert(fid.clone());
            }
        }
    }
    leaks.extend(leaks_ids);
    if !leaks.is_empty() {
        errors.push(format!(
            "draft.no-pipeline-leaks: section {} mentions pipeline internals {}; write for the venue reader",
            py_repr_str(section_id),
            py_repr_str_list(&leaks)
        ));
    }
    Ok(errors)
}

pub fn prose_words(expanded_text: &str) -> Vec<String> {
    let no_opt = re_cmd_opt_arg().replace_all(expanded_text, "$1");
    let prose = strip_latex_arguments(&no_opt);
    let no_cmd = re_latex_cmd_at().replace_all(&prose, " ");
    let no_sym = re_latex_sym().replace_all(&no_cmd, "");
    let cf = py_casefold(&no_sym);
    re_word_token()
        .find_iter(&cf)
        .map(|m| m.as_str().to_string())
        .filter(|w| !REFERENCE_WORDS.contains(&w.as_str()) && w.as_str() != "alg")
        .collect()
}

pub fn sentence_count(expanded_text: &str) -> usize {
    let prose = strip_latex_arguments(expanded_text);
    let mut count = 0usize;
    let mut pos = 0usize;
    while pos <= prose.len() {
        match re_sent_end().find_from_pos(&prose, pos) {
            Ok(Some(m)) => {
                count += 1;
                pos = m.end().max(pos + 1);
            }
            _ => break,
        }
    }
    count
}

pub fn anchors(raw_text: &str, expanded_text: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let prose = strip_latex_arguments(expanded_text);
    let mut nums: Vec<String> = re_num_plain()
        .find_iter(&prose)
        .map(|m| m.as_str().to_string())
        .collect();
    nums.sort();
    let mut cites: Vec<String> = Vec::new();
    for caps in re_cite().captures_iter(raw_text) {
        for k in caps[1].split(',') {
            cites.push(k.trim().to_string());
        }
    }
    cites.sort();
    let refs = refs_in_text(raw_text);
    (nums, cites, refs)
}

pub fn review_badness(review: &Value) -> (i64, i64, i64, i64) {
    let failed = review
        .get("checklist")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|r| r.get("pass") == Some(&Value::Bool(false)))
                .count() as i64
        })
        .unwrap_or(0);
    let overall = review.get("overall").and_then(as_exact_i64).unwrap_or(0);
    let rubric_sum: i64 = review
        .get("scores")
        .and_then(Value::as_object)
        .map(|m| m.values().filter_map(as_exact_i64).sum())
        .unwrap_or(0);
    let findings = review
        .get("findings")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0) as i64;
    (failed, -overall, -rubric_sum, findings)
}

pub fn render_measure(report: &Value) -> (i64, i64, i64, i64, i64) {
    let no_pdf = if report.get("compile_status").is_none_or(Value::is_null)
        || !report.as_object().is_some_and(|m| m.contains_key("pdf"))
    {
        1
    } else {
        0
    };
    let body_pages = report
        .get("body_pages")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let page_limit = report
        .get("page_limit")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let overfull = report
        .get("overfull")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0) as i64;
    let undef = report
        .get("undefined")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0) as i64;
    let fails = report
        .get("failures")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0) as i64;
    (
        no_pdf,
        (body_pages - page_limit).max(0),
        overfull,
        undef,
        fails,
    )
}

pub fn located_failures(main_tex: &str, report: &Value) -> Vec<String> {
    let main_lines: Vec<&str> = main_tex.split('\n').collect();
    let starts: Vec<(usize, String)> = main_lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            re_sec_label_line()
                .captures(line)
                .map(|c| (idx + 1, c[1].to_string()))
        })
        .collect();
    let section_at = |line_no: usize| -> String {
        let mut owner = "preamble/abstract".to_string();
        for (start, sid) in &starts {
            if *start <= line_no {
                owner = sid.clone();
            }
        }
        owner
    };
    let mut located = Vec::new();
    if let Some(fails) = report.get("failures").and_then(Value::as_array) {
        for item_v in fails {
            let item = item_v.as_str().unwrap_or("");
            located.push(item.to_string());
            for caps in re_overfull_line().captures_iter(item) {
                let first: usize = caps
                    .get(2)
                    .or_else(|| caps.get(4))
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(1);
                let last: usize = caps
                    .get(3)
                    .or_else(|| caps.get(4))
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(first);
                let s_idx = first.saturating_sub(1).min(main_lines.len());
                let e_idx = last.min(main_lines.len());
                let excerpt = main_lines[s_idx..e_idx].join(" ");
                located.push(format!(
                    "  overfull {}pt in section {}: \"{excerpt}\"",
                    &caps[1],
                    py_repr_str(&section_at(first))
                ));
            }
        }
    }
    let bp = report
        .get("body_pages")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let pl = report
        .get("page_limit")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if bp > pl {
        located.push(format!(
            "  the body is {bp} pages; cut it to {pl} by tightening prose, merging tables or dropping repetition, never by removing supported results"
        ));
    }
    located
}

pub fn adoption_line(
    comparison: Option<&Value>,
    adopted: bool,
    dropped: Option<&Value>,
    changes: usize,
) -> String {
    if let Some(dr) = dropped.filter(|v| v.is_object()) {
        let count = dr.get("count").and_then(Value::as_i64).unwrap_or(0);
        let reason = dr.get("reason").and_then(Value::as_str).unwrap_or("");
        let errs = dr
            .get("errors")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default();
        return format!(
            "Blind adoption check: skipped — {count} edits dropped: {reason} ({errs}) → draft kept"
        );
    }
    let Some(comp) = comparison.filter(|v| v.is_object()) else {
        return "Blind adoption check: not needed (no edit survived the gates) → draft kept"
            .to_string();
    };
    let verdict = comp.get("verdict").and_then(Value::as_str).unwrap_or("");
    let cand = comp
        .pointer("/totals/candidate")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "None".to_string());
    let base = comp
        .pointer("/totals/baseline")
        .map(|v| v.to_string())
        .unwrap_or_else(|| "None".to_string());
    let tail = if adopted {
        "revision adopted".to_string()
    } else {
        format!("draft kept; {changes} edits not adopted")
    };
    format!(
        "Blind adoption check: {verdict} (rubric totals over both orders: revision {cand}, draft {base}) → {tail}"
    )
}

pub fn body_text_before_references(text: &str) -> String {
    match re_refs_heading().find(text) {
        Some(m) => text[..m.start()].to_string(),
        None => text.to_string(),
    }
}

pub fn blind_explanation(result: &Value) -> String {
    if result.get("verdict").and_then(Value::as_str) != Some("no preference") {
        return "the judge preferred the previous version in both orders".to_string();
    }
    if is_truthy(result.get("position_bias")) {
        let pos = result
            .pointer("/rounds/0/winner_position")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        return format!("position bias: the judge picked position {pos} in both orders");
    }
    "each version won one order".to_string()
}

pub fn pipeline_slug(text: &str) -> String {
    let cleaned = re_slug_dash().replace_all(text, "-");
    let trimmed = cleaned.trim_matches('-');
    let trunc = truncate_chars(trimmed, 80);
    if trunc.is_empty() {
        "document".to_string()
    } else {
        trunc
    }
}

pub fn references_markdown(report: &Value) -> String {
    let cites = report
        .pointer("/checked/citations")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ver = report
        .pointer("/checked/verified")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut md = vec![
        "# Citation verification gate".to_string(),
        String::new(),
        format!("Checked {cites} cited keys; {ver} verified."),
        String::new(),
    ];
    let failures = report
        .get("failures")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty());
    if let Some(fails) = failures {
        md.push("## Refused".to_string());
        md.push(String::new());
        for f in fails {
            md.push(format!("- {}", val_str(Some(f))));
        }
    } else {
        md.push("## Verified citations".to_string());
        md.push(String::new());
        md.push("| key | title | authors | year |".to_string());
        md.push("|---|---|---|---|".to_string());
        let rows = report
            .get("rows")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if rows.is_empty() {
            md.push("| — | — | — | — |".to_string());
        } else {
            for r in rows {
                let authors = r
                    .pointer("/bib/authors")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                md.push(format!(
                    "| {} | {} | {authors} | {} |",
                    val_str(r.get("key")),
                    val_str(r.pointer("/bib/title")),
                    val_str(r.pointer("/bib/year"))
                ));
            }
        }
    }
    format!("{}\n", md.join("\n"))
}

pub fn provenance_markdown(report: &Value) -> String {
    let nums = report
        .pointer("/checked/numbers")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cites = report
        .pointer("/checked/citations")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let unsourced = report
        .get("unsourced")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let rounded = report
        .get("rounded")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut md = vec![
        "# Provenance gate".to_string(),
        String::new(),
        format!("Checked {nums} numbers and {cites} citations in the delivered text."),
        String::new(),
        format!(
            "## Unsourced ({}): delivery refused if any",
            unsourced.len()
        ),
        String::new(),
    ];
    if unsourced.is_empty() {
        md.push("- none".to_string());
    } else {
        for r in unsourced {
            md.push(format!("- {}", describe_provenance(r)));
        }
    }
    md.push(String::new());
    md.push(format!(
        "## Rounded or rescaled from a source value ({})",
        rounded.len()
    ));
    md.push(String::new());
    if rounded.is_empty() {
        md.push("- none".to_string());
    } else {
        for r in rounded {
            md.push(format!(
                "- {} at {}: {} from {} ({})",
                val_str(r.get("value")),
                val_str(r.get("location")),
                val_str(r.get("how")),
                val_str(r.get("source_value")),
                val_str(r.get("source"))
            ));
        }
    }
    format!("{}\n", md.join("\n"))
}

#[allow(clippy::too_many_arguments)]
pub fn writer_context(
    doc_type_name: &str,
    brief: &Value,
    page_limit: i64,
    draft_mode: bool,
    usable_facts: &[Value],
    strengths: &Map<String, Value>,
    data_rules: Option<&Value>,
    directives: &[String],
    figures: &[Value],
    novelty_rows: &[Value],
    bib_keys: &[String],
) -> ResearchResult<String> {
    let mut facts_out: Vec<Value> = Vec::new();
    for fact in usable_facts {
        let mut row = Map::new();
        for k in ["id", "kind", "text"] {
            if let Some(v) = fact.get(k).filter(|v| is_truthy(Some(v))) {
                row.insert(k.to_string(), v.clone());
            }
        }
        if let Some(fid) = fact.get("id").and_then(Value::as_str) {
            if let Some(st) = strengths.get(fid) {
                row.insert("evidence_strength".into(), st.clone());
            }
        }
        facts_out.push(Value::Object(row));
    }
    let rules = rules_for_type(doc_type_name, data_rules)?;
    let rules_text = rules
        .iter()
        .filter(|r| r.get("kind").and_then(Value::as_str) != Some("checklist"))
        .map(|r| format!("- [{}] {}", val_str(r.get("id")), val_str(r.get("text"))))
        .collect::<Vec<_>>()
        .join("\n");
    let guidance = outline_guidance_from_data(doc_type_name, data_rules);
    let facts_json = serde_json::to_string(&facts_out).unwrap_or_else(|_| "[]".to_string());
    let mut parts: Vec<String> = vec![
        format!(
            "Document type: {doc_type_name}. Title: {}.",
            val_str(brief.get("title"))
        ),
        format!(
            "Audience: {}. Goal: {}. Voice: {}. Language: {}. Page limit: {page_limit} body pages.",
            val_str(brief.get("audience")),
            val_str(brief.get("goal")),
            val_str(brief.get("voice")),
            val_str(brief.get("lang")),
        ),
        format!("Rules (all mandatory):\n{rules_text}"),
    ];
    if !guidance.is_empty() {
        parts.push(guidance);
    }
    parts.push(
        "Write only claims whose evidence_strength is strong or moderate as results; never state a weak or unsupported claim."
            .to_string(),
    );
    parts.push(
        "Write for the venue reader: never mention these instructions, the facts list, fact ids, sources, the project lead or requested experiments, and add no LaTeX comments. Gaps belong in Limitations as scientific limitations."
            .to_string(),
    );
    parts.push(format!(
        "Facts (the only facts you may use; every decimal or percentage you write must come from here{}):\n{facts_json}",
        if draft_mode { " or from the existing draft" } else { "" }
    ));
    if !directives.is_empty() {
        let dlines = directives
            .iter()
            .map(|d| format!("- {d}"))
            .collect::<Vec<_>>()
            .join("\n");
        parts.push(format!("Owner directives:\n{dlines}"));
    }
    if !figures.is_empty() {
        let fproj: Vec<Value> = figures
            .iter()
            .map(|f| {
                json!({
                    "label": f.get("label").cloned().unwrap_or(Value::Null),
                    "caption": f.get("caption").cloned().unwrap_or(Value::Null),
                    "supports": f.get("supports").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        parts.push(format!(
            "Figures (placed by the pipeline; reference them with \\ref{{<label>}}):\n{}",
            serde_json::to_string(&fproj).unwrap_or_else(|_| "[]".to_string())
        ));
    }
    if !novelty_rows.is_empty() {
        let nproj: Vec<Value> = novelty_rows
            .iter()
            .map(|r| {
                let mut m = Map::new();
                for k in [
                    "bib_key",
                    "authors",
                    "title",
                    "year",
                    "what_they_do",
                    "what_we_add",
                ] {
                    if let Some(v) = r.get(k).filter(|v| !v.is_null()) {
                        m.insert(k.to_string(), v.clone());
                    }
                }
                Value::Object(m)
            })
            .collect();
        let mode_note = if draft_mode {
            " (context only; add no new citation)"
        } else {
            " (name authors/methods and cite with \\citep{bib_key})"
        };
        parts.push(format!(
            "Positioning against closest work{mode_note}:\n{}",
            serde_json::to_string(&nproj).unwrap_or_else(|_| "[]".to_string())
        ));
    }
    if !bib_keys.is_empty() {
        parts.push(format!(
            "Bibliography keys available for \\citep/\\citet: {}",
            bib_keys.join(", ")
        ));
    }
    Ok(parts.join("\n\n"))
}

// ── Longform report recipe (`lib/longform/recipe.py`) ───────────────────────

pub fn recipe_depth(depth: &str) -> (usize, usize) {
    match depth {
        "brief" => (3, 400),
        "deep" => (8, 1000),
        _ => (5, 700),
    }
}

pub fn recipe_checkpoint_version(revision: &str, payload: &Value) -> String {
    let encoded = canonical_json_sorted(payload);
    let digest = &sha256_hex(encoded.as_bytes())[..20];
    format!("{revision}:{digest}")
}

pub fn recipe_parse_json(content: &str) -> ResearchResult<Value> {
    let trimmed = content.trim();
    let Some(m) = re_json_block().find(trimmed) else {
        return Err(ResearchError::value_error("no JSON in reply"));
    };
    serde_json::from_str(m.as_str())
        .map_err(|e| ResearchError::value_error(format!("invalid JSON: {e}")))
}

pub fn recipe_outline_prompt(topic: &str, lang: &str, depth: &str, cards: &[Value]) -> String {
    let (n_sections, _) = recipe_depth(depth);
    let facts = cards
        .iter()
        .enumerate()
        .map(|(i, c)| {
            format!(
                "[{}] {} ({})",
                i + 1,
                val_str(c.get("point")),
                val_str(c.get("url"))
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    if lang == "zh" {
        format!(
            "为主题《{topic}》拟一份研究报告大纲。只输出 JSON:{{\"title\":\"...\",\"sections\":[\"小节标题1\",...]}},恰好 {n_sections} 个小节,顺序自洽,不要编造事实卡以外的内容。\n\n事实卡:\n{facts}"
        )
    } else {
        format!(
            "Draft a research-report outline for \"{topic}\". Output ONLY JSON: {{\"title\":\"...\",\"sections\":[\"Section 1\",...]}} with exactly {n_sections} sections grounded in the cards.\n\nCards:\n{facts}"
        )
    }
}

pub fn recipe_parse_outline(content: &str, topic: &str, depth: &str) -> ResearchResult<Value> {
    let (n_sections, _) = recipe_depth(depth);
    let raw = recipe_parse_json(content)?;
    let sections: Vec<String> = raw
        .get("sections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|s| truncate_chars(val_str(Some(s)).trim(), 240))
                .filter(|s| !s.is_empty())
                .take(n_sections.min(10))
                .collect()
        })
        .unwrap_or_default();
    let title_raw = raw
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(topic);
    let title = truncate_chars(title_raw.trim(), 300);
    Ok(json!({
        "title": title,
        "sections": sections,
    }))
}

pub fn recipe_gate_outline(depth: &str, art: &Value) -> Vec<String> {
    let (required, _) = recipe_depth(depth);
    let sections = art
        .get("sections")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let actual = sections.len();
    if actual != required {
        return vec![format!(
            "outline has {actual} section(s); depth {} requires exactly {required}",
            py_repr_str(depth)
        )];
    }
    let uniq: HashSet<String> = sections
        .iter()
        .map(|s| py_casefold(val_str(Some(s)).trim()))
        .collect();
    if uniq.len() != actual {
        return vec!["outline contains duplicate section headings".to_string()];
    }
    Vec::new()
}

pub fn recipe_section_prompt_prefix(
    lang: &str,
    depth: &str,
    title: &str,
    cards: &[Value],
) -> String {
    let (_, words) = recipe_depth(depth);
    let facts = cards
        .iter()
        .enumerate()
        .map(|(i, c)| {
            format!(
                "[{}] {} ({})",
                i + 1,
                val_str(c.get("point")),
                val_str(c.get("url"))
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    if lang == "zh" {
        format!(
            "你在写研究报告《{title}》。每一节约 {words} 字，使用 markdown 正文且不重复小节标题；引用事实时用 [n] 角标。只依据下面的事实卡，不确定就不写。\n\n事实卡:\n{facts}\n\n"
        )
    } else {
        format!(
            "You are writing the report \"{title}\". Each section is about {words} words of markdown body and omits its heading. Cite facts as [n]. Ground everything in the cards; omit uncertain claims.\n\nCards:\n{facts}\n\n"
        )
    }
}

pub fn recipe_section_prompt(lang: &str, prefix: &str, heading: &str) -> String {
    if lang == "zh" {
        format!("{prefix}现在只写这一节:「{heading}」。")
    } else {
        format!("{prefix}Write ONLY the section \"{heading}\".")
    }
}

pub fn recipe_assemble_markdown(
    lang: &str,
    depth: &str,
    outline: &Value,
    cards: &[Value],
    section_artifacts: &Map<String, Value>,
) -> Value {
    let title = outline.get("title").and_then(Value::as_str).unwrap_or("");
    let headings = outline
        .get("sections")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut parts = vec![format!("# {title}\n")];
    let mut written = 0usize;
    for (idx, h_val) in headings.iter().enumerate() {
        let key = format!("section-{:02}", idx + 1);
        let Some(sec) = section_artifacts.get(&key).filter(|v| v.is_object()) else {
            continue;
        };
        written += 1;
        let heading = h_val.as_str().unwrap_or("");
        let body = sec.get("body").and_then(Value::as_str).unwrap_or("");
        parts.push(format!("\n## {heading}\n\n{body}\n"));
    }
    let src_hdr = if lang == "zh" {
        "参考来源"
    } else {
        "Sources"
    };
    parts.push(format!("\n## {src_hdr}\n\n"));
    for (idx, c) in cards.iter().enumerate() {
        let url = c.get("url").and_then(Value::as_str).unwrap_or("");
        let label = c
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(url);
        parts.push(format!("{}. [{label}]({url})\n", idx + 1));
    }
    let markdown = parts.join("");
    let (sections_requested, _) = recipe_depth(depth);
    json!({
        "markdown": markdown,
        "chars": markdown.chars().count(),
        "sections": headings.len(),
        "sections_written": written,
        "sections_requested": sections_requested,
        "sources": cards.len(),
        "title": title,
    })
}

pub fn digest_canonical(value: &Value) -> String {
    let s = canonical_json_sorted(value);
    sha256_hex(s.as_bytes())
}

pub fn json_compact(value: &Value) -> String {
    canonical_json_unsorted(value)
}
