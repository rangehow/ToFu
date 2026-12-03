//! Pure-Rust terminology self-containment audit & backfill gating engine.
//!
//! Replaces 100% of pure-domain logic in:
//!   - `lib/paper/terminology_audit/_acronyms.py`
//!   - `lib/paper/terminology_audit/_glossary.py`
//!   - `lib/paper/terminology_audit/_sections.py`
//!   - `lib/paper/terminology_audit/audit.py`
//!   - `lib/paper/terminology_backfill.py` (pure gating/prompt/addendum helpers)

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

const ADDENDUM_HEADER_EN: &str = "## 📖 Added definitions (glossary backfill)";
const ADDENDUM_HEADER_ZH: &str = "## 📖 补充术语定义（术语表补全）";
const MAX_BACKFILL_TERMS: usize = 60;

pub const STOPWORDS: &[&str] = &[
    "TL", "DR", "FAQ", "OK", "ID", "IDS", "URL", "URLS", "API", "APIS", "CPU", "GPU", "GPUS",
    "TPU", "TPUS", "RAM", "IO", "OS", "PDF", "HTML", "JSON", "CSV", "HTTP", "HTTPS", "AI", "ML",
    "NLP", "US", "UK", "EU", "AM", "PM", "UTC", "FYI", "ETC", "VS", "EG", "IE", "AKA", "NA",
    "TODO",
];

pub const WELL_KNOWN_ACRONYMS: &[&str] = &[
    // metrics
    "BLEU",
    "ROUGE",
    "METEOR",
    "CIDER",
    "BERTSCORE",
    "PPL",
    "FID",
    "IS",
    "MAP",
    "AUC",
    "AUROC",
    "F1",
    "MSE",
    "MAE",
    "RMSE",
    "MAPE",
    "NLL",
    "CE",
    "KL",
    "MI",
    "ELBO",
    "WER",
    "CER",
    "EM",
    "ACC",
    "PSNR",
    "SSIM",
    "SNR",
    "IOU",
    "MRR",
    "NDCG",
    "SOTA",
    // optimizers / training
    "SGD",
    "ADAM",
    "ADAMW",
    "ADAGRAD",
    "RMSPROP",
    "LR",
    "EMA",
    "BN",
    "LN",
    "DROPOUT",
    "MLE",
    "ERM",
    // model families / architectures
    "GPT",
    "BERT",
    "ROBERTA",
    "T5",
    "BART",
    "LLM",
    "LLMS",
    "RNN",
    "CNN",
    "LSTM",
    "GRU",
    "MLP",
    "MLPS",
    "GAN",
    "VAE",
    "MOE",
    "VIT",
    "CLIP",
    "RESNET",
    "TRANSFORMER",
    "SSM",
    // math / objects
    "ODE",
    "SDE",
    "PDE",
    "IID",
    "KKT",
    "PCA",
    "SVD",
    "MCMC",
    "RL",
    "IL",
    "DP",
    "RELU",
    "GELU",
    "SILU",
    "TANH",
    "SOFTMAX",
];

pub const COMMON_WORDS: &[&str] = &[
    "AND",
    "OR",
    "NOT",
    "BUT",
    "FOR",
    "NOR",
    "YET",
    "SO",
    "THE",
    "AN",
    "OF",
    "TO",
    "IN",
    "ON",
    "AT",
    "BY",
    "AS",
    "IS",
    "ARE",
    "WAS",
    "WERE",
    "BE",
    "BEEN",
    "WITH",
    "FROM",
    "INTO",
    "ONTO",
    "THIS",
    "THAT",
    "THESE",
    "THOSE",
    "IT",
    "ITS",
    "ALL",
    "ANY",
    "EACH",
    "MORE",
    "MOST",
    "SUCH",
    "NO",
    "ONLY",
    "OWN",
    "SAME",
    "THAN",
    "THEN",
    "ONCE",
    "HERE",
    "WHEN",
    "WHERE",
    "WHY",
    "HOW",
    "BOTH",
    "FEW",
    "NEW",
    "OLD",
    "GOOD",
    "BAD",
    "BEST",
    "WORST",
    "BASED",
    "EVIDENCE",
    "README",
    "NOTE",
    "NOTES",
    "WARNING",
    "CAUTION",
    "IMPORTANT",
    "SUMMARY",
    "OVERVIEW",
    "RESULTS",
    "METHOD",
    "METHODS",
    "ABSTRACT",
    "INTRO",
    "CONCLUSION",
    "APPENDIX",
    "REFERENCES",
    "TODO",
    "FIXME",
    "YES",
    "TRUE",
    "FALSE",
    "NONE",
    "NULL",
    "MEAN",
    "SUM",
    "MIN",
    "MAX",
    "AVG",
    "STD",
    "STEP",
    "STEPS",
    "DONE",
    "PASS",
    "FAIL",
    "ERROR",
    "INPUT",
    "OUTPUT",
    "DATA",
    "CODE",
    "TEXT",
    "IMAGE",
    "MODEL",
    "TRAIN",
    "TEST",
    "VALID",
    "EVAL",
    "LOSS",
    "GAIN",
    "RATE",
    "SIZE",
    "TIME",
    "COST",
];

fn stopwords_set() -> &'static HashSet<&'static str> {
    static S: OnceLock<HashSet<&'static str>> = OnceLock::new();
    S.get_or_init(|| STOPWORDS.iter().copied().collect())
}

fn well_known_set() -> &'static HashSet<&'static str> {
    static S: OnceLock<HashSet<&'static str>> = OnceLock::new();
    S.get_or_init(|| WELL_KNOWN_ACRONYMS.iter().copied().collect())
}

fn common_words_set() -> &'static HashSet<&'static str> {
    static S: OnceLock<HashSet<&'static str>> = OnceLock::new();
    S.get_or_init(|| COMMON_WORDS.iter().copied().collect())
}

fn re_acronym() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b[A-Za-z][A-Za-z0-9]*\b").unwrap())
}

fn re_fenced_code() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```.*?```").unwrap())
}

fn re_inline_code() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`[^`\n]*`").unwrap())
}

fn re_h2() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^##\s+(.*)$").unwrap())
}

fn re_glossary_hdr() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)core\s+terminology|核心术语|术语表|glossary").unwrap())
}

fn re_card_hdr() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)paper\s+card|论文信息卡|信息卡").unwrap())
}

fn re_related_hdr() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)research\s+landscape|related\s+work|研究全景|相关工作|研究图景").unwrap()
    })
}

fn re_table_row() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\|([^|\n]+)\|([^|\n]+)\|(.*)$").unwrap())
}

fn re_sep_cell() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[\s:\-]+$").unwrap())
}

pub fn has_two_caps(token: &str) -> bool {
    token.chars().filter(|c| c.is_uppercase()).count() >= 2
}

pub fn is_common_word(term: &str) -> bool {
    common_words_set().contains(term.to_ascii_uppercase().as_str())
}

pub fn strip_code(text: &str) -> String {
    let t1 = re_fenced_code().replace_all(text, " ");
    re_inline_code().replace_all(&t1, " ").into_owned()
}

pub fn extract_acronyms_ordered(text: &str) -> Vec<String> {
    let stops = stopwords_set();
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for m in re_acronym().find_iter(text) {
        let tok = m.as_str();
        if tok.len() < 2 || !has_two_caps(tok) {
            continue;
        }
        if stops.contains(tok.to_ascii_uppercase().as_str()) {
            continue;
        }
        if seen.insert(tok.to_owned()) {
            out.push(tok.to_owned());
        }
    }
    out
}

pub fn is_named_entity(term: &str) -> bool {
    let has_upper = term.chars().any(char::is_uppercase);
    let has_lower = term.chars().any(char::is_lowercase);
    has_upper && has_lower
}

pub fn parse_glossary(glossary_body: &str) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut idx_by_term: HashMap<String, usize> = HashMap::new();
    for cap in re_table_row().captures_iter(glossary_body) {
        let term_cell = cap[1].trim();
        let def_cell = cap[2].trim();
        if term_cell.is_empty() || re_sep_cell().is_match(term_cell) {
            continue;
        }
        let term_clean = term_cell.replace(['*', '_', '`'], "");
        let term = term_clean.trim();
        if term.is_empty()
            || matches!(
                term.to_lowercase().as_str(),
                "term" | "术语" | "field" | "字段"
            )
        {
            continue;
        }
        if let Some(&idx) = idx_by_term.get(term) {
            rows[idx].1 = def_cell.to_owned();
        } else {
            idx_by_term.insert(term.to_owned(), rows.len());
            rows.push((term.to_owned(), def_cell.to_owned()));
        }
    }
    rows
}

pub fn is_inline_defined(term: &str, body: &str) -> bool {
    let esc = regex::escape(term);
    let p1 = format!(r"{esc}\s*\(\s*[A-Za-z][^)]{{3,}}\)");
    if Regex::new(&p1).is_ok_and(|re| re.is_match(body)) {
        return true;
    }
    let p2 = format!(r"(?:[A-Z][A-Za-z\-]+\s+){{1,}}[A-Za-z\-]+\s*\(\s*{esc}\s*\)");
    Regex::new(&p2).is_ok_and(|re| re.is_match(body))
}

pub fn only_in_related_work(term: &str, sections: &[(String, String)]) -> bool {
    let pat = format!(r"\b{}\b", regex::escape(term));
    let Ok(esc) = Regex::new(&pat) else {
        return false;
    };
    let mut seen_related = false;
    let mut seen_other = false;
    for (header, body) in sections {
        if re_glossary_hdr().is_match(header) || re_card_hdr().is_match(header) {
            continue;
        }
        if !esc.is_match(&strip_code(body)) {
            continue;
        }
        if re_related_hdr().is_match(header) {
            seen_related = true;
        } else {
            seen_other = true;
        }
    }
    seen_related && !seen_other
}

pub fn split_sections(report_text: &str) -> Vec<(String, String)> {
    let matches: Vec<_> = re_h2().captures_iter(report_text).collect();
    if matches.is_empty() {
        return vec![(String::new(), report_text.to_owned())];
    }
    let mut sections = Vec::new();
    let first_start = matches[0].get(0).unwrap().start();
    let pre = report_text[..first_start].trim();
    if !pre.is_empty() {
        sections.push((String::new(), pre.to_owned()));
    }
    for (i, cap) in matches.iter().enumerate() {
        let header = cap[1].trim().to_owned();
        let start = cap.get(0).unwrap().end();
        let end = matches
            .get(i + 1)
            .map(|m| m.get(0).unwrap().start())
            .unwrap_or(report_text.len());
        sections.push((header, report_text[start..end].to_owned()));
    }
    sections
}

pub fn build_terminology_audit(
    report_text: &str,
    well_known_override: Option<&HashSet<String>>,
) -> Option<Value> {
    if report_text.trim().is_empty() {
        return None;
    }
    let sections = split_sections(report_text);
    let glossary_bodies: Vec<&str> = sections
        .iter()
        .filter(|(h, _)| re_glossary_hdr().is_match(h))
        .map(|(_, b)| b.as_str())
        .collect();
    if glossary_bodies.is_empty() {
        return None;
    }

    let mut glossary: Vec<(String, String)> = Vec::new();
    let mut g_idx: HashMap<String, usize> = HashMap::new();
    for gb in glossary_bodies {
        for (k, v) in parse_glossary(gb) {
            if let Some(&idx) = g_idx.get(&k) {
                glossary[idx].1 = v;
            } else {
                g_idx.insert(k.clone(), glossary.len());
                glossary.push((k, v));
            }
        }
    }
    if glossary.is_empty() {
        return None;
    }
    let glossary_terms_ci: HashSet<String> = glossary
        .iter()
        .map(|(t, _)| t.to_ascii_uppercase())
        .collect();

    let is_well_known = |key: &str| -> bool {
        match well_known_override {
            Some(custom) => custom.contains(key),
            None => well_known_set().contains(key),
        }
    };

    // Missing terms
    let mut missing = Vec::new();
    let mut seen_missing: HashSet<String> = HashSet::new();
    for (header, body) in &sections {
        if re_glossary_hdr().is_match(header) || re_card_hdr().is_match(header) {
            continue;
        }
        let clean = strip_code(body);
        for tok in extract_acronyms_ordered(&clean) {
            let key = tok.to_ascii_uppercase();
            if glossary_terms_ci.contains(&key) || !seen_missing.insert(key.clone()) {
                continue;
            }
            if is_well_known(&key) || is_common_word(&tok) || is_named_entity(&tok) {
                continue;
            }
            if is_inline_defined(&tok, report_text) || only_in_related_work(&tok, &sections) {
                continue;
            }
            let pat = format!(r"\b{}\b", regex::escape(&tok));
            let evidence = Regex::new(&pat)
                .ok()
                .and_then(|re| {
                    clean
                        .lines()
                        .find(|line| re.is_match(line))
                        .map(|l| l.trim().chars().take(200).collect::<String>())
                })
                .unwrap_or_default();
            missing.push(json!({
                "term": tok,
                "section": if header.is_empty() { "(title)" } else { header.as_str() },
                "evidence": evidence,
            }));
        }
    }

    // Dangling references
    let mut dangling = Vec::new();
    let mut seen_dangling: HashSet<(String, String)> = HashSet::new();
    for (term, definition) in &glossary {
        let own = term.to_ascii_uppercase();
        let clean = strip_code(definition);
        for tok in extract_acronyms_ordered(&clean) {
            let key = tok.to_ascii_uppercase();
            if key == own || glossary_terms_ci.contains(&key) {
                continue;
            }
            if is_well_known(&key)
                || is_common_word(&tok)
                || is_named_entity(&tok)
                || is_inline_defined(&tok, report_text)
            {
                continue;
            }
            if !seen_dangling.insert((own.clone(), key)) {
                continue;
            }
            dangling.push(json!({
                "term": term,
                "referencedTerm": tok,
                "definition": definition.chars().take(200).collect::<String>(),
            }));
        }
    }

    if missing.is_empty() && dangling.is_empty() {
        return None;
    }

    Some(json!({
        "glossaryCount": glossary.len(),
        "counts": {"missing": missing.len(), "dangling": dangling.len()},
        "missing": missing,
        "dangling": dangling,
    }))
}

// ── Terminology backfill pure helpers (`lib/paper/terminology_backfill.py`) ─

pub fn gap_terms(audit: &Value) -> HashSet<String> {
    let mut terms = HashSet::new();
    if let Some(arr) = audit.get("missing").and_then(Value::as_array) {
        for m in arr {
            if let Some(t) = m.get("term").and_then(Value::as_str) {
                let u = t.to_ascii_uppercase();
                if !u.is_empty() {
                    terms.insert(u);
                }
            }
        }
    }
    if let Some(arr) = audit.get("dangling").and_then(Value::as_array) {
        for d in arr {
            if let Some(t) = d.get("referencedTerm").and_then(Value::as_str) {
                let u = t.to_ascii_uppercase();
                if !u.is_empty() {
                    terms.insert(u);
                }
            }
        }
    }
    terms
}

pub fn backfill_prompt(report_text: &str, terms: &[String], ui_lang: &str) -> Vec<Value> {
    let zh = ui_lang == "zh";
    let (sys, request) = if zh {
        (
            "你在校对一篇论文讲解报告的术语自洽性。报告正文用到了下列术语，但术语表里没有\
             （或其定义又引用了未定义的术语）。请**仅依据报告正文如何使用这些术语**，为每个\
             术语写一句自洽的定义：定义本身**不得引入新的未定义缩写/术语**，要让完全没读过\
             原文的读者也能看懂。无法从正文可靠推断的术语就省略，不要臆造。你会先收到\
             报告，再收到本批需要定义的精确术语。只返回 STRICT JSON（无散文、无代码围栏），\
             形如 {\"术语\": \"一句定义\", ...}，作为你的最后一条消息。",
            format!("本批需要定义的术语：{}", terms.join(", ")),
        )
    } else {
        (
            "You are checking the terminology self-containment of a paper \
             explainer report. The body uses requested terms, but they are \
             missing from the glossary (or a glossary definition leans on them). \
             Define each term using ONLY how the report itself uses it, in ONE \
             self-contained sentence that introduces NO further undefined \
             acronym/jargon, understandable to a reader who never saw the \
             original paper. You will receive the report first and the exact \
             terms for this batch last. Omit any term you cannot reliably infer \
             from the body — never invent. Respond with STRICT JSON ONLY (no \
             prose or code fences), shaped {\"TERM\": \"one-sentence definition\", \
             ...}, as your final message.",
            format!("Terms to define: {}", terms.join(", ")),
        )
    };
    let user: String = format!("Report:\n\n{report_text}")
        .chars()
        .take(60000)
        .collect();
    vec![
        json!({"role": "system", "content": sys}),
        json!({"role": "user", "content": user}),
        json!({"role": "user", "content": request}),
    ]
}

pub fn definition_adds_new_gap(definition: &str, known_terms_ci: &HashSet<String>) -> bool {
    for tok in extract_acronyms_ordered(&strip_code(definition)) {
        if !known_terms_ci.contains(&tok.to_ascii_uppercase()) {
            return true;
        }
    }
    false
}

pub fn render_addendum(rows: &Map<String, Value>, ui_lang: &str) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let zh = ui_lang == "zh";
    let header = if zh {
        ADDENDUM_HEADER_ZH
    } else {
        ADDENDUM_HEADER_EN
    };
    let col_term = if zh { "术语" } else { "Term" };
    let col_def = if zh { "定义" } else { "Definition" };
    let mut lines = vec![
        header.to_owned(),
        String::new(),
        format!("| {col_term} | {col_def} |"),
        "|------|-----------|".to_owned(),
    ];
    for (term, def_val) in rows {
        let def_str = def_val.as_str().unwrap_or("");
        let safe_def = def_str.replace('|', "\\|").replace('\n', " ");
        lines.push(format!("| {term} | {} |", safe_def.trim()));
    }
    lines.join("\n")
}

pub fn keep_gap_closing_rows(
    report_text: &str,
    offered: &Map<String, Value>,
    audit: &Value,
    well_known_override: Option<&HashSet<String>>,
) -> Map<String, Value> {
    if offered.is_empty() {
        return Map::new();
    }
    let gap_ci = gap_terms(audit);
    if gap_ci.is_empty() {
        return Map::new();
    }

    let mut candidates = Map::new();
    for (t, d) in offered {
        if gap_ci.contains(&t.to_ascii_uppercase()) {
            candidates.insert(t.clone(), d.clone());
        }
    }
    if candidates.is_empty() {
        return Map::new();
    }

    let known_ci: HashSet<String> = candidates.keys().map(|t| t.to_ascii_uppercase()).collect();
    let mut accepted = Map::new();
    for (t, d) in candidates {
        let def_str = d.as_str().unwrap_or("");
        if !definition_adds_new_gap(def_str, &known_ci) {
            accepted.insert(t, d);
        }
    }
    if accepted.is_empty() {
        return Map::new();
    }

    let addendum = render_addendum(&accepted, "en");
    let combined = format!("{}\n\n{addendum}\n", report_text.trim_end());
    let after_audit = build_terminology_audit(&combined, well_known_override);
    let after = after_audit.as_ref().map(gap_terms).unwrap_or_default();

    let is_subset = after.is_subset(&gap_ci);
    let closed_any = gap_ci.difference(&after).next().is_some();
    if !is_subset || !closed_any {
        return Map::new();
    }
    accepted
}

pub fn select_backfill_terms(audit: &Value, max_terms: usize) -> Vec<String> {
    let cap = if max_terms == 0 {
        MAX_BACKFILL_TERMS
    } else {
        max_terms
    };
    let mut want = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (key, field) in [("missing", "term"), ("dangling", "referencedTerm")] {
        if let Some(rows) = audit.get(key).and_then(Value::as_array) {
            for row in rows {
                if let Some(term) = row
                    .get(field)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let upper = term.to_ascii_uppercase();
                    if seen.insert(upper) {
                        want.push(term.to_owned());
                        if want.len() >= cap {
                            return want;
                        }
                    }
                }
            }
        }
    }
    want
}

// ── Deep Pass 2: Terminology backfill orchestration helpers ───────────────

pub const DEFAULT_MAX_TERMS_PER_CALL: usize = 15;

fn extract_json_object_from_text(text: &str) -> Option<Map<String, Value>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(trimmed) {
        return Some(m);
    }
    // Strip markdown code fence if present, or scan outermost `{...}`.
    let bytes = trimmed.as_bytes();
    for (start, &b) in bytes.iter().enumerate() {
        if b != b'{' {
            continue;
        }
        let mut depth = 0usize;
        let mut in_str = false;
        let mut escape = false;
        for (idx, &ch) in bytes.iter().enumerate().skip(start) {
            if in_str {
                if escape {
                    escape = false;
                } else if ch == b'\\' {
                    escape = true;
                } else if ch == b'"' {
                    in_str = false;
                }
                continue;
            }
            match ch {
                b'"' => in_str = true,
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        if let Ok(Value::Object(m)) =
                            serde_json::from_str::<Value>(&trimmed[start..=idx])
                        {
                            return Some(m);
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Extract & normalize `{TERM: definition}` pairs (mirrors `terminology_backfill.py:107-163`).
pub fn parse_and_normalize_termfill_json(
    raw_obj: Option<&Value>,
    raw_text: Option<&str>,
) -> Map<String, Value> {
    let parsed_map = raw_obj
        .and_then(Value::as_object)
        .cloned()
        .or_else(|| raw_text.and_then(extract_json_object_from_text));
    let Some(obj) = parsed_map else {
        return Map::new();
    };
    let mut out = Map::new();
    for (k, v) in obj {
        let ks = k.trim();
        let vs_owned = match v {
            Value::String(s) => s,
            Value::Null => "None".to_string(),
            Value::Bool(b) => if b { "True" } else { "False" }.to_string(),
            other => other.to_string(),
        };
        let vs = vs_owned.trim();
        if !ks.is_empty() && !vs.is_empty() {
            out.insert(ks.to_string(), Value::String(vs.to_string()));
        }
    }
    out
}

/// Build the one-shot repair re-ask messages (`terminology_backfill.py:148-151`).
pub fn build_termfill_repair_messages(messages: &[Value], bad_content: &str) -> Vec<Value> {
    let mut out = messages.to_vec();
    out.push(json!({"role": "assistant", "content": bad_content}));
    out.push(json!({
        "role": "user",
        "content": "Your reply was not valid JSON. Reply with ONLY the JSON object {\"TERM\": \"definition\", ...}.",
    }));
    out
}

/// Select gap terms (capped at `max_terms`) and partition them into fixed-size chunks.
pub fn plan_termfill_chunks(audit: &Value, max_terms: usize, max_terms_per_call: usize) -> Value {
    let gap_ci = gap_terms(audit);
    if gap_ci.is_empty() {
        return json!({
            "gap_count": 0,
            "want": [],
            "capped": false,
            "chunks": [],
        });
    }
    let cap = if max_terms == 0 {
        MAX_BACKFILL_TERMS
    } else {
        max_terms
    };
    let per_call = if max_terms_per_call == 0 {
        DEFAULT_MAX_TERMS_PER_CALL
    } else {
        max_terms_per_call
    };
    let want = select_backfill_terms(audit, cap);
    let chunks: Vec<Vec<String>> = want.chunks(per_call).map(<[String]>::to_vec).collect();
    json!({
        "gap_count": gap_ci.len(),
        "want": want,
        "capped": gap_ci.len() > want.len(),
        "chunks": chunks,
    })
}

/// Sum normalized paper usage dicts across the 5 standard token keys; returns
/// `null` when no dict entries are present.
pub fn sum_paper_usage_dicts(usages: &[Value]) -> Value {
    let dicts: Vec<&Map<String, Value>> = usages.iter().filter_map(Value::as_object).collect();
    if dicts.is_empty() {
        return Value::Null;
    }
    let mut out = Map::new();
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "reasoning_tokens",
    ] {
        let total: i64 = dicts
            .iter()
            .map(|d| {
                d.get(key)
                    .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                    .unwrap_or(0)
            })
            .sum();
        out.insert(key.to_string(), json!(total));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn termfill_helpers_work() {
        let parsed = parse_and_normalize_termfill_json(
            None,
            Some("```json\n{\" FOO \": \" A foo bar \", \"\": \"drop\"}\n```"),
        );
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed["FOO"], "A foo bar");

        let plan = plan_termfill_chunks(
            &json!({
                "missing": [{"term": "AAA"}, {"term": "BBB"}, {"term": "CCC"}],
                "dangling": [{"referencedTerm": "DDD"}],
            }),
            3,
            2,
        );
        assert_eq!(plan["gap_count"], 4);
        assert_eq!(plan["capped"], true);
        assert_eq!(plan["chunks"], json!([["AAA", "BBB"], ["CCC"]]));

        let summed = sum_paper_usage_dicts(&[
            json!({"prompt_tokens": 10, "completion_tokens": 5}),
            json!({"prompt_tokens": 20, "reasoning_tokens": 3}),
        ]);
        assert_eq!(summed["prompt_tokens"], 30);
        assert_eq!(summed["completion_tokens"], 5);
        assert_eq!(summed["reasoning_tokens"], 3);
        assert_eq!(sum_paper_usage_dicts(&[]), Value::Null);
    }
}
