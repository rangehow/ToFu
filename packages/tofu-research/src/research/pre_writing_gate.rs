//! Pre-Writing Experiment Readiness Kill-Switch (including Model & Dataset
//! Frontier Currency), Top-5 Novelty Delta Matrix, and Authoritative BibTeX
//! Integrity Auditor.
//!
//! Three high-leverage CCF-A acceptance guardrails:
//!   1. `audit_pre_writing_readiness`: blocks drafting / submission before
//!      minimum empirical rigor exists (>=2 model families or datasets,
//!      contemporary baselines, paired statistical uncertainty, >=2 mechanism
//!      ablations, failure boundary, and current-generation models + peer-aligned
//!      benchmarks backed by `contracts/experiment_frontier_v1.json` and live
//!      peer-paper survey receipts).
//!   2. `build_novelty_delta_matrix`: extracts the Top-5 closest/recent concurrent
//!      papers from `.tofu/paper_novelty_audit.json` and checks explicit Related Work
//!      contrast coverage.
//!   3. `audit_bibtex_integrity`: parses `.bib` entries and verifies venue-inflation,
//!      required bibliographic fields, and authoritative Crossref/OpenAlex/arXiv cache matches.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::discovery_lit;

const FRONTIER_CONTRACT_RAW: &str =
    include_str!("../../../../contracts/experiment_frontier_v1.json");

#[derive(Debug, Clone, Deserialize)]
struct FrontierModelSpec {
    id: String,
    display_name: String,
    family: String,
    #[serde(default)]
    scale_tier: String,
    release_year: u32,
    release_month: u32,
    patterns: Vec<String>,
    #[serde(default)]
    superseded_by: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct FrontierBenchmarkSpec {
    id: String,
    display_name: String,
    domain: String,
    release_year: u32,
    patterns: Vec<String>,
    #[serde(default)]
    modern_peer_complements: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ExperimentFrontierContract {
    model_generations: Vec<FrontierModelSpec>,
    benchmarks: Vec<FrontierBenchmarkSpec>,
}

fn frontier_contract() -> &'static ExperimentFrontierContract {
    static CONTRACT: OnceLock<ExperimentFrontierContract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(FRONTIER_CONTRACT_RAW)
            .expect("contracts/experiment_frontier_v1.json must be valid JSON")
    })
}

/// Infer the target conference year from an explicit metadata year, a venue string
/// such as `"ACL 2027"` / `"ICML 2026"`, or `current_utc_year()`.
pub fn infer_target_year(venue_label: &str, meta_year: Option<u32>) -> u32 {
    if let Some(y) = meta_year.filter(|y| (2020..=2099).contains(y)) {
        return y;
    }
    static RE_YEAR: OnceLock<Regex> = OnceLock::new();
    let re = RE_YEAR.get_or_init(|| Regex::new(r"\b(20[2-9]\d)\b").expect("year regex"));
    if let Some(y) = re
        .captures(venue_label)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u32>().ok())
    {
        return y;
    }
    discovery_lit::current_utc_year().max(2026) as u32
}

// ── 1. Model & Dataset Frontier Currency + Pre-Writing Kill-Switch ──────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedModelGeneration {
    pub id: String,
    pub display_name: String,
    pub family: String,
    #[serde(default)]
    pub scale_tier: String,
    pub release_year: u32,
    pub release_month: u32,
    pub superseded: bool,
    #[serde(default)]
    pub superseded_by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedBenchmarkSuite {
    pub id: String,
    pub display_name: String,
    pub domain: String,
    pub release_year: u32,
    pub contemporary: bool,
    #[serde(default)]
    pub modern_peer_complements: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerExperimentalFrontier {
    pub reference_year: u32,
    pub peer_paper_count: usize,
    #[serde(default)]
    pub peer_models: Vec<DetectedModelGeneration>,
    #[serde(default)]
    pub peer_benchmarks: Vec<DetectedBenchmarkSuite>,
    pub peer_max_model_year: Option<u32>,
    pub peer_max_benchmark_year: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentCurrencyReport {
    pub reference_year: u32,
    pub current_generation_families: usize,
    pub superseded_model_count: usize,
    #[serde(default)]
    pub small_open_count: usize,
    #[serde(default)]
    pub large_open_count: usize,
    #[serde(default)]
    pub frontier_closed_count: usize,
    #[serde(default)]
    pub scale_diversity_advisory: Option<String>,
    pub contemporary_benchmark_count: usize,
    pub legacy_benchmark_count: usize,
    #[serde(default)]
    pub detected_models: Vec<DetectedModelGeneration>,
    #[serde(default)]
    pub detected_benchmarks: Vec<DetectedBenchmarkSuite>,
    #[serde(default)]
    pub peer_frontier: PeerExperimentalFrontier,
    #[serde(default)]
    pub recommended_model_upgrades: Vec<String>,
    #[serde(default)]
    pub recommended_benchmark_additions: Vec<String>,
}

/// Remove LaTeX comments, Related Work, Limitations, Ethical Considerations,
/// Future Work, and bibliography blocks so mere citations or future-work
/// mentions cannot falsely satisfy empirical model/dataset currency checks.
pub fn strip_non_empirical_tex_sections(raw: &str) -> String {
    let mut no_comments = String::with_capacity(raw.len());
    for line in raw.lines() {
        let bytes = line.as_bytes();
        let mut cut = line.len();
        for i in 0..bytes.len() {
            if bytes[i] == b'%' && (i == 0 || bytes[i - 1] != b'\\') {
                cut = i;
                break;
            }
        }
        no_comments.push_str(&line[..cut]);
        no_comments.push('\n');
    }

    // Truncate everything at \begin{thebibliography} or \bibliography{...}
    let body = if let Some(idx) = no_comments.find("\\begin{thebibliography}") {
        &no_comments[..idx]
    } else {
        &no_comments[..]
    };

    static RE_SEC: OnceLock<Regex> = OnceLock::new();
    let re_sec = RE_SEC.get_or_init(|| {
        Regex::new(r"(?i)\\section\*?\s*\{([^}]*)\}").expect("section heading regex")
    });
    let mut spans: Vec<(usize, usize, String)> = Vec::new();
    for cap in re_sec.captures_iter(body) {
        if let Some(m) = cap.get(0) {
            let title = cap
                .get(1)
                .map(|t| t.as_str().trim().to_ascii_lowercase())
                .unwrap_or_default();
            spans.push((m.start(), m.end(), title));
        }
    }
    if spans.is_empty() {
        return body.to_string();
    }

    let is_excluded_section = |title: &str| -> bool {
        title.contains("related work")
            || title.contains("prior work")
            || title.contains("background and related")
            || title.contains("limitation")
            || title.contains("future work")
            || title.contains("ethic")
            || title.contains("broader impact")
            || title.contains("societal impact")
            || title.contains("acknowledg")
            || title.contains("reference")
    };

    let mut out = String::with_capacity(body.len());
    out.push_str(&body[..spans[0].0]);
    for idx in 0..spans.len() {
        let start = spans[idx].0;
        let end = if idx + 1 < spans.len() {
            spans[idx + 1].0
        } else {
            body.len()
        };
        if !is_excluded_section(&spans[idx].2) {
            out.push_str(&body[start..end]);
        } else {
            out.push('\n');
        }
    }
    out
}

/// Mask matched character spans (replacing with spaces) so more specific tokens
/// like `"qwen3.5"` or `"mmlu-pro"` do not also match `"qwen3"` or `"mmlu"`.
fn match_and_mask_patterns(buf: &mut [u8], patterns: &[String]) -> bool {
    let mut matched = false;
    // Sort patterns longest-first for deterministic specificity
    let mut sorted: Vec<&str> = patterns.iter().map(String::as_str).collect();
    sorted.sort_by_key(|p| std::cmp::Reverse(p.len()));
    for pat in sorted {
        let pbytes = pat.as_bytes();
        if pbytes.is_empty() || pbytes.len() > buf.len() {
            continue;
        }
        let mut i = 0usize;
        while i + pbytes.len() <= buf.len() {
            if &buf[i..i + pbytes.len()] == pbytes {
                let left_ok = i == 0 || !buf[i - 1].is_ascii_alphanumeric();
                let right_end = i + pbytes.len();
                let pat_ends_delim = !pbytes[pbytes.len() - 1].is_ascii_alphanumeric();
                let right_ok = pat_ends_delim
                    || right_end == buf.len()
                    || !buf[right_end].is_ascii_alphanumeric();
                if left_ok && right_ok {
                    matched = true;
                    for b in &mut buf[i..right_end] {
                        *b = b' ';
                    }
                    i = right_end;
                    continue;
                }
            }
            i += 1;
        }
    }
    matched
}

fn effective_scale_tier(spec: &FrontierModelSpec) -> String {
    let raw = spec.scale_tier.trim();
    if !raw.is_empty() {
        return raw.to_string();
    }
    match spec.family.as_str() {
        "openai" | "anthropic" | "google_gemini" => "frontier_closed".to_string(),
        _ => "small_open".to_string(),
    }
}

/// Deterministically extract model generations and benchmarks from text using
/// `contracts/experiment_frontier_v1.json`, calibrated against `reference_year`.
pub fn detect_models_and_benchmarks(
    text: &str,
    reference_year: u32,
) -> (Vec<DetectedModelGeneration>, Vec<DetectedBenchmarkSuite>) {
    let contract = frontier_contract();
    let lower = text.to_ascii_lowercase();

    // 1. Model generations (match longest patterns first to avoid qwen3.5 -> qwen3 overlap)
    let mut model_buf = lower.as_bytes().to_vec();
    let mut model_order: Vec<&FrontierModelSpec> = contract.model_generations.iter().collect();
    model_order
        .sort_by_key(|m| std::cmp::Reverse(m.patterns.iter().map(String::len).max().unwrap_or(0)));
    let mut models = Vec::new();
    for spec in model_order {
        if match_and_mask_patterns(&mut model_buf, &spec.patterns) {
            let age_stale = reference_year.saturating_sub(spec.release_year) >= 2;
            let superseded = !spec.superseded_by.is_empty() || age_stale;
            models.push(DetectedModelGeneration {
                id: spec.id.clone(),
                display_name: spec.display_name.clone(),
                family: spec.family.clone(),
                scale_tier: effective_scale_tier(spec),
                release_year: spec.release_year,
                release_month: spec.release_month,
                superseded,
                superseded_by: spec.superseded_by.clone(),
            });
        }
    }
    models.sort_by(|a, b| {
        b.release_year
            .cmp(&a.release_year)
            .then_with(|| a.id.cmp(&b.id))
    });

    // 2. Benchmarks (match longest patterns first to avoid longbench-v2 -> longbench overlap)
    let mut bench_buf = lower.as_bytes().to_vec();
    let mut bench_order: Vec<&FrontierBenchmarkSpec> = contract.benchmarks.iter().collect();
    bench_order
        .sort_by_key(|b| std::cmp::Reverse(b.patterns.iter().map(String::len).max().unwrap_or(0)));
    let mut benchmarks = Vec::new();
    let min_contemporary_year = reference_year.saturating_sub(2);
    for spec in bench_order {
        if match_and_mask_patterns(&mut bench_buf, &spec.patterns) {
            let contemporary = spec.release_year >= min_contemporary_year;
            benchmarks.push(DetectedBenchmarkSuite {
                id: spec.id.clone(),
                display_name: spec.display_name.clone(),
                domain: spec.domain.clone(),
                release_year: spec.release_year,
                contemporary,
                modern_peer_complements: spec.modern_peer_complements.clone(),
            });
        }
    }
    benchmarks.sort_by(|a, b| {
        b.release_year
            .cmp(&a.release_year)
            .then_with(|| a.id.cmp(&b.id))
    });

    (models, benchmarks)
}

/// Extract recent peer papers' model generations and benchmark suites from
/// retrieved literature neighbors (`paper_novelty_audit`, survey `method_matrix`,
/// or `.tofu/peer_experiment_frontier.json`).
pub fn extract_peer_experimental_frontier(
    peer_records: &[Value],
    reference_year: u32,
) -> PeerExperimentalFrontier {
    let min_peer_year = reference_year.saturating_sub(1);
    let mut recent_blob = String::new();
    let mut recent_count = 0usize;
    for rec in peer_records {
        let yr = rec
            .get("year")
            .and_then(Value::as_u64)
            .map(|y| y as u32)
            .unwrap_or(reference_year);
        if yr < min_peer_year {
            continue;
        }
        recent_count += 1;
        for key in [
            "title",
            "abstract",
            "summary",
            "method_excerpt",
            "models_and_scales",
            "evaluation_tasks",
            "datasets",
        ] {
            if let Some(s) = rec.get(key).and_then(Value::as_str) {
                recent_blob.push(' ');
                recent_blob.push_str(s);
            }
        }
        recent_blob.push('\n');
    }
    let (peer_models, peer_benchmarks) = detect_models_and_benchmarks(&recent_blob, reference_year);
    let peer_max_model_year = peer_models.iter().map(|m| m.release_year).max();
    let peer_max_benchmark_year = peer_benchmarks.iter().map(|b| b.release_year).max();
    PeerExperimentalFrontier {
        reference_year,
        peer_paper_count: recent_count,
        peer_models,
        peer_benchmarks,
        peer_max_model_year,
        peer_max_benchmark_year,
    }
}

/// Serialize a concise peer-frontier summary JSON suitable for `.tofu/paper_novelty_audit.json`
/// and `.tofu/peer_experiment_frontier.json`.
pub fn build_peer_frontier_json(
    manuscript_empirical_text: &str,
    peer_records: &[Value],
    target_venue: &str,
    target_year: u32,
) -> Value {
    let ref_year = reference_year_for_audit(target_year);
    let peer = extract_peer_experimental_frontier(peer_records, ref_year);
    let (ms_models, ms_benchmarks) = detect_models_and_benchmarks(
        &strip_non_empirical_tex_sections(manuscript_empirical_text),
        ref_year,
    );
    let report = build_currency_report(ref_year, ms_models, ms_benchmarks, peer.clone());
    let (currency_gaps, currency_rx) = evaluate_currency_gaps(&report);
    json!({
        "schema": "tofu.research.peer_experiment_frontier/v1",
        "target_venue": target_venue,
        "target_year": target_year,
        "reference_year": ref_year,
        "currency_passed": currency_gaps.is_empty(),
        "currency_blocking_gaps": currency_gaps,
        "currency_prescriptions": currency_rx,
        "manuscript_currency": report,
        "peer_frontier": peer,
    })
}

fn reference_year_for_audit(target_year: u32) -> u32 {
    let now_year = discovery_lit::current_utc_year().max(2026) as u32;
    target_year.min(now_year)
}

fn build_currency_report(
    reference_year: u32,
    detected_models: Vec<DetectedModelGeneration>,
    detected_benchmarks: Vec<DetectedBenchmarkSuite>,
    peer_frontier: PeerExperimentalFrontier,
) -> ExperimentCurrencyReport {
    let current_fams: BTreeSet<&str> = detected_models
        .iter()
        .filter(|m| !m.superseded)
        .map(|m| m.family.as_str())
        .collect();
    let superseded_model_count = detected_models.iter().filter(|m| m.superseded).count();
    let small_open_count = detected_models
        .iter()
        .filter(|m| m.scale_tier == "small_open")
        .count();
    let large_open_count = detected_models
        .iter()
        .filter(|m| m.scale_tier == "large_open")
        .count();
    let frontier_closed_count = detected_models
        .iter()
        .filter(|m| m.scale_tier == "frontier_closed")
        .count();
    let scale_diversity_advisory =
        (small_open_count > 0 && large_open_count == 0 && frontier_closed_count == 0).then(|| {
            "scientific_bar.small_scale_open_only: all detected empirical models are small open-weight backbones (<=14B) with zero large open (>=26B) or frontier closed-source LLM validation; add at least one frontier validation slice (e.g. GPT-6.1 Terra / Gemini 4 Helium via authorized OAuth or a >=26B open model) before drafting so reviewers do not dock experimental_rigor for small-scale homogeneity."
                .to_string()
        });
    let peer_bench_ids: BTreeSet<&str> = peer_frontier
        .peer_benchmarks
        .iter()
        .map(|b| b.id.as_str())
        .collect();
    let contemporary_benchmark_count = detected_benchmarks
        .iter()
        .filter(|b| b.contemporary || peer_bench_ids.contains(b.id.as_str()))
        .count();
    let legacy_benchmark_count = detected_benchmarks
        .iter()
        .filter(|b| !b.contemporary && !peer_bench_ids.contains(b.id.as_str()))
        .count();

    let mut rec_models = BTreeSet::new();
    for m in detected_models.iter().filter(|m| m.superseded) {
        for s in &m.superseded_by {
            rec_models.insert(s.clone());
        }
    }
    for pm in peer_frontier.peer_models.iter().filter(|m| !m.superseded) {
        rec_models.insert(format!("{} ({} peer)", pm.display_name, pm.release_year));
    }

    let mut rec_benches = BTreeSet::new();
    for b in detected_benchmarks.iter().filter(|b| !b.contemporary) {
        for c in &b.modern_peer_complements {
            rec_benches.insert(c.clone());
        }
    }
    for pb in peer_frontier
        .peer_benchmarks
        .iter()
        .filter(|b| b.contemporary)
    {
        rec_benches.insert(format!("{} ({} peer)", pb.display_name, pb.release_year));
    }

    ExperimentCurrencyReport {
        reference_year,
        current_generation_families: current_fams.len(),
        superseded_model_count,
        small_open_count,
        large_open_count,
        frontier_closed_count,
        scale_diversity_advisory,
        contemporary_benchmark_count,
        legacy_benchmark_count,
        detected_models,
        detected_benchmarks,
        peer_frontier,
        recommended_model_upgrades: rec_models.into_iter().take(8).collect(),
        recommended_benchmark_additions: rec_benches.into_iter().take(8).collect(),
    }
}

fn evaluate_currency_gaps(report: &ExperimentCurrencyReport) -> (Vec<String>, Vec<String>) {
    let mut gaps = Vec::new();
    let mut rx = Vec::new();

    if !report.detected_models.is_empty() {
        let total_fams: BTreeSet<&str> = report
            .detected_models
            .iter()
            .map(|m| m.family.as_str())
            .collect();
        let superseded_names: Vec<String> = report
            .detected_models
            .iter()
            .filter(|m| m.superseded)
            .map(|m| format!("{} ({})", m.display_name, m.release_year))
            .collect();
        let current_names: Vec<String> = report
            .detected_models
            .iter()
            .filter(|m| !m.superseded)
            .map(|m| format!("{} ({})", m.display_name, m.release_year))
            .collect();
        let upgrade_hint = if report.recommended_model_upgrades.is_empty() {
            "current-generation same-scale open-weight models (e.g., Qwen3/3.5, Gemma-3/4, Ministral-3, Olmo-3, Llama-4)".to_string()
        } else {
            report.recommended_model_upgrades.join(", ")
        };

        if report.current_generation_families == 0 && report.superseded_model_count > 0 {
            gaps.push(format!(
                "pre_writing.superseded_main_backbones: all {} detected experiment model(s) are superseded legacy generations [{}] with 0 current-generation backbones as of {} (newer same-scale successors exist: {})",
                report.superseded_model_count,
                superseded_names.join(", "),
                report.reference_year,
                upgrade_hint
            ));
            rx.push(format!(
                "Audit recent peer papers and HuggingFace releases at the same parameter tier before freezing experiments; NEVER select main models solely from stale local disk caches. Upgrade main-experiment backbones to >=2 distinct current-generation families ({upgrade_hint})."
            ));
        } else if total_fams.len() >= 2
            && report.superseded_model_count >= 2
            && report.current_generation_families < 2
        {
            gaps.push(format!(
                "pre_writing.superseded_main_backbones: multi-family evaluation still relies predominantly on superseded models [{}] with only {} current-generation family [{}]; CCF-A requires >=2 distinct current-generation families when superseded backbones are present",
                superseded_names.join(", "),
                report.current_generation_families,
                current_names.join(", ")
            ));
            rx.push(format!(
                "Replace legacy backbones with >=2 distinct current-generation open-weight families ({upgrade_hint}) and relegate legacy models to an appendix cross-generation replication if retained."
            ));
        }

        if let (Some(peer_yr), Some(ms_max_yr)) = (
            report.peer_frontier.peer_max_model_year,
            report.detected_models.iter().map(|m| m.release_year).max(),
        ) {
            if peer_yr >= ms_max_yr.saturating_add(2) {
                gaps.push(format!(
                    "pre_writing.peer_model_lag: recent peer papers evaluate {peer_yr}-generation models while the manuscript's newest detected backbone is from {ms_max_yr}"
                ));
                rx.push(format!(
                    "Align main-experiment backbones with recent peer papers ({peer_yr} generation: {upgrade_hint})."
                ));
            }
        }
    }

    if !report.detected_benchmarks.is_empty()
        && report.contemporary_benchmark_count == 0
        && report.legacy_benchmark_count > 0
    {
        let legacy_names: Vec<String> = report
            .detected_benchmarks
            .iter()
            .filter(|b| !b.contemporary)
            .map(|b| format!("{} ({})", b.display_name, b.release_year))
            .collect();
        let bench_hint = if report.recommended_benchmark_additions.is_empty() {
            "a contemporary 2024-2026 peer benchmark from recent top-venue papers".to_string()
        } else {
            report.recommended_benchmark_additions.join(", ")
        };
        gaps.push(format!(
            "pre_writing.legacy_only_benchmarks: all {} detected benchmark(s) are legacy suites [{}] with 0 contemporary peer benchmarks (>= {}); add at least one modern peer benchmark ({})",
            report.legacy_benchmark_count,
            legacy_names.join(", "),
            report.reference_year.saturating_sub(2),
            bench_hint
        ));
        rx.push(format!(
            "Inspect recent 12-18 month peer papers at the target venue and add at least one contemporary benchmark alongside classic datasets (e.g. {bench_hint})."
        ));
    }

    (gaps, rx)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScientificBarAudit {
    pub claims_efficiency_or_speed: bool,
    pub has_execution_cost_metrics: bool,
    #[serde(default)]
    pub inert_named_mechanism_signals: Vec<String>,
    /// `"official_or_mixed"` | `"reimplemented_only"` | `"unspecified"`
    pub baseline_provenance: String,
    #[serde(default)]
    pub blocking_gaps: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub prescriptions: Vec<String>,
}

/// Deterministic Pillar-7 scientific bar audit verifying:
/// 1. Iso-cost honesty (efficiency/latency claims must report actual execution cost, not just step/retry caps),
/// 2. Named-mechanism causal non-inertness (detecting headline mechanisms explicitly reported as tying
///    trivial substitutes such as uniform FIFO or random selection), and
/// 3. Baseline fidelity provenance (flagging reimplementation-only comparisons for fidelity/official checks).
pub fn audit_scientific_bar(full_corpus: &str, empirical_corpus: &str) -> ScientificBarAudit {
    let full_lc = full_corpus.to_ascii_lowercase();
    let emp_lc = empirical_corpus.to_ascii_lowercase();

    // Inspect opening pitch (title + abstract + first 4k chars) for efficiency/latency claims.
    let opening: String = full_lc.chars().take(4_000).collect();
    let claims_efficiency_or_speed = [
        "efficiency",
        "speedup",
        "faster",
        "lower latency",
        "reduces latency",
        "latency reduction",
        "cost-effective",
        "reduces cost",
        "reduces waste",
    ]
    .iter()
    .any(|kw| opening.contains(kw));

    // Strip \begin{abstract}...\end{abstract} and \title{...} so marketing words like
    // "lowers latency" in the Abstract cannot satisfy empirical execution-cost measurement.
    static RE_ABS_TITLE: OnceLock<Regex> = OnceLock::new();
    let re_abs_title = RE_ABS_TITLE.get_or_init(|| {
        Regex::new(r"(?is)\\begin\{abstract\}[\s\S]*?\\end\{abstract\}|\\title\{[^}]*\}")
            .expect("abs title strip regex")
    });
    let emp_no_pitch = re_abs_title.replace_all(&emp_lc, " ");

    let has_execution_cost_metrics = [
        "wall-clock",
        "wall clock",
        "latency",
        "seconds",
        "s/q",
        "ms/q",
        "tokens/q",
        "total tokens",
        "prompt tokens",
        "flops",
        "throughput",
        "gpu-hours",
        "cost ($",
        "usd",
        "\\mathrm{s}",
    ]
    .iter()
    .any(|kw| emp_no_pitch.contains(kw));

    let inert_patterns = [
        "ties uniform fifo",
        "tie identically",
        "identical to fifo",
        "ties fifo",
        "matches fifo",
        "no gain over fifo",
        "no improvement over fifo",
        "ties random",
        "matches random",
        "indistinguishable from uniform",
        "empirically inert",
    ];
    let mut inert_named_mechanism_signals: Vec<String> = inert_patterns
        .iter()
        .filter(|pat| full_lc.contains(**pat))
        .map(|s| (*s).to_string())
        .collect();
    inert_named_mechanism_signals.sort();
    inert_named_mechanism_signals.dedup();

    let mentions_reimpl = [
        "reimplemented",
        "reimplementation",
        "matched-json harness",
        "matched-interface",
        "adapted into our harness",
        "rather than official external codebases",
    ]
    .iter()
    .any(|kw| full_lc.contains(kw));
    let mentions_official = [
        "official implementation",
        "official codebase",
        "official repository",
        "official repo",
        "authors' code",
        "authors' official",
        "upstream implementation",
    ]
    .iter()
    .any(|kw| full_lc.contains(kw));
    let baseline_provenance = if mentions_official && !full_lc.contains("rather than official") {
        "official_or_mixed".to_string()
    } else if mentions_reimpl {
        "reimplemented_only".to_string()
    } else {
        "unspecified".to_string()
    };

    let mut blocking_gaps = Vec::new();
    let mut warnings = Vec::new();
    let mut prescriptions = Vec::new();

    if claims_efficiency_or_speed && !has_execution_cost_metrics {
        blocking_gaps.push(
            "scientific_bar.efficiency_claim_without_execution_cost: opening claims efficiency/latency/cost gains without reporting matched execution-cost metrics (wall-clock latency, total tokens, or FLOPs) in empirical sections".to_string(),
        );
        prescriptions.push(
            "Measure and report wall-clock latency, total inference tokens, or tool-call cost across all compared arms (iso-cost curves), or remove efficiency/latency claims.".to_string(),
        );
    }

    if !inert_named_mechanism_signals.is_empty() {
        warnings.push(format!(
            "scientific_bar.inert_named_mechanism: manuscript reports a mechanism tying a trivial substitute ({}); verify that the title, abstract, and headline contributions are anchored on the empirically active causal driver rather than an inert sub-component",
            inert_named_mechanism_signals.join(", ")
        ));
        prescriptions.push(
            "Either re-anchor the paper's headline thesis on the component whose ablation drives the observed gain (demoting the tied component to an honest secondary ablation), or upgrade the algorithm/regime so the named mechanism yields a statistically significant advantage over FIFO/uniform.".to_string(),
        );
    }

    if baseline_provenance == "reimplemented_only" {
        warnings.push(
            "scientific_bar.reimplemented_baselines_only: competing external baselines appear to be reimplemented inside a custom harness without an official-codebase reference check; verify reproduction fidelity against published numbers or run at least one official upstream implementation at matched token/latency cost".to_string(),
        );
        prescriptions.push(
            "Run at least one official upstream competitor codebase (or report a verified reproduction sanity check + iso-cost curve) to rule out harness-artifact collapse.".to_string(),
        );
    }

    ScientificBarAudit {
        claims_efficiency_or_speed,
        has_execution_cost_metrics,
        inert_named_mechanism_signals,
        baseline_provenance,
        blocking_gaps,
        warnings,
        prescriptions,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PreWritingEvidenceInput {
    pub target_venue: String,
    pub target_year: u32,
    pub distinct_model_families: usize,
    pub distinct_datasets: usize,
    pub baseline_count: usize,
    pub contemporary_baseline_count: usize,
    pub has_statistical_uncertainty: bool,
    pub ablation_count: usize,
    pub has_failure_boundary: bool,
    #[serde(default)]
    pub currency: ExperimentCurrencyReport,
    #[serde(default)]
    pub scientific_bar: ScientificBarAudit,
    #[serde(default)]
    pub discovered_artifacts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreWritingGateVerdict {
    pub ready_to_draft: bool,
    pub decision: String, // "READY_TO_DRAFT" | "RETURN_TO_FOUNDRY"
    pub pillars_passed: usize,
    pub pillars_total: usize,
    pub evidence: PreWritingEvidenceInput,
    #[serde(default)]
    pub currency_blocking_gaps: Vec<String>,
    #[serde(default)]
    pub blocking_gaps: Vec<String>,
    #[serde(default)]
    pub foundry_prescriptions: Vec<String>,
}

/// Evaluate the 6 mandatory CCF-A empirical readiness pillars before drafting LaTeX
/// (including Model & Dataset Frontier Currency against `contracts/experiment_frontier_v1.json`
/// and retrieved peer-paper experimental setups).
pub fn audit_pre_writing_readiness(ev: PreWritingEvidenceInput) -> PreWritingGateVerdict {
    let mut blocking_gaps = Vec::new();
    let mut prescriptions = Vec::new();
    let mut passed = 0usize;

    // Pillar 1: Breadth (>=2 distinct model families OR >=2 distinct datasets/domains)
    if ev.distinct_model_families >= 2 || ev.distinct_datasets >= 2 {
        passed += 1;
    } else {
        blocking_gaps.push(format!(
            "pre_writing.single_family_single_dataset: only {} model family(ies) and {} dataset(s) detected (CCF-A requires >=2 independent model families or >=2 distinct benchmarks)",
            ev.distinct_model_families, ev.distinct_datasets
        ));
        prescriptions.push(
            "Run a paired replication on a second independent current-generation open-weight model family (e.g. Qwen3/3.5, Gemma-3/4, Ministral-3, Olmo-3) or a second out-of-domain benchmark before writing."
                .to_string(),
        );
    }

    // Pillar 2: Contemporary strong baselines (>=3 baselines incl. >=1 within 18-24 months)
    if ev.baseline_count >= 3 && ev.contemporary_baseline_count >= 1 {
        passed += 1;
    } else {
        blocking_gaps.push(format!(
            "pre_writing.weak_or_stale_baselines: detected {} total baseline(s) and {} contemporary baseline(s) (require >=3 baselines with >=1 recent {}-{} SOTA comparator)",
            ev.baseline_count,
            ev.contemporary_baseline_count,
            ev.target_year.saturating_sub(2),
            ev.target_year
        ));
        prescriptions.push(
            "Add at least one budget-matched contemporary SOTA baseline from the past 18 months before drafting."
                .to_string(),
        );
    }

    // Pillar 3: Paired statistical significance & uncertainty quantification
    if ev.has_statistical_uncertainty {
        passed += 1;
    } else {
        blocking_gaps.push(
            "pre_writing.missing_statistical_uncertainty: no paired p-values, bootstrap 95% CIs, or multi-seed variance found in experiment artifacts"
                .to_string(),
        );
        prescriptions.push(
            "Compute multi-seed mean±SD or exact paired McNemar/Wilcoxon p-values + bootstrap 95% CIs across all headline contrasts."
                .to_string(),
        );
    }

    // Pillar 4: Mechanism-isolating ablations (>=2 controlled contrasts)
    if ev.ablation_count >= 2 {
        passed += 1;
    } else {
        blocking_gaps.push(format!(
            "pre_writing.insufficient_ablations: only {} mechanism ablation(s) found (require >=2 controlled ablations isolating the proposed mechanism from confounds)",
            ev.ablation_count
        ));
        prescriptions.push(
            "Run at least two component/budget-matched ablations (e.g. removing the core gate/priority rule while keeping compute fixed)."
                .to_string(),
        );
    }

    // Pillar 5: Candid failure boundary / negative regime
    if ev.has_failure_boundary {
        passed += 1;
    } else {
        blocking_gaps.push(
            "pre_writing.missing_failure_boundary: no explicit failure mode, negative boundary, or crossover breakdown analysis documented"
                .to_string(),
        );
        prescriptions.push(
            "Identify and empirically test at least one regime where the proposed method breaks down or offers zero surplus."
                .to_string(),
        );
    }

    // Pillar 6: Model & Dataset Frontier Currency (anti-stale-cache & peer-alignment guardrail)
    let (currency_blocking_gaps, currency_rx) = evaluate_currency_gaps(&ev.currency);
    if currency_blocking_gaps.is_empty() {
        passed += 1;
    } else {
        blocking_gaps.extend(currency_blocking_gaps.iter().cloned());
        prescriptions.extend(currency_rx);
    }

    // Pillar 7: Scientific Bar — Claim-to-Mechanism Causal Isolation & Iso-Cost Honesty
    if ev.scientific_bar.blocking_gaps.is_empty() {
        passed += 1;
    } else {
        blocking_gaps.extend(ev.scientific_bar.blocking_gaps.iter().cloned());
    }
    prescriptions.extend(ev.scientific_bar.prescriptions.iter().cloned());
    if let Some(ref adv) = ev.currency.scale_diversity_advisory {
        if !prescriptions.iter().any(|p| p == adv) {
            prescriptions.push(adv.clone());
        }
    }

    let ready = blocking_gaps.is_empty();
    PreWritingGateVerdict {
        ready_to_draft: ready,
        decision: if ready {
            "READY_TO_DRAFT".to_string()
        } else {
            "RETURN_TO_FOUNDRY".to_string()
        },
        pillars_passed: passed,
        pillars_total: 7,
        evidence: ev,
        currency_blocking_gaps,
        blocking_gaps,
        foundry_prescriptions: prescriptions,
    }
}

fn load_peer_frontier_from_project(
    project_dir: &Path,
    reference_year: u32,
) -> PeerExperimentalFrontier {
    // Prefer dedicated `.tofu/peer_experiment_frontier.json`, then `.tofu/paper_novelty_audit.json`.
    for rel in [
        ".tofu/peer_experiment_frontier.json",
        ".tofu/paper_novelty_audit.json",
    ] {
        let p = project_dir.join(rel);
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(pf) = v.get("peer_frontier") {
            if let Ok(parsed) = serde_json::from_value::<PeerExperimentalFrontier>(pf.clone()) {
                if parsed.peer_paper_count > 0
                    || !parsed.peer_models.is_empty()
                    || !parsed.peer_benchmarks.is_empty()
                {
                    return parsed;
                }
            }
        }
        let mut records = Vec::new();
        for key in ["missing_key_papers", "closest_prior_work", "prior_work"] {
            if let Some(arr) = v.get(key).and_then(Value::as_array) {
                records.extend(arr.iter().cloned());
            }
        }
        if !records.is_empty() {
            return extract_peer_experimental_frontier(&records, reference_year);
        }
    }
    PeerExperimentalFrontier {
        reference_year,
        ..PeerExperimentalFrontier::default()
    }
}

fn count_contemporary_baseline_citations(text: &str, min_recent_year: u32, max_year: u32) -> usize {
    static RE_CITE_YR: OnceLock<Regex> = OnceLock::new();
    let re = RE_CITE_YR.get_or_init(|| {
        Regex::new(r"(?i)(?:\\cite[a-z]*\*?(?:\[[^\]]*\])*\{[^}]*(20[2-9]\d)[^}]*\}|\([A-Z][A-Za-z\s.&,-]{1,40}(20[2-9]\d)\))")
            .expect("contemporary citation regex")
    });
    let mut hits = BTreeSet::new();
    for cap in re.captures_iter(text) {
        let yr_str = cap.get(1).or_else(|| cap.get(2)).map(|m| m.as_str());
        if let Some(y) = yr_str.and_then(|s| s.parse::<u32>().ok()) {
            if (min_recent_year..=max_year).contains(&y) {
                hits.insert(
                    cap.get(0)
                        .map(|m| m.as_str().to_string())
                        .unwrap_or_default(),
                );
            }
        }
    }
    hits.len()
}

/// Strip free-text third-party document fields (e.g. external paper titles/abstracts
/// inside wild-corpus audit manifests such as `{"papers": [{"title": "..."}]}`) so
/// third-party metadata never masquerades as benchmarks or backbones evaluated by
/// this manuscript while preserving all top-level experiment summaries and metrics.
fn sanitize_json_for_empirical_currency(raw: &str) -> String {
    let Ok(mut val) = serde_json::from_str::<Value>(raw) else {
        return raw.to_string();
    };
    fn strip_nested_doc_blobs(node: &mut Value, inside_record_array: bool) {
        const RECORD_ARRAY_KEYS: &[&str] = &[
            "papers",
            "instances",
            "records",
            "samples",
            "items",
            "corpus",
            "missing_key_papers",
            "closest_prior_art",
            "prior_work",
            "documents",
        ];
        const THIRD_PARTY_TEXT_KEYS: &[&str] = &[
            "title",
            "abstract",
            "raw_text",
            "reason",
            "prompt",
            "response",
            "bibtex",
            "rebuttal_note",
            "figure_tex",
            "layout_tex",
        ];
        match node {
            Value::Object(map) => {
                if inside_record_array {
                    for &k in THIRD_PARTY_TEXT_KEYS {
                        map.remove(k);
                    }
                }
                for (k, v) in map.iter_mut() {
                    let is_rec_arr = inside_record_array
                        || RECORD_ARRAY_KEYS
                            .iter()
                            .any(|rk| k.eq_ignore_ascii_case(rk));
                    strip_nested_doc_blobs(v, is_rec_arr);
                }
            }
            Value::Array(arr) => {
                for item in arr.iter_mut() {
                    strip_nested_doc_blobs(item, inside_record_array);
                }
            }
            _ => {}
        }
    }
    strip_nested_doc_blobs(&mut val, false);
    serde_json::to_string(&val).unwrap_or_else(|_| raw.to_string())
}

/// Auto-discover empirical readiness & model/dataset currency signals from a
/// workspace's experiment summaries, markdown logs, peer-frontier receipts, and
/// TeX sources (deterministic, zero network calls).
pub fn discover_pre_writing_evidence(
    project_dir: &Path,
    target_venue: &str,
    target_year: u32,
    extra_text: &str,
) -> PreWritingEvidenceInput {
    let mut full_corpus = extra_text.to_string();
    let mut empirical_corpus = strip_non_empirical_tex_sections(extra_text);
    let mut artifacts = Vec::new();
    let mut candidate_paths = Vec::new();
    for rel_dir in ["results", "data", "analysis", "reports", "."] {
        let dir = project_dir.join(rel_dir);
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten().take(48) {
            let p = entry.path();
            if p.is_file() {
                candidate_paths.push(p);
            } else if p.is_dir() && matches!(rel_dir, "results" | "data") {
                if let Ok(sub_rd) = std::fs::read_dir(&p) {
                    for sub in sub_rd.flatten().take(24) {
                        let sp = sub.path();
                        if sp.is_file() {
                            candidate_paths.push(sp);
                        }
                    }
                }
            }
        }
    }
    for p in candidate_paths {
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if matches!(ext, "json" | "md" | "csv" | "tex") {
            if let Ok(meta) = p.metadata() {
                if meta.len() <= 256_000 {
                    if let Ok(txt) = std::fs::read_to_string(&p) {
                        if let Ok(rel) = p.strip_prefix(project_dir) {
                            artifacts.push(rel.to_string_lossy().replace('\\', "/"));
                        }
                        full_corpus.push('\n');
                        full_corpus.push_str(&txt);
                        empirical_corpus.push('\n');
                        if ext == "tex" {
                            empirical_corpus.push_str(&strip_non_empirical_tex_sections(&txt));
                        } else if ext == "json" {
                            empirical_corpus.push_str(&sanitize_json_for_empirical_currency(&txt));
                        } else {
                            empirical_corpus.push_str(&txt);
                        }
                    }
                }
            }
        }
    }

    let ref_year = reference_year_for_audit(target_year);
    let (detected_models, detected_benchmarks) =
        detect_models_and_benchmarks(&empirical_corpus, ref_year);
    let peer_frontier = load_peer_frontier_from_project(project_dir, ref_year);
    let currency = build_currency_report(
        ref_year,
        detected_models,
        detected_benchmarks,
        peer_frontier,
    );

    let lower = full_corpus.to_ascii_lowercase();
    let empirical_lower = empirical_corpus.to_ascii_lowercase();

    let distinct_model_families = currency
        .detected_models
        .iter()
        .map(|m| m.family.as_str())
        .collect::<BTreeSet<_>>()
        .len();

    // Count contract benchmarks + bespoke domain suites (e.g. post-cutoff / synthetic / domain corpora)
    let mut dataset_names: BTreeSet<String> = currency
        .detected_benchmarks
        .iter()
        .map(|b| b.id.clone())
        .collect();
    for extra_ds in [
        "ships200",
        "natural_wiki",
        "wiki200",
        "c200",
        "post-cutoff",
        "pubmed",
    ] {
        if empirical_lower.contains(extra_ds) {
            dataset_names.insert(extra_ds.to_string());
        }
    }
    let distinct_datasets = dataset_names.len();

    let baseline_markers = [
        "grpo",
        "ppo",
        "taud",
        "doremi",
        "pcgrad",
        "dwa",
        "gradnorm",
        "kendall",
        "llmcompiler",
        "autogen",
        "metagpt",
        "conductor",
        "react",
        "bm25",
        "splade",
        "carmel",
        "de-moura",
        "demoura",
        "fp32",
        "bf16",
        "adamw",
        "serial",
        "naive_parallel",
        "width_capped",
        "static_deleg",
        "snapkv",
        "h2o",
        "streamingllm",
    ];
    let baseline_count = baseline_markers
        .iter()
        .filter(|b| empirical_lower.contains(**b))
        .count();

    let min_recent_year = ref_year.saturating_sub(2);
    let contemporary_baseline_count = count_contemporary_baseline_citations(
        &full_corpus,
        min_recent_year,
        target_year.max(ref_year),
    )
    .max(usize::from(
        currency.contemporary_benchmark_count > 0 && baseline_count >= 2,
    ));

    let has_statistical_uncertainty = lower.contains("mcnemar")
        || lower.contains("wilcoxon")
        || lower.contains("bootstrap")
        || lower.contains("95% ci")
        || lower.contains("ci95")
        || lower.contains("\\pm")
        || lower.contains("p-value")
        || lower.contains("p =")
        || lower.contains("p{=}");

    let ablation_markers = [
        "ablation",
        "ablate",
        "double dissociation",
        "factorial",
        "disentangl",
        "sensitivity",
        "credit_off",
        "gate_off",
        "downstream",
        "deconfound",
        "matched-budget",
        "budget-matched",
        "retry-matched",
    ];
    let ablation_count = ablation_markers
        .iter()
        .filter(|a| lower.contains(**a))
        .count();

    let has_failure_boundary = lower.contains("failure")
        || lower.contains("negative boundary")
        || lower.contains("breaks down")
        || lower.contains("collapse")
        || lower.contains("limitations")
        || lower.contains("error taxonomy")
        || lower.contains("boundary");

    let mut scientific_bar = audit_scientific_bar(&full_corpus, &empirical_corpus);
    if let Some(ref adv) = currency.scale_diversity_advisory {
        scientific_bar.warnings.push(adv.clone());
    }

    PreWritingEvidenceInput {
        target_venue: target_venue.to_string(),
        target_year,
        distinct_model_families,
        distinct_datasets,
        baseline_count,
        contemporary_baseline_count,
        has_statistical_uncertainty,
        ablation_count,
        has_failure_boundary,
        currency,
        scientific_bar,
        discovered_artifacts: artifacts.into_iter().take(24).collect(),
    }
}

// ── 2. Top-5 Concurrent Novelty Delta Matrix ────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoveltyDeltaRow {
    pub title: String,
    pub year: Option<u32>,
    pub venue_or_source: String,
    pub overlap_risk: String,
    pub contrasted_in_related_work: bool,
    pub core_difference_required: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NoveltyDeltaMatrix {
    pub active: bool,
    pub rows: Vec<NoveltyDeltaRow>,
    pub uncontrasted_count: usize,
    pub markdown_table: String,
}

/// Build a structured Top-K Novelty Delta Matrix from `.tofu/paper_novelty_audit.json`
/// and check whether each closest concurrent work is explicitly contrasted in Related Work.
pub fn build_novelty_delta_matrix(
    novelty_receipt: &Value,
    related_work_or_full_tex: &str,
    max_rows: usize,
) -> NoveltyDeltaMatrix {
    let candidates = novelty_receipt
        .get("closest_prior_work")
        .or_else(|| novelty_receipt.get("closest_papers"))
        .or_else(|| novelty_receipt.get("overlapping_papers"))
        .or_else(|| novelty_receipt.get("prior_work"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if candidates.is_empty() {
        return NoveltyDeltaMatrix::default();
    }
    let tex_lower = related_work_or_full_tex.to_ascii_lowercase();
    let mut rows = Vec::new();
    for item in candidates.iter().take(max_rows.max(1)) {
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Untitled")
            .trim()
            .to_string();
        let year = item.get("year").and_then(Value::as_u64).map(|y| y as u32);
        let venue = item
            .get("venue")
            .or_else(|| item.get("source"))
            .and_then(Value::as_str)
            .unwrap_or("arXiv")
            .trim()
            .to_string();
        let overlap = item
            .get("overlap_risk")
            .or_else(|| item.get("similarity"))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => format!("{n}"),
                _ => "high".to_string(),
            })
            .unwrap_or_else(|| "medium".to_string());
        let diff = item
            .get("delta")
            .or_else(|| item.get("distinction"))
            .or_else(|| item.get("why_relevant"))
            .and_then(Value::as_str)
            .unwrap_or("Explicitly contrast mechanism, assumptions, and experimental setting.")
            .trim()
            .to_string();

        // Check whether either an author surname, acronym, or >=2 significant title tokens appear in the manuscript
        let sig_tokens: Vec<String> = title
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| t.len() >= 5)
            .map(|t| t.to_ascii_lowercase())
            .collect();
        let hits = sig_tokens
            .iter()
            .filter(|t| tex_lower.contains(t.as_str()))
            .count();
        let author_hit = item
            .get("first_author")
            .or_else(|| item.get("authors"))
            .and_then(Value::as_str)
            .and_then(|a| a.split_whitespace().last())
            .filter(|s| s.len() >= 4)
            .is_some_and(|surname| tex_lower.contains(&surname.to_ascii_lowercase()));
        let contrasted = author_hit || hits >= 2 || (sig_tokens.len() == 1 && hits == 1);

        rows.push(NoveltyDeltaRow {
            title,
            year,
            venue_or_source: venue,
            overlap_risk: overlap,
            contrasted_in_related_work: contrasted,
            core_difference_required: diff,
        });
    }

    let uncontrasted_count = rows
        .iter()
        .filter(|r| !r.contrasted_in_related_work)
        .count();
    let mut md = String::from(
        "| Closest Prior / Concurrent Work | Year | Venue | Overlap | Contrasted in MS? | Required Distinction |\n\
         |---|---|---|---|---|---|\n",
    );
    for r in &rows {
        md.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            r.title.replace('|', "/"),
            r.year.map(|y| y.to_string()).unwrap_or_else(|| "-".into()),
            r.venue_or_source.replace('|', "/"),
            r.overlap_risk,
            if r.contrasted_in_related_work {
                "YES"
            } else {
                "MISSING"
            },
            r.core_difference_required.replace('|', "/"),
        ));
    }

    NoveltyDeltaMatrix {
        active: true,
        rows,
        uncontrasted_count,
        markdown_table: md,
    }
}

// ── 3. Authoritative BibTeX Integrity & Venue-Inflation Auditor ─────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedBibRecord {
    pub key: String,
    pub entry_type: String,
    pub title: String,
    pub author: String,
    pub year: Option<u32>,
    pub venue: String,
    pub doi: Option<String>,
    pub eprint: Option<String>,
    pub pages: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BibIntegrityAudit {
    pub active: bool,
    pub passed: bool,
    pub total_entries: usize,
    pub verified_external_count: usize,
    #[serde(default)]
    pub venue_inflation_warnings: Vec<String>,
    #[serde(default)]
    pub missing_field_warnings: Vec<String>,
    #[serde(default)]
    pub blocking_errors: Vec<String>,
}

fn extract_bib_field(body: &str, field: &str) -> Option<String> {
    let re = Regex::new(&format!(r"(?is)\b{field}\s*=\s*(?:\{{((?:[^{{}}]|(?:\{{[^{{}}]*\}}))*)\}}|\x22([^\x22]*)\x22|(\d{{4}}))")).ok()?;
    let cap = re.captures(body)?;
    let val = cap
        .get(1)
        .or_else(|| cap.get(2))
        .or_else(|| cap.get(3))?
        .as_str()
        .replace(['\n', '\r'], " ");
    let clean = val
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(['{', '}'], "");
    (!clean.is_empty()).then_some(clean)
}

/// Parse BibTeX records deterministically with balanced braces.
pub fn parse_bib_records(bib_raw: &str) -> Vec<ParsedBibRecord> {
    static RE_START: OnceLock<Regex> = OnceLock::new();
    let re = RE_START.get_or_init(|| {
        Regex::new(r"@([A-Za-z]+)\s*\{\s*([^,\s\}]+)\s*,").expect("valid static regex: bib_start")
    });
    let mut records = Vec::new();
    let bytes = bib_raw.as_bytes();
    for cap in re.captures_iter(bib_raw) {
        let entry_type = cap[1].to_ascii_lowercase();
        if matches!(entry_type.as_str(), "comment" | "preamble" | "string") {
            continue;
        }
        let key = cap[2].trim().to_string();
        let Some(whole) = cap.get(0) else {
            continue;
        };
        let body_start = whole.end();
        let mut depth = 1i32;
        let mut i = body_start;
        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        let body_end = if depth == 0 {
            i.saturating_sub(1).max(body_start)
        } else {
            bytes.len()
        };
        let body = &bib_raw[body_start..body_end];
        let title = extract_bib_field(body, "title").unwrap_or_default();
        let author = extract_bib_field(body, "author").unwrap_or_default();
        let year = extract_bib_field(body, "year").and_then(|y| y.parse::<u32>().ok());
        let venue = extract_bib_field(body, "booktitle")
            .or_else(|| extract_bib_field(body, "journal"))
            .or_else(|| extract_bib_field(body, "howpublished"))
            .unwrap_or_default();
        let doi = extract_bib_field(body, "doi");
        let eprint = extract_bib_field(body, "eprint");
        let pages = extract_bib_field(body, "pages");
        records.push(ParsedBibRecord {
            key,
            entry_type,
            title,
            author,
            year,
            venue,
            doi,
            eprint,
            pages,
        });
    }
    records
}

fn title_token_jaccard(a: &str, b: &str) -> f64 {
    let tok = |s: &str| -> BTreeSet<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 3)
            .map(|w| w.to_ascii_lowercase())
            .collect()
    };
    let sa = tok(a);
    let sb = tok(b);
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count() as f64;
    let union = sa.union(&sb).count() as f64;
    inter / union.max(1.0)
}

/// Audit BibTeX metadata hygiene, venue inflation (arXiv/workshop mislabeled as main conference),
/// and cross-check against authoritative Crossref/OpenAlex/arXiv cache records when supplied.
pub fn audit_bibtex_integrity(
    bib_raw: &str,
    verified_cache: Option<&BTreeMap<String, Value>>,
) -> BibIntegrityAudit {
    let records = parse_bib_records(bib_raw);
    if records.is_empty() {
        return BibIntegrityAudit::default();
    }
    let mut blocking_errors = Vec::new();
    let mut venue_warnings = Vec::new();
    let mut field_warnings = Vec::new();
    let mut verified_external_count = 0usize;

    let main_conf_tags = [
        "icml", "neurips", "nips", "iclr", "acl", "emnlp", "naacl", "cvpr", "iccv", "aaai",
        "ijcai", "sigir", "kdd", "www",
    ];

    for r in &records {
        if r.title.is_empty() || r.author.is_empty() || r.year.is_none() {
            field_warnings.push(format!(
                "bib.incomplete_entry: '{}' missing required title/author/year",
                r.key
            ));
        }
        let v_lower = r.venue.to_ascii_lowercase();
        let claims_main_conf = main_conf_tags.iter().any(|t| v_lower.contains(t));
        let is_arxiv_venue = v_lower.contains("arxiv") || v_lower.contains("corr");

        // Offline anomaly: `@inproceedings` citing arXiv as journal/booktitle without real proceedings
        if r.entry_type == "inproceedings" && is_arxiv_venue && !claims_main_conf {
            venue_warnings.push(format!(
                "bib.arxiv_typed_as_inproceedings: '{}' is @inproceedings with venue '{}' (use @article/@misc for preprints)",
                r.key, r.venue
            ));
        }

        // Cross-check against authoritative Crossref/OpenAlex/arXiv cache entry when available
        if let Some(cache) = verified_cache {
            if let Some(auth) = cache.get(&r.key) {
                verified_external_count += 1;
                if let Some(auth_title) = auth.get("title").and_then(Value::as_str) {
                    let sim = title_token_jaccard(&r.title, auth_title);
                    if sim < 0.60 {
                        blocking_errors.push(format!(
                            "bib.hallucinated_or_mismatched_title: '{}' BibTeX title '{}' diverges from authoritative record '{}' (Jaccard={:.2})",
                            r.key, r.title, auth_title, sim
                        ));
                    }
                }
                if let (Some(bib_y), Some(auth_y)) = (
                    r.year,
                    auth.get("year").and_then(Value::as_u64).map(|y| y as u32),
                ) {
                    if bib_y.abs_diff(auth_y) > 1 {
                        blocking_errors.push(format!(
                            "bib.year_mismatch: '{}' lists year {}, authoritative metadata reports {}",
                            r.key, bib_y, auth_y
                        ));
                    }
                }
                if let Some(auth_venue) = auth.get("venue").and_then(Value::as_str) {
                    let av = auth_venue.to_ascii_lowercase();
                    let auth_is_preprint_only = av.contains("arxiv") || av.contains("preprint");
                    let auth_is_workshop = av.contains("workshop");
                    let bib_mentions_workshop = v_lower.contains("workshop");
                    if claims_main_conf && auth_is_preprint_only {
                        blocking_errors.push(format!(
                            "bib.venue_inflation: '{}' claims main conference '{}' but authoritative metadata shows preprint-only '{}'",
                            r.key, r.venue, auth_venue
                        ));
                    } else if claims_main_conf && auth_is_workshop && !bib_mentions_workshop {
                        venue_warnings.push(format!(
                            "bib.workshop_as_main: '{}' omits Workshop qualifier (authoritative: '{}')",
                            r.key, auth_venue
                        ));
                    }
                }
            }
        }
    }

    let passed = blocking_errors.is_empty();
    BibIntegrityAudit {
        active: true,
        passed,
        total_entries: records.len(),
        verified_external_count,
        venue_inflation_warnings: venue_warnings,
        missing_field_warnings: field_warnings,
        blocking_errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pre_writing_kill_switch_blocks_weak_single_model_experiments_and_passes_complete_suite() {
        let weak = PreWritingEvidenceInput {
            target_venue: "ICML 2027".into(),
            target_year: 2027,
            distinct_model_families: 1,
            distinct_datasets: 1,
            baseline_count: 1,
            contemporary_baseline_count: 0,
            has_statistical_uncertainty: false,
            ablation_count: 1,
            has_failure_boundary: false,
            currency: ExperimentCurrencyReport::default(),
            scientific_bar: ScientificBarAudit::default(),
            discovered_artifacts: vec![],
        };
        let v_weak = audit_pre_writing_readiness(weak);
        assert!(!v_weak.ready_to_draft);
        assert_eq!(v_weak.decision, "RETURN_TO_FOUNDRY");
        // 5 structural pillars fail; pillars 6-7 pass vacuously when no LLM/benchmark/claims declared
        assert_eq!(v_weak.pillars_passed, 2);
        assert_eq!(v_weak.pillars_total, 7);
        assert_eq!(v_weak.blocking_gaps.len(), 5);

        let strong = PreWritingEvidenceInput {
            target_venue: "ICML 2027".into(),
            target_year: 2027,
            distinct_model_families: 3,
            distinct_datasets: 3,
            baseline_count: 6,
            contemporary_baseline_count: 2,
            has_statistical_uncertainty: true,
            ablation_count: 3,
            has_failure_boundary: true,
            currency: ExperimentCurrencyReport::default(),
            scientific_bar: ScientificBarAudit::default(),
            discovered_artifacts: vec!["results/summary.json".into()],
        };
        let v_strong = audit_pre_writing_readiness(strong);
        assert!(v_strong.ready_to_draft);
        assert_eq!(v_strong.decision, "READY_TO_DRAFT");
        assert_eq!(v_strong.pillars_passed, 7);
        assert_eq!(v_strong.pillars_total, 7);
    }

    #[test]
    fn third_party_paper_titles_in_data_json_do_not_false_trigger_legacy_benchmark_gate() {
        let tmp =
            std::env::temp_dir().join(format!("tofu-currency-wild-titles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("data")).unwrap();
        let wild_json = serde_json::json!({
            "n_papers_audited": 103,
            "any_exec_defect_rate": 0.796,
            "papers": [
                {
                    "arxiv_id": "2501.00001",
                    "title": "Evaluating MMLU and GSM8K Formatting Quality Across Preprints",
                    "abstract": "We study MMLU-Pro and HotpotQA layout artifacts.",
                    "wild_flagged": true
                }
            ]
        });
        std::fs::write(
            tmp.join("data/wild_arxiv_audit.json"),
            serde_json::to_string_pretty(&wild_json).unwrap(),
        )
        .unwrap();

        let tex = r#"
\section{Experiments}
We evaluate Qwen3-8B, Gemma-4-E4B-it, and Olmo-3-7B-Instruct on SciVerifyBench-ACL against three baselines (McNemar p=1e-9, ablations, failure boundary).
"#;
        let ev = discover_pre_writing_evidence(&tmp, "ACL 2027", 2027, tex);
        let verdict = audit_pre_writing_readiness(ev);
        assert!(
            !verdict
                .currency_blocking_gaps
                .iter()
                .any(|g| g.contains("legacy_only_benchmarks")),
            "third-party arXiv titles in data/*.json must not trigger legacy_only_benchmarks: {:?}",
            verdict.currency_blocking_gaps
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn currency_gate_blocks_superseded_2024_backbones_and_legacy_only_benchmarks_even_when_cited_in_related_work(
    ) {
        let tmp = std::env::temp_dir().join(format!("tofu-currency-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let tex = r#"
\title{Parallel Width Is a Symptom}
\begin{abstract}
Across Qwen2.5-7B-Instruct, Meta-Llama-3.1-8B-Instruct, and Gemma-2-9B-IT on HotpotQA and MuSiQue, our scheduler reduces waste (McNemar p=0.001).
\end{abstract}
\section{Related Work}
Recent work evaluates Qwen3.5-9B, Gemma-4-12B, and ToolHop (Ye et al., 2025).
\section{Experiments}
We evaluate Qwen2.5-7B-Instruct, Meta-Llama-3.1-8B-Instruct, and Gemma-2-9B-IT on HotpotQA and MuSiQue against serial, naive_parallel, and LLMCompiler (Kim et al., 2024) with retry-matched ablations.
\section*{Limitations}
Evaluating Qwen3.5-9B, Gemma-4-E4B-it, and ToolHop is left for future work.
"#;
        let ev = discover_pre_writing_evidence(&tmp, "ACL 2027", 2027, tex);
        let verdict = audit_pre_writing_readiness(ev);
        assert!(!verdict.ready_to_draft);
        assert_eq!(verdict.decision, "RETURN_TO_FOUNDRY");
        assert!(
            verdict
                .currency_blocking_gaps
                .iter()
                .any(|g| g.contains("pre_writing.superseded_main_backbones")),
            "expected superseded_main_backbones block, got: {:?}",
            verdict.currency_blocking_gaps
        );
        assert!(
            verdict
                .currency_blocking_gaps
                .iter()
                .any(|g| g.contains("pre_writing.legacy_only_benchmarks")),
            "expected legacy_only_benchmarks block, got: {:?}",
            verdict.currency_blocking_gaps
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn currency_gate_blocks_single_modern_mixed_with_two_superseded_backbones() {
        let tmp = std::env::temp_dir().join(format!("tofu-currency-mixed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let tex = r#"
\section{Experiments}
We evaluate Qwen3.5-9B, Meta-Llama-3.1-8B-Instruct, and Gemma-2-9B-IT on ToolHop and HotpotQA against serial, naive_parallel, and LLMCompiler (Kim et al., 2024) with paired Wilcoxon p-values and budget-matched ablations; failure boundary is analyzed.
"#;
        let ev = discover_pre_writing_evidence(&tmp, "ACL 2027", 2027, tex);
        let verdict = audit_pre_writing_readiness(ev);
        assert!(
            verdict
                .currency_blocking_gaps
                .iter()
                .any(|g| g.contains("pre_writing.superseded_main_backbones")),
            "1 modern + 2 superseded models must still block: {:?}",
            verdict.currency_blocking_gaps
        );
        assert!(
            !verdict
                .currency_blocking_gaps
                .iter()
                .any(|g| g.contains("legacy_only_benchmarks")),
            "ToolHop (2025) satisfies contemporary benchmark currency"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn currency_gate_passes_upgraded_2026_three_family_and_toolhop_suite_even_with_appendix_legacy_note(
    ) {
        let tmp = std::env::temp_dir().join(format!("tofu-currency-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let tex = r#"
\section{Experiments}
Our main 2026 suite spans Qwen3.5-9B, Gemma-4-E4B-it, and Olmo-3-7B-Instruct on HotpotQA, MuSiQue, and ToolHop (Ye et al., 2025) against serial, naive_parallel, and LLMCompiler (Kim et al., 2024) with budget-matched and downstream ablations, McNemar p-values, and failure boundary analysis.
\appendix
\section{Cross-Generation Legacy Replication}
For continuity we also report 2024 Qwen2.5-7B and Gemma-2-9B results.
"#;
        let ev = discover_pre_writing_evidence(&tmp, "ACL 2027", 2027, tex);
        let verdict = audit_pre_writing_readiness(ev);
        assert!(
            verdict.currency_blocking_gaps.is_empty(),
            "upgraded 2026 3-family + ToolHop suite must pass currency gate: {:?}",
            verdict.currency_blocking_gaps
        );
        assert!(
            verdict.ready_to_draft,
            "blocking gaps: {:?}",
            verdict.blocking_gaps
        );
        assert_eq!(verdict.pillars_passed, 7);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn peer_frontier_overlay_flags_peer_model_lag_and_non_llm_papers_do_not_false_positive() {
        let tmp = std::env::temp_dir().join(format!("tofu-currency-peer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join(".tofu")).unwrap();
        std::fs::write(
            tmp.join(".tofu/peer_experiment_frontier.json"),
            serde_json::to_string(&build_peer_frontier_json(
                "",
                &[json!({
                    "title": "Agentic DAG Planning on Qwen3.5-9B and ToolHop",
                    "year": 2026,
                    "abstract": "We benchmark Qwen3.5-9B and Gemma-4-12B on ToolHop and BrowseComp."
                })],
                "ACL 2027",
                2027,
            ))
            .unwrap(),
        )
        .unwrap();

        // Non-LLM classical IR paper (0 detected LLM models) must NOT trigger model staleness
        let ir_tex = r"\section{Experiments} We compare BM25, SPLADE, and Carmel on FineWeb (2024) with bootstrap 95% CI, ablations, and failure analysis.";
        let ev_ir = discover_pre_writing_evidence(&tmp, "SIGIR 2027", 2027, ir_tex);
        let v_ir = audit_pre_writing_readiness(ev_ir);
        assert!(
            v_ir.currency_blocking_gaps.is_empty(),
            "non-LLM paper must not false-positive: {:?}",
            v_ir.currency_blocking_gaps
        );
        assert_eq!(
            v_ir.evidence.currency.peer_frontier.peer_max_model_year,
            Some(2026)
        );

        // Legacy 2024 LLM paper triggers both superseded_main_backbones and peer_model_lag
        let old_llm_tex = r"\section{Experiments} We evaluate Qwen2.5-7B on ToolHop.";
        let ev_old = discover_pre_writing_evidence(&tmp, "ACL 2027", 2027, old_llm_tex);
        let v_old = audit_pre_writing_readiness(ev_old);
        assert!(v_old
            .currency_blocking_gaps
            .iter()
            .any(|g| g.contains("pre_writing.peer_model_lag")));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn novelty_delta_matrix_flags_uncontrasted_concurrent_competitor() {
        let receipt = json!({
            "closest_prior_work": [
                {"title": "LLMCompiler: Parallel Function Calling", "year": 2024, "venue": "ICML", "overlap_risk": "high", "delta": "Single-shot DAG without cascading retry allocation"},
                {"title": "FlashWave: Adaptive Multi-Hop Speculation", "year": 2026, "venue": "ICLR", "overlap_risk": "high", "delta": "Contrast speculative rollback vs Foata upstream retries"}
            ]
        });
        let tex = "We compare closely against LLMCompiler (Kim et al., 2024) for parallel function calling.";
        let m = build_novelty_delta_matrix(&receipt, tex, 5);
        assert!(m.active);
        assert_eq!(m.rows.len(), 2);
        assert!(m.rows[0].contrasted_in_related_work);
        assert!(!m.rows[1].contrasted_in_related_work);
        assert_eq!(m.uncontrasted_count, 1);
        assert!(m.markdown_table.contains("MISSING"));
    }

    #[test]
    fn bibtex_integrity_blocks_venue_inflation_and_title_hallucination() {
        let bib = r#"
@inproceedings{fake2026,
  title = {Magic Zero-Cost Perfect Reasoning},
  author = {Doe, Jane},
  year = {2026},
  booktitle = {Proceedings of ICML 2026}
}
@inproceedings{real2024,
  title = {An LLM Compiler for Parallel Function Calling},
  author = {Kim, Sehoon and Moon, Suhong},
  year = {2024},
  booktitle = {Proceedings of ICML 2024}
}
"#;
        let mut cache = BTreeMap::new();
        cache.insert(
            "fake2026".into(),
            json!({"title": "Preliminary Notes on Simple Prompting", "year": 2024, "venue": "arXiv preprint"}),
        );
        cache.insert(
            "real2024".into(),
            json!({"title": "An LLM Compiler for Parallel Function Calling", "year": 2024, "venue": "ICML"}),
        );
        let audit = audit_bibtex_integrity(bib, Some(&cache));
        assert!(!audit.passed);
        assert!(audit
            .blocking_errors
            .iter()
            .any(|e| e.contains("bib.venue_inflation")));
        assert!(audit
            .blocking_errors
            .iter()
            .any(|e| e.contains("bib.hallucinated_or_mismatched_title")));
        assert!(audit
            .blocking_errors
            .iter()
            .any(|e| e.contains("bib.year_mismatch")));
    }

    #[test]
    fn parse_bibtex_records_handles_unclosed_trailing_multibyte_utf8_without_panicking() {
        let truncated_cjk = "@article{k2026,\n  title = {中文标题未闭合🦀";
        let records = parse_bib_records(truncated_cjk);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].key, "k2026");
    }

    #[test]
    fn scientific_bar_blocks_unmeasured_efficiency_claims_and_flags_inert_mechanism_and_reimpl() {
        let pitch_without_cost = r"\title{Faster Parallel Agents}\begin{abstract}Our scheduler improves efficiency and lowers latency.\end{abstract}\section{Experiments}We report accuracy 21.8% across matched-JSON harness reimplementations; Online-EB ties uniform FIFO on ToolHop.";
        let sb = audit_scientific_bar(pitch_without_cost, pitch_without_cost);
        assert!(sb.claims_efficiency_or_speed);
        assert!(!sb.has_execution_cost_metrics);
        assert!(sb
            .blocking_gaps
            .iter()
            .any(|g| g.contains("efficiency_claim_without_execution_cost")));
        assert!(!sb.inert_named_mechanism_signals.is_empty());
        assert_eq!(sb.baseline_provenance, "reimplemented_only");
        assert!(sb
            .warnings
            .iter()
            .any(|w| w.contains("inert_named_mechanism")));
        assert!(sb
            .warnings
            .iter()
            .any(|w| w.contains("reimplemented_baselines_only")));

        // Once wall-clock latency is reported, the efficiency-cost blocker clears
        let with_cost = format!("{pitch_without_cost} End-to-end wall-clock latency is 2.89s/q.");
        let sb2 = audit_scientific_bar(&with_cost, &with_cost);
        assert!(sb2.has_execution_cost_metrics);
        assert!(sb2.blocking_gaps.is_empty());
    }

    #[test]
    fn scale_tier_detects_frontier_closed_and_advises_on_small_open_only() {
        let small_only =
            "We evaluate Qwen3-8B, Qwen3.5-9B, Gemma-4-E4B, and Olmo-3-7B on ToolHop and FRAMES.";
        let (m_small, b_small) = detect_models_and_benchmarks(small_only, 2026);
        let rep_small =
            build_currency_report(2026, m_small, b_small, PeerExperimentalFrontier::default());
        assert!(rep_small.small_open_count >= 3);
        assert_eq!(rep_small.large_open_count, 0);
        assert_eq!(rep_small.frontier_closed_count, 0);
        assert!(rep_small
            .scale_diversity_advisory
            .as_deref()
            .is_some_and(|s| s.contains("small_scale_open_only")));

        let with_frontier = format!(
            "{small_only} We add frontier validation on GPT-6.1-Terra and Gemini-4-Helium plus Qwen3.5-32B."
        );
        let (m_front, b_front) = detect_models_and_benchmarks(&with_frontier, 2026);
        let rep_front =
            build_currency_report(2026, m_front, b_front, PeerExperimentalFrontier::default());
        assert!(rep_front.frontier_closed_count >= 2);
        assert!(rep_front.large_open_count >= 1);
        assert!(rep_front.scale_diversity_advisory.is_none());
    }
}
