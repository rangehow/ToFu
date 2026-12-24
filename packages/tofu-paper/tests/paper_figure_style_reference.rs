//! Contract guard for docs/PAPER_FIGURE_STYLE_REFERENCE.md and
//! contracts/paper_figure_style_reference_v1.json.
//!
//! Validates shape, sample/venue counts, figure-count arithmetic, taxonomy
//! and comprehension rubric mapping, URL schemes, constraint/recipe structure,
//! aggregate consistency, and the document/contract cross-reference.

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

const CONTRACT_PATH: &str = "contracts/paper_figure_style_reference_v1.json";
const DOC_PATH: &str = "docs/PAPER_FIGURE_STYLE_REFERENCE.md";
const SNAPSHOT: &str = "2026-12-20";
const VENUES: [&str; 4] = ["ICML2025", "NeurIPS2025", "ACL2025", "CHI2025"];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn load_contract() -> (String, Value) {
    let text = fs::read_to_string(repo_root().join(CONTRACT_PATH))
        .expect("contract file must exist and be readable");
    let value: Value = serde_json::from_str(&text).expect("contract must be valid JSON");
    (text, value)
}

fn object<'a>(value: &'a Value, key: &str) -> &'a Value {
    value
        .get(key)
        .unwrap_or_else(|| panic!("missing object field {key}"))
        .as_object()
        .map(|_| value.get(key).unwrap())
        .expect("field must be an object")
}

fn array<'a>(value: &'a Value, key: &str) -> &'a Vec<Value> {
    value
        .get(key)
        .unwrap_or_else(|| panic!("missing array field {key}"))
        .as_array()
        .expect("field must be an array")
}

fn non_empty_str<'a>(value: &'a Value, key: &str) -> &'a str {
    let text = value
        .get(key)
        .unwrap_or_else(|| panic!("missing string field {key}"))
        .as_str()
        .expect("field must be a string");
    assert!(!text.trim().is_empty(), "field {key} must be non-empty");
    text
}

fn number(value: &Value, key: &str) -> f64 {
    value
        .get(key)
        .unwrap_or_else(|| panic!("missing numeric field {key}"))
        .as_f64()
        .expect("field must be numeric")
}

fn count(value: &Value, key: &str) -> u64 {
    value
        .get(key)
        .unwrap_or_else(|| panic!("missing count field {key}"))
        .as_u64()
        .expect("field must be a non-negative integer")
}

fn map<'a>(value: &'a Value, key: &str) -> &'a serde_json::Map<String, Value> {
    object(value, key)
        .as_object()
        .expect("field must be an object")
}

fn count_map_sum(value: &Value, key: &str) -> u64 {
    map(value, key)
        .values()
        .map(|v| v.as_u64().expect("map values must be counts"))
        .sum()
}

#[test]
fn contract_has_expected_snapshot_and_sample_shape() {
    let (text, c) = load_contract();
    assert_eq!(c["schema"], "tofu.paper.figure_style_reference/v1");
    assert_eq!(c["version"], 1);
    assert_eq!(c["snapshot_date"], SNAPSHOT);
    assert_eq!(c["authority_doc"], DOC_PATH);
    assert!(
        !text.contains("/mnt/"),
        "contract must not embed local absolute paths"
    );
    assert!(
        !text.contains("extracted/"),
        "contract must not embed scratch source paths"
    );

    let sample = object(&c, "sample");
    assert!(!non_empty_str(sample, "selection").is_empty());
    let papers = array(sample, "papers");
    assert_eq!(papers.len(), 12, "exactly 12 sampled papers");
    let mut ids = BTreeSet::new();
    let mut venue_counts = std::collections::BTreeMap::new();
    for paper in papers {
        let id = non_empty_str(paper, "id");
        assert!(ids.insert(id.to_string()), "duplicate paper id {id}");
        let venue_key = non_empty_str(paper, "venue_key");
        *venue_counts.entry(venue_key.to_string()).or_insert(0u64) += 1;
        non_empty_str(paper, "title");
        non_empty_str(paper, "award");
        assert!(!array(paper, "authors").is_empty(), "paper {id} authors");
        let citation = non_empty_str(paper, "citation");
        assert!(
            citation.contains(id),
            "citation for {id} names the arXiv id"
        );
        let urls = object(paper, "urls");
        for key in ["award", "arxiv_abs", "arxiv_pdf", "arxiv_source"] {
            let url = non_empty_str(urls, key);
            assert!(
                url.starts_with("https://"),
                "paper {id} {key} must be https"
            );
        }
        assert!(non_empty_str(urls, "arxiv_abs").ends_with(id));
        let layout = object(paper, "layout");
        let columns = count(layout, "columns");
        assert!(columns == 1 || columns == 2, "paper {id} columns 1 or 2");
        assert!(number(layout, "body_font_pt") > 0.0);
        assert!(number(layout, "text_width_pt") >= number(layout, "column_width_pt"));
    }
    assert_eq!(venue_counts.len(), VENUES.len());
    for venue in VENUES {
        assert_eq!(
            venue_counts.get(venue),
            Some(&3),
            "venue {venue} has 3 papers"
        );
    }
    assert_eq!(ids.len(), 12);
}

#[test]
fn figure_count_arithmetic_and_taxonomy_are_consistent() {
    let (_, c) = load_contract();
    let taxonomy = object(&c, "classification_taxonomy");
    let levels = map(taxonomy, "comprehension_levels");
    let panels = map(taxonomy, "panel_class");
    let spans = map(taxonomy, "float_span");
    let mediums = map(taxonomy, "medium");
    assert!(levels.len() >= 4 && panels.len() >= 6 && spans.len() >= 4 && mediums.len() >= 3);

    let papers = array(object(&c, "sample"), "papers");
    let mut main_sum = 0u64;
    let mut total_sum = 0u64;
    for paper in papers {
        let id = non_empty_str(paper, "id");
        let fc = object(paper, "figure_counts");
        let main = count(fc, "graphic_figures_main");
        let appendix = count(fc, "graphic_figures_appendix");
        let total = count(fc, "graphic_figures_total");
        assert!(main >= 1 && appendix <= total);
        assert_eq!(main + appendix, total, "paper {id} main + appendix = total");
        assert_eq!(
            count(fc, "double_column_float_count") + count(fc, "single_column_float_count"),
            main,
            "paper {id} float classes sum to main figures"
        );
        let share = number(fc, "figure_star_share");
        let expected = count(fc, "double_column_float_count") as f64 / main as f64;
        assert!(
            (share - expected).abs() <= 0.002,
            "paper {id} figure* share"
        );
        main_sum += main;
        total_sum += total;

        let style = object(paper, "figure_style");
        assert_eq!(
            count_map_sum(object(style, "columns"), "float_span_counts"),
            main
        );
        assert_eq!(
            count_map_sum(object(style, "panels"), "panel_class_counts"),
            main
        );
        assert_eq!(
            count_map_sum(object(style, "medium"), "medium_counts"),
            main
        );
        let medium = object(style, "medium");
        assert_eq!(
            medium.get("html_or_svg_generated_observed"),
            Some(&Value::Bool(false))
        );
        assert_eq!(count(medium, "tikz_picture_environments_in_source"), 0);
        let typography = object(style, "typography");
        if let Some(v) = typography
            .get("median_effective_font_median_pt")
            .and_then(Value::as_f64)
        {
            assert!(v > 0.0);
        }
        let words = object(style, "words");
        assert!(number(words, "median_caption_words") > 0.0);
        let palette = object(style, "palette");
        non_empty_str(palette, "class");
        assert!(!array(palette, "top_hex").is_empty());
        let margins = object(style, "margins");
        assert!(
            number(margins, "median_content_area_fraction") > 0.0
                && number(margins, "median_content_area_fraction") <= 1.0
        );

        let sc = object(style, "standalone_comprehension");
        for role in ["hero", "result"] {
            let figure = object(sc, role);
            let comp = object(figure, "comprehension");
            let comp_score = count(comp, "score");
            assert!(comp_score <= 3, "score is 0..=3");
            let level = non_empty_str(comp, "level");
            let rubric = levels
                .get(level)
                .unwrap_or_else(|| panic!("rubric level {level} documented"));
            assert_eq!(
                rubric.get("score").and_then(Value::as_u64),
                Some(comp_score)
            );
            non_empty_str(rubric, "definition");
            non_empty_str(comp, "without_caption");
            non_empty_str(comp, "needs_caption_for");
            non_empty_str(comp, "basis");
            let confidence = non_empty_str(comp, "confidence");
            assert!(matches!(confidence, "high" | "medium" | "low"));
            non_empty_str(figure, "env");
            let env = non_empty_str(figure, "env");
            assert!(env == "figure" || env == "figure*");
            assert!(count(figure, "figure_index") >= 1);
            assert!(panels.get(non_empty_str(figure, "panel_class")).is_some());
            assert!(spans.get(non_empty_str(figure, "float_span")).is_some());
            assert!(mediums.get(non_empty_str(figure, "medium")).is_some());
        }
    }
    assert_eq!(main_sum, 80, "80 main-body graphic figures in sample");
    assert_eq!(
        total_sum, 124,
        "124 active graphic figures including appendix"
    );
    let aggregate = object(object(&c, "sample"), "aggregate");
    let overall = aggregate.get("overall").expect("overall");
    assert_eq!(count(overall, "papers"), 12);
    assert_eq!(count(overall, "main_figures"), main_sum);
    let venue_agg = object(aggregate, "by_venue");
    for venue in VENUES {
        assert_eq!(count(venue_agg.get(venue).unwrap(), "papers"), 3);
    }
}

#[test]
fn constraints_recipes_limitations_and_doc_link_are_complete() {
    let (_, c) = load_contract();
    let constraints = array(&c, "actionable_constraints");
    assert!(constraints.len() >= 10, "at least 10 constraints");
    let mut constraint_ids = BTreeSet::new();
    for item in constraints {
        let id = non_empty_str(item, "id");
        assert!(
            constraint_ids.insert(id.to_string()),
            "duplicate constraint id {id}"
        );
        non_empty_str(item, "constraint");
        non_empty_str(item, "evidence");
        non_empty_str(item, "enforcement_hint");
    }
    let recipes = array(&c, "do_dont_recipes");
    assert!(recipes.len() >= 10, "at least 10 recipes");
    let mut recipe_ids = BTreeSet::new();
    for item in recipes {
        let id = non_empty_str(item, "id");
        assert!(
            recipe_ids.insert(id.to_string()),
            "duplicate recipe id {id}"
        );
        non_empty_str(item, "do");
        non_empty_str(item, "dont");
        non_empty_str(item, "why");
    }
    let limitations = array(&c, "limitations");
    assert!(limitations.len() >= 6, "limitations must be explicit");
    for item in limitations {
        let text = item.as_str().expect("limitation must be a string");
        assert!(text.trim().len() > 20);
    }
    let score_section = object(
        object(&c, "sample").get("aggregate").unwrap(),
        "comprehension_scores",
    );
    assert_eq!(count(score_section, "total_scored_figures"), 24);
    let hist_sum: u64 = map(score_section, "histogram")
        .values()
        .map(|v| v.as_u64().expect("score count"))
        .sum();
    assert_eq!(hist_sum, 24, "every scored figure is counted once");

    let doc = fs::read_to_string(repo_root().join(DOC_PATH)).expect("reference doc exists");
    assert!(doc.contains(CONTRACT_PATH), "doc names the contract");
    assert!(doc.contains(SNAPSHOT), "doc names the snapshot date");
    assert!(
        doc.contains("Caption-free comprehension rubric")
            || doc.contains("caption-free comprehension")
    );
    let fences = doc
        .lines()
        .filter(|line| line.trim_start().starts_with("```"))
        .count();
    assert_eq!(fences % 2, 0, "doc code fences are balanced");
}
