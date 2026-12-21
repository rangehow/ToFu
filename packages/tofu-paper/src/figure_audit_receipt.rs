//! Content-addressed figure measurement & quality audit receipts
//! (`.tofu/figure_audits.json`, schema `tofu.paper.figure-audits/v1`).
//!
//! Why this exists:
//! `project_overview::audit_overview_figures` previously only regex-parsed inline
//! `\begin{tikzpicture}` bodies, leaving EVERY external matplotlib/PDF/HTML-SVG/
//! hybrid T2I+vector figure permanently `unverified` -> forced `red`.
//!
//! By emitting a SHA-256-bound measurement receipt whenever `paper_figure`,
//! `paper_compile`, `paper_audit`, or `research_document` measures a figure PDF/PNG/TeX
//! with Poppler (`pdftotext -bbox-layout`), MuPDF (`mutool draw -F svg`), and pure-Rust
//! PNG pixel QA, `project_overview` verifies the live on-disk asset's SHA-256 against the
//! receipt: matching bytes project the real measured `FigureAuditInput`; any modified or
//! unmeasured asset fails closed and stays `unverified` (never spoofed green).

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tofu_research::research::figure_depth_audit::{FigureAuditInput, FigureRole, PanelAlignment};
use tofu_research::research::figures::PalettePreset;

pub const FIGURE_AUDIT_RECEIPT_SCHEMA: &str = "tofu.paper.figure-audits/v1";
pub const FIGURE_AUDIT_RECEIPT_REL_PATH: &str = ".tofu/figure_audits.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureAuditReceiptEntry {
    /// Normalized POSIX relative path from project root (e.g. `paper/figs/out/fig1.pdf`).
    pub asset_rel_path: String,
    /// Hex SHA-256 of the exact asset bytes measured.
    pub asset_sha256: String,
    #[serde(default)]
    pub figure_label: Option<String>,
    pub role: FigureRole,
    #[serde(default)]
    pub printed_width_mm: Option<f64>,
    #[serde(default)]
    pub native_width_pt: Option<f64>,
    #[serde(default)]
    pub native_height_pt: Option<f64>,
    #[serde(default)]
    pub box_count: Option<usize>,
    #[serde(default)]
    pub concrete_examples: Option<usize>,
    #[serde(default)]
    pub has_quantitative_values: Option<bool>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub label_budget_chars: Option<usize>,
    #[serde(default)]
    pub is_decorative_only: bool,
    pub prose_chars: usize,
    pub caption_dependent: bool,
    pub panel_width_fraction: f64,
    pub panel_gutter_cm: f64,
    pub panel_vertical_alignment: PanelAlignment,
    pub font_size_pt: f64,
    pub palette: PalettePreset,
    #[serde(default)]
    pub text_overlaps: usize,
    #[serde(default)]
    pub graphic_overlaps: usize,
    #[serde(default)]
    pub edge_clipped: bool,
    #[serde(default)]
    pub t2i_assisted: bool,
    #[serde(default)]
    pub measured_at_ms: i64,
}

impl FigureAuditReceiptEntry {
    pub fn to_audit_input(&self) -> FigureAuditInput {
        FigureAuditInput {
            role: self.role,
            box_count: self.box_count,
            concrete_examples: self.concrete_examples,
            has_quantitative_values: self.has_quantitative_values,
            labels: self.labels.clone(),
            label_budget_chars: self.label_budget_chars,
            is_decorative_only: self.is_decorative_only,
            prose_chars: Some(self.prose_chars),
            caption_dependent: Some(self.caption_dependent),
            panel_width_fraction: Some(self.panel_width_fraction),
            panel_gutter_cm: Some(self.panel_gutter_cm),
            panel_vertical_alignment: Some(self.panel_vertical_alignment),
            font_size_pt: Some(self.font_size_pt),
            palette: Some(self.palette),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureAuditReceiptStore {
    pub schema: String,
    #[serde(default)]
    pub entries: HashMap<String, FigureAuditReceiptEntry>,
}

impl Default for FigureAuditReceiptStore {
    fn default() -> Self {
        Self {
            schema: FIGURE_AUDIT_RECEIPT_SCHEMA.to_string(),
            entries: HashMap::new(),
        }
    }
}

pub fn sha256_bytes_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub fn sha256_file_hex(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(sha256_bytes_hex(&bytes))
}

/// Normalize a relative path to forward-slash POSIX without leading `./`.
pub fn normalize_rel_asset_key(rel: &str) -> String {
    let clean = rel.trim().replace('\\', "/");
    clean.trim_start_matches("./").to_string()
}

/// Load a store from `<root>/.tofu/figure_audits.json` (fail-closed on invalid schema/JSON).
pub fn load_receipt_store(root: &Path) -> FigureAuditReceiptStore {
    let path = root.join(FIGURE_AUDIT_RECEIPT_REL_PATH);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return FigureAuditReceiptStore::default();
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return FigureAuditReceiptStore::default();
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return FigureAuditReceiptStore::default();
    };
    let Ok(store) = serde_json::from_slice::<FigureAuditReceiptStore>(&bytes) else {
        return FigureAuditReceiptStore::default();
    };
    if store.schema != FIGURE_AUDIT_RECEIPT_SCHEMA {
        return FigureAuditReceiptStore::default();
    }
    store
}

/// Atomically upsert one measured figure audit receipt into `<root>/.tofu/figure_audits.json`.
pub fn upsert_receipt_entry(root: &Path, entry: FigureAuditReceiptEntry) -> Result<(), String> {
    let path = root.join(FIGURE_AUDIT_RECEIPT_REL_PATH);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let mut store = load_receipt_store(root);
    let key = normalize_rel_asset_key(&entry.asset_rel_path);
    store.entries.insert(key, entry);
    let encoded = serde_json::to_string_pretty(&store)
        .map_err(|e| format!("failed to serialize figure audit receipts: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, encoded)
        .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .map_err(|e| format!("failed to commit {}: {e}", path.display()))?;
    Ok(())
}

/// Look up a figure receipt by candidate relative paths and verify its SHA-256
/// directly against `disk_path`. Fail-closed: returns `None` if missing,
/// unreadable, or if a single byte of `disk_path` differs from `entry.asset_sha256`.
pub fn verified_receipt_for_disk_file(
    store: &FigureAuditReceiptStore,
    disk_path: &Path,
    candidate_rel_paths: &[&str],
) -> Option<FigureAuditReceiptEntry> {
    let actual_sha = sha256_file_hex(disk_path)?;
    for raw in candidate_rel_paths {
        let key = normalize_rel_asset_key(raw);
        if key.is_empty() {
            continue;
        }
        let matched = store.entries.get(&key).or_else(|| {
            store.entries.values().find(|e| {
                let ek = normalize_rel_asset_key(&e.asset_rel_path);
                ek == key || ek.ends_with(&format!("/{key}")) || key.ends_with(&format!("/{ek}"))
            })
        });
        if let Some(entry) = matched {
            if actual_sha.eq_ignore_ascii_case(&entry.asset_sha256) {
                return Some(entry.clone());
            }
        }
    }
    None
}

/// Look up a figure receipt by relative asset path and verify its SHA-256 against
/// the live on-disk asset bytes. Returns `None` if missing, unreadable, or stale!
pub fn verified_receipt_for_asset(
    store: &FigureAuditReceiptStore,
    root: &Path,
    asset_rel_path: &str,
) -> Option<FigureAuditReceiptEntry> {
    let key = normalize_rel_asset_key(asset_rel_path);
    let entry = store.entries.get(&key).or_else(|| {
        // Also match by suffix when a manuscript lives under a subdirectory relative to root.
        store.entries.values().find(|e| {
            let ek = normalize_rel_asset_key(&e.asset_rel_path);
            ek == key || ek.ends_with(&format!("/{key}")) || key.ends_with(&format!("/{ek}"))
        })
    })?;
    let disk_path = {
        let p = root.join(&entry.asset_rel_path);
        if p.is_file() {
            p
        } else {
            root.join(asset_rel_path)
        }
    };
    let actual_sha = sha256_file_hex(&disk_path)?;
    if actual_sha.eq_ignore_ascii_case(&entry.asset_sha256) {
        Some(entry.clone())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_verifies_exact_sha256_and_rejects_stale_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let fig_dir = root.join("paper/figs");
        std::fs::create_dir_all(&fig_dir).expect("mkdir");
        let pdf = fig_dir.join("fig1.pdf");
        std::fs::write(&pdf, b"%PDF-1.7 test-bytes-v1").expect("write v1");
        let sha1 = sha256_file_hex(&pdf).expect("sha1");

        let entry = FigureAuditReceiptEntry {
            asset_rel_path: "paper/figs/fig1.pdf".to_string(),
            asset_sha256: sha1,
            figure_label: Some("fig:overview".to_string()),
            role: FigureRole::ResultChart,
            printed_width_mm: Some(160.0),
            native_width_pt: Some(453.5),
            native_height_pt: Some(210.0),
            box_count: None,
            concrete_examples: None,
            has_quantitative_values: Some(true),
            labels: vec!["Accuracy (%)".to_string(), "Budget".to_string()],
            label_budget_chars: None,
            is_decorative_only: false,
            prose_chars: 42,
            caption_dependent: false,
            panel_width_fraction: 0.92,
            panel_gutter_cm: 0.35,
            panel_vertical_alignment: PanelAlignment::Center,
            font_size_pt: 8.0,
            palette: PalettePreset::OkabeIto,
            text_overlaps: 0,
            graphic_overlaps: 0,
            edge_clipped: false,
            t2i_assisted: false,
            measured_at_ms: 12345,
        };
        upsert_receipt_entry(root, entry.clone()).expect("upsert");
        let loaded = load_receipt_store(root);
        assert_eq!(
            verified_receipt_for_asset(&loaded, root, "paper/figs/fig1.pdf"),
            Some(entry)
        );

        // Mutating a single byte invalidates the receipt (fail-closed!).
        std::fs::write(&pdf, b"%PDF-1.7 test-bytes-v2").expect("write v2");
        assert!(verified_receipt_for_asset(&loaded, root, "paper/figs/fig1.pdf").is_none());
    }
}
