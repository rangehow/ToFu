//! Content-addressed figure measurement & quality audit receipts
//! (`.tofu/figure_audits.json`, schema `tofu.paper.figure-audits/v1`).
//!
//! `paper_figure` (`paper_studio.rs`) and external paper workflows persist
//! SHA-256-bound measurement receipts here. For manuscript submission readiness,
//! `project_overview::audit_overview_figures_with_receipts` strictly validates
//! schema (`deny_unknown_fields`, required fields, value ranges, strict relative
//! paths), requires an exact TeX float `figure_label` match, and verifies the
//! live requested PDF bytes against `asset_sha256` (rejecting symlinks,
//! traversal, and suffix lookalikes). When both a receipt and a valid
//! `reports/figure_measurements.json` sidecar exist, the sidecar (which adds a
//! canonical row checksum and manuscript binding) takes precedence.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tofu_research::research::figure_depth_audit::{FigureAuditInput, FigureRole, PanelAlignment};
use tofu_research::research::figures::PalettePreset;

pub const FIGURE_AUDIT_RECEIPT_SCHEMA: &str = "tofu.paper.figure-audits/v1";
pub const FIGURE_AUDIT_RECEIPT_REL_PATH: &str = ".tofu/figure_audits.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FigureAuditReceiptEntry {
    /// Normalized POSIX relative path from project root (e.g. `paper/figs/out/fig1.pdf`).
    pub asset_rel_path: String,
    /// Hex SHA-256 of the exact asset bytes measured.
    pub asset_sha256: String,
    pub figure_label: Option<String>,
    pub role: FigureRole,
    pub printed_width_mm: Option<f64>,
    pub native_width_pt: Option<f64>,
    pub native_height_pt: Option<f64>,
    pub box_count: Option<usize>,
    pub concrete_examples: Option<usize>,
    pub has_quantitative_values: Option<bool>,
    pub labels: Vec<String>,
    pub label_budget_chars: Option<usize>,
    pub is_decorative_only: bool,
    pub prose_chars: usize,
    pub caption_dependent: bool,
    pub panel_width_fraction: f64,
    pub panel_gutter_cm: f64,
    pub panel_vertical_alignment: PanelAlignment,
    pub font_size_pt: f64,
    pub palette: PalettePreset,
    pub text_overlaps: usize,
    pub graphic_overlaps: usize,
    pub edge_clipped: bool,
    pub t2i_assisted: bool,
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
            text_overlaps: Some(self.text_overlaps),
            graphic_overlaps: Some(self.graphic_overlaps),
            edge_clipped: Some(self.edge_clipped),
            t2i_assisted: Some(self.t2i_assisted),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn strict_rel_path(rel: &str) -> Option<String> {
    crate::figure_measurements::normalize_strict_rel_path(rel)
}

fn validate_receipt_entry(entry: &FigureAuditReceiptEntry) -> Result<(), String> {
    if strict_rel_path(&entry.asset_rel_path).as_deref() != Some(entry.asset_rel_path.as_str()) {
        return Err("asset_rel_path must be a clean POSIX relative path".to_string());
    }
    if !is_lower_hex_64(&entry.asset_sha256) {
        return Err("asset_sha256 must be 64 lowercase hex".to_string());
    }
    if let Some(label) = entry.figure_label.as_deref() {
        if label.trim().is_empty() || label.trim() != label {
            return Err("figure_label must be a non-empty exact TeX label".to_string());
        }
    }
    if !entry.panel_width_fraction.is_finite()
        || entry.panel_width_fraction <= 0.0
        || entry.panel_width_fraction > 1.0
    {
        return Err("panel_width_fraction must be in (0, 1]".to_string());
    }
    if !entry.panel_gutter_cm.is_finite() || entry.panel_gutter_cm < 0.0 {
        return Err("panel_gutter_cm must be finite and >= 0".to_string());
    }
    if !entry.font_size_pt.is_finite() || entry.font_size_pt <= 0.0 {
        return Err("font_size_pt must be finite and > 0".to_string());
    }
    if entry.measured_at_ms < 0 {
        return Err("measured_at_ms must be non-negative".to_string());
    }
    for (name, value) in [
        ("printed_width_mm", entry.printed_width_mm),
        ("native_width_pt", entry.native_width_pt),
        ("native_height_pt", entry.native_height_pt),
    ] {
        if let Some(v) = value {
            if !v.is_finite() || v < 0.0 {
                return Err(format!("{name} must be finite and >= 0"));
            }
        }
    }
    Ok(())
}

fn validate_receipt_store(store: &FigureAuditReceiptStore) -> Result<(), String> {
    if store.schema != FIGURE_AUDIT_RECEIPT_SCHEMA {
        return Err("unexpected figure_audits schema".to_string());
    }
    for (key, entry) in &store.entries {
        if strict_rel_path(key).as_deref() != Some(key.as_str()) {
            return Err(format!("invalid receipt key {key:?}"));
        }
        if strict_rel_path(&entry.asset_rel_path).as_deref() != Some(key.as_str()) {
            return Err(format!(
                "receipt key {key:?} does not match entry asset_rel_path {:?}",
                entry.asset_rel_path
            ));
        }
        validate_receipt_entry(entry)?;
    }
    Ok(())
}

/// Load and strictly validate a store from `<root>/.tofu/figure_audits.json`.
/// Missing, symlinked, unreadable, schema-invalid, unknown-field, or invalid
/// entries fail closed as an empty store.
pub fn load_receipt_store(root: &Path) -> FigureAuditReceiptStore {
    let empty = FigureAuditReceiptStore::default();
    let path = root.join(FIGURE_AUDIT_RECEIPT_REL_PATH);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return empty;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return empty;
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return empty;
    };
    let Ok(store) = serde_json::from_slice::<FigureAuditReceiptStore>(&bytes) else {
        return empty;
    };
    if validate_receipt_store(&store).is_err() {
        return empty;
    }
    store
}

/// Atomically upsert one measured figure audit receipt into `<root>/.tofu/figure_audits.json`.
pub fn upsert_receipt_entry(root: &Path, entry: FigureAuditReceiptEntry) -> Result<(), String> {
    validate_receipt_entry(&entry)?;
    let key = strict_rel_path(&entry.asset_rel_path)
        .ok_or_else(|| "asset_rel_path must be a clean POSIX relative path".to_string())?;
    let path = root.join(FIGURE_AUDIT_RECEIPT_REL_PATH);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let mut store = load_receipt_store(root);
    store.entries.insert(key, entry);
    validate_receipt_store(&store)?;
    let encoded = serde_json::to_string_pretty(&store)
        .map_err(|e| format!("failed to serialize figure audit receipts: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, encoded).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .map_err(|e| format!("failed to commit {}: {e}", path.display()))?;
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

/// Look up a receipt by exact candidate relative paths, require its
/// `figure_label` to equal one of the actual TeX float labels, and verify its
/// SHA-256 against the requested live `disk_path`. Fail-closed: no suffix
/// matching; missing/ambiguous/unknown label, symlink, unreadable file, or any
/// byte difference returns `None`.
pub fn verified_receipt_for_disk_file(
    store: &FigureAuditReceiptStore,
    disk_path: &Path,
    candidate_rel_paths: &[&str],
    expected_figure_labels: &[&str],
) -> Option<FigureAuditReceiptEntry> {
    if expected_figure_labels.is_empty() {
        return None;
    }
    let actual_sha = sha256_file_hex(disk_path)?;
    for raw in candidate_rel_paths {
        let key = strict_rel_path(raw)?;
        let Some(entry) = store.entries.get(&key) else {
            continue;
        };
        let Some(label) = entry.figure_label.as_deref() else {
            continue;
        };
        if !expected_figure_labels.contains(&label) {
            continue;
        }
        if validate_receipt_entry(entry).is_err() {
            continue;
        }
        if actual_sha.eq_ignore_ascii_case(&entry.asset_sha256) {
            return Some(entry.clone());
        }
    }
    None
}

/// Look up a receipt by exact normalized relative path and verify the SHA-256
/// of the requested live asset (walking every path component without
/// symlinks, staying inside `root`). `entry.asset_rel_path` is never used to
/// pick the file to hash; it must equal the requested path. Requires an exact
/// label match from `expected_figure_labels`.
pub fn verified_receipt_for_asset(
    store: &FigureAuditReceiptStore,
    root: &Path,
    asset_rel_path: &str,
    expected_figure_labels: &[&str],
) -> Option<FigureAuditReceiptEntry> {
    if expected_figure_labels.is_empty() {
        return None;
    }
    let key = strict_rel_path(asset_rel_path)?;
    let entry = store.entries.get(&key)?;
    let label = entry.figure_label.as_deref()?;
    if !expected_figure_labels.contains(&label) {
        return None;
    }
    validate_receipt_entry(entry).ok()?;
    let actual_sha = hash_regular_file_under_root(root, &key)?;
    if actual_sha.eq_ignore_ascii_case(&entry.asset_sha256) {
        Some(entry.clone())
    } else {
        None
    }
}

/// Look up a receipt by exact normalized relative path and verify the SHA-256
/// of the live asset under `root` without requiring a TeX float label match.
/// Intended for standalone figure auditing (`paper_audit`); manuscript readiness
/// gates MUST use [`verified_receipt_for_disk_file`] or [`verified_receipt_for_asset`].
pub fn verified_receipt_for_asset_unbound(
    store: &FigureAuditReceiptStore,
    root: &Path,
    asset_rel_path: &str,
) -> Option<FigureAuditReceiptEntry> {
    let key = strict_rel_path(asset_rel_path)?;
    let entry = store.entries.get(&key)?;
    validate_receipt_entry(entry).ok()?;
    let actual_sha = hash_regular_file_under_root(root, &key)?;
    if actual_sha.eq_ignore_ascii_case(&entry.asset_sha256) {
        Some(entry.clone())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(asset_rel_path: &str, sha: &str, label: &str) -> FigureAuditReceiptEntry {
        FigureAuditReceiptEntry {
            asset_rel_path: asset_rel_path.to_string(),
            asset_sha256: sha.to_string(),
            figure_label: Some(label.to_string()),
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
        }
    }

    #[test]
    fn receipt_verifies_exact_sha256_label_and_rejects_stale_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let fig_dir = root.join("paper/figs");
        std::fs::create_dir_all(&fig_dir).expect("mkdir");
        let pdf = fig_dir.join("fig1.pdf");
        std::fs::write(&pdf, b"%PDF-1.7 test-bytes-v1").expect("write v1");
        let sha1 = sha256_file_hex(&pdf).expect("sha1");
        upsert_receipt_entry(root, entry("paper/figs/fig1.pdf", &sha1, "fig:overview"))
            .expect("upsert");
        let loaded = load_receipt_store(root);
        assert_eq!(
            verified_receipt_for_asset(&loaded, root, "paper/figs/fig1.pdf", &["fig:overview"]),
            Some(entry("paper/figs/fig1.pdf", &sha1, "fig:overview"))
        );
        // Label must bind exactly.
        assert!(
            verified_receipt_for_asset(&loaded, root, "paper/figs/fig1.pdf", &["fig:result"])
                .is_none()
        );
        assert!(verified_receipt_for_disk_file(
            &loaded,
            &pdf,
            &["paper/figs/fig1.pdf"],
            &["fig:TOTALLY_OTHER"]
        )
        .is_none());
        // Mutating a single byte invalidates the receipt (fail-closed!).
        std::fs::write(&pdf, b"%PDF-1.7 test-bytes-v2").expect("write v2");
        assert!(verified_receipt_for_asset(
            &loaded,
            root,
            "paper/figs/fig1.pdf",
            &["fig:overview"]
        )
        .is_none());
    }

    #[test]
    fn rejects_unknown_missing_and_invalid_fields_on_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let fig_dir = root.join("paper/figs");
        std::fs::create_dir_all(&fig_dir).expect("mkdir");
        let pdf = fig_dir.join("fig1.pdf");
        std::fs::write(&pdf, b"%PDF-1.7 test-bytes-v1").expect("write");
        let sha1 = sha256_file_hex(&pdf).expect("sha1");
        let base = entry("paper/figs/fig1.pdf", &sha1, "fig:overview");
        let good = serde_json::json!({
            "schema": FIGURE_AUDIT_RECEIPT_SCHEMA,
            "entries": {"paper/figs/fig1.pdf": serde_json::to_value(&base).expect("value")},
        });
        let write = |v: &serde_json::Value| {
            std::fs::create_dir_all(root.join(".tofu")).expect("mkdir");
            std::fs::write(
                root.join(FIGURE_AUDIT_RECEIPT_REL_PATH),
                serde_json::to_vec(v).expect("json"),
            )
            .expect("write");
        };
        write(&good);
        assert_eq!(load_receipt_store(root).entries.len(), 1);

        // Unknown entry field.
        let mut unknown = good.clone();
        unknown["entries"]["paper/figs/fig1.pdf"]["verdict"] = serde_json::json!("passed");
        write(&unknown);
        assert!(load_receipt_store(root).entries.is_empty());

        // Unknown top-level field.
        let mut unknown_top = good.clone();
        unknown_top["extra"] = serde_json::json!(true);
        write(&unknown_top);
        assert!(load_receipt_store(root).entries.is_empty());

        // Missing required defect field (incomplete receipt).
        let mut missing = good.clone();
        missing["entries"]["paper/figs/fig1.pdf"]
            .as_object_mut()
            .expect("obj")
            .remove("text_overlaps");
        write(&missing);
        assert!(load_receipt_store(root).entries.is_empty());

        // Invalid hash / path / label.
        for mutate in [
            |v: &mut serde_json::Value| {
                v["entries"]["paper/figs/fig1.pdf"]["asset_sha256"] =
                    serde_json::json!("not-a-sha");
            },
            |v: &mut serde_json::Value| {
                v["entries"]["paper/figs/fig1.pdf"]["asset_rel_path"] =
                    serde_json::json!("../outside.pdf");
            },
            |v: &mut serde_json::Value| {
                v["entries"]["paper/figs/fig1.pdf"]["figure_label"] = serde_json::json!("");
            },
        ] {
            let mut bad = good.clone();
            mutate(&mut bad);
            write(&bad);
            assert!(load_receipt_store(root).entries.is_empty());
        }
    }

    #[test]
    fn rejects_symlink_traversal_and_suffix_lookalikes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let real_dir = root.join("paper/figs");
        std::fs::create_dir_all(&real_dir).expect("mkdir");
        std::fs::create_dir_all(root.join("other/figs")).expect("mkdir other");
        let real = real_dir.join("fig1.pdf");
        let outside = root.join("other/figs/fig1.pdf");
        std::fs::write(&real, b"%PDF real").expect("write real");
        std::fs::write(&outside, b"%PDF other").expect("write other");
        let sha_real = sha256_file_hex(&real).expect("sha real");
        upsert_receipt_entry(
            root,
            entry("paper/figs/fig1.pdf", &sha_real, "fig:overview"),
        )
        .expect("upsert");
        let loaded = load_receipt_store(root);
        // Suffix lookalike key must not match.
        assert!(verified_receipt_for_disk_file(
            &loaded,
            &real,
            &["figs/fig1.pdf"],
            &["fig:overview"]
        )
        .is_none());
        // Traversal request must be rejected.
        assert!(verified_receipt_for_asset(
            &loaded,
            root,
            "paper/figs/../figs/fig1.pdf",
            &["fig:overview"]
        )
        .is_none());
        // Symlinked asset path must be rejected even when bytes hash to the receipt.
        let link = real_dir.join("link.pdf");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let sha_link = sha256_file_hex(&link);
        assert!(sha_link.is_none(), "sha256_file_hex must refuse symlink");
        assert!(hash_regular_file_under_root(root, "paper/figs/link.pdf").is_none());
        // Entry pointing at another file must not hash that entry path.
        let sha_other = sha256_file_hex(&outside).expect("sha other");
        assert!(hash_regular_file_under_root(root, "other/figs/fig1.pdf").is_some());
        assert_ne!(sha_real, sha_other);
    }

    #[test]
    fn to_audit_input_maps_measured_defect_fields() {
        let mut bad = entry("paper/figs/fig1.pdf", &"0".repeat(64), "fig:overview");
        bad.text_overlaps = 9;
        bad.graphic_overlaps = 9;
        bad.edge_clipped = true;
        bad.t2i_assisted = true;
        let input = bad.to_audit_input();
        let audit = tofu_research::research::figure_depth_audit::audit_figure_style(&input);
        for code in [
            "text_overlap",
            "graphic_overlap",
            "edge_clipped",
            "t2i_assisted",
        ] {
            assert!(
                audit.findings.iter().any(|f| f.code == code),
                "missing {code}: {:?}",
                audit.findings
            );
        }
    }
}
