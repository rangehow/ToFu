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
use serde_json::{json, Value};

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
}
