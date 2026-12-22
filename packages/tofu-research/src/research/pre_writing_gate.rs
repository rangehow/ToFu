//! Pre-Writing Experiment Readiness Kill-Switch, Top-5 Novelty Delta Matrix,
//! and Authoritative BibTeX Integrity Auditor.
//!
//! Three high-leverage CCF-A acceptance guardrails:
//!   1. `audit_pre_writing_readiness`: blocks drafting before minimum empirical
//!      rigor exists (>=2 model families or datasets, contemporary baselines,
//!      paired statistical uncertainty, >=2 mechanism ablations, failure boundary).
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
use serde_json::Value;

// ── 1. Pre-Writing Experiment Readiness Kill-Switch ─────────────────────────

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
    pub blocking_gaps: Vec<String>,
    #[serde(default)]
    pub foundry_prescriptions: Vec<String>,
}

/// Evaluate the 5 mandatory CCF-A empirical readiness pillars before drafting LaTeX.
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
            "Run a paired replication on a second independent open-weight model family (e.g. Llama/Gemma/Qwen) or a second out-of-domain benchmark before writing."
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

    let ready = blocking_gaps.is_empty();
    PreWritingGateVerdict {
        ready_to_draft: ready,
        decision: if ready {
            "READY_TO_DRAFT".to_string()
        } else {
            "RETURN_TO_FOUNDRY".to_string()
        },
        pillars_passed: passed,
        pillars_total: 5,
        evidence: ev,
        blocking_gaps,
        foundry_prescriptions: prescriptions,
    }
}

/// Auto-discover empirical readiness signals from a workspace's experiment summaries,
/// markdown logs, and TeX sources (deterministic, zero network calls).
pub fn discover_pre_writing_evidence(
    project_dir: &Path,
    target_venue: &str,
    target_year: u32,
    extra_text: &str,
) -> PreWritingEvidenceInput {
    let mut corpus = extra_text.to_string();
    let mut artifacts = Vec::new();
    for rel_dir in ["results", "data", "analysis", "reports", "."] {
        let dir = project_dir.join(rel_dir);
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten().take(48) {
            let p = entry.path();
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            if matches!(ext, "json" | "md" | "csv" | "tex") {
                if let Ok(meta) = p.metadata() {
                    if meta.len() <= 256_000 {
                        if let Ok(txt) = std::fs::read_to_string(&p) {
                            if let Ok(rel) = p.strip_prefix(project_dir) {
                                artifacts.push(rel.to_string_lossy().replace('\\', "/"));
                            }
                            corpus.push('\n');
                            corpus.push_str(&txt);
                        }
                    }
                }
            }
        }
    }
    let lower = corpus.to_ascii_lowercase();

    let family_markers: &[(&str, &[&str])] = &[
        ("qwen", &["qwen", "qwen2", "qwen3"]),
        ("llama", &["llama-3", "llama3", "meta-llama"]),
        ("gemma", &["gemma-2", "gemma2", "gemma-2b", "gemma-9b"]),
        ("mistral", &["mistral", "mixtral"]),
        ("deepseek", &["deepseek"]),
        ("phi", &["phi-3", "phi-4"]),
        ("gpt", &["gpt-4", "gpt-5"]),
        ("claude", &["claude-3", "claude-4"]),
        ("gemini", &["gemini-2", "gemini-3"]),
    ];
    let distinct_model_families = family_markers
        .iter()
        .filter(|(_, pats)| pats.iter().any(|p| lower.contains(p)))
        .count();

    let dataset_markers = [
        "hotpotqa",
        "musique",
        "naturalqa",
        "squad",
        "mbpp",
        "humaneval",
        "swe-bench",
        "gsm8k",
        "mmlu",
        "ships200",
        "natural_wiki",
        "wikipedia",
        "wiki200",
        "c200",
        "post-cutoff",
        "wikitext",
        "fineweb",
        "pubmed",
        "arxiv",
    ];
    let distinct_datasets = dataset_markers
        .iter()
        .filter(|d| lower.contains(**d))
        .count();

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
    ];
    let baseline_count = baseline_markers
        .iter()
        .filter(|b| lower.contains(**b))
        .count();

    let min_recent_year = target_year.saturating_sub(2);
    let contemporary_baseline_count = (min_recent_year..=target_year)
        .filter(|yr| lower.contains(&yr.to_string()))
        .count();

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
        let body = &bib_raw[body_start..i.saturating_sub(1).max(body_start)];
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
            discovered_artifacts: vec![],
        };
        let v_weak = audit_pre_writing_readiness(weak);
        assert!(!v_weak.ready_to_draft);
        assert_eq!(v_weak.decision, "RETURN_TO_FOUNDRY");
        assert_eq!(v_weak.pillars_passed, 0);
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
            discovered_artifacts: vec!["results/summary.json".into()],
        };
        let v_strong = audit_pre_writing_readiness(strong);
        assert!(v_strong.ready_to_draft);
        assert_eq!(v_strong.decision, "READY_TO_DRAFT");
        assert_eq!(v_strong.pillars_passed, 5);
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
}
