//! Independent behavior spec for `paper_figure(action="inspect", role=...)`.
//!
//! The `paper_figure` tool contract names four canonical figure roles
//! (`concept_hero`, `method_diagram`, `result_chart`, `other`) and historically
//! accepted figure-kind aliases. `inspect` must preserve the declared role in
//! the returned and persisted audit receipt instead of collapsing
//! `method_diagram`/`other` into `result_chart`.

use base64::prelude::{Engine as _, BASE64_STANDARD};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

use tofu_core_rs::engine::tools::paper_studio::run_paper_studio_tool;

// Valid 1x1 white PNG (white keeps pixel edge-clipping false).
const WHITE_1X1_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aQcwAAAAASUVORK5CYII=";

fn write_probe_png(root: &Path) {
    let figs = root.join("figs");
    fs::create_dir_all(&figs).expect("create figs dir");
    fs::write(
        figs.join("probe.png"),
        BASE64_STANDARD
            .decode(WHITE_1X1_PNG_B64)
            .expect("decode 1x1 PNG"),
    )
    .expect("write probe PNG");
}

fn inspect(root: &Path, role: Option<&str>) -> Value {
    let mut args = json!({
        "action": "inspect",
        "path": "figs/probe.png",
        "attach_preview": false,
    });
    if let Some(role) = role {
        args["role"] = json!(role);
    }
    let (raw, _) = run_paper_studio_tool(root, 1, "paper_figure", &args)
        .unwrap_or_else(|e| panic!("inspect role={role:?} failed: {e}"));
    serde_json::from_str(&raw).expect("inspect output is JSON")
}

#[test]
fn inspect_receipt_keeps_canonical_roles_and_legacy_kind_aliases() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write_probe_png(root);

    // (requested role hint, receipt role, box_count, concrete_examples, has_quantitative_values)
    let cases: &[(&str, &str, Option<u64>, Option<u64>, Option<bool>)] = &[
        ("concept_hero", "concept_hero", Some(4), Some(1), None),
        ("method_diagram", "method_diagram", Some(3), None, None),
        ("result_chart", "result_chart", None, None, Some(true)),
        ("other", "other", None, None, None),
        // Legacy figure-kind hints remain compatible.
        ("architecture_flow", "method_diagram", Some(3), None, None),
        ("bar", "result_chart", None, None, Some(true)),
        ("table", "other", None, None, None),
    ];

    for &(requested, expected_role, expected_boxes, expected_examples, expected_quantitative) in
        cases
    {
        let out = inspect(root, Some(requested));
        let receipt = &out["figure_audit_receipt"];
        assert_eq!(
            receipt["role"], expected_role,
            "role hint {requested:?} must preserve {expected_role}: {out:#}"
        );
        assert_eq!(
            receipt["box_count"].as_u64(),
            expected_boxes,
            "box_count for role hint {requested:?}: {out:#}"
        );
        assert_eq!(
            receipt["concrete_examples"].as_u64(),
            expected_examples,
            "concrete_examples for role hint {requested:?}: {out:#}"
        );
        assert_eq!(
            receipt["has_quantitative_values"].as_bool(),
            expected_quantitative,
            "has_quantitative_values for role hint {requested:?}: {out:#}"
        );
        assert_eq!(
            out["style_audit"]["records"][0]["role"], expected_role,
            "house-style audit must evaluate the parsed role for {requested:?}: {out:#}"
        );

        let store: Value = serde_json::from_str(
            &fs::read_to_string(root.join(".tofu/figure_audits.json"))
                .expect("persisted figure audit store"),
        )
        .expect("store JSON");
        assert_eq!(store["schema"], "tofu.paper.figure-audits/v1");
        assert_eq!(
            store["entries"]["figs/probe.png"]["role"], expected_role,
            "persisted receipt for {requested:?}: {store:#}"
        );
    }
}

#[test]
fn inspect_omitted_role_keeps_legacy_result_chart_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write_probe_png(root);

    let out = inspect(root, None);
    assert_eq!(
        out["figure_audit_receipt"]["role"], "result_chart",
        "{out:#}"
    );
    assert_eq!(
        out["figure_audit_receipt"]["has_quantitative_values"].as_bool(),
        Some(true),
        "{out:#}"
    );
}
