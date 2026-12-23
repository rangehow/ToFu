//! Contract guard for `contracts/paper_figure_exemplar_pack_v1.json` and
//! `docs/PAPER_FIGURE_WORKSHOP.md`.

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

const CONTRACT_PATH: &str = "contracts/paper_figure_exemplar_pack_v1.json";
const DOC_PATH: &str = "docs/PAPER_FIGURE_WORKSHOP.md";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn exemplar_pack_contract_validates_schema_urls_and_bars() {
    let text = fs::read_to_string(repo_root().join(CONTRACT_PATH))
        .expect("contracts/paper_figure_exemplar_pack_v1.json must exist");
    let c: Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!(c["schema"], "tofu.paper.figure_exemplar_pack/v1");
    assert_eq!(c["version"], 1);
    assert_eq!(c["authority_doc"], DOC_PATH);
    assert!(!text.contains("/mnt/"), "must not embed local paths");

    let bars = c["visual_jury_bars"].as_object().expect("visual_jury_bars");
    for key in [
        "min_blind_comprehension_10",
        "min_aesthetic_craft_10",
        "min_scientific_faithfulness_10",
        "min_exemplar_alignment_10",
    ] {
        let v = bars
            .get(key)
            .and_then(Value::as_f64)
            .unwrap_or_else(|| panic!("missing numeric bar {key}"));
        assert!((5.0..=9.5).contains(&v), "bar {key}={v} out of range");
    }
    assert!(
        bars.get("min_independent_vision_families")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            >= 2
    );

    let packs = c["packs"].as_array().expect("packs array");
    assert!(!packs.is_empty());
    let default_id = c["scope"]["default_pack_id"]
        .as_str()
        .expect("default_pack_id");
    assert!(
        packs.iter().any(|p| p["id"].as_str() == Some(default_id)),
        "default_pack_id must exist in packs"
    );

    let mut seen_packs = BTreeSet::new();
    for pack in packs {
        let pid = pack["id"].as_str().expect("pack id");
        assert!(seen_packs.insert(pid.to_string()), "duplicate pack {pid}");
        let papers = pack["papers"].as_array().expect("pack papers");
        assert!(papers.len() >= 4, "pack {pid} must cite >= 4 papers");
        let mut seen_arxiv = BTreeSet::new();
        for paper in papers {
            let aid = paper["arxiv_id"].as_str().expect("arxiv_id");
            assert!(
                seen_arxiv.insert(aid.to_string()),
                "duplicate arxiv_id {aid}"
            );
            let abs = paper["urls"]["arxiv_abs"].as_str().expect("arxiv_abs");
            let pdf = paper["urls"]["arxiv_pdf"].as_str().expect("arxiv_pdf");
            assert!(abs.starts_with("https://arxiv.org/abs/"));
            assert!(pdf.starts_with("https://arxiv.org/pdf/"));
            assert!(
                !paper["reference_pages"]
                    .as_array()
                    .expect("reference_pages")
                    .is_empty(),
                "paper {aid} must name reference_pages"
            );
        }
    }

    // Verify `tofu_research::research::figure_exemplars` deserializes the exact same contract cleanly.
    let resolved = tofu_research::research::figure_exemplars::resolve_exemplar_pack(None);
    assert_eq!(resolved.id, default_id);
}
