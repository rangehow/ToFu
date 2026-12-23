//! Pure-Rust breakthrough novelty discovery & adversarial prior-art tournament engine.
//!
//! Designed so both fast writer models and frontier models systematically discover
//! CCF-A-caliber, non-incremental research propositions instead of "A+B stitching"
//! or minor heuristic tweaks:
//!
//!   1. `extract_assumption_landscape` — deterministic assumption graph, limitation
//!      clusters, and TF-IDF corpus profile over surveyed papers & `method_matrix`
//!   2. `build_tournament_ideation_messages` — 5 orthogonal scientific discovery operators
//!      (`assumption_inversion`, `exact_invariant`, `diagnostic_to_mechanism`,
//!      `falsifiable_separation`, `unifying_abstraction`) with explicit pivot exclusion
//!   3. `structural_novelty_gate` — zero-LLM hard gate enforcing formal theoretical claim,
//!      violated prior assumption, distinguishing ablation, falsifiable prediction,
//!      adversarial kill queries, and corpus lexical-overlap checks
//!   4. `build_adversarial_killer_messages` & `normalize_prosecutor_verdict` — adversarial
//!      CCF-A prior-art prosecutor calibrated on a strict 1–10 scale against retrieved
//!      neighbors (including full abstracts + method-section excerpts + venues/citations)
//!   5. `build_novelty_deepening_messages` & `evaluate_novelty_tournament` — deterministic
//!      hard-kill & novelty-first Pareto ranker with automatic formal hardening &
//!      orthogonal pivot synthesis when no candidate clears the CCF-A novelty bar.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::bib_citations::normalize_arxiv_id;
use crate::research_pipeline::sanitize_retrieval_query;

pub const DISCOVERY_OPERATORS: &[&str] = &[
    "assumption_inversion",
    "exact_invariant",
    "diagnostic_to_mechanism",
    "falsifiable_separation",
    "unifying_abstraction",
];

pub const TOURNAMENT_AXES: &[&str] = &[
    "novelty",
    "theoretical_depth",
    "falsifiability",
    "significance",
    "anti_ab_integrity",
];

pub const MIN_CCFA_NOVELTY_SCORE: i64 = 7;
pub const MIN_CCFA_THEORY_SCORE: i64 = 6;
pub const MIN_CCFA_FALSIFIABILITY_SCORE: i64 = 7;
pub const MIN_CCFA_ANTI_AB_SCORE: i64 = 7;
const MIN_SUBSTANTIVE_CHARS: usize = 24;
const CORPUS_OVERLAP_WARNING: f64 = 0.42;
const CORPUS_OVERLAP_FATAL: f64 = 0.68;

const STOPWORDS: &[&str] = &[
    "a",
    "an",
    "the",
    "of",
    "for",
    "and",
    "or",
    "to",
    "in",
    "on",
    "with",
    "by",
    "via",
    "using",
    "from",
    "into",
    "at",
    "as",
    "is",
    "are",
    "be",
    "been",
    "being",
    "that",
    "this",
    "these",
    "those",
    "it",
    "its",
    "their",
    "our",
    "we",
    "can",
    "may",
    "might",
    "also",
    "such",
    "than",
    "then",
    "when",
    "where",
    "which",
    "while",
    "both",
    "each",
    "more",
    "most",
    "other",
    "over",
    "under",
    "between",
    "through",
    "during",
    "without",
    "within",
    "based",
    "method",
    "methods",
    "model",
    "models",
    "approach",
    "paper",
    "work",
    "works",
    "prior",
    "existing",
    "proposed",
    "novel",
    "new",
    "show",
    "shows",
    "demonstrate",
    "evaluate",
    "results",
    "performance",
];

const FORMAL_CLAIM_CUES: &[&str] = &[
    "theorem",
    "proposition",
    "lemma",
    "corollary",
    "bound",
    "minimax",
    "closed-form",
    "exact",
    "invariant",
    "necessary and sufficient",
    "if and only if",
    "iff",
    "eigenvalue",
    "singular value",
    "spectral",
    "rank",
    "variance",
    "bias",
    "entropy",
    "divergence",
    "wasserstein",
    "lipschitz",
    "convex",
    "optimal",
    "lower bound",
    "upper bound",
    "complexity",
    "o(",
    "\\le",
    "\\ge",
    "<=",
    ">=",
    "=",
    "proof",
    "characteriz",
    "identif",
    "equivalence",
    "conservation",
    "tradeoff",
    "phase transition",
    "scaling law",
    "monoton",
    "isomorph",
    "duality",
    "fixed point",
    "convergence",
    "regret",
    "sample complexity",
];

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z][A-Za-z0-9_-]{2,}").expect("static regex"))
}

fn content_tokens(text: &str) -> Vec<String> {
    let stop: HashSet<&str> = STOPWORDS.iter().copied().collect();
    token_re()
        .find_iter(text)
        .map(|m| m.as_str().to_lowercase())
        .filter(|tok| !stop.contains(tok.as_str()) && tok.len() >= 3)
        .collect()
}

fn bigrams(tokens: &[String]) -> HashSet<(String, String)> {
    tokens
        .windows(2)
        .map(|w| (w[0].clone(), w[1].clone()))
        .collect()
}

fn flatten_value_text(val: &Value, depth: usize) -> String {
    if depth > 4 {
        return String::new();
    }
    match val {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Array(arr) => arr
            .iter()
            .map(|v| flatten_value_text(v, depth + 1))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("; "),
        Value::Object(map) => map
            .iter()
            .filter_map(|(k, v)| {
                let inner = flatten_value_text(v, depth + 1);
                if inner.is_empty() {
                    None
                } else {
                    Some(format!("{k}: {inner}"))
                }
            })
            .collect::<Vec<_>>()
            .join("; "),
        Value::Null => String::new(),
    }
}

fn normalize_text_field(obj: &Map<String, Value>, key: &str) -> String {
    obj.get(key)
        .map(|v| flatten_value_text(v, 0))
        .unwrap_or_default()
}

fn idf_cosine(a: &[String], b: &[String], idf: &HashMap<String, f64>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut tf_a: HashMap<&str, f64> = HashMap::new();
    let mut tf_b: HashMap<&str, f64> = HashMap::new();
    for t in a {
        *tf_a.entry(t.as_str()).or_insert(0.0) += 1.0;
    }
    for t in b {
        *tf_b.entry(t.as_str()).or_insert(0.0) += 1.0;
    }
    let mut dot = 0.0;
    let mut norm_a = 0.0;
    let mut norm_b = 0.0;
    for (tok, &cnt) in &tf_a {
        let w = (1.0 + cnt.ln()) * idf.get(*tok).copied().unwrap_or(1.5);
        norm_a += w * w;
        if let Some(&cnt_b) = tf_b.get(tok) {
            let wb = (1.0 + cnt_b.ln()) * idf.get(*tok).copied().unwrap_or(1.5);
            dot += w * wb;
        }
    }
    for (tok, &cnt) in &tf_b {
        let wb = (1.0 + cnt.ln()) * idf.get(*tok).copied().unwrap_or(1.5);
        norm_b += wb * wb;
    }
    if norm_a <= 0.0 || norm_b <= 0.0 {
        return 0.0;
    }
    dot / (norm_a.sqrt() * norm_b.sqrt())
}

fn bigram_jaccard(a: &[String], b: &[String]) -> f64 {
    let ba = bigrams(a);
    let bb = bigrams(b);
    if ba.is_empty() || bb.is_empty() {
        return 0.0;
    }
    let inter = ba.intersection(&bb).count() as f64;
    let union = ba.union(&bb).count() as f64;
    if union <= 0.0 {
        0.0
    } else {
        inter / union
    }
}

fn corpus_idf(docs: &[Vec<String>]) -> HashMap<String, f64> {
    let n = docs.len().max(1) as f64;
    let mut df: HashMap<String, usize> = HashMap::new();
    for doc in docs {
        let uniq: HashSet<&str> = doc.iter().map(String::as_str).collect();
        for tok in uniq {
            *df.entry(tok.to_string()).or_insert(0) += 1;
        }
    }
    df.into_iter()
        .map(|(k, c)| (k, ((n + 1.0) / (c as f64 + 1.0)).ln() + 1.0))
        .collect()
}

/// Extract shared assumptions, failure-mode clusters, benchmark/baseline landscape,
/// and lexical IDF profile from surveyed papers and a `method_matrix` (zero LLM, pure Rust).
pub fn extract_assumption_landscape(survey_papers: &[Value], method_matrix: &[Value]) -> Value {
    let mut paper_assumptions: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut paper_limitations: Vec<(String, String)> = Vec::new();
    let mut paper_tasks: Vec<(String, String)> = Vec::new();
    let mut paper_models: Vec<(String, String)> = Vec::new();
    let mut all_docs: Vec<Vec<String>> = Vec::new();

    for row in method_matrix {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let pid = normalize_arxiv_id(obj.get("paper").unwrap_or(&Value::Null));
        let pid = if pid.is_empty() {
            normalize_text_field(obj, "paper")
        } else {
            pid
        };
        let assump = normalize_text_field(obj, "assumptions");
        let limit = normalize_text_field(obj, "limitation");
        let method = normalize_text_field(obj, "method");
        let tasks = normalize_text_field(obj, "evaluation_tasks");
        let models = normalize_text_field(obj, "models_and_scales");
        let doc_toks = content_tokens(&format!("{method} {assump} {limit}"));
        if !doc_toks.is_empty() {
            all_docs.push(doc_toks);
        }
        if !assump.is_empty() && !assump.eq_ignore_ascii_case("unknown") {
            let toks = content_tokens(&assump);
            paper_assumptions.push((pid.clone(), assump, toks));
        }
        if !limit.is_empty() && !limit.eq_ignore_ascii_case("unknown") {
            paper_limitations.push((pid.clone(), limit));
        }
        if !models.is_empty() && !models.eq_ignore_ascii_case("unknown") {
            paper_models.push((pid.clone(), models));
        }
        if !tasks.is_empty() && !tasks.eq_ignore_ascii_case("unknown") {
            paper_tasks.push((pid, tasks));
        }
    }

    for paper in survey_papers {
        let Some(obj) = paper.as_object() else {
            continue;
        };
        let title = normalize_text_field(obj, "title");
        let summary = normalize_text_field(obj, "summary");
        let abst = normalize_text_field(obj, "abstract");
        let toks = content_tokens(&format!("{title} {summary} {abst}"));
        if !toks.is_empty() {
            all_docs.push(toks);
        }
    }

    let idf = corpus_idf(&all_docs);

    // Group assumptions that share high-IDF concepts across >= 2 papers.
    let mut concept_papers: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (pid, text, toks) in &paper_assumptions {
        let uniq: HashSet<&str> = toks.iter().map(String::as_str).collect();
        for tok in uniq {
            concept_papers
                .entry(tok.to_string())
                .or_default()
                .push((pid.clone(), text.clone()));
        }
    }

    let mut shared_assumptions: Vec<Value> = concept_papers
        .iter()
        .filter(|(_, rows)| {
            let uniq_ids: HashSet<&str> = rows.iter().map(|(p, _)| p.as_str()).collect();
            uniq_ids.len() >= 2
        })
        .map(|(concept, rows)| {
            let mut paper_ids: Vec<String> = rows
                .iter()
                .map(|(p, _)| p.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            paper_ids.sort();
            let examples: Vec<String> = rows
                .iter()
                .take(3)
                .map(|(p, txt)| format!("[{p}] {txt}"))
                .collect();
            json!({
                "concept": concept,
                "paper_count": paper_ids.len(),
                "papers": paper_ids,
                "idf": (idf.get(concept).copied().unwrap_or(1.0) * 100.0).round() / 100.0,
                "examples": examples,
            })
        })
        .collect();

    shared_assumptions.sort_by(|a, b| {
        let ca = a["paper_count"].as_u64().unwrap_or(0);
        let cb = b["paper_count"].as_u64().unwrap_or(0);
        cb.cmp(&ca).then_with(|| {
            let ia = a["idf"].as_f64().unwrap_or(0.0);
            let ib = b["idf"].as_f64().unwrap_or(0.0);
            ib.partial_cmp(&ia).unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    shared_assumptions.truncate(16);

    let mut top_domain_terms: Vec<(String, usize)> = {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for doc in &all_docs {
            let uniq: HashSet<&str> = doc.iter().map(String::as_str).collect();
            for tok in uniq {
                *counts.entry(tok.to_string()).or_insert(0) += 1;
            }
        }
        counts.into_iter().collect()
    };
    top_domain_terms.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_domain_terms.truncate(24);

    json!({
        "paper_count": survey_papers.len().max(method_matrix.len()),
        "method_matrix_rows": method_matrix.len(),
        "shared_assumptions": shared_assumptions,
        "limitations": paper_limitations
            .into_iter()
            .take(16)
            .map(|(p, l)| json!({"paper": p, "limitation": l}))
            .collect::<Vec<_>>(),
        "peer_models_and_scales": paper_models
            .into_iter()
            .take(16)
            .map(|(p, m)| json!({"paper": p, "models_and_scales": m}))
            .collect::<Vec<_>>(),
        "evaluation_benchmarks": paper_tasks
            .into_iter()
            .take(16)
            .map(|(p, t)| json!({"paper": p, "tasks": t}))
            .collect::<Vec<_>>(),
        "saturated_domain_terms": top_domain_terms
            .into_iter()
            .map(|(t, c)| json!({"term": t, "doc_freq": c}))
            .collect::<Vec<_>>(),
    })
}

/// Build ideation messages forcing 5 orthogonal scientific discovery operators and
/// incorporating exclusion constraints from prior killed rounds.
pub fn build_tournament_ideation_messages(
    topic: &str,
    venue: &str,
    landscape: &Value,
    open_gaps: &[Value],
    prior_killed: &[Value],
    constraints: &str,
    lang: &str,
) -> Value {
    let zh = lang.starts_with("zh");
    let sys = if zh {
        format!(
            "你是冲击 {venue} (CCF-A 主会) Oral/Best Paper 的首席研究科学家。\n\
             你的唯一任务是提出**真正具备机理级突破、领域洞察深度与理论厚度**的原创研究命题，绝不产出「A+B 缝合」、换数据集/换 backbone、或无原理支撑的启发式小修。\n\
             你必须沿着五个正交科学发现算子各提出至少 1 个独立候选命题（共 5–6 个）：\n\
             1) `assumption_inversion`：找出文献中 >=2 篇代表作共同依赖的隐含假设，刻画它失效的精确条件并提出颠覆性替代；\n\
             2) `exact_invariant`：推导一个闭式定理、紧界、守恒量或结构等价性，把此前割裂的经验现象统一起来；\n\
             3) `diagnostic_to_mechanism`：将可精确测量的失效机理转化为零额外超参、有理论保证的新算法；\n\
             4) `falsifiable_separation`：设计一个关键预测，你的理论与所有既有基线给出相反符号或截然不同的缩放律；\n\
             5) `unifying_abstraction`：用一个极简的统一数学/算法抽象消除现有多套复杂组件的割裂，在简化系统的同时实现机理级突破。\n\n\
             每个候选命题必须严格包含 JSON 字段：\n\
             `id`, `operator` (上述 5 选 1), `title`, `linked_gap_id`, `corpus_anchor_ids` (数组), \
             `violated_assumption`, `theoretical_claim` (必须含明确的数学命题/定理/紧界/闭式刻画), \
             `core_mechanism`, `novelty_claim`, `distinguishing_ablation` (明确隔离核心机理与简单启发式的消融臂), \
             `falsifiable_prediction` (可证伪的定量或符号预测), `why_prior_cannot_tune_around`, \
             `experimental_plan` (必须基于该领域真实主流公开模型与标准基准数据集、强当代 SOTA 基线、配对统计显著性检验与耗时/内存/FLOPs 实测，禁止玩具合成数据), \
             `adversarial_queries` (2–4 条专门用来在 arXiv/OpenAlex/Crossref 上尝试证伪/枪毙本 idea 新颖性的检索词)。\n\
             只输出一个 JSON 对象：`{{\"candidates\": [...]}}`。"
        )
    } else {
        format!(
            "You are a principal research scientist targeting a decisive Accept / Oral at {venue} (CCF-A main conference).\n\
             Your SOLE objective is to invent genuinely breakthrough, mechanism-level research propositions with mathematical/theoretical depth and deep mastery of the field — NEVER \"A+B stitching\", backbone/dataset swaps, or unprincipled heuristic tweaks.\n\
             Generate 5–6 orthogonal candidate propositions covering ALL FIVE scientific discovery operators (at least one per operator):\n\
             1) `assumption_inversion`: pinpoint a formal hidden assumption shared by >=2 surveyed works, characterize the exact regime where it breaks, and replace it;\n\
             2) `exact_invariant`: derive a closed-form theorem, sharp bound, spectral/information-theoretic invariant, or exact equivalence unifying disparate empirical phenomena;\n\
             3) `diagnostic_to_mechanism`: turn a sharp measurable failure mode into a hyperparameter-free, theoretically grounded algorithm;\n\
             4) `falsifiable_separation`: formulate a critical prediction where your theory predicts the OPPOSITE sign or scaling law from every existing heuristic/baseline;\n\
             5) `unifying_abstraction`: collapse fragmented multi-component SOTA pipelines into one minimal mathematical/algorithmic principle that is simultaneously simpler and stronger.\n\n\
             Every candidate MUST be a JSON object with ALL fields:\n\
             `id`, `operator` (one of the 5 above), `title`, `linked_gap_id`, `corpus_anchor_ids` (array of cited ids), \
             `violated_assumption`, `theoretical_claim` (MUST state an explicit theorem/proposition/bound/closed-form characterization, not hand-wavy prose), \
             `core_mechanism`, `novelty_claim`, `distinguishing_ablation` (exact control arm separating the core mechanism from simpler heuristics), \
             `falsifiable_prediction` (concrete quantitative/sign prediction that could fail), `why_prior_cannot_tune_around`, \
             `experimental_plan` (MUST specify real standard benchmarks & models for this field, strong contemporary 2024–2026 baselines, ablations, paired statistical uncertainty, and wall-clock/memory/FLOPs measurements — NO synthetic toy-only tasks), \
             `adversarial_queries` (2–4 targeted search queries explicitly crafted to TRY TO KILL this idea by finding closest prior art on arXiv/OpenAlex/Crossref).\n\
             Return ONLY one JSON object: `{{\"candidates\": [...]}}`."
        )
    };

    let mut user_parts = vec![
        format!("## RESEARCH TOPIC\n{topic}"),
        format!(
            "## ASSUMPTION & BENCHMARK LANDSCAPE (extracted from surveyed literature)\n{}",
            serde_json::to_string_pretty(landscape).unwrap_or_else(|_| "{}".to_string())
        ),
        format!(
            "## VERIFIED OPEN GAPS\n{}",
            serde_json::to_string_pretty(open_gaps).unwrap_or_else(|_| "[]".to_string())
        ),
    ];
    if !constraints.trim().is_empty() {
        user_parts.push(format!(
            "## AVAILABLE REAL COMPUTE / MODELS / DATASETS CONSTRAINTS\n{}",
            constraints.trim()
        ));
    }
    if !prior_killed.is_empty() {
        user_parts.push(format!(
            "## PREVIOUSLY KILLED IDEAS — DO NOT REPEAT OR VARIATION-TWEAK THESE\n\
             You MUST pivot to strictly orthogonal mechanisms that avoid EVERY collision below:\n{}",
            serde_json::to_string_pretty(prior_killed).unwrap_or_else(|_| "[]".to_string())
        ));
    }

    json!([
        {"role": "system", "content": sys},
        {"role": "user", "content": user_parts.join("\n\n")},
    ])
}

/// Build formal deepening & mathematical repair messages taking the strongest
/// non-fatal candidates plus exact prosecutor kill reasons / elevation directives,
/// alongside orthogonal pivots so Round 2+ can BOTH harden promising seeds into
/// airtight theorems AND explore genuinely orthogonal mechanisms.
pub fn build_novelty_deepening_messages(
    topic: &str,
    venue: &str,
    landscape: &Value,
    open_gaps: &[Value],
    promising_seeds: &[Value],
    prior_killed: &[Value],
    constraints: &str,
    lang: &str,
) -> Value {
    let zh = lang.starts_with("zh");
    let sys = if zh {
        format!(
            "你是冲击 {venue} (CCF-A) Best Paper / Oral 的理论与实验首席科学家，正在执行**新颖性深化与定理严谨化（Round 2+）**。\n\
             第一轮候选已被先例检察官逐条指出数学漏洞、隐藏超参或与已有工作的重叠。\n\
             请同时沿两条路径产出 4–5 个**彻底升级**的新候选命题：\n\
             - 路径 A（2–3 个，深化修复）：从 `PROMISING SEEDS` 中挑选碰撞最轻、可证伪性最高的方向，**逐条彻底解决检察官列出的每一个数学漏洞与先例差异**——明确写出所有前提假设、给出可逐行核验的严谨定理/闭式刻画与证明思路（绝不写假公式或过度宣称），并定义超越所有已指名先例的机理级新算法/诊断量；\n\
             - 路径 B（2 个，正交突破）：彻底避开 `PREVIOUSLY KILLED IDEAS` 的所有重叠区域，沿未覆盖的科学算子提出全新的机理级突破。\n\
             每个候选必须严格包含全部字段：`id`, `operator`, `title`, `linked_gap_id`, `corpus_anchor_ids`, \
             `violated_assumption`, `theoretical_claim`（含显式假设与严格可证的定理/命题及证明大纲）, \
             `core_mechanism`, `novelty_claim`, `distinguishing_ablation`, `falsifiable_prediction`, \
             `why_prior_cannot_tune_around`, `experimental_plan`, `adversarial_queries`（2–4 条）。\n\
             只输出一个 JSON 对象：`{{\"candidates\": [...]}}`。"
        )
    } else {
        format!(
            "You are a principal research scientist targeting an undeniable Accept / Oral at {venue} (CCF-A), executing **Round 2+ Formal Deepening & Theorem Hardening**.\n\
             Round 1 candidates were prosecuted against retrieved prior art; every mathematical error, hidden hyperparameter, and prior-art overlap is listed below.\n\
             Produce 4–5 radically stronger candidates split across TWO tracks:\n\
             - Track A (2–3 candidates — Formal Hardening): take the strongest non-fatal seeds from `PROMISING SEEDS` and **rigorously resolve EVERY prosecutor objection**: replace any hand-wavy or invalid formula with an assumption-explicit, mathematically airtight theorem/proposition (including exact definitions, proof sketch, and necessary/sufficient conditions — ZERO overclaiming), and establish a clear mechanism-level delta that prior work CANNOT match via tuning;\n\
             - Track B (2 candidates — Orthogonal Breakthrough): invent completely orthogonal mechanism-level propositions that avoid EVERY prior-art collision in `PREVIOUSLY KILLED IDEAS`.\n\
             Every candidate MUST contain ALL JSON fields: `id`, `operator` (one of `assumption_inversion`, `exact_invariant`, `diagnostic_to_mechanism`, `falsifiable_separation`, `unifying_abstraction`), `title`, `linked_gap_id`, `corpus_anchor_ids`, `violated_assumption`, `theoretical_claim` (explicit assumptions + airtight theorem/bound + proof sketch), `core_mechanism`, `novelty_claim`, `distinguishing_ablation`, `falsifiable_prediction`, `why_prior_cannot_tune_around`, `experimental_plan` (real models, real standard domain benchmarks, strong contemporary baselines, ablations, runtime/memory, paired statistical tests), `adversarial_queries` (2–4 killer queries).\n\
             Return ONLY one JSON object: `{{\"candidates\": [...]}}`."
        )
    };

    let mut user_parts = vec![
        format!("## RESEARCH TOPIC\n{topic}"),
        format!(
            "## ASSUMPTION LANDSCAPE\n{}",
            serde_json::to_string_pretty(landscape).unwrap_or_else(|_| "{}".to_string())
        ),
        format!(
            "## VERIFIED OPEN GAPS\n{}",
            serde_json::to_string_pretty(open_gaps).unwrap_or_else(|_| "[]".to_string())
        ),
        format!(
            "## PROMISING SEEDS + PROSECUTOR ELEVATION DIRECTIVES (Track A targets)\n{}",
            serde_json::to_string_pretty(promising_seeds).unwrap_or_else(|_| "[]".to_string())
        ),
        format!(
            "## PREVIOUSLY KILLED IDEAS & PRIOR-ART COLLISIONS (Avoid completely in Track B)\n{}",
            serde_json::to_string_pretty(prior_killed).unwrap_or_else(|_| "[]".to_string())
        ),
    ];
    if !constraints.trim().is_empty() {
        user_parts.push(format!(
            "## AVAILABLE REAL COMPUTE / MODELS / DATASETS CONSTRAINTS\n{}",
            constraints.trim()
        ));
    }
    json!([
        {"role": "system", "content": sys},
        {"role": "user", "content": user_parts.join("\n\n")},
    ])
}

/// Pure-Rust zero-LLM structural & lexical-overlap gate for tournament candidates.
pub fn structural_novelty_gate(
    candidate: &Value,
    valid_gap_ids: &HashSet<String>,
    corpus_papers: &[Value],
) -> Value {
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let Some(obj) = candidate.as_object() else {
        return json!({
            "passed": false,
            "errors": ["candidate must be a JSON object"],
            "warnings": [],
            "max_neighbor_overlap": 0.0,
            "closest_corpus_paper": Value::Null,
            "sanitized_adversarial_queries": [],
        });
    };

    let operator = normalize_text_field(obj, "operator").to_lowercase();
    if !DISCOVERY_OPERATORS.contains(&operator.as_str()) {
        errors.push(format!(
            "operator {operator:?} must be one of {:?}",
            DISCOVERY_OPERATORS
        ));
    }

    let required_substantive = [
        ("title", 10usize),
        ("violated_assumption", MIN_SUBSTANTIVE_CHARS),
        ("theoretical_claim", MIN_SUBSTANTIVE_CHARS),
        ("core_mechanism", MIN_SUBSTANTIVE_CHARS),
        ("novelty_claim", MIN_SUBSTANTIVE_CHARS),
        ("distinguishing_ablation", MIN_SUBSTANTIVE_CHARS),
        ("falsifiable_prediction", MIN_SUBSTANTIVE_CHARS),
        ("why_prior_cannot_tune_around", MIN_SUBSTANTIVE_CHARS),
    ];
    for (field, min_len) in required_substantive {
        let val = normalize_text_field(obj, field);
        if val.chars().count() < min_len {
            errors.push(format!(
                "field {field:?} is missing or too vague (<{min_len} chars)"
            ));
        }
    }

    // Verify theoretical_claim actually contains a formal/mathematical/structural anchor.
    let theory_lc = normalize_text_field(obj, "theoretical_claim").to_lowercase();
    if !theory_lc.is_empty() && !FORMAL_CLAIM_CUES.iter().any(|cue| theory_lc.contains(cue)) {
        errors.push(
            "theoretical_claim lacks any formal mathematical/structural anchor \
             (theorem/proposition/bound/invariant/closed-form/variance/spectral/equivalence)"
                .to_string(),
        );
    }

    // Gap grounding check (when valid_gap_ids is non-empty).
    let gid = normalize_text_field(obj, "linked_gap_id");
    if !valid_gap_ids.is_empty() && !valid_gap_ids.contains(&gid) {
        errors.push(format!(
            "linked_gap_id {gid:?} does not match any verified open_gap id"
        ));
    }

    // Adversarial prior-art killer queries check.
    let raw_queries: Vec<String> = obj
        .get("adversarial_queries")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|q| sanitize_retrieval_query(Some(q), 140))
                .filter(|q| q.split_whitespace().count() >= 2)
                .collect()
        })
        .unwrap_or_default();
    if raw_queries.len() < 2 {
        errors.push(
            "adversarial_queries must contain at least 2 multi-term queries designed to find closest prior art"
                .to_string(),
        );
    }

    // Compute deterministic IDF-weighted cosine & bigram overlap against surveyed corpus.
    let cand_text = format!(
        "{} {} {}",
        normalize_text_field(obj, "title"),
        normalize_text_field(obj, "core_mechanism"),
        normalize_text_field(obj, "novelty_claim")
    );
    let cand_toks = content_tokens(&cand_text);

    let mut corpus_docs: Vec<(String, String, Vec<String>)> = Vec::new();
    let mut all_docs: Vec<Vec<String>> = vec![cand_toks.clone()];
    for paper in corpus_papers {
        let Some(p) = paper.as_object() else {
            continue;
        };
        let pid = normalize_arxiv_id(
            p.get("arxiv_id")
                .or_else(|| p.get("id"))
                .unwrap_or(&Value::Null),
        );
        let title = normalize_text_field(p, "title");
        let body = format!(
            "{} {} {}",
            title,
            normalize_text_field(p, "summary"),
            normalize_text_field(p, "abstract")
        );
        let toks = content_tokens(&body);
        if !toks.is_empty() {
            all_docs.push(toks.clone());
            corpus_docs.push((
                if pid.is_empty() { title.clone() } else { pid },
                title,
                toks,
            ));
        }
    }
    let idf = corpus_idf(&all_docs);

    let mut max_overlap = 0.0_f64;
    let mut closest: Option<(String, String, f64, f64)> = None;
    for (pid, title, toks) in &corpus_docs {
        let cos = idf_cosine(&cand_toks, toks, &idf);
        let bg = bigram_jaccard(&cand_toks, toks);
        let combined = 0.65 * cos + 0.35 * bg;
        if combined > max_overlap {
            max_overlap = combined;
            closest = Some((pid.clone(), title.clone(), cos, bg));
        }
    }

    if max_overlap >= CORPUS_OVERLAP_FATAL {
        if let Some((ref pid, ref title, _, _)) = closest {
            errors.push(format!(
                "high lexical/structural overlap ({max_overlap:.2}) with surveyed paper [{pid}] {title:?} — looks like a restatement rather than a new mechanism"
            ));
        }
    } else if max_overlap >= CORPUS_OVERLAP_WARNING {
        if let Some((ref pid, ref title, _, _)) = closest {
            warnings.push(format!(
                "moderate lexical overlap ({max_overlap:.2}) with [{pid}] {title:?}; prosecutor must verify sharp mechanism delta"
            ));
        }
    }

    let closest_json = closest
        .map(|(pid, title, cos, bg)| {
            json!({
                "id": pid,
                "title": title,
                "idf_cosine": (cos * 1000.0).round() / 1000.0,
                "bigram_jaccard": (bg * 1000.0).round() / 1000.0,
                "combined_overlap": ((0.65 * cos + 0.35 * bg) * 1000.0).round() / 1000.0,
            })
        })
        .unwrap_or(Value::Null);

    json!({
        "passed": errors.is_empty(),
        "errors": errors,
        "warnings": warnings,
        "max_neighbor_overlap": (max_overlap * 1000.0).round() / 1000.0,
        "closest_corpus_paper": closest_json,
        "sanitized_adversarial_queries": raw_queries,
    })
}

/// Build adversarial CCF-A Prior-Art Prosecutor messages judging a candidate strictly
/// against freshly retrieved arXiv/OpenAlex/Semantic Scholar neighbors (including
/// method-section excerpts when available) on a calibrated 1–10 scale.
pub fn build_adversarial_killer_messages(
    candidate: &Value,
    retrieved_neighbors: &[Value],
    venue: &str,
    lang: &str,
) -> Value {
    let zh = lang.starts_with("zh");
    let sys = if zh {
        format!(
            "你是 {venue} (CCF-A) 最严苛的新颖性主审与先例检察官（Prior-Art Prosecutor）。\n\
             你的任务是**尽一切可能用下方真实检索到的邻近论文（含摘要与方法节摘录）击穿/枪毙这个命题**；只有经受住你最严苛审查且无法被先例覆盖的真正机理级突破才能幸存。\n\
             铁律：\n\
             1) 新颖性只能相对下方 `RETRIEVED PRIOR ART` 判定，绝不轻信提案自报的新颖性声明。\n\
             2) 如果核心思想是已有两项技术的拼接（A+B stitch）、换数据集/模型、或已有启发式的微小变体，必须标注 `mechanism_delta` 为 `A+B-stitch` / `incremental-variant` / `already-done`，且 `scores.novelty` 不得高于 4。\n\
             3) 按 CCF-A 真实标准 1–10 整数打分（7 = 明确超过顶会接收线，8 = 强接收/Oral 潜力，<=5 = 拒稿）：\n\
                `novelty`, `theoretical_depth`, `falsifiability`, `significance`, `anti_ab_integrity`。\n\
             4) 给出具体可执行的 `elevation_directives`（如何把理论证明、关键消融或实验设计拔高到无可争议的顶会 Accept）。\n\
             只输出一个 JSON：\n\
             {{\"mechanism_delta\":\"paradigm-shift|mechanism-level|incremental-variant|A+B-stitch|already-done\",\
               \"collision_severity\":\"none|partial|fatal\",\
               \"closest_prior_art\":[{{\"id\":\"...\",\"title\":\"...\",\"overlap_analysis\":\"...\",\"surviving_delta\":\"...\"}}],\
               \"scores\":{{\"novelty\":n,\"theoretical_depth\":n,\"falsifiability\":n,\"significance\":n,\"anti_ab_integrity\":n}},\
               \"kill_reasons\":[\"...\"],\
               \"elevation_directives\":[\"...\"],\
               \"verdict\":\"...\"}}"
        )
    } else {
        format!(
            "You are the strictest {venue} (CCF-A) Area Chair and Adversarial Prior-Art Prosecutor.\n\
             Your job is to TRY TO KILL this research proposition using the RETRIEVED PRIOR ART (abstracts and method-section excerpts) below. Only a genuine, non-incremental, mechanism-level breakthrough with solid theoretical depth may survive.\n\
             Iron rules:\n\
             1) Judge novelty STRICTLY against `RETRIEVED PRIOR ART` below — never take the candidate's self-reported novelty claims at face value.\n\
             2) If the idea is an A+B combination of existing techniques, a backbone/dataset swap, or a minor variant of an existing heuristic, classify `mechanism_delta` as `A+B-stitch`, `incremental-variant`, or `already-done` and cap `scores.novelty` at <= 4.\n\
             3) Score 1–10 integers on real CCF-A standards (7 = clear accept bar, 8 = strong accept / spotlight, <= 5 = reject):\n\
                `novelty`, `theoretical_depth`, `falsifiability`, `significance`, `anti_ab_integrity`.\n\
             4) Provide concrete `elevation_directives` specifying exact theorems, distinguishing ablations, or real benchmarks required for an undeniable CCF-A Accept.\n\
             Return ONLY one JSON object:\n\
             {{\"mechanism_delta\":\"paradigm-shift|mechanism-level|incremental-variant|A+B-stitch|already-done\",\
               \"collision_severity\":\"none|partial|fatal\",\
               \"closest_prior_art\":[{{\"id\":\"...\",\"title\":\"...\",\"overlap_analysis\":\"...\",\"surviving_delta\":\"...\"}}],\
               \"scores\":{{\"novelty\":n,\"theoretical_depth\":n,\"falsifiability\":n,\"significance\":n,\"anti_ab_integrity\":n}},\
               \"kill_reasons\":[\"...\"],\
               \"elevation_directives\":[\"...\"],\
               \"verdict\":\"...\"}}"
        )
    };

    let mut neigh_lines: Vec<String> = Vec::new();
    for (idx, row) in retrieved_neighbors.iter().take(20).enumerate() {
        let Some(m) = row.as_object() else {
            continue;
        };
        let pid = normalize_arxiv_id(
            m.get("arxiv_id")
                .or_else(|| m.get("id"))
                .unwrap_or(&Value::Null),
        );
        let pid = if pid.is_empty() {
            normalize_text_field(m, "doi")
        } else {
            pid
        };
        let year = m
            .get("year")
            .filter(|v| !v.is_null())
            .map(|v| v.to_string().trim_matches('"').to_string())
            .unwrap_or_default();
        let venue_tag = normalize_text_field(m, "venue");
        let cites = m
            .get("citation_count")
            .and_then(Value::as_u64)
            .map(|c| format!(" | {c} cites"))
            .unwrap_or_default();
        let venue_str = if venue_tag.is_empty() {
            String::new()
        } else {
            format!(" | {venue_tag}")
        };
        let title = normalize_text_field(m, "title");
        let summary = {
            let s = normalize_text_field(m, "summary");
            if s.is_empty() {
                normalize_text_field(m, "abstract")
            } else {
                s
            }
        };
        let snippet: String = summary.chars().take(600).collect();
        let method_ex: String = normalize_text_field(m, "method_excerpt")
            .chars()
            .take(900)
            .collect();
        let mut entry = format!(
            "{}. [{} | {}{}{}] {}\n   Abstract: {}",
            idx + 1,
            if pid.is_empty() { "unknown" } else { &pid },
            if year.is_empty() { "?" } else { &year },
            venue_str,
            cites,
            title,
            snippet
        );
        if !method_ex.is_empty() {
            entry.push_str(&format!("\n   Method excerpt: {method_ex}"));
        }
        neigh_lines.push(entry);
    }
    let neighbors_block = if neigh_lines.is_empty() {
        "(EXTERNAL RETRIEVAL UNAVAILABLE — 0 external records fetched due to offline/rate-limit; evaluate novelty cautiously on mechanism depth and cited bibliography, and do NOT assign collision_severity=\"fatal\" solely because external search returned 0 records)"
            .to_string()
    } else {
        neigh_lines.join("\n")
    };

    let user = format!(
        "## RETRIEVED PRIOR ART (ground truth for novelty prosecution)\n{neighbors_block}\n\n\
         ## CANDIDATE RESEARCH PROPOSITION\n{}",
        serde_json::to_string_pretty(candidate).unwrap_or_else(|_| "{}".to_string())
    );

    json!([
        {"role": "system", "content": sys},
        {"role": "user", "content": user},
    ])
}

fn coerce_score_10(v: &Value) -> Option<i64> {
    let f = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !f.is_finite() {
        return None;
    }
    Some((f.round() as i64).clamp(1, 10))
}

/// Normalize & enforce deterministic score caps on a prosecutor JSON verdict.
pub fn normalize_prosecutor_verdict(parsed: &Value) -> Option<Value> {
    let obj = parsed.as_object()?;
    let raw_scores = obj.get("scores").and_then(Value::as_object)?;
    let mut scores = Map::new();
    let mut sum = 0_i64;
    let mut count = 0_usize;
    for &axis in TOURNAMENT_AXES {
        let s = raw_scores.get(axis).and_then(coerce_score_10)?;
        scores.insert(axis.to_string(), json!(s));
        sum += s;
        count += 1;
    }
    if count != TOURNAMENT_AXES.len() {
        return None;
    }

    let delta = normalize_text_field(obj, "mechanism_delta").to_lowercase();
    let delta_norm = match delta.as_str() {
        "paradigm-shift"
        | "mechanism-level"
        | "incremental-variant"
        | "a+b-stitch"
        | "already-done" => delta,
        _ => "incremental-variant".to_string(),
    };
    let sev = normalize_text_field(obj, "collision_severity").to_lowercase();
    let sev_norm = match sev.as_str() {
        "none" | "partial" | "fatal" => sev,
        _ => "partial".to_string(),
    };

    // Enforce deterministic cap: non-mechanism deltas or fatal collisions cap novelty at <= 4.
    let non_mechanism = matches!(
        delta_norm.as_str(),
        "incremental-variant" | "a+b-stitch" | "already-done"
    );
    let mut novelty_capped = false;
    if non_mechanism || sev_norm == "fatal" {
        if let Some(nov) = scores.get("novelty").and_then(Value::as_i64) {
            if nov > 4 {
                sum -= nov - 4;
                scores.insert("novelty".to_string(), json!(4));
                novelty_capped = true;
            }
        }
    }

    let mean = ((sum as f64 / count as f64) * 100.0).round() / 100.0;
    let kill_reasons: Vec<String> = obj
        .get("kill_reasons")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let directives: Vec<String> = obj
        .get("elevation_directives")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let closest = obj
        .get("closest_prior_art")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    Some(json!({
        "mechanism_delta": delta_norm,
        "collision_severity": sev_norm,
        "scores": Value::Object(scores),
        "mean_score": mean,
        "novelty_capped": novelty_capped,
        "closest_prior_art": closest,
        "kill_reasons": kill_reasons,
        "elevation_directives": directives,
        "verdict": normalize_text_field(obj, "verdict"),
    }))
}

/// Pure-Rust hard-kill tournament evaluator & pivot constraint synthesizer.
///
/// Each item in `entries` has:
///   `{"candidate": {...}, "structural_gate": {...}, "retrieved_count": N, "prosecution": {...}}`
pub fn evaluate_novelty_tournament(entries: &[Value]) -> Value {
    let mut survivors: Vec<(i64, i64, i64, i64, Value)> = Vec::new();
    let mut killed: Vec<Value> = Vec::new();
    let mut pivot_constraints: Vec<Value> = Vec::new();

    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let cand = obj.get("candidate").cloned().unwrap_or(Value::Null);
        let gate = obj.get("structural_gate").cloned().unwrap_or(Value::Null);
        let retrieved_count = obj
            .get("retrieved_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let raw_pros = obj.get("prosecution").unwrap_or(&Value::Null);
        let pros = normalize_prosecutor_verdict(raw_pros);

        let mut reasons: Vec<String> = Vec::new();
        if !gate.get("passed").and_then(Value::as_bool).unwrap_or(false) {
            reasons.push("failed deterministic structural novelty gate".to_string());
        }
        if retrieved_count == 0 {
            reasons.push(
                "zero retrieved prior-art neighbors (unverified novelty cannot pass)".to_string(),
            );
        }

        let Some(ref p) = pros else {
            reasons.push("missing or malformed adversarial prosecutor verdict".to_string());
            killed.push(json!({
                "candidate": cand,
                "structural_gate": gate,
                "prosecution": Value::Null,
                "hard_kill_reasons": reasons,
            }));
            continue;
        };

        let delta = p["mechanism_delta"].as_str().unwrap_or("");
        let sev = p["collision_severity"].as_str().unwrap_or("");
        let nov = p["scores"]["novelty"].as_i64().unwrap_or(0);
        let thy = p["scores"]["theoretical_depth"].as_i64().unwrap_or(0);
        let fal = p["scores"]["falsifiability"].as_i64().unwrap_or(0);
        let ab = p["scores"]["anti_ab_integrity"].as_i64().unwrap_or(0);
        let mean_x100 = (p["mean_score"].as_f64().unwrap_or(0.0) * 100.0).round() as i64;
        let overlap_x1000 = (gate
            .get("max_neighbor_overlap")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            * 1000.0)
            .round() as i64;

        if sev == "fatal" {
            reasons.push("fatal prior-art collision identified by prosecutor".to_string());
        }
        if !matches!(delta, "paradigm-shift" | "mechanism-level") {
            reasons.push(format!(
                "mechanism_delta={delta:?} does not meet mechanism-level CCF-A novelty bar"
            ));
        }
        if nov < MIN_CCFA_NOVELTY_SCORE {
            reasons.push(format!(
                "novelty {nov}/10 < CCF-A bar ({MIN_CCFA_NOVELTY_SCORE}/10)"
            ));
        }
        if thy < MIN_CCFA_THEORY_SCORE {
            reasons.push(format!(
                "theoretical_depth {thy}/10 < CCF-A bar ({MIN_CCFA_THEORY_SCORE}/10)"
            ));
        }
        if fal < MIN_CCFA_FALSIFIABILITY_SCORE {
            reasons.push(format!(
                "falsifiability {fal}/10 < CCF-A bar ({MIN_CCFA_FALSIFIABILITY_SCORE}/10)"
            ));
        }
        if ab < MIN_CCFA_ANTI_AB_SCORE {
            reasons.push(format!(
                "anti_ab_integrity {ab}/10 < CCF-A bar ({MIN_CCFA_ANTI_AB_SCORE}/10)"
            ));
        }

        if reasons.is_empty() {
            survivors.push((
                nov,
                thy,
                mean_x100,
                -overlap_x1000,
                json!({
                    "candidate": cand,
                    "structural_gate": gate,
                    "retrieved_count": retrieved_count,
                    "prosecution": p,
                }),
            ));
        } else {
            let title = cand
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let closest_ids: Vec<String> = p["closest_prior_art"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.get("title").and_then(Value::as_str).map(str::to_string))
                        .take(2)
                        .collect()
                })
                .unwrap_or_default();
            pivot_constraints.push(json!({
                "killed_title": title,
                "hard_kill_reasons": reasons,
                "colliding_prior_art": closest_ids,
                "elevation_directives": p["elevation_directives"],
            }));
            killed.push(json!({
                "candidate": cand,
                "structural_gate": gate,
                "retrieved_count": retrieved_count,
                "prosecution": p,
                "hard_kill_reasons": reasons,
            }));
        }
    }

    survivors.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.cmp(&a.3))
    });

    let ranked_survivors: Vec<Value> = survivors.into_iter().map(|t| t.4).collect();
    let winner = ranked_survivors.first().cloned().unwrap_or(Value::Null);
    let status = if winner.is_null() {
        "needs_pivot"
    } else {
        "winner_found"
    };

    json!({
        "status": status,
        "survivor_count": ranked_survivors.len(),
        "killed_count": killed.len(),
        "winner": winner,
        "ranked_survivors": ranked_survivors,
        "killed": killed,
        "pivot_constraints": pivot_constraints,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assumption_landscape_finds_shared_assumptions_and_benchmarks() {
        let matrix = vec![
            json!({
                "paper": "2401.00001",
                "method": "Dense cosine retrieval",
                "assumptions": "Assumes isotropic embedding geometry with uniform query variance",
                "evaluation_tasks": "HotpotQA, MuSiQue",
                "limitation": "Fails under anisotropic hubness"
            }),
            json!({
                "paper": "2402.00002",
                "method": "Query expansion reranking",
                "assumptions": "Assumes isotropic embedding space across multi-hop queries",
                "evaluation_tasks": "HotpotQA, 2WikiMultiHopQA",
                "limitation": "Degrades on bridge entities"
            }),
        ];
        let out = extract_assumption_landscape(&[], &matrix);
        let shared = out["shared_assumptions"].as_array().unwrap();
        assert!(shared
            .iter()
            .any(|r| r["concept"] == "isotropic" && r["paper_count"] == 2));
        assert!(shared
            .iter()
            .any(|r| r["concept"] == "embedding" && r["paper_count"] == 2));
        assert_eq!(out["evaluation_benchmarks"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn structural_gate_rejects_vague_heuristic_and_accepts_formal_unifying_candidate() {
        let gaps: HashSet<String> = ["gap_1".to_string()].into_iter().collect();
        let bad = json!({
            "operator": "assumption_inversion",
            "title": "Combine A and B for better retrieval",
            "linked_gap_id": "gap_1",
            "violated_assumption": "Prior work is slow",
            "theoretical_claim": "Our heuristic works better empirically on many tasks",
            "core_mechanism": "Plug module A into module B and tune weights",
            "novelty_claim": "First to combine A and B together on benchmark C",
            "distinguishing_ablation": "Remove module B to see score drop",
            "falsifiable_prediction": "Accuracy goes up by 2 points on dataset C",
            "why_prior_cannot_tune_around": "Prior work did not combine them",
            "adversarial_queries": ["short"]
        });
        let bad_res = structural_novelty_gate(&bad, &gaps, &[]);
        assert_eq!(bad_res["passed"], false);

        let good = json!({
            "operator": "unifying_abstraction",
            "title": "Spectral Anisotropy Conservation in Multi-Hop Dense Retrieval",
            "linked_gap_id": "gap_1",
            "violated_assumption": "All bi-encoder retrieval methods assume inner-product ranking is invariant to query-conditioned covariance anisotropy",
            "theoretical_claim": "Theorem 1 derives an exact closed-form upper bound on recall-at-k distortion proportional to the spectral condition ratio of the local tangent covariance",
            "core_mechanism": "Zero-parameter local spectral whitening projected strictly onto the top-r singular subspace identified by the Marchenko-Pastur edge",
            "novelty_claim": "Establishes exact spectral conservation linking bridge-entity collapse to rank-1 directional dominance rather than global mean shift",
            "distinguishing_ablation": "Compare local tangent spectral whitening against global ZCA whitening, mean-centering, and isotropic temperature scaling at matched runtime",
            "falsifiable_prediction": "Predicts recall gain correlates positively (Spearman rho > 0.6) with per-query top-1 eigenvalue share and vanishes on synthetically isotropized corpora",
            "why_prior_cannot_tune_around": "Scalar temperature and global centering preserve directional rank-1 anisotropy within query neighborhoods",
            "adversarial_queries": [
                "local spectral whitening dense retrieval anisotropy",
                "Marchenko Pastur embedding whitening multi-hop QA"
            ]
        });
        let good_res = structural_novelty_gate(&good, &gaps, &[]);
        assert_eq!(good_res["passed"], true, "errors={:?}", good_res["errors"]);
    }

    #[test]
    fn prosecutor_messages_include_method_excerpt_and_citations() {
        let cand = json!({"title": "Test Idea"});
        let neighbors = vec![json!({
            "arxiv_id": "2501.00001",
            "year": 2025,
            "venue": "NeurIPS",
            "citation_count": 320,
            "title": "Prior Method",
            "summary": "Abstract summary text.",
            "method_excerpt": "Section 3: We solve min_x L(x) via projected mirror descent."
        })];
        let msgs = build_adversarial_killer_messages(&cand, &neighbors, "NeurIPS", "en");
        let user = msgs[1]["content"].as_str().unwrap();
        assert!(user.contains("320 cites"), "{user}");
        assert!(user.contains("projected mirror descent"), "{user}");
    }

    #[test]
    fn tournament_hard_kills_incremental_and_ranks_true_breakthrough() {
        let entries = vec![
            json!({
                "candidate": {"id": "c1", "title": "A+B Stitch"},
                "structural_gate": {"passed": true, "max_neighbor_overlap": 0.15},
                "retrieved_count": 6,
                "prosecution": {
                    "mechanism_delta": "A+B-stitch",
                    "collision_severity": "partial",
                    "scores": {"novelty": 9, "theoretical_depth": 8, "falsifiability": 8, "significance": 8, "anti_ab_integrity": 8},
                    "kill_reasons": ["Glues two existing modules"],
                    "elevation_directives": ["Derive a unified theory"]
                }
            }),
            json!({
                "candidate": {"id": "c2", "title": "Mechanism Breakthrough"},
                "structural_gate": {"passed": true, "max_neighbor_overlap": 0.18},
                "retrieved_count": 8,
                "prosecution": {
                    "mechanism_delta": "mechanism-level",
                    "collision_severity": "none",
                    "scores": {"novelty": 8, "theoretical_depth": 8, "falsifiability": 8, "significance": 8, "anti_ab_integrity": 9},
                    "kill_reasons": [],
                    "elevation_directives": ["Add cross-architecture validation"]
                }
            }),
        ];
        let out = evaluate_novelty_tournament(&entries);
        assert_eq!(out["status"], "winner_found");
        assert_eq!(out["survivor_count"], 1);
        assert_eq!(out["killed_count"], 1);
        assert_eq!(out["winner"]["candidate"]["id"], "c2");
        assert_eq!(out["killed"][0]["prosecution"]["scores"]["novelty"], 4);
    }
}
