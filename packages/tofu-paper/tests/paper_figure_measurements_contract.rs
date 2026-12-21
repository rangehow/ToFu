//! Contract guard for contracts/paper_figure_measurements_v1.json.
//!
//! Pins the measured-PDF sidecar path, path conventions, metric semantics,
//! and the canonical checksum reference vector consumed by
//! `packages/tofu-paper/src/figure_measurements.rs`.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use tofu_paper::figure_measurements::{
    canonical_json_string, canonical_row_checksum, parse_figure_measurements_str,
    FIGURE_MEASUREMENTS_REL_PATH, FIGURE_MEASUREMENTS_SCHEMA,
};

const CONTRACT_PATH: &str = "contracts/paper_figure_measurements_v1.json";
const DOC_PATH: &str = "docs/PAPER_QUALITY.md";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn load_contract() -> Value {
    let text = fs::read_to_string(repo_root().join(CONTRACT_PATH))
        .expect("contract file must exist and be readable");
    serde_json::from_str(&text).expect("contract must be valid JSON")
}

#[test]
fn contract_pins_paths_schema_and_authority_doc() {
    let c = load_contract();
    assert_eq!(c["schema"], "tofu.paper.figure_measurements_contract/v1");
    assert_eq!(c["sidecar_schema"], FIGURE_MEASUREMENTS_SCHEMA);
    assert_eq!(c["authority_doc"], DOC_PATH);
    assert_eq!(
        c["guard"],
        "packages/tofu-paper/tests/paper_figure_measurements_contract.rs"
    );
    assert_eq!(
        c["path"]["fixed"],
        "<main_dir>/reports/figure_measurements.json"
    );
    assert_eq!(
        c["path"]["paper_a_example"],
        "paper/reports/figure_measurements.json"
    );
    assert_eq!(c["path"]["repo_root_fallback"], false);
    assert_eq!(
        FIGURE_MEASUREMENTS_REL_PATH,
        "reports/figure_measurements.json"
    );
    assert_eq!(c["paths"]["manuscript"]["base"], "repo_root");
    assert_eq!(c["paths"]["manuscript"]["example"], "paper/main.tex");
    assert_eq!(c["paths"]["source_pdf"]["base"], "repo_root");
    assert_eq!(
        c["paths"]["source_pdf"]["example"],
        "paper/figs/out/q_curve.pdf"
    );
    assert!(
        repo_root().join(DOC_PATH).is_file(),
        "authority doc missing"
    );
}

#[test]
fn contract_pins_metric_semantics() {
    let c = load_contract();
    let metrics = &c["metrics"];
    assert_eq!(metrics["panel_gutter_cm"]["constraint"], ">= 0.0");
    assert!(metrics["panel_gutter_cm"]["semantics"]
        .as_str()
        .expect("semantics")
        .contains("single-panel"));
    assert!(metrics["panel_gutter_cm"]["semantics"]
        .as_str()
        .expect("semantics")
        .contains("internal"));
    assert_eq!(
        metrics["panel_vertical_alignment"]["values"],
        serde_json::json!(["center", "top", "bottom"])
    );
    assert!(metrics["panel_vertical_alignment"]["semantics"]
        .as_str()
        .expect("semantics")
        .contains("single-panel"));
    assert_eq!(metrics["font_size_pt"]["constraint"], "> 0.0");
    assert!(metrics["font_size_pt"]["semantics"]
        .as_str()
        .expect("semantics")
        .contains("minimum"));
    assert_eq!(
        metrics["palette"]["values"],
        serde_json::json!(["editorial", "okabe_ito", "nature", "acl"])
    );
}

#[test]
fn contract_checksum_reference_vector_reproduces_exactly() {
    let c = load_contract();
    let checksum = &c["checksum_sha256"];
    let row = &checksum["reference_row_without_checksum"];
    let canonical = canonical_json_string(row);
    assert_eq!(
        canonical,
        checksum["reference_canonical_json"]
            .as_str()
            .expect("canonical")
    );
    assert_eq!(
        canonical_row_checksum(row).as_deref(),
        checksum["reference_sha256"].as_str()
    );

    // A full sidecar using the reference row plus checksum validates.
    let mut row_with_checksum = row.clone();
    row_with_checksum["checksum_sha256"] = checksum["reference_sha256"].clone();
    let file = serde_json::json!({
        "schema": FIGURE_MEASUREMENTS_SCHEMA,
        "manuscript": "paper/main.tex",
        "figures": [row_with_checksum],
    });
    let parsed = parse_figure_measurements_str(&serde_json::to_string(&file).expect("json"))
        .expect("reference vector must validate");
    assert_eq!(parsed.figures.len(), 1);
    assert_eq!(parsed.figures[0].figure_label, "fig:q-curve");
    assert_eq!(parsed.figures[0].metrics.panel_gutter_cm, 0.353);
}
#[test]
fn contract_draft_cross_check_checksum_passes_canonicalization() {
    let c = load_contract();
    let cross = &c["checksum_sha256"]["draft_cross_check"];
    let row = &cross["row_without_checksum"];
    let canonical = canonical_json_string(row);
    assert_eq!(
        canonical,
        cross["canonical_json"].as_str().expect("canonical")
    );
    assert_eq!(
        canonical_row_checksum(row).as_deref(),
        cross["claimed_checksum_sha256"].as_str()
    );
    assert_eq!(cross["matches"], true);
}
