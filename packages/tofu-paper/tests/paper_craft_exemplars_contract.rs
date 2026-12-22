//! Contract guard for `contracts/paper_craft_exemplars_v1.json` and
//! `docs/PAPER_CRAFT_EXEMPLARS.md`.

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

const CONTRACT_PATH: &str = "contracts/paper_craft_exemplars_v1.json";
const DOC_PATH: &str = "docs/PAPER_CRAFT_EXEMPLARS.md";
const SNAPSHOT: &str = "2026-12-22";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn craft_exemplars_contract_is_complete_traceable_and_consistent() {
    let text = fs::read_to_string(repo_root().join(CONTRACT_PATH))
        .expect("contracts/paper_craft_exemplars_v1.json must exist");
    assert!(
        !text.contains("/mnt/"),
        "contract must not embed local absolute paths"
    );
    let c: Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!(c["schema"], "tofu.paper.craft_exemplars/v1");
    assert_eq!(c["version"], 1);
    assert_eq!(c["snapshot_date"], SNAPSHOT);
    assert_eq!(c["authority_doc"], DOC_PATH);

    let papers = c["papers"].as_array().expect("papers array");
    assert_eq!(papers.len(), 22);
    assert_eq!(c["scope"]["paper_count"].as_u64(), Some(22));

    let mut ids = BTreeSet::new();
    for p in papers {
        let id = p["arxiv_id"].as_str().expect("arxiv_id");
        assert!(ids.insert(id.to_string()), "duplicate arxiv_id {id}");
        assert!(!p["title"].as_str().unwrap_or("").trim().is_empty());
        assert!(!p["venue"].as_str().unwrap_or("").trim().is_empty());
        assert!(!p["award"].as_str().unwrap_or("").trim().is_empty());
        for ukey in ["arxiv_abs", "arxiv_pdf", "arxiv_source"] {
            let u = p["urls"][ukey].as_str().expect("url");
            assert!(u.starts_with("https://arxiv.org/"), "bad url {u}");
        }
    }

    let cats = c["four_figure_categories"]
        .as_array()
        .expect("four_figure_categories");
    let cat_names: BTreeSet<&str> = cats.iter().filter_map(|v| v["category"].as_str()).collect();
    for required in [
        "problem_story",
        "mechanism_explainer",
        "method_architecture",
        "result_chart",
    ] {
        assert!(cat_names.contains(required), "missing category {required}");
    }
    for cat in cats {
        assert!(!cat["visual_grammar"].as_array().unwrap().is_empty());
        assert!(!cat["anti_patterns"].as_array().unwrap().is_empty());
    }

    let bounds = c["derived_gate_bounds"]
        .as_object()
        .expect("derived_gate_bounds");
    assert!(bounds["abstract_printed_words_max"].as_u64().unwrap() >= 220);
    assert_eq!(bounds["abstract_pvalues_max"].as_u64(), Some(0));
    assert!(bounds["min_arraystretch_floor"].as_f64().unwrap() >= 0.88);
    assert!(bounds["wide_fig_min_width_frac"].as_f64().unwrap() >= 0.85);

    let doc = fs::read_to_string(repo_root().join(DOC_PATH))
        .expect("docs/PAPER_CRAFT_EXEMPLARS.md must exist");
    assert!(doc.contains(CONTRACT_PATH));
    assert!(doc.contains(SNAPSHOT));
    let fences = doc
        .lines()
        .filter(|l| l.trim_start().starts_with("```"))
        .count();
    assert_eq!(fences % 2, 0, "balanced code fences");
}
