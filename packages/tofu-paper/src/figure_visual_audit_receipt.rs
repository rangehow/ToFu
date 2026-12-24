//! SHA-256-bound dual-channel multi-model visual jury receipts
//! (`.tofu/figure_visual_audits.json`, schema `tofu.paper.figure-visual-audits/v1`).
//!
//! Binds every manuscript figure asset's exact live bytes (`asset_sha256`) to its
//! independent multi-model Dual-Channel Visual Audit verdict (Channel 1: 15-second
//! caption-free blind comprehension + aesthetic craft; Channel 2: paper-grounded
//! scientific faithfulness + Qiguang Chen / custom exemplar parity).
//!
//! Fail-closed & tamper-resistant:
//! - Strict `deny_unknown_fields`, clean POSIX relative paths, symlink/traversal refusal.
//! - Re-evaluates stored judge scores against `visual_jury_bars()` on load/audit so
//!   forging `"passed": true` with sub-bar aesthetics or comprehension fails closed.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use tofu_research::research::figure_workshop::{
    evaluate_dual_channel_visual_consensus, DualChannelJudgeVerdict, DualChannelVisualConsensus,
};

use crate::figure_audit_receipt::sha256_bytes_hex;

pub const FIGURE_VISUAL_AUDIT_SCHEMA: &str = "tofu.paper.figure-visual-audits/v1";
pub const FIGURE_VISUAL_AUDIT_REL_PATH: &str = ".tofu/figure_visual_audits.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FigureVisualAuditReceiptEntry {
    pub asset_rel_path: String,
    pub asset_sha256: String,
    pub figure_label: Option<String>,
    pub category: String,
    pub exemplar_pack_id: String,
    pub passed: bool,
    pub unbiased_multi_model: bool,
    pub judge_count: usize,
    pub distinct_vision_families: usize,
    pub mean_blind_comprehension_10: f64,
    pub mean_aesthetic_craft_10: f64,
    pub mean_scientific_faithfulness_10: f64,
    pub mean_exemplar_alignment_10: f64,
    pub composite_10: f64,
    #[serde(default)]
    pub blocking_reasons: Vec<String>,
    #[serde(default)]
    pub judges: Vec<DualChannelJudgeVerdict>,
    #[serde(default)]
    pub pptx_rel_path: Option<String>,
    pub measured_at_ms: i64,
}

impl FigureVisualAuditReceiptEntry {
    pub fn from_consensus(
        asset_rel_path: String,
        asset_sha256: String,
        figure_label: Option<String>,
        category: String,
        exemplar_pack_id: String,
        consensus: &DualChannelVisualConsensus,
        pptx_rel_path: Option<String>,
        measured_at_ms: i64,
    ) -> Self {
        Self {
            asset_rel_path,
            asset_sha256,
            figure_label,
            category,
            exemplar_pack_id,
            passed: consensus.passed,
            unbiased_multi_model: consensus.unbiased_multi_model,
            judge_count: consensus.judge_count,
            distinct_vision_families: consensus.distinct_vision_families,
            mean_blind_comprehension_10: consensus.mean_blind_comprehension_10,
            mean_aesthetic_craft_10: consensus.mean_aesthetic_craft_10,
            mean_scientific_faithfulness_10: consensus.mean_scientific_faithfulness_10,
            mean_exemplar_alignment_10: consensus.mean_exemplar_alignment_10,
            composite_10: consensus.composite_10,
            blocking_reasons: consensus.blocking_reasons.clone(),
            judges: consensus.judges.clone(),
            pptx_rel_path,
            measured_at_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FigureVisualAuditReceiptStore {
    pub schema: String,
    #[serde(default)]
    pub entries: HashMap<String, FigureVisualAuditReceiptEntry>,
}

impl Default for FigureVisualAuditReceiptStore {
    fn default() -> Self {
        Self {
            schema: FIGURE_VISUAL_AUDIT_SCHEMA.to_string(),
            entries: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualAuditCoverageSummary {
    pub schema: String,
    pub passed: bool,
    pub total_main_body_figures: usize,
    pub verified_passed_figures: usize,
    pub missing_or_stale_figures: Vec<String>,
    pub failed_figures: Vec<String>,
    pub blocking_errors: Vec<String>,
}

fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn strict_rel_path(rel: &str) -> Option<String> {
    crate::figure_measurements::normalize_strict_rel_path(rel)
}

fn validate_entry(entry: &FigureVisualAuditReceiptEntry) -> Result<(), String> {
    if strict_rel_path(&entry.asset_rel_path).as_deref() != Some(entry.asset_rel_path.as_str()) {
        return Err("asset_rel_path must be a clean POSIX relative path".to_string());
    }
    if !is_lower_hex_64(&entry.asset_sha256) {
        return Err("asset_sha256 must be 64 lowercase hex".to_string());
    }
    if let Some(ref pptx) = entry.pptx_rel_path {
        if strict_rel_path(pptx).as_deref() != Some(pptx.as_str()) {
            return Err("pptx_rel_path must be a clean POSIX relative path".to_string());
        }
    }
    if entry.measured_at_ms < 0 {
        return Err("measured_at_ms must be non-negative".to_string());
    }
    for (name, val) in [
        (
            "mean_blind_comprehension_10",
            entry.mean_blind_comprehension_10,
        ),
        ("mean_aesthetic_craft_10", entry.mean_aesthetic_craft_10),
        (
            "mean_scientific_faithfulness_10",
            entry.mean_scientific_faithfulness_10,
        ),
        (
            "mean_exemplar_alignment_10",
            entry.mean_exemplar_alignment_10,
        ),
        ("composite_10", entry.composite_10),
    ] {
        if !val.is_finite() || !(0.0..=10.0).contains(&val) {
            return Err(format!("{name} must be finite in [0, 10]"));
        }
    }
    Ok(())
}

fn validate_store(store: &FigureVisualAuditReceiptStore) -> Result<(), String> {
    if store.schema != FIGURE_VISUAL_AUDIT_SCHEMA {
        return Err("unexpected figure_visual_audits schema".to_string());
    }
    for (key, entry) in &store.entries {
        if strict_rel_path(key).as_deref() != Some(key.as_str()) {
            return Err(format!("invalid visual receipt key {key:?}"));
        }
        if strict_rel_path(&entry.asset_rel_path).as_deref() != Some(key.as_str()) {
            return Err(format!(
                "visual receipt key {key:?} does not match asset_rel_path {:?}",
                entry.asset_rel_path
            ));
        }
        validate_entry(entry)?;
    }
    Ok(())
}

fn hash_regular_file_under_root(root: &Path, rel: &str) -> Option<String> {
    let canon_root = std::fs::canonicalize(root).ok()?;
    let mut cur = root.to_path_buf();
    for part in rel.split('/') {
        cur.push(part);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        if !meta.file_type().is_file() && !meta.file_type().is_dir() {
            return None;
        }
    }
    let meta = std::fs::symlink_metadata(&cur).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let canon = std::fs::canonicalize(&cur).ok()?;
    if !canon.starts_with(&canon_root) || canon.strip_prefix(&canon_root).ok()? != Path::new(rel) {
        return None;
    }
    let bytes = std::fs::read(&cur).ok()?;
    Some(sha256_bytes_hex(&bytes))
}

/// Load and strictly validate `.tofu/figure_visual_audits.json` (fail-closed on any corruption).
pub fn load_visual_receipt_store(root: &Path) -> FigureVisualAuditReceiptStore {
    let empty = FigureVisualAuditReceiptStore::default();
    let path = root.join(FIGURE_VISUAL_AUDIT_REL_PATH);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return empty;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return empty;
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return empty;
    };
    let Ok(store) = serde_json::from_slice::<FigureVisualAuditReceiptStore>(&bytes) else {
        return empty;
    };
    if validate_store(&store).is_err() {
        return empty;
    }
    store
}

/// Atomically upsert one SHA-256-bound visual audit receipt into `.tofu/figure_visual_audits.json`.
pub fn upsert_visual_receipt_entry(
    root: &Path,
    entry: FigureVisualAuditReceiptEntry,
) -> Result<(), String> {
    validate_entry(&entry)?;
    let key = strict_rel_path(&entry.asset_rel_path)
        .ok_or_else(|| "asset_rel_path must be a clean POSIX relative path".to_string())?;
    let path = root.join(FIGURE_VISUAL_AUDIT_REL_PATH);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let mut store = load_visual_receipt_store(root);
    store.entries.insert(key, entry);
    validate_store(&store)?;
    let encoded = serde_json::to_string_pretty(&store)
        .map_err(|e| format!("failed to serialize visual audit receipts: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, encoded).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .map_err(|e| format!("failed to commit {}: {e}", path.display()))?;
    Ok(())
}

/// Look up a visual audit receipt by exact clean relative path and verify the SHA-256
/// of the live asset under `root` (fail-closed on any byte modification or symlink).
pub fn verified_visual_receipt_for_asset(
    store: &FigureVisualAuditReceiptStore,
    root: &Path,
    asset_rel_path: &str,
) -> Option<FigureVisualAuditReceiptEntry> {
    let key = strict_rel_path(asset_rel_path)?;
    let entry = store.entries.get(&key)?;
    validate_entry(entry).ok()?;
    let actual_sha = hash_regular_file_under_root(root, &key)?;
    if actual_sha.eq_ignore_ascii_case(&entry.asset_sha256) {
        Some(entry.clone())
    } else {
        None
    }
}

/// Audit dual-channel multi-model visual jury coverage for every main-body graphic.
/// Re-computes consensus strictly from stored judge verdicts so forged `"passed": true`
/// booleans never bypass quality bars.
pub fn audit_main_body_visual_receipts(
    root: &Path,
    main_body_graphics: &[String],
    require_multi_family: bool,
) -> VisualAuditCoverageSummary {
    let store = load_visual_receipt_store(root);
    let mut verified_passed = 0usize;
    let mut missing_or_stale = Vec::new();
    let mut failed_figures = Vec::new();
    let mut blocking_errors = Vec::new();

    for rel_graphic in main_body_graphics {
        let norm = rel_graphic.trim_start_matches("./");
        let matched = verified_visual_receipt_for_asset(&store, root, norm).or_else(|| {
            // Also check normalized suffix-free match when paper sits in subdirectory.
            store.entries.keys().find_map(|k| {
                if k == norm {
                    verified_visual_receipt_for_asset(&store, root, k)
                } else {
                    None
                }
            })
        });
        let Some(entry) = matched else {
            missing_or_stale.push(rel_graphic.clone());
            blocking_errors.push(format!(
                "figure_visual_audit.missing_or_stale: main-body graphic '{rel_graphic}' lacks a fresh SHA-256-verified dual-channel visual jury receipt (run `paper_figure(action='workshop')` or `paper_panel_review(action='blind_figure_check')`)"
            ));
            continue;
        };
        let recomputed =
            evaluate_dual_channel_visual_consensus(entry.judges.clone(), require_multi_family);
        if recomputed.passed {
            verified_passed += 1;
        } else {
            failed_figures.push(format!(
                "{rel_graphic} (blind={:.1}, aesthetic={:.1}, faithful={:.1}, exemplar={:.1})",
                recomputed.mean_blind_comprehension_10,
                recomputed.mean_aesthetic_craft_10,
                recomputed.mean_scientific_faithfulness_10,
                recomputed.mean_exemplar_alignment_10
            ));
            for reason in recomputed.blocking_reasons {
                blocking_errors.push(format!("figure '{rel_graphic}': {reason}"));
            }
        }
    }

    VisualAuditCoverageSummary {
        schema: FIGURE_VISUAL_AUDIT_SCHEMA.to_string(),
        passed: blocking_errors.is_empty(),
        total_main_body_figures: main_body_graphics.len(),
        verified_passed_figures: verified_passed,
        missing_or_stale_figures: missing_or_stale,
        failed_figures,
        blocking_errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::figure_audit_receipt::sha256_file_hex;

    fn good_judge(model: &str, family: &str, aesthetic: f64) -> DualChannelJudgeVerdict {
        DualChannelJudgeVerdict {
            judge_model: model.to_string(),
            creator_family: family.to_string(),
            vision_inspected: true,
            blind_comprehension_10: 8.2,
            aesthetic_craft_10: aesthetic,
            scientific_faithfulness_10: 8.5,
            exemplar_alignment_10: 8.0,
            reconstructed_message: "Clear 3-stage architecture".to_string(),
            factual_mismatches: Vec::new(),
            visual_defects: Vec::new(),
            actionable_fixes: Vec::new(),
        }
    }

    #[test]
    fn visual_receipt_verifies_sha256_and_rejects_forged_passed_flag() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("figures")).expect("mkdir");
        let fig = root.join("figures/fig1.pdf");
        std::fs::write(&fig, b"%PDF-1.7 fig1-v1").expect("write");
        let sha = sha256_file_hex(&fig).expect("sha");

        // 1. Valid passing multi-family receipt passes audit
        let judges = vec![
            good_judge("gemini-3", "google", 8.1),
            good_judge("claude-4", "anthropic", 7.9),
        ];
        let consensus = evaluate_dual_channel_visual_consensus(judges, true);
        assert!(consensus.passed);
        let entry = FigureVisualAuditReceiptEntry::from_consensus(
            "figures/fig1.pdf".to_string(),
            sha.clone(),
            Some("fig:overview".to_string()),
            "method_architecture".to_string(),
            "qiguang_chen".to_string(),
            &consensus,
            Some("figures/fig1.pptx".to_string()),
            12345,
        );
        upsert_visual_receipt_entry(root, entry).expect("upsert");
        let summary =
            audit_main_body_visual_receipts(root, &["figures/fig1.pdf".to_string()], true);
        assert!(summary.passed, "{summary:?}");
        assert_eq!(summary.verified_passed_figures, 1);

        // 2. Forging passed=true with low aesthetic score is caught via recomputation
        let bad_judges = vec![
            good_judge("gemini-3", "google", 4.5),
            good_judge("claude-4", "anthropic", 5.0),
        ];
        let mut forged = FigureVisualAuditReceiptEntry::from_consensus(
            "figures/fig1.pdf".to_string(),
            sha,
            Some("fig:overview".to_string()),
            "method_architecture".to_string(),
            "qiguang_chen".to_string(),
            &evaluate_dual_channel_visual_consensus(bad_judges, true),
            None,
            12346,
        );
        forged.passed = true; // attempted tamper
        forged.blocking_reasons.clear();
        upsert_visual_receipt_entry(root, forged).expect("upsert forged");
        let tampered_summary =
            audit_main_body_visual_receipts(root, &["figures/fig1.pdf".to_string()], true);
        assert!(!tampered_summary.passed);
        assert!(tampered_summary
            .blocking_errors
            .iter()
            .any(|e| e.contains("aesthetic_craft_low")));

        // 3. Mutating PDF bytes invalidates receipt (stale)
        std::fs::write(&fig, b"%PDF-1.7 fig1-v2-modified").expect("mutate");
        let stale_summary =
            audit_main_body_visual_receipts(root, &["figures/fig1.pdf".to_string()], true);
        assert!(!stale_summary.passed);
        assert_eq!(
            stale_summary.missing_or_stale_figures,
            vec!["figures/fig1.pdf".to_string()]
        );
    }
}
