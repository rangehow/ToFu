//! Contract guard for `contracts/experiment_frontier_v1.json` and its
//! documentation in `docs/PAPER_QUALITY.md`.

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

const CONTRACT_PATH: &str = "contracts/experiment_frontier_v1.json";
const DOC_PATH: &str = "docs/PAPER_QUALITY.md";
const SNAPSHOT: &str = "2026-12-25";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn experiment_frontier_contract_is_complete_and_consistent() {
    let text = fs::read_to_string(repo_root().join(CONTRACT_PATH))
        .expect("contracts/experiment_frontier_v1.json must exist");
    assert!(
        !text.contains("/mnt/"),
        "contract must not embed local absolute paths"
    );
    let c: Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!(c["schema"], "tofu.research.experiment_frontier/v1");
    assert_eq!(c["version"], 1);
    assert_eq!(c["snapshot_date"], SNAPSHOT);
    assert_eq!(c["authority_doc"], DOC_PATH);

    let models = c["model_generations"]
        .as_array()
        .expect("model_generations array");
    assert!(models.len() >= 20, "must cover major open & API lineages");
    let mut model_ids = BTreeSet::new();
    for m in models {
        let id = m["id"].as_str().expect("model id");
        assert!(model_ids.insert(id.to_string()), "duplicate model id {id}");
        assert!(!m["family"].as_str().unwrap_or("").is_empty());
        let year = m["release_year"].as_u64().expect("release_year");
        assert!((2018..=2030).contains(&year), "bad release_year for {id}");
        let month = m["release_month"].as_u64().expect("release_month");
        assert!((1..=12).contains(&month), "bad release_month for {id}");
        let pats = m["patterns"].as_array().expect("patterns");
        assert!(!pats.is_empty(), "empty patterns for {id}");
        if let Some(tier) = m.get("scale_tier").and_then(Value::as_str) {
            assert!(
                matches!(tier, "small_open" | "large_open" | "frontier_closed"),
                "unexpected scale_tier '{tier}' for {id}"
            );
        }
    }
    for required in [
        "qwen3.5-large",
        "qwen3.5",
        "qwen2.5",
        "gemma-4-large",
        "gemma-4",
        "gemma-2",
        "llama-3.1",
        "ministral-3",
        "olmo-3-large",
        "olmo-3",
        "gpt-6-frontier",
        "claude-5-frontier",
        "gemini-4-frontier",
    ] {
        assert!(model_ids.contains(required), "missing lineage {required}");
    }

    let benchmarks = c["benchmarks"].as_array().expect("benchmarks array");
    assert!(
        benchmarks.len() >= 20,
        "must cover modern and legacy benchmarks"
    );
    let mut bench_ids = BTreeSet::new();
    for b in benchmarks {
        let id = b["id"].as_str().expect("benchmark id");
        assert!(
            bench_ids.insert(id.to_string()),
            "duplicate benchmark id {id}"
        );
        let year = b["release_year"].as_u64().expect("release_year");
        assert!((2015..=2030).contains(&year), "bad release_year for {id}");
        assert!(!b["patterns"].as_array().expect("patterns").is_empty());
    }
    for required in ["toolhop", "frames", "browsecomp", "hotpotqa", "musique"] {
        assert!(bench_ids.contains(required), "missing benchmark {required}");
    }

    let doc =
        fs::read_to_string(repo_root().join(DOC_PATH)).expect("docs/PAPER_QUALITY.md must exist");
    assert!(
        doc.contains(CONTRACT_PATH),
        "docs/PAPER_QUALITY.md must reference {CONTRACT_PATH}"
    );
}
