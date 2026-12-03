//! Insight prompts/anchors/rendering, recommendation grounding helpers, and checkpoint cards.
//!
//! Replaces pure-domain logic from:
//! - `lib/paper/insight_prompts.py`
//! - `lib/paper/insight_engine/_anchors.py`
//! - `lib/paper/insight_engine/_render.py`
//! - `lib/paper/recommend_engine/_ground.py`
//! - `lib/paper/recommend_engine/_research.py` (system prompt)
//! - `lib/paper/checkpoint_engine.py` (prompts, card filtering/anchoring, markdown rendering)

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::bib_citations::{extract_arxiv_id, normalize_arxiv_id};
use crate::paper_tools::{py_round, py_truthy};
use crate::prompts_and_report::date_anchor_clause;

// ── Embedded byte-exact prompts ───────────────────────────────────────────

pub const INSIGHT_SYSTEM_EN: &str = include_str!("data/insight_system_en.txt");
pub const INSIGHT_SYSTEM_ZH: &str = include_str!("data/insight_system_zh.txt");
pub const INSIGHT_RUBRIC: &str = include_str!("data/insight_rubric.txt");
pub const RECOMMEND_SYSTEM: &str = include_str!("data/recommend_system.txt");
pub const CHECKPOINT_SYSTEM_EN: &str = include_str!("data/checkpoint_system_en.txt");
pub const CHECKPOINT_SYSTEM_ZH: &str = include_str!("data/checkpoint_system_zh.txt");

pub const RUBRIC_AXES: &[&str] = &[
    "thesis_strength",
    "novelty_of_idea",
    "defensible_grounded_opinion",
    "transfer_concreteness",
];

pub fn insight_system_prompt(ui_lang: &str) -> &'static str {
    if ui_lang == "zh" {
        INSIGHT_SYSTEM_ZH
    } else {
        INSIGHT_SYSTEM_EN
    }
}

pub fn rubric_prompt(report_md: &str) -> String {
    INSIGHT_RUBRIC.replace("{report}", report_md)
}

pub fn recommend_system_prompt() -> &'static str {
    RECOMMEND_SYSTEM
}

// ── Deterministic anchor resolution (lib/paper/insight_engine/_anchors.py) ─

pub const FUZZY_THRESHOLD: f64 = 0.6;

fn code_fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```.*?```").unwrap())
}

fn h23_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^(#{2,3})[ \t\f\v]+(.+?)[ \t\f\v]*$").unwrap())
}

fn non_word_or_cjk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[^\w\u{4e00}-\u{9fff}\u{3400}-\u{4dbf}\u{f900}-\u{faff}\u{3040}-\u{30ff}]+")
            .unwrap()
    })
}

fn is_cjk_anchor_char(c: char) -> bool {
    matches!(
        c,
        '\u{3040}'..='\u{30ff}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
    )
}

#[derive(Debug, Clone)]
pub struct ReportHeading {
    pub index: usize,
    pub level: usize,
    pub text: String,
}

impl ReportHeading {
    pub fn to_value(&self) -> Value {
        json!({
            "index": self.index,
            "level": self.level,
            "text": self.text,
        })
    }

    pub fn from_value(v: &Value, fallback_idx: usize) -> Option<Self> {
        let obj = v.as_object()?;
        let text = obj.get("text").and_then(Value::as_str)?.to_string();
        let index = obj
            .get("index")
            .and_then(Value::as_u64)
            .map(|u| u as usize)
            .unwrap_or(fallback_idx);
        let level = obj
            .get("level")
            .and_then(Value::as_u64)
            .map(|u| u as usize)
            .unwrap_or(2);
        Some(Self { index, level, text })
    }
}

pub fn extract_report_headings(report_md: &str) -> Vec<ReportHeading> {
    let body = code_fence_re().replace_all(report_md, "");
    let mut out = Vec::new();
    for caps in h23_re().captures_iter(&body) {
        let level = caps.get(1).unwrap().as_str().len();
        let text = caps.get(2).unwrap().as_str().trim().to_string();
        out.push(ReportHeading {
            index: out.len(),
            level,
            text,
        });
    }
    out
}

pub fn norm_anchor_text(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let lowered = s.to_lowercase();
    let replaced = non_word_or_cjk_re().replace_all(&lowered, " ");
    replaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn anchor_token_set(s: &str) -> HashSet<String> {
    let normed = norm_anchor_text(s);
    let mut toks = HashSet::new();
    for part in normed.split_whitespace() {
        let mut latin_buf = String::new();
        for ch in part.chars() {
            if is_cjk_anchor_char(ch) {
                toks.insert(ch.to_string());
                if !latin_buf.is_empty() {
                    toks.insert(std::mem::take(&mut latin_buf));
                }
            } else {
                latin_buf.push(ch);
            }
        }
        if !latin_buf.is_empty() {
            toks.insert(latin_buf);
        }
    }
    toks
}

pub fn resolve_anchor(anchor_text: &str, headings: &[ReportHeading]) -> Option<usize> {
    if anchor_text.is_empty() || headings.is_empty() {
        return None;
    }
    let want = norm_anchor_text(anchor_text);
    if want.is_empty() {
        return None;
    }

    // 1. Exact normalized match
    for h in headings {
        if norm_anchor_text(&h.text) == want {
            return Some(h.index);
        }
    }

    // 2. Fuzzy Jaccard overlap >= 0.6; ties go to earlier heading.
    let want_toks = anchor_token_set(anchor_text);
    if want_toks.is_empty() {
        return None;
    }
    let mut best_idx: Option<usize> = None;
    let mut best_score: f64 = 0.0;
    for h in headings {
        let have = anchor_token_set(&h.text);
        if have.is_empty() {
            continue;
        }
        let inter = want_toks.intersection(&have).count();
        if inter == 0 {
            continue;
        }
        let union = want_toks.union(&have).count();
        let score = (inter as f64) / (union as f64);
        if score > best_score {
            best_score = score;
            best_idx = Some(h.index);
        }
    }
    if best_score >= FUZZY_THRESHOLD {
        best_idx
    } else {
        None
    }
}

pub fn resolve_insight_anchors(insight: &Value, report_md: &str) -> (Value, Value) {
    let Some(mut obj) = insight.as_object().cloned() else {
        return (insight.clone(), json!({"nominated": 0, "resolved": 0}));
    };
    let headings = extract_report_headings(report_md);
    let mut nominated: usize = 0;
    let mut resolved: usize = 0;

    for list_key in ["connections", "provocations"] {
        if let Some(Value::Array(items)) = obj.get_mut(list_key) {
            for item in items.iter_mut() {
                let Some(item_obj) = item.as_object_mut() else {
                    continue;
                };
                let nom_str = match item_obj.get("anchor") {
                    None | Some(Value::Null) => continue,
                    Some(Value::String(s)) if s.is_empty() => continue,
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Bool(false)) => continue,
                    Some(other) => other.to_string(),
                };
                nominated += 1;
                let idx = resolve_anchor(&nom_str, &headings);
                match idx {
                    Some(i) => {
                        resolved += 1;
                        item_obj.insert("anchor_idx".into(), json!(i));
                    }
                    None => {
                        item_obj.insert("anchor_idx".into(), Value::Null);
                    }
                }
            }
        }
    }

    (
        Value::Object(obj),
        json!({"nominated": nominated, "resolved": resolved}),
    )
}

// ── Insight Markdown rendering (lib/paper/insight_engine/_render.py) ──────

fn ref_md(card: Option<&Value>) -> String {
    let Some(obj) = card.and_then(Value::as_object) else {
        return String::new();
    };
    let arxiv_id = obj.get("arxiv_id").and_then(Value::as_str).unwrap_or("");
    if arxiv_id.is_empty() {
        return String::new();
    }
    let url = obj
        .get("abs_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://arxiv.org/abs/{arxiv_id}"));
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(arxiv_id);
    format!(" ([{title}]({url}))")
}

pub fn render_insight_markdown(insight: &Value, ui_lang: &str) -> String {
    let Some(obj) = insight.as_object() else {
        return String::new();
    };
    let zh = ui_lang == "zh";
    let (h_section, h_thesis, h_conns, h_opinion, h_open, h_prov) = if zh {
        (
            "## 💡 洞见与灵感",
            "### 这篇论文的赌注",
            "### 与你读过的工作的联系",
            "### 一个观点",
            "### 值得你周一动手的开放问题",
            "### 挑衅式追问",
        )
    } else {
        (
            "## 💡 Insight & Ideas",
            "### The Bet",
            "### Connections to Your Reading",
            "### A Take",
            "### Open Problems Worth Your Monday",
            "### Provocations",
        )
    };

    let mut out: Vec<String> = vec![h_section.to_string(), String::new()];

    let thesis = obj
        .get("thesis")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !thesis.is_empty() {
        let kw = if zh {
            "关键结论："
        } else {
            "Key takeaway:"
        };
        out.push(h_thesis.to_string());
        out.push(String::new());
        out.push(format!("> {kw} {thesis}"));
        out.push(String::new());
    }

    let conns: Vec<&serde_json::Map<String, Value>> = obj
        .get("connections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|c| {
                    !c.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .is_empty()
                })
                .collect()
        })
        .unwrap_or_default();
    if !conns.is_empty() {
        out.push(h_conns.to_string());
        out.push(String::new());
        for c in conns {
            let text = c.get("text").and_then(Value::as_str).unwrap_or("").trim();
            out.push(format!("- {text}{}", ref_md(c.get("paper"))));
        }
        out.push(String::new());
    }

    let opinion = obj
        .get("opinion")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !opinion.is_empty() {
        out.push(h_opinion.to_string());
        out.push(String::new());
        out.push(opinion.to_string());
        out.push(String::new());
    }

    let ops: Vec<&serde_json::Map<String, Value>> = obj
        .get("open_problems")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|o| {
                    !o.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .is_empty()
                })
                .collect()
        })
        .unwrap_or_default();
    if !ops.is_empty() {
        out.push(h_open.to_string());
        out.push(String::new());
        for o in ops {
            let text = o.get("text").and_then(Value::as_str).unwrap_or("").trim();
            out.push(format!("- {text}{}", ref_md(o.get("grounded_by"))));
        }
        out.push(String::new());
    }

    let mut provs: Vec<String> = Vec::new();
    if let Some(arr) = obj.get("provocations").and_then(Value::as_array) {
        for p in arr {
            match p {
                Value::String(s) if !s.trim().is_empty() => provs.push(s.trim().to_string()),
                Value::Object(m) => {
                    let t = m.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    if !t.is_empty() {
                        provs.push(t.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    if !provs.is_empty() {
        out.push(h_prov.to_string());
        out.push(String::new());
        for p in provs {
            out.push(format!("- {p}"));
        }
        out.push(String::new());
    }

    let joined = out.join("\n");
    format!("{}\n", joined.trim_end())
}

// ── Recommend grounding helpers (lib/paper/recommend_engine/_ground.py) ──

const GROUND_STOPWORDS: &[&str] = &[
    "a", "an", "the", "of", "for", "and", "or", "to", "in", "on", "via", "with", "is", "are", "be",
    "model", "models", "learning", "network", "networks", "neural", "deep", "using", "towards",
    "toward", "new", "from",
];

fn title_alnum_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[a-z0-9]+").unwrap())
}

pub fn detect_lang(text: &str) -> &'static str {
    for ch in text.chars() {
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            return "zh";
        }
    }
    "en"
}

pub fn title_tokens(s: &str) -> HashSet<String> {
    let lowered = s.to_lowercase();
    title_alnum_re()
        .find_iter(&lowered)
        .map(|m| m.as_str())
        .filter(|t| t.len() > 1 && !GROUND_STOPWORDS.contains(t))
        .map(str::to_string)
        .collect()
}

/// Python-compatible banker's rounding (round half to even) for `round(0.4 * len)`.
fn py_round_usize(val: f64) -> usize {
    let f = val.floor();
    let diff = val - f;
    if (diff - 0.5).abs() < 1e-12 {
        let n = f as usize;
        if n % 2 == 0 {
            n
        } else {
            n + 1
        }
    } else {
        val.round() as usize
    }
}

pub fn title_grounded(claimed_title: &str, real_title: &str) -> bool {
    let ct = title_tokens(claimed_title);
    let rt = title_tokens(real_title);
    if ct.is_empty() || rt.is_empty() {
        return false;
    }
    let shared = ct.intersection(&rt).count();
    let need = 2usize.max(py_round_usize(0.4 * (ct.len() as f64)));
    shared >= need.min(ct.len()) && shared >= 2
}

pub fn card_from_result(result: &Value, why: &str, venue: &str) -> Value {
    let mut obj = result.as_object().cloned().unwrap_or_default();
    obj.insert("why".into(), Value::String(why.trim().to_string()));
    obj.insert("venue".into(), Value::String(venue.trim().to_string()));
    Value::Object(obj)
}

// ── Checkpoint prompt & anchoring (lib/paper/checkpoint_engine.py) ────────

pub const CHECKPOINT_MAX_CARDS: usize = 8;

pub fn build_checkpoint_messages(report_md: &str, ui_lang: &str) -> Option<Value> {
    let report = report_md.trim();
    if report.is_empty() {
        return None;
    }
    let headings = extract_report_headings(report);
    if headings.len() < 3 {
        return None;
    }
    let zh = ui_lang == "zh";
    let n = CHECKPOINT_MAX_CARDS.min(3usize.max(headings.len() - 2));
    let system = (if zh {
        CHECKPOINT_SYSTEM_ZH
    } else {
        CHECKPOINT_SYSTEM_EN
    })
    .replace("{n}", &n.to_string());
    let heading_list = headings
        .iter()
        .map(|h| format!("- {}", h.text))
        .collect::<Vec<_>>()
        .join("\n");
    let report_slice: String = report.chars().take(80_000).collect();
    let header = if zh {
        "## 报告的小节标题（从这里挑并逐字照抄）\n"
    } else {
        "## The report section headings (pick from these; copy exactly)\n"
    };
    let user = format!("{header}{heading_list}\n\n---\n\n{report_slice}");
    let headings_val: Vec<Value> = headings.iter().map(ReportHeading::to_value).collect();
    Some(json!({
        "headings": headings_val,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ],
    }))
}

pub fn filter_and_anchor_checkpoints(
    cards: &[Value],
    headings: &[ReportHeading],
    max_cards: usize,
) -> Vec<Value> {
    let mut items = Vec::new();
    for c in cards.iter().take(max_cards.saturating_mul(2)) {
        let Some(obj) = c.as_object() else {
            continue;
        };
        let question = obj
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let answer = obj
            .get("answer")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let section = obj
            .get("section")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if question.is_empty() || answer.is_empty() {
            continue;
        }
        let idx = if section.is_empty() {
            None
        } else {
            resolve_anchor(section, headings)
        };
        let Some(idx) = idx else {
            continue;
        };
        if let Some(heading) = headings.get(idx) {
            items.push(json!({
                "section": heading.text,
                "anchor_idx": idx,
                "question": question,
                "answer": answer,
            }));
            if items.len() >= max_cards {
                break;
            }
        }
    }
    items
}

pub fn render_checkpoints_markdown(items: &[Value], ui_lang: &str) -> String {
    let zh = ui_lang == "zh";
    let mut lines = vec![
        if zh {
            "## 🧠 随堂检查".to_string()
        } else {
            "## 🧠 Checkpoints".to_string()
        },
        String::new(),
    ];
    for item in items {
        if let Some(obj) = item.as_object() {
            let section = obj.get("section").and_then(Value::as_str).unwrap_or("");
            let question = obj.get("question").and_then(Value::as_str).unwrap_or("");
            let answer = obj.get("answer").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("- **{section}** — {question} → {answer}"));
        }
    }
    format!("{}\n", lines.join("\n"))
}

// ── Deep Pass 2: insight, recommend, checkpoint orchestration helpers ─────

pub const INSIGHT_GATE_THRESHOLD: f64 = 4.0;
pub const GROUND_ATTEMPT_MULTIPLIER: usize = 2;

const INSIGHT_REPAIR_INSTRUCTION: &str = "Your previous reply could not be parsed as JSON. Do NOT research further and do NOT add any prose, explanation, apology, or code fences. Reply with ONLY the single JSON object described earlier — starting with { and ending with } and nothing else.";
const CHECKPOINT_REPAIR_INSTRUCTION: &str = "Your previous reply could not be parsed as JSON. Reply with ONLY the single JSON object described earlier — starting with { and ending with } and nothing else.";

fn h1_title_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^#[ \t\f\v]+(.+?)[ \t\f\v]*$").unwrap())
}

/// True if a claimed connection/ref refers back to the paper under analysis.
pub fn insight_is_self_reference(
    ref_val: &Value,
    conn_text: &str,
    self_aid: Option<&str>,
    self_title: &str,
) -> bool {
    let self_aid_clean = self_aid.map(str::trim).filter(|s| !s.is_empty());
    let self_title_clean = self_title.trim();
    if let Some(ref_obj) = ref_val.as_object() {
        if let Some(said) = self_aid_clean {
            let raw_aid = ref_obj.get("arxiv_id").filter(|v| !v.is_null()).map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            });
            if let Some(raw) = raw_aid.filter(|s| !s.is_empty()) {
                if let Some(claimed) = extract_arxiv_id(&raw) {
                    if normalize_arxiv_id(&Value::String(claimed))
                        == normalize_arxiv_id(&Value::String(said.to_string()))
                    {
                        return true;
                    }
                }
            }
        }
        if !self_title_clean.is_empty() {
            let rt = ref_obj
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !rt.is_empty() && title_grounded(rt, self_title_clean) {
                return true;
            }
        }
    }
    if !self_title_clean.is_empty() && !conn_text.is_empty() {
        let st = self_title_clean.to_lowercase();
        if st.chars().count() >= 8 && conn_text.to_lowercase().matches(&st).count() >= 2 {
            return true;
        }
    }
    false
}

/// Resolve the paper's `(arxiv_id, title)` from explicit args, library metadata,
/// and the report's first 2500 characters.
pub fn extract_report_head_identity(
    report_md: &str,
    self_arxiv_id: Option<&str>,
    self_title: Option<&str>,
    library_arxiv_id: Option<&str>,
    library_title: Option<&str>,
) -> Value {
    let mut aid = self_arxiv_id
        .filter(|s| !s.is_empty())
        .and_then(extract_arxiv_id);
    let mut title = self_title.unwrap_or("").trim().to_string();
    if aid.is_some() && !title.is_empty() {
        return json!({"arxiv_id": aid, "title": title});
    }
    if title.is_empty() {
        if let Some(lt) = library_title {
            title = lt.trim().to_string();
        }
    }
    if aid.is_none() {
        if let Some(laid) = library_arxiv_id.filter(|s| !s.is_empty()) {
            aid = extract_arxiv_id(laid);
        }
    }
    let head: String = report_md.chars().take(2500).collect();
    if title.is_empty() {
        if let Some(caps) = h1_title_re().captures(&head) {
            title = caps[1].trim().to_string();
        }
    }
    if aid.is_none() {
        aid = extract_arxiv_id(&head);
    }
    json!({"arxiv_id": aid, "title": title})
}

/// Match arXiv search results against a claimed title/id for both
/// `insight_engine._grounding._ground_ref` (`mode="insight"`) and
/// `recommend_engine._ground._ground_candidate` (`mode="recommend"`).
pub fn match_arxiv_grounding_candidates(
    title: &str,
    raw_arxiv_id: Option<&str>,
    search_results: &[Value],
    real_title_fallback: Option<&str>,
    mode: &str,
    why: &str,
    venue: &str,
) -> Value {
    let clean_title = title.trim();
    let claimed_id = raw_arxiv_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(extract_arxiv_id);
    if clean_title.is_empty() && claimed_id.is_none() {
        return json!({
            "card": Value::Null,
            "needs_direct_title_lookup": false,
            "claimed_id": Value::Null,
        });
    }
    let make_card = |r: &Value| -> Value {
        if mode == "recommend" {
            card_from_result(r, why, venue)
        } else {
            let aid = r.get("arxiv_id").and_then(Value::as_str).unwrap_or("");
            let rtitle = r
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(clean_title);
            let abs_url = r
                .get("abs_url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("https://arxiv.org/abs/{aid}"));
            json!({
                "title": rtitle,
                "arxiv_id": r.get("arxiv_id").cloned().unwrap_or(Value::Null),
                "abs_url": abs_url,
            })
        }
    };

    if let Some(ref cid) = claimed_id {
        let norm_cid = normalize_arxiv_id(&Value::String(cid.clone()));
        for r in search_results {
            let raid = r.get("arxiv_id").unwrap_or(&Value::Null);
            if normalize_arxiv_id(raid) == norm_cid {
                return json!({
                    "card": make_card(r),
                    "needs_direct_title_lookup": false,
                    "claimed_id": cid,
                });
            }
        }
    }

    if let Some(first) = search_results.first() {
        let real_title = first.get("title").and_then(Value::as_str).unwrap_or("");
        if title_grounded(clean_title, real_title) {
            return json!({
                "card": make_card(first),
                "needs_direct_title_lookup": false,
                "claimed_id": claimed_id,
            });
        }
    }

    if let Some(ref cid) = claimed_id {
        if let Some(rt) = real_title_fallback.filter(|s| !s.is_empty()) {
            let card = if mode == "recommend" {
                card_from_result(
                    &json!({
                        "arxiv_id": cid,
                        "title": rt,
                        "authors": [],
                        "summary": "",
                        "published": "",
                        "primary_category": "",
                        "pdf_url": format!("https://arxiv.org/pdf/{cid}.pdf"),
                        "abs_url": format!("https://arxiv.org/abs/{cid}"),
                    }),
                    why,
                    venue,
                )
            } else {
                json!({
                    "title": rt,
                    "arxiv_id": cid,
                    "abs_url": format!("https://arxiv.org/abs/{cid}"),
                })
            };
            return json!({
                "card": card,
                "needs_direct_title_lookup": false,
                "claimed_id": cid,
            });
        }
        return json!({
            "card": Value::Null,
            "needs_direct_title_lookup": true,
            "claimed_id": cid,
        });
    }

    json!({
        "card": Value::Null,
        "needs_direct_title_lookup": false,
        "claimed_id": Value::Null,
    })
}

/// Format the reader's library and memories into the reader-context prompt block.
pub fn render_reader_context(library: &[Value], memories: &[Value], ui_lang: &str) -> String {
    if library.is_empty() && memories.is_empty() {
        return String::new();
    }
    let zh = ui_lang == "zh";
    let mut lines = vec![if zh {
        "## 读者背景（用于迁移——不要复述；用来搭桥）".to_string()
    } else {
        "## READER CONTEXT (for transfer — do NOT restate; use to build bridges)".to_string()
    }];
    if !library.is_empty() {
        lines.push(if zh {
            "\n### 读者已经读过的论文（他的文库）：".to_string()
        } else {
            "\n### Papers the reader has already read (their library):".to_string()
        });
        for it in library {
            let title = it.get("title").and_then(Value::as_str).unwrap_or("");
            let aid = it.get("arxiv_id").and_then(Value::as_str).unwrap_or("");
            let suffix = if aid.is_empty() {
                String::new()
            } else {
                format!(" (arXiv:{aid})")
            };
            lines.push(format!("- {title}{suffix}"));
        }
    }
    if !memories.is_empty() {
        lines.push(if zh {
            "\n### 读者关心的问题/笔记（他的记忆库）：".to_string()
        } else {
            "\n### Problems / notes the reader cares about (their memory store):".to_string()
        });
        for m in memories {
            let name = m.get("name").and_then(Value::as_str).unwrap_or("");
            let desc = m.get("description").and_then(Value::as_str).unwrap_or("");
            let suffix = if desc.is_empty() {
                String::new()
            } else {
                format!(" — {desc}")
            };
            lines.push(format!("- {name}{suffix}"));
        }
    }
    lines.join("\n")
}

fn coerce_rubric_score(v: &Value) -> Option<i64> {
    let f = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => return None,
    };
    if !f.is_finite() {
        return None;
    }
    let rounded = py_round(f, 0) as i64;
    Some(rounded.clamp(1, 5))
}

/// Score a parsed rubric JSON object across the 4 `RUBRIC_AXES` and recompute
/// `overall` + `gate_fires` (`_rubric.py:89-125`).
pub fn score_insight_rubric_parsed(parsed: &Value) -> Value {
    let Some(obj) = parsed.as_object() else {
        return Value::Null;
    };
    let raw_scores = obj.get("scores").and_then(Value::as_object);
    let mut scores = Map::new();
    let mut sum = 0i64;
    let mut count = 0usize;
    if let Some(rs) = raw_scores {
        for &axis in RUBRIC_AXES {
            if let Some(v) = rs.get(axis) {
                if let Some(s) = coerce_rubric_score(v) {
                    scores.insert(axis.to_string(), json!(s));
                    sum += s;
                    count += 1;
                }
            }
        }
    }
    if count == 0 {
        return Value::Null;
    }
    let overall = py_round((sum as f64) / (count as f64), 2);
    let mut justifs = Map::new();
    if let Some(jobj) = obj.get("justifications").and_then(Value::as_object) {
        for (k, v) in jobj {
            let s = match v {
                Value::String(st) => st.clone(),
                Value::Null => "None".to_string(),
                Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
                other => other.to_string(),
            };
            justifs.insert(k.clone(), Value::String(s));
        }
    }
    let verdict = obj
        .get("one_line_verdict")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    json!({
        "scores": Value::Object(scores),
        "overall": overall,
        "justifications": Value::Object(justifs),
        "one_line_verdict": verdict,
        "raw": parsed,
        "gate_fires": overall <= INSIGHT_GATE_THRESHOLD + 1e-9,
    })
}

/// Build the initial insight synthesis messages (plus deterministic `task_id`
/// and `user_question`) OR the one-shot JSON repair follow-up messages.
#[allow(clippy::too_many_arguments)]
pub fn build_insight_synthesize_messages(
    paper_text: &str,
    report_md: &str,
    reader_context: &str,
    ui_lang: &str,
    today: Option<&str>,
    bad_content: Option<&str>,
    existing_messages: Option<&[Value]>,
) -> Value {
    if let Some(bad) = bad_content {
        let mut reask = existing_messages.map(<[Value]>::to_vec).unwrap_or_default();
        let clipped: String = bad.chars().take(6000).collect();
        reask.push(json!({"role": "assistant", "content": clipped}));
        reask.push(json!({"role": "user", "content": INSIGHT_REPAIR_INSTRUCTION}));
        return json!({"messages": reask});
    }

    let system = format!(
        "{}{}",
        date_anchor_clause(ui_lang, today),
        insight_system_prompt(ui_lang)
    );
    let mut user_parts: Vec<String> = Vec::new();
    if !reader_context.is_empty() {
        user_parts.push(reader_context.to_string());
    }
    user_parts.push(format!(
        "## THE EXPLAINER REPORT (already written — synthesize on top, do not restate)\n\n{report_md}"
    ));
    if !paper_text.is_empty() {
        user_parts.push(format!("## PAPER TEXT (reference)\n\n{paper_text}"));
    }
    let user_content = user_parts.join("\n\n---\n\n");
    let source_for_q = if !report_md.is_empty() {
        report_md
    } else {
        paper_text
    };
    let user_question: String = source_for_q.chars().take(300).collect();
    let mut hasher = Sha256::new();
    hasher.update(user_question.as_bytes());
    let digest = hex::encode(hasher.finalize());
    let task_id = format!("paper-insight-{}", &digest[..16]);

    json!({
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user_content},
        ],
        "user_question": user_question,
        "task_id": task_id,
    })
}

/// Build the insight persistence `meta` dict and optionally sum rubric + synthesis usage.
pub fn build_insight_persist_meta(
    items: Option<&Value>,
    usage: Option<&Value>,
    baseline: Option<f64>,
    rubric_usage: Option<&Value>,
    synthesis_usage: Option<&Value>,
) -> Value {
    let total_usage = if let Some(u) = usage.filter(|v| !v.is_null()) {
        u.clone()
    } else {
        let a = rubric_usage.and_then(Value::as_object);
        let b = synthesis_usage.and_then(Value::as_object);
        if a.is_none_or(Map::is_empty) && b.is_none_or(Map::is_empty) {
            Value::Null
        } else {
            let mut sum_obj = Map::new();
            for key in [
                "prompt_tokens",
                "completion_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
                "reasoning_tokens",
            ] {
                let va = a
                    .and_then(|m| m.get(key))
                    .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                    .unwrap_or(0);
                let vb = b
                    .and_then(|m| m.get(key))
                    .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                    .unwrap_or(0);
                sum_obj.insert(key.to_string(), json!(va + vb));
            }
            Value::Object(sum_obj)
        }
    };

    let mut meta = Map::new();
    meta.insert("kind".into(), json!("insight"));
    if let Some(it) = items.filter(|v| !v.is_null()) {
        meta.insert("v".into(), json!(2));
        meta.insert("items".into(), it.clone());
        if let Some(b) = baseline {
            meta.insert("baseline".into(), json!(b));
        }
        if py_truthy(&total_usage) {
            meta.insert("usage".into(), total_usage.clone());
        }
    }
    json!({
        "meta": Value::Object(meta),
        "usage": total_usage,
    })
}

/// Three-level feature flag resolution (`cfg[cfg_key]` > `env_value` > `default_enabled`).
pub fn resolve_paper_feature_flag(
    cfg: Option<&Value>,
    cfg_key: &str,
    env_value: Option<&str>,
    default_enabled: bool,
) -> bool {
    if !cfg_key.is_empty() {
        if let Some(obj) = cfg.and_then(Value::as_object) {
            if let Some(v) = obj.get(cfg_key) {
                return py_truthy(v);
            }
        }
    }
    if let Some(env) = env_value {
        let low = env.trim().to_ascii_lowercase();
        if !low.is_empty() {
            return matches!(low.as_str(), "1" | "true" | "yes" | "on");
        }
    }
    default_enabled
}

/// Validate description, clamp `max_results`, slice candidate grounding attempts,
/// and build the `interpret_done` (or early `done`) event (`recommend_engine/_events.py`).
pub fn plan_recommend_attempts(
    description: &str,
    max_results: i64,
    parsed: Option<&Value>,
) -> Value {
    let query = description.trim();
    let raw_max = if max_results == 0 { 6 } else { max_results };
    let clamped_max = raw_max.clamp(1, 12) as usize;
    if query.is_empty() {
        return json!({
            "empty": true,
            "query": query,
            "max_results": clamped_max,
            "done_event": {
                "type": "done",
                "query": query,
                "resultCount": 0,
                "correctionPresent": false,
            },
        });
    }
    let Some(parsed_val) = parsed.filter(|v| !v.is_null()) else {
        return json!({
            "empty": true,
            "query": query,
            "max_results": clamped_max,
            "done_event": {
                "type": "done",
                "query": query,
                "resultCount": 0,
                "correctionPresent": false,
            },
        });
    };
    let parsed_obj = parsed_val.as_object();
    let agent_usage = parsed_obj
        .and_then(|o| o.get("_agentUsageV1"))
        .filter(|v| v.is_object())
        .cloned();
    let candidates = parsed_obj
        .and_then(|o| o.get("candidates"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let attempts: Vec<Value> = candidates
        .iter()
        .take(clamped_max * GROUND_ATTEMPT_MULTIPLIER)
        .filter(|c| c.is_object())
        .cloned()
        .collect();
    let raw_correction = parsed_obj
        .and_then(|o| o.get("correction"))
        .cloned()
        .unwrap_or(Value::Null);
    let correction_pending = raw_correction
        .as_object()
        .and_then(|o| o.get("note"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());

    let mut interpret_event = Map::new();
    interpret_event.insert("type".into(), json!("interpret_done"));
    interpret_event.insert("query".into(), json!(query));
    interpret_event.insert("candidateCount".into(), json!(attempts.len()));
    interpret_event.insert("correctionPending".into(), json!(correction_pending));
    if let Some(ref au) = agent_usage {
        interpret_event.insert("agentUsageV1".into(), au.clone());
    }

    json!({
        "empty": false,
        "query": query,
        "max_results": clamped_max,
        "attempts": attempts,
        "raw_correction": raw_correction,
        "correction_pending": correction_pending,
        "agent_usage": agent_usage,
        "interpret_event": Value::Object(interpret_event),
        "total_candidates": candidates.len(),
    })
}

/// Fold a stream of recommend events into the legacy blocking response shape
/// (`recommend_engine/_events.py:recommend_papers`).
pub fn fold_recommend_events(description: &str, events: &[Value]) -> Value {
    let query = description.trim();
    let mut results: Vec<Value> = Vec::new();
    let mut correction = Value::Null;
    let mut llm_error = false;
    let mut agent_usage = Value::Null;

    for ev in events {
        let Some(obj) = ev.as_object() else {
            continue;
        };
        match obj.get("type").and_then(Value::as_str) {
            Some("candidate") => {
                if let Some(card) = obj.get("card") {
                    results.push(card.clone());
                }
            }
            Some("interpret_done") => {
                agent_usage = obj.get("agentUsageV1").cloned().unwrap_or(Value::Null);
            }
            Some("correction") => {
                correction = obj.get("correction").cloned().unwrap_or(Value::Null);
            }
            Some("error") => {
                llm_error = obj.get("llmError").map(py_truthy).unwrap_or(false);
            }
            _ => {}
        }
    }

    json!({
        "query": query,
        "correction": correction,
        "results": results,
        "llmError": llm_error,
        "agentUsageV1": agent_usage,
    })
}

/// Extract checkpoint card list from a parsed JSON value (`checkpoint_engine.py:_parse_json_obj`).
pub fn parse_checkpoint_cards(parsed_obj: &Value) -> Vec<Value> {
    if let Some(obj) = parsed_obj.as_object() {
        if let Some(arr) = obj.get("checkpoints").and_then(Value::as_array) {
            return arr.clone();
        }
    } else if let Some(arr) = parsed_obj.as_array() {
        return arr.clone();
    }
    Vec::new()
}

/// Build the checkpoint one-shot repair payload (`checkpoint_engine.py:158-164`).
pub fn build_checkpoint_repair_messages(messages: &[Value], bad_content: &str) -> Value {
    let clipped: String = bad_content.chars().take(6000).collect();
    let mut repair_prefix = messages.to_vec();
    repair_prefix.push(json!({"role": "assistant", "content": clipped}));
    json!({
        "messages_prefix": repair_prefix,
        "assistant_message": {"role": "assistant", "content": clipped},
        "injection_id": "paper_output_repair",
        "injection_text": CHECKPOINT_REPAIR_INSTRUCTION,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_exact_and_fuzzy_resolution() {
        let md = "## TL;DR\n\n## Method — How It Works\n\n### Experimental Setup\n";
        let headings = extract_report_headings(md);
        assert_eq!(headings.len(), 3);
        assert_eq!(resolve_anchor("Method — How It Works", &headings), Some(1));
        assert_eq!(resolve_anchor("Method How It Works", &headings), Some(1));
        assert_eq!(resolve_anchor("Completely Different", &headings), None);
    }

    #[test]
    fn title_grounding_threshold() {
        assert!(title_grounded(
            "Attention Is All You Need",
            "Attention Is All You Need"
        ));
        assert!(!title_grounded(
            "Deep Neural Models",
            "Deep Neural Learning"
        ));
    }

    #[test]
    fn self_reference_and_head_identity_work() {
        let id = extract_report_head_identity(
            "# Attention Is All You Need\nhttps://arxiv.org/abs/1706.03762v7\n",
            None,
            None,
            None,
            None,
        );
        assert_eq!(id["title"], "Attention Is All You Need");
        assert_eq!(id["arxiv_id"], "1706.03762v7");
        assert!(insight_is_self_reference(
            &json!({"arxiv_id": "1706.03762v1"}),
            "",
            Some("1706.03762v7"),
            "Attention Is All You Need",
        ));
        assert!(insight_is_self_reference(
            &Value::Null,
            "Attention Is All You Need generalizes Attention Is All You Need itself.",
            None,
            "Attention Is All You Need",
        ));
    }

    #[test]
    fn rubric_and_recommend_helpers_work() {
        let scored = score_insight_rubric_parsed(&json!({
            "scores": {
                "thesis_strength": 4,
                "novelty_of_idea": "3.6",
                "defensible_grounded_opinion": 5,
                "transfer_concreteness": 3,
            },
            "justifications": {"thesis_strength": "good"},
            "one_line_verdict": " solid ",
        }));
        assert_eq!(scored["overall"], 4.0);
        assert_eq!(scored["gate_fires"], true);
        assert_eq!(scored["one_line_verdict"], "solid");

        let plan = plan_recommend_attempts(
            "  transformer attention  ",
            20,
            Some(&json!({
                "candidates": [{"title": "A"}, "bad", {"title": "B"}],
                "correction": {"note": "Actually Vaswani et al."},
                "_agentUsageV1": {"rounds": 1},
            })),
        );
        assert_eq!(plan["max_results"], 12);
        assert_eq!(plan["interpret_event"]["candidateCount"], 2);
        assert_eq!(plan["interpret_event"]["correctionPending"], true);
        let folded = fold_recommend_events(
            "  transformer  ",
            &[
                plan["interpret_event"].clone(),
                json!({"type": "candidate", "card": {"arxiv_id": "1706.03762"}}),
            ],
        );
        assert_eq!(folded["results"].as_array().unwrap().len(), 1);
        assert_eq!(folded["agentUsageV1"]["rounds"], 1);
    }

    #[test]
    fn feature_flag_and_checkpoints_helpers_work() {
        assert!(!resolve_paper_feature_flag(
            Some(&json!({"paperInsightEnabled": false})),
            "paperInsightEnabled",
            Some("1"),
            true,
        ));
        assert!(!resolve_paper_feature_flag(
            None,
            "paperInsightEnabled",
            Some("off"),
            true,
        ));
        assert!(resolve_paper_feature_flag(
            None,
            "paperInsightEnabled",
            None,
            true,
        ));
        assert_eq!(
            parse_checkpoint_cards(&json!({"checkpoints": [{"q": 1}]})).len(),
            1
        );
    }
}
