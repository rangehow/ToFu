//! Hash-bound measured PDF figure sidecar
//! (`<main_dir>/reports/figure_measurements.json`, schema
//! `tofu.paper.figure_measurements/v1`).
//!
//! Why this exists:
//! `project_overview::audit_overview_figures_with_receipts` can only audit
//! inline TikZ/pgfplots figures from TeX; external matplotlib/PDF/SVG figures
//! were permanently `figure_quality_unverified` unless a ToFu-measured
//! `.tofu/figure_audits.json` receipt existed. This module validates an
//! explicitly measured sidecar JSON whose rows are bound to one real figure
//! float, one resolved on-disk PDF (`source_pdf` + `source_pdf_sha256`), and
//! one self-consistent canonical checksum. Invalid, incomplete, stale, or
//! checksum-mismatched data fails closed (no metrics trusted -> unverified).
//!
//! Contract pins (see `contracts/paper_figure_measurements_v1.json`):
//! - Only `<main_dir>/reports/figure_measurements.json` is read, where
//!   `<main_dir>` is the directory containing the manuscript entry `.tex`
//!   (for `paper/main.tex` that is `paper/reports/figure_measurements.json`).
//!   There is no fallback to `<canon_root>/reports/figure_measurements.json`.
//! - `manuscript` is repo-root-relative (`paper/main.tex`).
//! - `source_pdf` is repo-root-relative POSIX (`paper/figs/out/q_curve.pdf`),
//!   matching the resolved primary `\includegraphics` asset of the bound float.
//! - Metrics: `prose_chars` >= 0; `panel_width_fraction` in `(0, 1]`;
//!   `panel_gutter_cm` >= 0 (`0.0` is the single-panel / not-applicable
//!   sentinel; composites report the minimum internal inter-panel gap in cm);
//!   `panel_vertical_alignment` in `center|top|bottom` (`center` for aligned
//!   multi-panel and for single-panel); `font_size_pt` > 0 is the minimum
//!   effective printed font size in points; `palette` is lowercase snake_case
//!   (`editorial|okabe_ito|nature|acl`).
//! - `checksum_sha256` is the lowercase SHA-256 hex of the compact JSON
//!   serialization of the row with `checksum_sha256` removed, object keys
//!   sorted lexicographically, no whitespace, shortest round-trip floats, and
//!   standard minimal string escaping (ASCII is never `\u`-escaped).
//!
//! Anti-forgery boundary: JSON alone cannot prove a real measurement (hashes,
//! tool names, and the checksum are all writer-controlled). This gate only
//! prevents missing/stale/corrupted sidecars from being treated as verified
//! evidence; it hard-binds every accepted row to the live PDF bytes.

use std::path::Path;

use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use tofu_research::research::figure_depth_audit::{FigureAuditInput, FigureRole, PanelAlignment};
use tofu_research::research::figures::PalettePreset;

pub const FIGURE_MEASUREMENTS_SCHEMA: &str = "tofu.paper.figure_measurements/v1";
/// Relative to the manuscript directory (`<main_dir>`), never the repo root.
pub const FIGURE_MEASUREMENTS_REL_PATH: &str = "reports/figure_measurements.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FigureMeasurementsFile {
    pub schema: String,
    pub manuscript: String,
    pub figures: Vec<FigureMeasurementRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FigureMeasurementRow {
    pub figure_label: String,
    pub source_pdf: String,
    pub source_pdf_sha256: String,
    pub measurement_tool: String,
    pub measurement_tool_version: String,
    pub measurement_method: String,
    pub measured_at: String,
    pub metrics: FigureMeasurementMetrics,
    pub checksum_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FigureMeasurementMetrics {
    pub prose_chars: usize,
    pub caption_dependent: bool,
    pub panel_width_fraction: f64,
    pub panel_gutter_cm: f64,
    pub panel_vertical_alignment: PanelAlignment,
    pub font_size_pt: f64,
    pub palette: PalettePreset,
}

impl FigureMeasurementRow {
    /// Project the measured PDF facts into the shared figure audit input.
    /// Sidecar rows carry no depth role/labels, so they audit as `Other` with
    /// all presentation facts supplied (never guessed).
    pub fn to_audit_input(&self) -> FigureAuditInput {
        FigureAuditInput {
            role: FigureRole::Other,
            box_count: None,
            concrete_examples: None,
            has_quantitative_values: None,
            labels: Vec::new(),
            label_budget_chars: None,
            is_decorative_only: false,
            prose_chars: Some(self.metrics.prose_chars),
            caption_dependent: Some(self.metrics.caption_dependent),
            panel_width_fraction: Some(self.metrics.panel_width_fraction),
            panel_gutter_cm: Some(self.metrics.panel_gutter_cm),
            panel_vertical_alignment: Some(self.metrics.panel_vertical_alignment),
            font_size_pt: Some(self.metrics.font_size_pt),
            palette: Some(self.metrics.palette),
            text_overlaps: None,
            graphic_overlaps: None,
            edge_clipped: None,
            t2i_assisted: None,
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Strict POSIX relative path: no absolute paths, backslashes, empty
/// components, `.` or `..` segments, or trailing slash.
pub fn normalize_strict_rel_path(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains('\\') || raw.starts_with('/') || raw.ends_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for part in raw.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        parts.push(part);
    }
    Some(parts.join("/"))
}

fn write_canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => {
            let encoded = serde_json::to_string(number).unwrap_or_default();
            out.push_str(&encoded);
        }
        Value::String(text) => {
            let encoded = serde_json::to_string(text).unwrap_or_default();
            out.push_str(&encoded);
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            out.push('{');
            for (idx, key) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                let encoded = serde_json::to_string(key).unwrap_or_default();
                out.push_str(&encoded);
                out.push(':');
                if let Some(child) = map.get(key) {
                    write_canonical_json(child, out);
                }
            }
            out.push('}');
        }
    }
}

/// Canonical compact JSON: keys sorted lexicographically, no whitespace,
/// shortest round-trip numbers, standard minimal string escaping.
pub fn canonical_json_string(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(value, &mut out);
    out
}

/// Canonical checksum of one row: remove `checksum_sha256`, canonicalize, hash.
pub fn canonical_row_checksum(row: &Value) -> Option<String> {
    let object = row.as_object()?;
    let mut filtered = serde_json::Map::new();
    for (key, value) in object {
        if key != "checksum_sha256" {
            filtered.insert(key.clone(), value.clone());
        }
    }
    let canonical = canonical_json_string(&Value::Object(filtered));
    Some(sha256_hex(canonical.as_bytes()))
}

fn valid_utc_rfc3339(value: &str) -> bool {
    DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.offset().local_minus_utc() == 0)
        .unwrap_or(false)
}

fn non_empty_trimmed(value: &str) -> bool {
    !value.trim().is_empty() && value.trim() == value
}

fn validate_metrics(metrics: &FigureMeasurementMetrics) -> Result<(), String> {
    if !metrics.panel_width_fraction.is_finite()
        || metrics.panel_width_fraction <= 0.0
        || metrics.panel_width_fraction > 1.0
    {
        return Err("panel_width_fraction must be in (0, 1]".to_string());
    }
    if !metrics.panel_gutter_cm.is_finite() || metrics.panel_gutter_cm < 0.0 {
        return Err("panel_gutter_cm must be finite and >= 0.0".to_string());
    }
    if !metrics.font_size_pt.is_finite() || metrics.font_size_pt <= 0.0 {
        return Err("font_size_pt must be finite and > 0.0".to_string());
    }
    Ok(())
}

/// Validate a parsed JSON value into the strict measurements file. Any schema
/// error, unknown/self-reported key, invalid metric, duplicate label, or
/// checksum mismatch rejects the whole file (fail-closed).
pub fn validate_figure_measurements_value(value: &Value) -> Result<FigureMeasurementsFile, String> {
    let file: FigureMeasurementsFile = serde_json::from_value(value.clone())
        .map_err(|e| format!("invalid figure_measurements schema: {e}"))?;
    if file.schema != FIGURE_MEASUREMENTS_SCHEMA {
        return Err(format!(
            "unexpected figure_measurements schema {:?}",
            file.schema
        ));
    }
    if normalize_strict_rel_path(&file.manuscript).as_deref() != Some(file.manuscript.as_str()) {
        return Err("manuscript must be a clean repo-relative POSIX path".to_string());
    }
    if !file.manuscript.ends_with(".tex") {
        return Err("manuscript must name the entry .tex file".to_string());
    }
    if file.figures.is_empty() {
        return Err("figure_measurements figures must be non-empty".to_string());
    }
    let raw_rows = value
        .get("figures")
        .and_then(Value::as_array)
        .ok_or_else(|| "figures must be an array".to_string())?;
    if raw_rows.len() != file.figures.len() {
        return Err("figures array shape mismatch".to_string());
    }
    let mut seen_labels = std::collections::HashSet::new();
    for (row, raw_row) in file.figures.iter().zip(raw_rows.iter()) {
        if !non_empty_trimmed(&row.figure_label) {
            return Err(
                "figure_label must be non-empty without surrounding whitespace".to_string(),
            );
        }
        if !seen_labels.insert(row.figure_label.clone()) {
            return Err(format!("duplicate figure_label {}", row.figure_label));
        }
        if normalize_strict_rel_path(&row.source_pdf).as_deref() != Some(row.source_pdf.as_str())
            || !row.source_pdf.ends_with(".pdf")
        {
            return Err(format!(
                "source_pdf {} must be a clean repo-root-relative .pdf path",
                row.source_pdf
            ));
        }
        if !is_lower_hex_64(&row.source_pdf_sha256) {
            return Err("source_pdf_sha256 must be 64 lowercase hex".to_string());
        }
        if !is_lower_hex_64(&row.checksum_sha256) {
            return Err("checksum_sha256 must be 64 lowercase hex".to_string());
        }
        for (name, text) in [
            ("measurement_tool", &row.measurement_tool),
            ("measurement_tool_version", &row.measurement_tool_version),
            ("measurement_method", &row.measurement_method),
        ] {
            if !non_empty_trimmed(text) {
                return Err(format!(
                    "{name} must be non-empty without surrounding whitespace"
                ));
            }
        }
        if !valid_utc_rfc3339(&row.measured_at) {
            return Err("measured_at must be RFC3339 with zero UTC offset".to_string());
        }
        validate_metrics(&row.metrics)?;
        let computed = canonical_row_checksum(raw_row)
            .ok_or_else(|| "figure measurement row must be a JSON object".to_string())?;
        if computed != row.checksum_sha256 {
            return Err(format!("checksum_sha256 mismatch for {}", row.figure_label));
        }
    }
    Ok(file)
}

pub fn parse_figure_measurements_str(text: &str) -> Result<FigureMeasurementsFile, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("invalid figure_measurements JSON: {e}"))?;
    validate_figure_measurements_value(&value)
}

/// Load and validate `<main_dir>/reports/figure_measurements.json`. Missing,
/// symlinked, unreadable, or invalid files return `None` (fail-closed).
pub fn load_figure_measurements(main_dir: &Path) -> Option<FigureMeasurementsFile> {
    let path = main_dir.join(FIGURE_MEASUREMENTS_REL_PATH);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    parse_figure_measurements_str(&text).ok()
}

/// True when the sidecar names this manuscript's repo-relative entry `.tex`.
pub fn manuscript_path_matches(file: &FigureMeasurementsFile, main_rel: &str) -> bool {
    normalize_strict_rel_path(main_rel).as_deref() == Some(file.manuscript.as_str())
}

/// Verify a row is hard-bound to the live resolved PDF on disk: exact
/// main_dir-relative `source_pdf` match plus SHA-256 of the real file bytes.
pub fn row_bound_to_disk_pdf(
    row: &FigureMeasurementRow,
    expected_source_pdf_rel: &str,
    disk_path: &Path,
) -> bool {
    if row.source_pdf != expected_source_pdf_rel {
        return false;
    }
    let Some(actual) = crate::figure_audit_receipt::sha256_file_hex(disk_path) else {
        return false;
    };
    actual.eq_ignore_ascii_case(&row.source_pdf_sha256)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_row_without_checksum() -> Value {
        json!({
            "figure_label": "fig:q-curve",
            "source_pdf": "paper/figs/out/q_curve.pdf",
            "source_pdf_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "measurement_tool": "pymupdf",
            "measurement_tool_version": "1.24.10",
            "measurement_method": "pymupdf-drawings-and-text-spans",
            "measured_at": "2026-12-20T00:00:00Z",
            "metrics": {
                "prose_chars": 88,
                "caption_dependent": false,
                "panel_width_fraction": 0.904,
                "panel_gutter_cm": 0.353,
                "panel_vertical_alignment": "center",
                "font_size_pt": 7.5,
                "palette": "editorial"
            }
        })
    }

    fn sample_row() -> Value {
        let mut row = sample_row_without_checksum();
        let checksum = canonical_row_checksum(&row).expect("checksum");
        row["checksum_sha256"] = json!(checksum);
        row
    }

    fn sample_file() -> Value {
        json!({
            "schema": FIGURE_MEASUREMENTS_SCHEMA,
            "manuscript": "paper/main.tex",
            "figures": [sample_row()]
        })
    }

    #[test]
    fn reference_vector_matches_contract_pin() {
        let row = sample_row_without_checksum();
        let canonical = canonical_json_string(&row);
        assert_eq!(
            canonical,
            "{\"figure_label\":\"fig:q-curve\",\"measured_at\":\"2026-12-20T00:00:00Z\",\"measurement_method\":\"pymupdf-drawings-and-text-spans\",\"measurement_tool\":\"pymupdf\",\"measurement_tool_version\":\"1.24.10\",\"metrics\":{\"caption_dependent\":false,\"font_size_pt\":7.5,\"palette\":\"editorial\",\"panel_gutter_cm\":0.353,\"panel_vertical_alignment\":\"center\",\"panel_width_fraction\":0.904,\"prose_chars\":88},\"source_pdf\":\"paper/figs/out/q_curve.pdf\",\"source_pdf_sha256\":\"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"}"
        );
        assert_eq!(
            sha256_hex(canonical.as_bytes()),
            "c3d2bc4e936650efb1cfbbe4b097dd4eb8744a96017fd016eb32aa427ec4d140"
        );
    }

    #[test]
    fn validates_well_formed_file_and_projects_all_presentation_metrics() {
        let file = validate_figure_measurements_value(&sample_file()).expect("valid");
        assert_eq!(file.manuscript, "paper/main.tex");
        let input = file.figures[0].to_audit_input();
        assert_eq!(input.role, FigureRole::Other);
        assert_eq!(input.prose_chars, Some(88));
        assert_eq!(input.caption_dependent, Some(false));
        assert_eq!(input.panel_width_fraction, Some(0.904));
        assert_eq!(input.panel_gutter_cm, Some(0.353));
        assert_eq!(input.panel_vertical_alignment, Some(PanelAlignment::Center));
        assert_eq!(input.font_size_pt, Some(7.5));
        assert_eq!(input.palette, Some(PalettePreset::Editorial));
        assert!(crate::figure_measurements::manuscript_path_matches(
            &file,
            "paper/main.tex"
        ));
        assert!(!crate::figure_measurements::manuscript_path_matches(
            &file,
            "other/main.tex"
        ));
    }

    #[test]
    fn rejects_unknown_and_self_reported_fields() {
        let mut with_verdict = sample_row();
        with_verdict["verdict"] = json!("passed");
        let mut file = sample_file();
        file["figures"] = json!([with_verdict]);
        assert!(validate_figure_measurements_value(&file).is_err());

        let mut file = sample_file();
        file["status"] = json!("passed");
        assert!(validate_figure_measurements_value(&file).is_err());

        let mut row = sample_row();
        row["metrics"]["passed"] = json!(true);
        let mut file = sample_file();
        file["figures"] = json!([row]);
        assert!(validate_figure_measurements_value(&file).is_err());
    }

    #[test]
    fn rejects_checksum_mismatch_and_bad_hex() {
        let mut row = sample_row();
        row["checksum_sha256"] = json!("0".repeat(64));
        let mut file = sample_file();
        file["figures"] = json!([row]);
        assert!(validate_figure_measurements_value(&file).is_err());

        let mut row = sample_row();
        row["source_pdf_sha256"] =
            json!("0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef");
        let checksum = canonical_row_checksum(&row).expect("checksum");
        row["checksum_sha256"] = json!(checksum);
        let mut file = sample_file();
        file["figures"] = json!([row]);
        assert!(validate_figure_measurements_value(&file).is_err());
    }

    #[test]
    fn rejects_invalid_metric_semantics() {
        for (field, value) in [
            ("panel_width_fraction", json!(0.0)),
            ("panel_width_fraction", json!(1.2)),
            ("panel_gutter_cm", json!(-0.01)),
            ("font_size_pt", json!(0.0)),
            ("panel_vertical_alignment", json!("aligned")),
            ("palette", json!("okabe-ito")),
        ] {
            let mut row = sample_row_without_checksum();
            row["metrics"][field] = value;
            let checksum = canonical_row_checksum(&row).expect("checksum");
            row["checksum_sha256"] = json!(checksum);
            let mut file = sample_file();
            file["figures"] = json!([row]);
            assert!(
                validate_figure_measurements_value(&file).is_err(),
                "{field} should be rejected"
            );
        }
        // Single-panel sentinel 0.0 and okabe_ito spelling are valid.
        let mut row = sample_row_without_checksum();
        row["metrics"]["panel_gutter_cm"] = json!(0.0);
        row["metrics"]["palette"] = json!("okabe_ito");
        let checksum = canonical_row_checksum(&row).expect("checksum");
        row["checksum_sha256"] = json!(checksum);
        let mut file = sample_file();
        file["figures"] = json!([row]);
        assert!(validate_figure_measurements_value(&file).is_ok());
    }

    #[test]
    fn rejects_non_utc_time_duplicate_labels_and_empty_figures() {
        let mut row = sample_row_without_checksum();
        row["measured_at"] = json!("2026-12-20T00:00:00+08:00");
        let checksum = canonical_row_checksum(&row).expect("checksum");
        row["checksum_sha256"] = json!(checksum);
        let mut file = sample_file();
        file["figures"] = json!([row]);
        assert!(validate_figure_measurements_value(&file).is_err());

        let mut file = sample_file();
        file["figures"] = json!([sample_row(), sample_row()]);
        assert!(validate_figure_measurements_value(&file).is_err());

        let mut file = sample_file();
        file["figures"] = json!([]);
        assert!(validate_figure_measurements_value(&file).is_err());
    }

    #[test]
    fn load_reads_only_main_dir_sidecar_and_rejects_missing_or_symlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main_dir = dir.path().join("paper");
        std::fs::create_dir_all(&main_dir).expect("mkdir");
        assert!(load_figure_measurements(&main_dir).is_none());

        // Repo-root-only sidecar is ignored (no fallback).
        let root_sidecar = dir.path().join(FIGURE_MEASUREMENTS_REL_PATH);
        std::fs::create_dir_all(root_sidecar.parent().expect("parent")).expect("mkdir root");
        std::fs::write(
            &root_sidecar,
            serde_json::to_string(&sample_file()).expect("json"),
        )
        .expect("write root sidecar");
        assert!(load_figure_measurements(&main_dir).is_none());

        let sidecar = main_dir.join(FIGURE_MEASUREMENTS_REL_PATH);
        std::fs::create_dir_all(sidecar.parent().expect("parent")).expect("mkdir sidecar");
        std::fs::write(
            &sidecar,
            serde_json::to_string(&sample_file()).expect("json"),
        )
        .expect("write sidecar");
        let loaded = load_figure_measurements(&main_dir).expect("loaded");
        assert_eq!(loaded.figures.len(), 1);

        #[cfg(unix)]
        {
            std::fs::remove_file(&sidecar).expect("remove");
            std::os::unix::fs::symlink(&root_sidecar, &sidecar).expect("symlink");
            assert!(load_figure_measurements(&main_dir).is_none());
        }
    }
}
