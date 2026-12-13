use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tofu-deck-composer-{tag}-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn semantic_multi_layout_deck_exports_editable_pptx_sidecar_and_passes_qa() {
    let dir = temp_dir("multi");
    let out_pptx = dir.join("launch.pptx");
    let payload = json!({
        "out_path": out_pptx.to_string_lossy(),
        "title": "ToFu Q4 Product Launch",
        "theme_preset": "midnight_tech",
        "slides": [
            {
                "layout": "cover",
                "kicker": "Q4 2026",
                "title": "ToFu Studio 2.0",
                "subtitle": "Editable PPTX & Synchronized Audio-Video Production",
                "meta": "Product Engineering · Dec 2026",
                "notes": "[Host]: Welcome everyone to the Q4 launch of ToFu Studio 2.0."
            },
            {
                "layout": "kpi_grid",
                "title": "Measured Production Gains",
                "metrics": [
                    {"value": "3.4×", "label": "Faster Deck Export", "support": "Pure-Rust OOXML packaging"},
                    {"value": "100%", "label": "Editable Primitives", "support": "Native text, tables, charts"},
                    {"value": "-14 LUFS", "label": "Broadcast Mix", "support": "Auto voiceover ducking"}
                ],
                "notes": "Every metric is backed by deterministic Rust verification."
            },
            {
                "layout": "chart_insight",
                "title": "Latency Dropped Across Every Stage",
                "chart": {
                    "chartType": "column",
                    "categories": ["Plan", "Render", "QA", "Export"],
                    "series": [{"name": "ms", "values": [12, 48, 21, 95]}]
                },
                "bullets": [
                    "Zero Chromium dependency: instant pure-Rust HTML/SVG previews",
                    "Atomic writes: previous deliverable stays intact on failure"
                ],
                "notes": "Here we compare latency across the four export stages."
            },
            {
                "layout": "table_summary",
                "title": "Lead vs Worker Responsibility Split",
                "table": {
                    "headers": ["Stage", "Lead (Coordinator)", "Worker (L2)"],
                    "rows": [
                        ["Planning & Budget", "Owns quote + approval", "Inherits approved cap"],
                        ["Authoring & Render", "Delegates cleanly", "Owns PPTX & A/V build"],
                        ["Acceptance QA", "Runs slides_qa & inspect", "Self-checks before handoff"]
                    ]
                },
                "notes": "Clear separation avoids deadlocks and keeps context lean."
            },
            {
                "layout": "process",
                "title": "Four-Step Verified Workflow",
                "items": [
                    {"label": "Plan", "detail": "Structure outline & theme"},
                    {"label": "Produce", "detail": "Generate editable PPTX"},
                    {"label": "QA", "detail": "Verify layout & XML"},
                    {"label": "Edit", "detail": "Live browser patch/restyle"}
                ],
                "notes": "Every step writes a verifiable receipt."
            },
            {
                "layout": "closing",
                "title": "Ready for Production",
                "subtitle": "Open in PowerPoint, WPS, Keynote, or edit live in ToFu",
                "bullets": ["Try restyling with 8 built-in contrast-safe themes"]
            }
        ]
    });

    let receipt = export_deck_with_sidecar(&payload).expect("export semantic deck");
    assert_eq!(receipt["ok"], true, "receipt: {receipt}");
    assert_eq!(receipt["slide_count"], 6);
    assert_eq!(receipt["theme_preset"], "midnight_tech");
    assert_eq!(receipt["pptx_qa"]["ok"], true);
    assert_eq!(receipt["pptx_qa"]["slides"], 6);
    assert!(receipt["pptx_qa"]["editableTextBoxes"].as_u64().unwrap() >= 12);
    assert_eq!(receipt["pptx_qa"]["nativeCharts"], 1);
    assert_eq!(receipt["pptx_qa"]["nativeTables"], 1);

    let sidecar = sidecar_path_for_pptx(&out_pptx);
    assert!(sidecar.is_file(), "sidecar .pptd.json must exist");

    // Rich manifest exposes charts, tables, shapes, and undo/redo history
    let manifest = inspect_deck_manifest(&out_pptx).expect("manifest");
    assert_eq!(manifest["editable"], true);
    assert_eq!(manifest["slide_count"], 6);
    assert_eq!(manifest["history"]["can_undo"], false);
    let chart_el = manifest["pages"][2]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["elementType"] == "chart")
        .expect("chart element in manifest");
    assert_eq!(chart_el["chart"]["chartType"], "column");
    let chart_id = chart_el["elementId"].as_str().unwrap().to_owned();

    let table_el = manifest["pages"][3]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["elementType"] == "table")
        .expect("table element in manifest");
    let table_id = table_el["elementId"].as_str().unwrap().to_owned();

    // Edit chart data, table cell, element style (string align + style key), bounds, and add element
    let p_chart = patch_deck_from_payload(&json!({
        "path": out_pptx.to_string_lossy(),
        "page": 3,
        "ops": [
            {
                "op": "set_chart",
                "target": chart_id,
                "chartType": "bar",
                "categories": ["Plan", "Render", "QA", "Export"],
                "series": [{"name": "P95 ms", "values": [10, 32, 18, 64]}]
            },
            {
                "op": "add_element",
                "elementType": "text",
                "text": "Verified Native Chart",
                "bounds": [820, 620, 360, 48]
            }
        ]
    }))
    .expect("patch chart & add element");
    assert_eq!(p_chart["ok"], true, "p_chart: {p_chart}");
    assert_eq!(p_chart["history"]["can_undo"], true);

    let p_table = patch_deck_from_payload(&json!({
        "path": out_pptx.to_string_lossy(),
        "page": 4,
        "ops": [
            {"op": "set_table", "target": table_id, "row": 1, "col": 2, "text": "Inherits token automatically"}
        ]
    }))
    .expect("patch table cell");
    assert_eq!(p_table["ok"], true, "p_table: {p_table}");

    let p_style = patch_deck_from_payload(&json!({
        "path": out_pptx.to_string_lossy(),
        "page": 1,
        "ops": [
            {"op": "set_text", "target": "cover-title", "text": "ToFu Studio 2.1"},
            {"op": "set_style", "target": "cover-title", "style": {"align": "center", "bold": true}},
            {"op": "set_bounds", "target": "cover-title", "bounds": [70, 160, 1140, 140]}
        ],
        "notes": "[Host]: Updated welcome narration."
    }))
    .expect("patch style & bounds");
    assert_eq!(p_style["ok"], true, "p_style: {p_style}");

    // Page operations: add_page, duplicate_page, move_page, delete_page
    let p_add = patch_deck_from_payload(&json!({
        "path": out_pptx.to_string_lossy(),
        "page_ops": [{"op": "add_page", "after_page": 2, "layout": "content", "title": "Inserted Slide"}]
    }))
    .expect("add page");
    assert_eq!(p_add["ok"], true);
    assert_eq!(p_add["slide_count"], 7);

    let p_move = patch_deck_from_payload(&json!({
        "path": out_pptx.to_string_lossy(),
        "page_ops": [{"op": "move_page", "from_page": 3, "to_page": 2}]
    }))
    .expect("move page");
    assert_eq!(p_move["ok"], true);
    let m_moved = inspect_deck_manifest(&out_pptx).expect("manifest after move");
    assert_eq!(m_moved["pages"][1]["title"], "Inserted Slide");

    // Durable Undo + Redo restore exact deck snapshots
    let undone = patch_deck_from_payload(&json!({
        "path": out_pptx.to_string_lossy(),
        "history_action": "undo"
    }))
    .expect("undo move");
    assert_eq!(undone["ok"], true);
    assert_eq!(undone["history"]["can_redo"], true);
    let m_undone = inspect_deck_manifest(&out_pptx).expect("manifest after undo");
    assert_eq!(m_undone["pages"][2]["title"], "Inserted Slide");

    let redone = patch_deck_from_payload(&json!({
        "path": out_pptx.to_string_lossy(),
        "history_action": "redo"
    }))
    .expect("redo move");
    assert_eq!(redone["ok"], true);
    let m_redone = inspect_deck_manifest(&out_pptx).expect("manifest after redo");
    assert_eq!(m_redone["pages"][1]["title"], "Inserted Slide");

    // Zero-LLM theme swap restyles all pages cleanly
    let restyled =
        restyle_deck_on_disk(&out_pptx, Some("warm_studio"), None, None).expect("restyle deck");
    assert_eq!(restyled["ok"], true, "restyled: {restyled}");
    assert_eq!(restyled["theme_preset"], "warm_studio");
    let html_after = render_deck_page_html_from_disk(&out_pptx, 2)
        .expect("render html after")
        .expect("page 2 html");
    assert!(
        html_after.contains("#F7F3EC"),
        "warm_studio background must take effect"
    );

    // Narration script extraction parses speaker role prefix cleanly
    let (_, _, loaded_deck) = load_sidecar_deck(&out_pptx).unwrap();
    let segs = extract_deck_narration_segments(&loaded_deck);
    assert_eq!(segs.len(), 7);
    assert_eq!(segs[0]["speaker"], "Host");
    assert_eq!(segs[0]["text"], "Updated welcome narration.");

    std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
}
