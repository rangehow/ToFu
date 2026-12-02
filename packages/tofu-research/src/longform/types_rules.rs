//! Document types, style measurements, and durable writing rules
//! (ports `lib/longform/documents/types.py`, `style_metrics.py`, `rules.py`).

use crate::error::{ResearchError, ResearchResult};
use crate::json_util::{py_repr_str, py_repr_str_list, py_repr_value};
use crate::longform::latex_scan::{format_py_g, py_casefold, strip_latex_comments};
use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

// ── Document types (`lib/longform/documents/types.py`) ──────────────────────

pub fn document_types_all() -> Value {
    json!({
        "paper": {
            "name": "paper",
            "sections": [
                ["abstract", "Abstract"],
                ["introduction", "Introduction"],
                ["related_work", "Related Work"],
                ["method", "Method"],
                ["experiments", "Experiments"],
                ["conclusion", "Conclusion"],
                ["limitations", "Limitations"],
            ],
            "reviewer": "You are an experienced area chair for a top machine-learning or NLP venue, reviewing independently and strictly.",
            "rubric": [
                ["novelty", "how new the idea is against the closest prior work"],
                ["clarity", "how clearly the problem, method and results read"],
                ["story", "whether the paper builds one convincing argument"],
                ["evidence", "whether experiments, figures and tables support every claim"],
                ["soundness", "whether the method and evaluation are correct"],
                ["figures", "whether figures and tables are publication quality and informative"],
            ],
            "needs_venue": true,
            "evidence_audit": true,
            "novelty_positioning": true,
            "body_end_after": "conclusion",
        },
        "resume": {
            "name": "resume",
            "sections": [
                ["header", "Header"],
                ["education", "Education"],
                ["projects", "Projects"],
                ["experience", "Experience"],
                ["publications", "Publications"],
                ["skills", "Skills"],
            ],
            "reviewer": "You are a senior hiring manager for research and research-engineering roles screening resumes for a strong shortlist.",
            "rubric": [
                ["strength", "reads like a strong, professional resume"],
                ["distinctiveness", "what sets this candidate apart is obvious"],
                ["skimmability", "each line is one crisp insight with its result"],
                ["evidence", "claims are concrete and verifiable"],
            ],
            "needs_venue": false,
            "evidence_audit": false,
            "novelty_positioning": false,
            "body_end_after": "",
        },
        "longform": {
            "name": "longform",
            "sections": [
                ["summary", "Summary"],
                ["body", "Body"],
                ["conclusion", "Conclusion"],
            ],
            "reviewer": "You are a demanding senior editor reviewing a long-form report.",
            "rubric": [
                ["clarity", "how clearly it reads"],
                ["story", "whether it builds one argument"],
                ["evidence", "whether every claim is sourced"],
            ],
            "needs_venue": false,
            "evidence_audit": true,
            "novelty_positioning": false,
            "body_end_after": "",
        },
    })
}

pub fn get_document_type(name: &str) -> ResearchResult<Value> {
    let all = document_types_all();
    if let Some(dt) = all.get(name) {
        return Ok(dt.clone());
    }
    let mut keys: Vec<String> = all.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    Err(ResearchError::value_error(format!(
        "unknown document type {}; one of {}",
        py_repr_str(name),
        py_repr_str_list(&keys)
    )))
}

// ── Style metrics (`lib/longform/documents/style_metrics.py`) ───────────────

pub const HEDGES: &[&str] = &[
    "may",
    "might",
    "could",
    "possibly",
    "perhaps",
    "suggest",
    "suggests",
    "appear",
    "appears",
    "seem",
    "seems",
    "likely",
    "potentially",
    "somewhat",
    "relatively",
    "presumably",
    "arguably",
    "probably",
    "tend",
    "tends",
    "approximately",
    "roughly",
    "partially",
    "unclear",
    "speculate",
];

pub const BOOSTERS: &[&str] = &[
    "clearly",
    "significantly",
    "substantially",
    "dramatically",
    "remarkably",
    "consistently",
    "strongly",
    "drastically",
    "considerably",
    "greatly",
    "always",
    "definitely",
    "undoubtedly",
    "superior",
    "surprisingly",
    "striking",
    "strikingly",
    "crucially",
    "importantly",
];

pub const PROMO: &[&str] = &[
    "novel",
    "sota",
    "outperform",
    "outperforms",
    "outperforming",
    "unprecedented",
    "groundbreaking",
    "superior",
    "first",
];

fn re_abbr() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b(e\.g|i\.e|et al|etc|Fig|Figs|Eq|Eqs|Sec|Secs|Tab|vs|cf|resp|approx|No)\.")
            .unwrap()
    })
}

fn re_sent() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"(?<=[.!?])\s+(?=[A-Z(\[])").unwrap())
}

fn re_word() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z][A-Za-z'-]*").unwrap())
}

fn re_nominal() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b[a-z]{4,}(tion|tions|ment|ments|ness|ance|ances|ence|ences|ity|ities|ization|izations)\b")
            .unwrap()
    })
}

fn re_passive() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(is|are|was|were|be|been|being)\s+(\w+ly\s+)?(\w+ed|built|done|made|shown|known|given|taken|seen|chosen|drawn|written|found|run|set)\b")
            .unwrap()
    })
}

fn re_we() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(we|our|us)\b").unwrap())
}

fn re_citation() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\[\d+(?:[,–-]\s*\d+)*\]|et al\.,? \(?\d{4}|\(\w[^()]{0,60}\d{4}[a-z]?\)")
            .unwrap()
    })
}

fn re_contrib_list() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(contributions?|in summary|to summarize|specifically, we|our main)[^.]{0,80}(:|as follows)|•|(\(1\)|\(i\)|1\))[^.]{5,200}(\(2\)|\(ii\)|2\))")
            .unwrap()
    })
}

fn re_finding_verbs() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bwe (show|find|demonstrate|prove|observe|reveal|establish|identify)\b")
            .unwrap()
    })
}

fn re_num_strip_cite_year() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[[\d,\s–-]+\]|\b(19|20)\d\d[a-z]?\b").unwrap())
}

fn re_number_token() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b\d+(?:\.\d+)?%?").unwrap())
}

fn re_drop_arg() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:cite[a-z]*|ref|eqref|autoref|cref|Cref|label|includegraphics|url|href|input|vspace|hspace|setlength)\*?(?:\[[^\]]*\])*(?:\{[^{}]*\})+")
            .unwrap()
    })
}

fn re_keep_arg() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\[a-zA-Z]+\*?(?:\[[^\]]*\])?\{([^{}]*)\}").unwrap())
}

fn re_env_item() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\item\b").unwrap())
}

fn re_float_env() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(r"(?s)\\begin\{(figure|table|equation|align)\*?\}.*?\\end\{\1\*?\}")
            .unwrap()
    })
}

fn re_dollar_math() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$[^$]*\$").unwrap())
}

fn re_latex_cmd() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\[a-zA-Z]+\*?").unwrap())
}

fn re_ws() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

pub fn sentences(text: &str) -> Vec<String> {
    let protected = re_abbr().replace_all(text, |caps: &regex::Captures| {
        caps.get(0).unwrap().as_str().replace('.', "§")
    });
    let mut parts: Vec<&str> = Vec::new();
    let mut last = 0usize;
    let mut pos = 0usize;
    while pos <= protected.len() {
        match re_sent().find_from_pos(&protected, pos) {
            Ok(Some(m)) => {
                parts.push(&protected[last..m.start()]);
                last = m.end();
                pos = m.end().max(pos + 1);
            }
            _ => break,
        }
    }
    parts.push(&protected[last..]);
    parts
        .into_iter()
        .filter(|s| s.split_whitespace().count() >= 3)
        .map(|s| s.replace('§', "."))
        .collect()
}

pub fn words(text: &str) -> Vec<String> {
    re_word()
        .find_iter(text)
        .map(|m| m.as_str().to_string())
        .collect()
}

fn rate(count: usize, n: usize) -> f64 {
    if n == 0 {
        f64::NAN
    } else {
        1000.0 * (count as f64) / (n as f64)
    }
}

pub struct LexicalStats {
    pub n_words: usize,
    pub sent_len_mean: f64,
    pub sent_len_sd: f64,
    pub hedge_per_k: f64,
    pub booster_per_k: f64,
    pub promo_per_k: f64,
    pub we_per_k: f64,
    pub passive_per_sent: f64,
    pub nominal_per_k: f64,
    pub question_per_k: f64,
    pub novel_per_k: f64,
    pub number_per_k: f64,
    pub citation_per_k: f64,
}

pub fn lexical_stats(text: &str) -> LexicalStats {
    let tokens: Vec<String> = words(text).into_iter().map(|w| w.to_lowercase()).collect();
    let n = tokens.len();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for t in &tokens {
        *counts.entry(t.as_str()).or_insert(0) += 1;
    }
    let sents = sentences(text);
    let lengths: Vec<f64> = sents.iter().map(|s| words(s).len() as f64).collect();
    let sent_len_mean = if lengths.is_empty() {
        f64::NAN
    } else {
        lengths.iter().sum::<f64>() / (lengths.len() as f64)
    };
    let sent_len_sd = if lengths.len() > 1 {
        let var = lengths
            .iter()
            .map(|&x| (x - sent_len_mean).powi(2))
            .sum::<f64>()
            / (lengths.len() as f64);
        var.sqrt()
    } else {
        f64::NAN
    };
    let low = text.to_lowercase();
    let hedge_sum: usize = HEDGES
        .iter()
        .map(|h| counts.get(h).copied().unwrap_or(0))
        .sum();
    let booster_sum: usize = BOOSTERS
        .iter()
        .map(|b| counts.get(b).copied().unwrap_or(0))
        .sum();
    let promo_sum: usize = PROMO
        .iter()
        .map(|p| counts.get(p).copied().unwrap_or(0))
        .sum::<usize>()
        + low.matches("state-of-the-art").count();
    let we_count = re_we().find_iter(text).count();
    let passive_count = re_passive().find_iter(text).count();
    let nominal_count = re_nominal().find_iter(&low).count();
    let stripped_nums = re_num_strip_cite_year().replace_all(text, " ");
    let num_count = re_number_token().find_iter(&stripped_nums).count();
    let cite_count = re_citation().find_iter(text).count();

    LexicalStats {
        n_words: n,
        sent_len_mean,
        sent_len_sd,
        hedge_per_k: rate(hedge_sum, n),
        booster_per_k: rate(booster_sum, n),
        promo_per_k: rate(promo_sum, n),
        we_per_k: rate(we_count, n),
        passive_per_sent: if sents.is_empty() {
            f64::NAN
        } else {
            (passive_count as f64) / (sents.len() as f64)
        },
        nominal_per_k: rate(nominal_count, n),
        question_per_k: rate(text.matches('?').count(), n),
        novel_per_k: rate(counts.get("novel").copied().unwrap_or(0), n),
        number_per_k: rate(num_count, n),
        citation_per_k: rate(cite_count, n),
    }
}

fn f64_or_nan_marker(v: f64) -> Value {
    if v.is_nan() {
        Value::Null
    } else {
        json!(v)
    }
}

/// JSON representation of `lexical(text)`. NaNs are encoded as `null` for JSON transport;
/// the thin Python wrapper converts `None` back to `float('nan')`.
pub fn lexical_json(text: &str) -> Value {
    let s = lexical_stats(text);
    json!({
        "n_words": s.n_words,
        "sent_len_mean": f64_or_nan_marker(s.sent_len_mean),
        "sent_len_sd": f64_or_nan_marker(s.sent_len_sd),
        "hedge_per_k": f64_or_nan_marker(s.hedge_per_k),
        "booster_per_k": f64_or_nan_marker(s.booster_per_k),
        "promo_per_k": f64_or_nan_marker(s.promo_per_k),
        "we_per_k": f64_or_nan_marker(s.we_per_k),
        "passive_per_sent": f64_or_nan_marker(s.passive_per_sent),
        "nominal_per_k": f64_or_nan_marker(s.nominal_per_k),
        "question_per_k": f64_or_nan_marker(s.question_per_k),
        "novel_per_k": f64_or_nan_marker(s.novel_per_k),
        "number_per_k": f64_or_nan_marker(s.number_per_k),
        "citation_per_k": f64_or_nan_marker(s.citation_per_k),
    })
}

pub fn contribution_list(text: &str) -> i64 {
    if re_contrib_list().is_match(text) {
        1
    } else {
        0
    }
}

pub fn finding_verbs_per_k(text: &str) -> f64 {
    rate(
        re_finding_verbs().find_iter(text).count(),
        words(text).len(),
    )
}

pub fn prose(latex: &str) -> String {
    let text = strip_latex_comments(latex);
    let text = re_float_env().replace_all(&text, " ").into_owned();
    let text = re_drop_arg().replace_all(&text, " [1] ").into_owned();
    let text = re_env_item().replace_all(&text, " • ").into_owned();
    let mut text = re_dollar_math().replace_all(&text, "x").into_owned();
    for _ in 0..3 {
        text = re_keep_arg().replace_all(&text, "$1").into_owned();
    }
    let text = re_latex_cmd().replace_all(&text, " ").into_owned();
    let text = text.replace('~', " ").replace(['{', '}'], "");
    re_ws().replace_all(&text, " ").trim().to_string()
}

fn metric_label(name: &str) -> Option<&'static str> {
    Some(match name {
        "words" => "words",
        "sentences" => "sentences",
        "sent_len_mean" => "words per sentence",
        "hedge_per_k" => "hedges per 1000 words",
        "booster_per_k" => "boosters per 1000 words",
        "promo_per_k" => "promotional words per 1000 words",
        "novel_per_k" => "\"novel\" per 1000 words",
        "we_per_k" => "first-person (we/our/us) per 1000 words",
        "passive_per_sent" => "passive constructions per sentence",
        "nominal_per_k" => "nominalisations per 1000 words",
        "number_per_k" => "numbers per 1000 words",
        "has_number" => "a concrete number (1 = yes)",
        "contribution_list" => "an explicit contribution list (1 = yes)",
        "finding_verbs_per_k" => "\"we show/find/demonstrate...\" per 1000 words",
        _ => return None,
    })
}

pub fn evaluate_metric(name: &str, text: &str) -> Option<f64> {
    Some(match name {
        "words" => words(text).len() as f64,
        "sentences" => sentences(text).len() as f64,
        "sent_len_mean" => lexical_stats(text).sent_len_mean,
        "hedge_per_k" => lexical_stats(text).hedge_per_k,
        "booster_per_k" => lexical_stats(text).booster_per_k,
        "promo_per_k" => lexical_stats(text).promo_per_k,
        "novel_per_k" => lexical_stats(text).novel_per_k,
        "we_per_k" => lexical_stats(text).we_per_k,
        "passive_per_sent" => lexical_stats(text).passive_per_sent,
        "nominal_per_k" => lexical_stats(text).nominal_per_k,
        "number_per_k" => lexical_stats(text).number_per_k,
        "has_number" => {
            if text.chars().any(|c| c.is_ascii_digit()) {
                1.0
            } else {
                0.0
            }
        }
        "contribution_list" => contribution_list(text) as f64,
        "finding_verbs_per_k" => finding_verbs_per_k(text),
        _ => return None,
    })
}

pub fn check_style_metric(
    metric: &Value,
    section_text: &str,
    plain: bool,
) -> ResearchResult<Option<String>> {
    let Some(obj) = metric.as_object() else {
        return Err(ResearchError::value_error(format!(
            "unknown style metric {}",
            py_repr_value(metric)
        )));
    };
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| ResearchError::key_error("'name'"))?;
    let op = obj
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| ResearchError::key_error("'op'"))?;
    let val_raw = obj
        .get("value")
        .ok_or_else(|| ResearchError::key_error("'value'"))?;
    let value = val_raw
        .as_f64()
        .or_else(|| val_raw.as_str().and_then(|s| s.parse::<f64>().ok()))
        .ok_or_else(|| ResearchError::value_error("invalid metric value"))?;

    let Some(label) = metric_label(name) else {
        return Err(ResearchError::value_error(format!(
            "unknown style metric {}",
            py_repr_value(metric)
        )));
    };
    if op != "<=" && op != ">=" {
        return Err(ResearchError::value_error(format!(
            "unknown style metric {}",
            py_repr_value(metric)
        )));
    }
    let owned;
    let text: &str = if plain {
        section_text
    } else {
        owned = prose(section_text);
        &owned
    };
    let measured = evaluate_metric(name, text).unwrap();
    if measured.is_nan() {
        return Ok(None);
    }
    let ok = if op == "<=" {
        measured <= value
    } else {
        measured >= value
    };
    if ok {
        return Ok(None);
    }
    let target = if op == "<=" { "at most" } else { "at least" };
    let why = obj
        .get("why")
        .and_then(Value::as_str)
        .unwrap_or("award/high-citation papers vs matched controls");
    Ok(Some(format!(
        "has {} {}; the evidence target is {} {} ({})",
        format_py_g(measured, 3),
        label,
        target,
        format_py_g(value, 6),
        why
    )))
}

// ── Durable writing rules (`lib/longform/documents/rules.py`) ───────────────

const PAPER_ORIGIN: &str = "owner standing paper rules, 2026-11-18 (Global Router route note for the writing-pipeline request)";
const PAPER_FENCE_ORIGIN: &str = "owner, 2026-11-18 (Coordinator Turn e09572cb): \"少宣称自己能做到什么地步，就谨慎地表达，但不要特地用言语再设置围栏\"";
const CITATION_ORIGIN: &str = "owner, 2026-11-26: a plausible fabricated bibliography entry passed the deliver gate; every cited key must resolve to a verified public record";
const APPENDIX_ORIGIN: &str = "owner, 2026-11-26: top-venue appendices must be detailed but earned with real material, never padding; measured conventions of 19 ICML/NeurIPS/ICLR/ACL papers (knowledge-restored project, APPENDIX_CONVENTIONS_TOP_VENUES.md)";
const RESUME_ORIGIN: &str = "owner corrections to resume v1-v3, 2026-11-17/18 (Coordinator conversation, resume Workers 4e66c2f2/82891b57)";

const HEDGES_EN: &[&str] = &[
    "we believe",
    "we think",
    "we hope",
    "we feel",
    "it seems",
    "seems to",
    "arguably",
    "somewhat",
    "to some extent",
    "to a certain extent",
    "perhaps",
    "possibly",
    "might be able to",
    "may potentially",
    "could potentially",
    "attempt to",
    "attempts to",
    "we try to",
    "tries to",
    "a first step",
    "preliminary",
    "relatively novel",
    "not significant",
    "it is possible that",
    "in a sense",
    "hopefully",
];
const HEDGES_ZH: &[&str] = &[
    "可能",
    "或许",
    "也许",
    "一定程度上",
    "尝试",
    "初步",
    "似乎",
    "我们认为",
    "希望",
];
const FENCES_EN: &[&str] = &[
    "we do not claim",
    "we don't claim",
    "we make no claim",
    "we caution",
    "should not be interpreted",
    "should not be read as",
    "is not intended to",
    "our scope is limited",
    "we stress that",
    "merely",
    "a first step",
    "preliminary",
    "attempt to",
    "attempts to",
    "we try to",
    "tries to",
    "we believe",
    "we think",
    "we hope",
    "we feel",
    "hopefully",
    "to some extent",
    "to a certain extent",
    "in a sense",
];
const FENCES_ZH: &[&str] = &[
    "我们并不声称",
    "不应被理解为",
    "仅仅",
    "初步",
    "尝试",
    "一定程度上",
    "我们认为",
    "希望",
];
const OVERCLAIMS_EN: &[&str] = &[
    "always outperforms",
    "universally",
    "in all cases",
    "definitively",
    "completely solves",
    "solves the problem of",
    "never fails",
    "guarantees that",
    "without any loss",
    "for any task",
];
const RESUME_FENCES: &[&str] = &[
    "for researchers",
    "面向研究者",
    "directing ai",
    "directed ai",
    "by directing",
    "指挥 ai",
    "指挥ai",
    "not counted",
    "rather than overselling",
    "still below",
    "未计入",
    "不显著",
    "helped",
    "assisted",
    "协助",
];

fn rule_json(
    id: &str,
    kind: &str,
    text: &str,
    origin: &str,
    stage: &str,
    phrases: &[&str],
    exempt_sections: &[&str],
) -> Value {
    json!({
        "id": id,
        "kind": kind,
        "text": text,
        "origin": origin,
        "stage": stage,
        "phrases": phrases,
        "exempt_sections": exempt_sections,
        "metric": [],
    })
}

pub fn builtin_rules() -> Vec<Value> {
    let mut fences: Vec<&str> = Vec::new();
    fences.extend_from_slice(FENCES_EN);
    fences.extend_from_slice(FENCES_ZH);

    let mut resume_phrases: Vec<&str> = Vec::new();
    resume_phrases.extend_from_slice(HEDGES_EN);
    resume_phrases.extend_from_slice(HEDGES_ZH);
    resume_phrases.extend_from_slice(RESUME_FENCES);

    vec![
        // shared
        rule_json("dossier.sourced", "gate", "Every fact names its source; local sources exist and contain every number the fact states.", "pipeline invariant", "dossier", &[], &[]),
        rule_json("dossier.confirmed-only", "gate", "Facts awaiting owner confirmation are never written; they are listed for the owner instead.", RESUME_ORIGIN, "outline", &[], &[]),
        rule_json("draft.no-invented-numbers", "gate", "Every reported number (decimal or percentage) appears in a usable dossier fact.", "pipeline invariant", "draft", &[], &[]),
        rule_json("draft.keep-supported-results", "gate", "Revising an existing draft never deletes a result the evidence audit rated strong or moderate.", "first live existing-draft run, 2026-11-18 (edits emptied the abstract's supported results)", "revise", &[], &[]),
        rule_json("draft.no-pipeline-leaks", "gate", "The document never mentions the pipeline: no dossier, fact ids, sources, project lead or experiment requests in the text.", "first sample-paper run, 2026-11-18 (table captions cited \"dossier fact\" ids)", "draft", &[], &[]),
        rule_json("draft.latex-syntax", "gate", "Write valid LaTeX prose: always escape percent signs as \\% (never bare 61.5%), escape underscores as \\_ outside math and command arguments, and keep braces and \\begin/\\end environments balanced.", "small-model live baseline, 2026-12-01 (unescaped % silently commented out rendered paragraphs)", "draft", &[], &[]),
        rule_json("deliver.references", "gate", "Every cited key resolves to a bibliography entry whose title, ordered authors and year match the public record (docs/PAPER_CITATIONS.md: 0.85 title similarity, year ±1, first-author surname); mismatch, not_found, retracted, unverified and unverifiable refuse delivery.", CITATION_ORIGIN, "deliver", &[], &[]),
        // paper
        rule_json("paper.official-template", "gate", "Use the venue's newest official LaTeX template, fetched from its official source in this run; never an old or vendored copy.", PAPER_ORIGIN, "intake", &[], &[]),
        rule_json("paper.no-fences", "lint", "Claim only what the evidence shows and phrase it carefully (calibrated words such as \"suggests\" are fine), but never add sentences that fence the claim off (\"we do not claim\", \"should not be interpreted as\", \"merely\", \"a first step\").", PAPER_FENCE_ORIGIN, "", &fences, &["limitations"]),
        rule_json("paper.no-overclaim", "lint", "No universal or absolute claims; state each result for the settings tested.", PAPER_FENCE_ORIGIN, "", OVERCLAIMS_EN, &[]),
        rule_json("paper.solid-experiments", "gate", "Every claim is backed by an experiment, figure or table; each gap becomes an experiment request to the project lead, not a wording fix.", PAPER_ORIGIN, "evidence", &[], &[]),
        rule_json("paper.novelty", "gate", "Position against the closest 2025-2026 work with a clear, evidenced delta.", PAPER_ORIGIN, "novelty", &[], &[]),
        rule_json("paper.story", "checklist", "The introduction states the problem, the gap and the contribution in its first paragraph, and every section advances one takeaway.", PAPER_ORIGIN, "", &[], &[]),
        rule_json("paper.real-novelty", "checklist", "The novelty is stated precisely against named closest work, not as generic improvement.", PAPER_ORIGIN, "", &[], &[]),
        rule_json("paper.claims-supported", "checklist", "Every claim in the text points to its experiment, figure or table.", PAPER_ORIGIN, "", &[], &[]),
        rule_json("paper.calibrated-claims", "checklist", "Each claim is stated no more strongly than its evidence, with calibrated wording where the evidence is moderate, and without fence sentences outside the Limitations section.", PAPER_FENCE_ORIGIN, "", &[], &[]),
        rule_json("paper.figure-qa", "gate", "Figures are publication quality: vector or high-resolution raster, embedded fonts, captioned, labelled and referenced.", PAPER_ORIGIN, "render", &[], &[]),
        rule_json("paper.appendix-evidence", "gate", "Every appendix section is referenced from the body and names at least one checkable artifact (a table whose cells match its declared data columns row by row, a figure, dataset, prompt, proof, captured command output or checklist) or an explicit NOT-MEASURED reason; no appendix section is unplanned.", APPENDIX_ORIGIN, "render", &[], &[]),
        rule_json("paper.compile-clean", "gate", "The PDF compiles with no errors, no overfull boxes, no undefined references or citations, and the body within the page limit.", PAPER_ORIGIN, "render", &[], &[]),
        rule_json("paper.independent-review", "gate", "An independent reviewer (a different model from the writer) critiques against the venue rubric before targeted revision.", PAPER_ORIGIN, "critique", &[], &[]),
        rule_json("paper.blind-ab", "gate", "Deliver only a version a blind judge prefers over the previous draft in both presentation orders.", PAPER_ORIGIN, "blind", &[], &[]),
        // resume
        rule_json("resume.complete-coverage", "gate", "Every role and project the dossier marks for inclusion appears in every length variant; the one-page version compresses, it does not drop experience.", RESUME_ORIGIN, "outline", &[], &[]),
        rule_json("resume.accepted-first-author", "gate", "First-author counts include only accepted papers; preprints are labelled as preprints.", RESUME_ORIGIN, "dossier", &[], &[]),
        rule_json("resume.lead-distinctive", "checklist", "The flagship project leads with what is distinctive and early about it; performance appears once, briefly.", RESUME_ORIGIN, "", &[], &[]),
        rule_json("resume.insight-not-detail", "checklist", "Each bullet is one crisp insight with its result, not an implementation dump.", RESUME_ORIGIN, "", &[], &[]),
        rule_json("resume.confident-voice", "lint", "Confident first-person-free voice: no caveats, no audience qualifiers, no \"how it was built\".", RESUME_ORIGIN, "", &resume_phrases, &[]),
        rule_json("resume.org-timeline", "gate", "Organisations and periods come only from owner-confirmed timeline facts; each period is its own entry.", RESUME_ORIGIN, "outline", &[], &[]),
    ]
}

pub fn parse_data_rules(data: &Value) -> ResearchResult<Vec<Value>> {
    let Some(rows) = data.get("rules").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut rules = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(ro) = row.as_object() else {
            return Err(ResearchError::value_error(format!(
                "data rule {} needs id, text and origin",
                py_repr_value(row)
            )));
        };
        let kind = ro.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind != "lint" && kind != "checklist" {
            let rid = ro.get("id").cloned().unwrap_or(Value::Null);
            return Err(ResearchError::value_error(format!(
                "data rule {}: kind must be lint or checklist",
                py_repr_value(&rid)
            )));
        }
        let id = ro.get("id").and_then(Value::as_str).unwrap_or("");
        let text_raw = ro.get("text").and_then(Value::as_str).unwrap_or("");
        let origin = ro.get("origin").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() || text_raw.is_empty() || origin.is_empty() {
            return Err(ResearchError::value_error(format!(
                "data rule {} needs id, text and origin",
                py_repr_value(row)
            )));
        }
        let mut text = text_raw.to_string();
        if let Some(ex) = ro.get("exemplars").and_then(Value::as_array) {
            if !ex.is_empty() {
                let parts: Vec<String> = ex
                    .iter()
                    .map(|q| format!("\"{}\"", q.as_str().unwrap_or("")))
                    .collect();
                text.push_str(" Exemplars: ");
                text.push_str(&parts.join(" | "));
            }
        }
        let mut metric_pairs: Vec<Value> = Vec::new();
        if let Some(m) = ro.get("metric").and_then(Value::as_object) {
            if !m.is_empty() {
                let has_req = ["name", "section", "op", "value"]
                    .iter()
                    .all(|k| m.contains_key(*k));
                if kind != "lint" || !has_req {
                    return Err(ResearchError::value_error(format!(
                        "data rule {}: a metric needs kind lint and name, section, op, value",
                        py_repr_str(id)
                    )));
                }
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                for k in keys {
                    metric_pairs.push(json!([k, m[k]]));
                }
            }
        }
        let phrases: Vec<String> = ro
            .get("phrases")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|p| {
                        let s = match p {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        py_casefold(&s)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let exempt: Vec<String> = ro
            .get("exempt_sections")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();
        rules.push(json!({
            "id": id,
            "kind": kind,
            "text": text,
            "origin": origin,
            "stage": "",
            "phrases": phrases,
            "exempt_sections": exempt,
            "metric": metric_pairs,
        }));
    }
    Ok(rules)
}

pub fn outline_guidance_from_data(doc_type: &str, data: Option<&Value>) -> String {
    if doc_type != "paper" {
        return String::new();
    }
    let Some(outlines) = data
        .and_then(|d| d.get("outlines"))
        .and_then(Value::as_object)
    else {
        return String::new();
    };
    if outlines.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "Structure of the abstract and introduction, measured on award-winning and highly cited papers: first decide which type this paper is, then follow that type's move order (a move the evidence cannot fill is left out, never invented).".to_string()
    ];
    for (paper_type, row) in outlines {
        let Some(ro) = row.as_object() else {
            continue;
        };
        let applies = ro.get("applies_to").and_then(Value::as_str).unwrap_or("");
        let abs_moves: Vec<&str> = ro
            .get("abstract")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let intro_moves: Vec<&str> = ro
            .get("introduction")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let contribs = ro
            .get("contributions")
            .and_then(Value::as_str)
            .unwrap_or("");
        lines.push(format!(
            "- {paper_type} ({applies}): abstract {}; introduction paragraphs {}; contributions: {contribs}.",
            abs_moves.join(" -> "),
            intro_moves.join(" -> ")
        ));
        if let Some(ex) = ro.get("exemplars").and_then(Value::as_object) {
            for (mv, quote) in ex {
                let q = quote.as_str().unwrap_or("");
                lines.push(format!("    {mv} exemplar: \"{q}\""));
            }
        }
    }
    lines.join("\n")
}

pub fn rules_for_type(doc_type: &str, data: Option<&Value>) -> ResearchResult<Vec<Value>> {
    let mut all = builtin_rules();
    if let Some(d) = data {
        all.extend(parse_data_rules(d)?);
    }
    let prefix = format!("{doc_type}.");
    Ok(all
        .into_iter()
        .filter(|r| {
            let id = r.get("id").and_then(Value::as_str).unwrap_or("");
            id.starts_with(&prefix)
                || matches!(
                    id.split('.').next().unwrap_or(""),
                    "dossier" | "draft" | "deliver"
                )
        })
        .collect())
}

// ── LaTeX syntax & lint helpers ─────────────────────────────────────────────

fn re_arg_cmds() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let mut cmds = vec![
            "cite",
            "citet",
            "citep",
            "citeauthor",
            "citeyear",
            "ref",
            "eqref",
            "autoref",
            "cref",
            "Cref",
            "label",
            "includegraphics",
            "url",
            "href",
            "usepackage",
            "vspace",
            "hspace",
            "begin",
            "end",
            "input",
            "setlength",
            "resizebox",
            "scalebox",
            "multicolumn",
            "cline",
            "cmidrule",
        ];
        cmds.sort_by_key(|a| std::cmp::Reverse(a.len()));
        let pat = format!(
            r"\\(?:{}) \*?(?:\[[^\]]*\])*(?:\{{[^{{}}]*\}})*",
            cmds.join("|")
        )
        .replace(" \\*", "\\*");
        Regex::new(&pat).unwrap()
    })
}

fn re_code_arg() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(
            r"\\(?:texttt|path|nolinkurl|lstinline|code|verb)\*?(?:\{[^{}]*\}|([^A-Za-z\s]).*?\1)",
        )
        .unwrap()
    })
}

fn re_math_env() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(
            r"(?s)\\begin\{(equation|align|gather|multline|eqnarray|math|displaymath|flalign|alignat)\*?\}.*?\\end\{\1\*?\}",
        )
        .unwrap()
    })
}

fn re_display_math() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\$\$.*?\$\$|\\\[.*?\\\]|\\\(.*?\\\)").unwrap())
}

fn re_inline_math() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"(?<!\\)\$[^$\n]+?(?<!\\)\$").unwrap())
}

fn re_unescaped_num_pct() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"(?<!\\)\b\d+(?:\.\d+)?\s*(?<!\\)%").unwrap())
}

fn re_unescaped_midline_pct() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"(?<=[A-Za-z0-9.,;:])(?<!\\)%\s*\S").unwrap())
}

fn re_unescaped_underscore() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"(?<!\\)_").unwrap())
}

fn re_unescaped_underscore_sample() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r".{0,12}(?<!\\)_.{0,12}").unwrap())
}

fn re_verb_span() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"\\verb\*?([^A-Za-z\s]).*?\1").unwrap())
}

fn re_env_token() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\(begin|end)\{([A-Za-z0-9*]+)\}").unwrap())
}

fn re_option() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[[^\]]*\]").unwrap())
}

fn re_reported_num() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(r"(?<![\w.])(\d+(?:\.\d+)?)\s*\\?%|(?<![\w.])(\d+\.\d+)(?![\w.])").unwrap()
    })
}

fn re_standalone_num() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| FancyRegex::new(r"(?<![\w.\-])(\d+(?:\.\d+)?)(?![\w]|\.\d)").unwrap())
}

fn re_any_num() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+(?:\.\d+)?").unwrap())
}

fn strip_math_and_code(text: &str) -> String {
    let c = strip_latex_comments(text);
    let c = re_math_env().replace_all(&c, " ").into_owned();
    let c = re_display_math().replace_all(&c, " ").into_owned();
    let c = re_inline_math().replace_all(&c, " ").into_owned();
    let c = re_code_arg().replace_all(&c, " ").into_owned();
    re_arg_cmds().replace_all(&c, " ").into_owned()
}

pub fn strip_latex_arguments(text: &str) -> String {
    let c = strip_latex_comments(text);
    re_arg_cmds().replace_all(&c, " ").into_owned()
}

fn char_slice(s: &str, start_char: usize, end_char: usize) -> String {
    s.chars()
        .skip(start_char)
        .take(end_char.saturating_sub(start_char))
        .collect()
}

pub fn latex_syntax_errors(section_id: &str, text: &str, check_balance: bool) -> Vec<String> {
    let mut errors = Vec::new();
    let mut pct_samples: Vec<String> = Vec::new();
    for line in text.lines() {
        let stripped = line.trim_start();
        if stripped.is_empty() || stripped.starts_with('%') {
            continue;
        }
        let m = re_unescaped_num_pct()
            .find(line)
            .ok()
            .flatten()
            .or_else(|| re_unescaped_midline_pct().find(line).ok().flatten());
        if let Some(mat) = m {
            let start_c = line[..mat.start()].chars().count().saturating_sub(12);
            let end_c = (line[..mat.end()].chars().count() + 18).min(line.chars().count());
            pct_samples.push(char_slice(line, start_c, end_c).trim().to_string());
        }
    }
    if !pct_samples.is_empty() {
        let top: Vec<String> = pct_samples.into_iter().take(3).collect();
        errors.push(format!(
            "draft.latex-syntax: section {} has unescaped \"%\" in prose (must be \"\\%\" or it comments out the rest of the line): {}",
            py_repr_str(section_id),
            py_repr_str_list(&top)
        ));
    }

    let prose_only = strip_math_and_code(text);
    if re_unescaped_underscore()
        .is_match(&prose_only)
        .unwrap_or(false)
    {
        let sample = re_unescaped_underscore_sample()
            .find(&prose_only)
            .ok()
            .flatten()
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_else(|| "_".to_string());
        errors.push(format!(
            "draft.latex-syntax: section {} has unescaped \"_\" outside math/code ({}); escape as \"\\_\" or wrap in math/\\texttt",
            py_repr_str(section_id),
            py_repr_str(&sample)
        ));
    }

    if !check_balance {
        return errors;
    }

    let structural_lines: Vec<String> = text
        .lines()
        .map(|line| {
            if line.trim_start().starts_with('%') {
                String::new()
            } else {
                strip_latex_comments(line)
            }
        })
        .collect();
    let structural = re_verb_span()
        .replace_all(&structural_lines.join("\n"), "")
        .into_owned();

    let mut stack: Vec<String> = Vec::new();
    for caps in re_env_token().captures_iter(&structural) {
        let kind = &caps[1];
        let env = &caps[2];
        if kind == "begin" {
            stack.push(env.to_string());
        } else if stack.last().map(String::as_str) != Some(env) {
            errors.push(format!(
                "draft.latex-syntax: section {} has mismatched \\end{{{}}} (open stack: {})",
                py_repr_str(section_id),
                env,
                py_repr_str_list(&stack)
            ));
            stack.clear();
            break;
        } else {
            stack.pop();
        }
    }
    if !stack.is_empty() {
        errors.push(format!(
            "draft.latex-syntax: section {} has unclosed environment(s) {}",
            py_repr_str(section_id),
            py_repr_str_list(&stack)
        ));
    }

    let mut depth: i64 = 0;
    let mut unbalanced = false;
    let chars: Vec<char> = structural.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            i += 2;
            continue;
        }
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
            if depth < 0 {
                unbalanced = true;
                break;
            }
        }
        i += 1;
    }
    if unbalanced || depth != 0 {
        errors.push(format!(
            "draft.latex-syntax: section {} has unbalanced curly braces {{ / }}",
            py_repr_str(section_id)
        ));
    }
    errors
}

fn phrase_matches(phrase: &str, prose_cf: &str) -> bool {
    let has_cjk = phrase
        .chars()
        .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
    if has_cjk {
        return prose_cf.contains(phrase);
    }
    let pat = format!(r"(?<![\w\-]){}(?![\w\-])", regex::escape(phrase));
    FancyRegex::new(&pat)
        .ok()
        .and_then(|re| re.is_match(prose_cf).ok())
        .unwrap_or(false)
}

pub fn lint_text(rules: &[Value], section_id: &str, text: &str) -> ResearchResult<Vec<String>> {
    let prose_cf = py_casefold(&strip_latex_arguments(text));
    let mut findings = Vec::new();
    for rule in rules {
        let Some(ro) = rule.as_object() else {
            continue;
        };
        if ro.get("kind").and_then(Value::as_str) != Some("lint") {
            continue;
        }
        let exempt = ro
            .get("exempt_sections")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(section_id)));
        if exempt {
            continue;
        }
        let rid = ro.get("id").and_then(Value::as_str).unwrap_or("");
        if let Some(phrases) = ro.get("phrases").and_then(Value::as_array) {
            for ph in phrases {
                if let Some(p) = ph.as_str() {
                    if phrase_matches(p, &prose_cf) {
                        findings.push(format!(
                            "{}: section {} uses {}",
                            rid,
                            py_repr_str(section_id),
                            py_repr_str(p)
                        ));
                    }
                }
            }
        }
        if let Some(metric_val) = ro.get("metric") {
            let metric_map: Option<Map<String, Value>> = match metric_val {
                Value::Object(m) if !m.is_empty() => Some(m.clone()),
                Value::Array(arr) if !arr.is_empty() => {
                    let mut m = Map::new();
                    for pair in arr {
                        if let Some(p) = pair.as_array() {
                            if p.len() == 2 {
                                if let Some(k) = p[0].as_str() {
                                    m.insert(k.to_string(), p[1].clone());
                                }
                            }
                        }
                    }
                    if m.is_empty() {
                        None
                    } else {
                        Some(m)
                    }
                }
                _ => None,
            };
            if let Some(m) = metric_map {
                if m.get("section").and_then(Value::as_str) == Some(section_id) {
                    if let Some(msg) = check_style_metric(&Value::Object(m), text, false)? {
                        findings.push(format!(
                            "{}: section {} {}",
                            rid,
                            py_repr_str(section_id),
                            msg
                        ));
                    }
                }
            }
        }
    }
    Ok(findings)
}

fn canonical_number(value: &str) -> String {
    if value.contains('.') {
        let trimmed = value.trim_end_matches('0').trim_end_matches('.');
        if trimmed.is_empty() {
            "0".to_string()
        } else {
            trimmed.to_string()
        }
    } else {
        value.to_string()
    }
}

pub fn reported_numbers(text: &str) -> Vec<String> {
    let cleaned = re_option()
        .replace_all(&strip_latex_arguments(text), " ")
        .into_owned();
    let mut found: HashSet<String> = HashSet::new();
    let mut pos = 0usize;
    while pos <= cleaned.len() {
        match re_reported_num().captures_from_pos(&cleaned, pos) {
            Ok(Some(caps)) => {
                let m0 = caps.get(0).unwrap();
                let val = caps
                    .get(1)
                    .or_else(|| caps.get(2))
                    .map(|m| m.as_str())
                    .unwrap_or("");
                if !val.is_empty() {
                    found.insert(canonical_number(val));
                }
                pos = m0.end().max(pos + 1);
            }
            _ => break,
        }
    }
    let mut out: Vec<String> = found.into_iter().collect();
    out.sort();
    out
}

pub fn stated_numbers(text: &str) -> Vec<String> {
    let mut found: HashSet<String> = HashSet::new();
    let mut pos = 0usize;
    while pos <= text.len() {
        match re_standalone_num().captures_from_pos(text, pos) {
            Ok(Some(caps)) => {
                let m0 = caps.get(0).unwrap();
                if let Some(m1) = caps.get(1) {
                    found.insert(canonical_number(m1.as_str()));
                }
                pos = m0.end().max(pos + 1);
            }
            _ => break,
        }
    }
    let mut out: Vec<String> = found.into_iter().collect();
    out.sort();
    out
}

pub fn numbers_in(text: &str) -> Vec<String> {
    let mut found: HashSet<String> = HashSet::new();
    for m in re_any_num().find_iter(text) {
        found.insert(canonical_number(m.as_str()));
    }
    let mut out: Vec<String> = found.into_iter().collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_style_metrics_and_rules() {
        let p = prose(r"We show \textbf{82.5\%} accuracy \cite{foo} on $x_1$.");
        assert!(p.contains("82.5"));
        let errs = latex_syntax_errors("intro", "Accuracy is 61.5% on test.", true);
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("unescaped \"%\""));
        let nums = reported_numbers(r"We achieve 61.50\% and 0.90 accuracy.");
        assert_eq!(nums, vec!["0.9", "61.5"]);
    }
}
