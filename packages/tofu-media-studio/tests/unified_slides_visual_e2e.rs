//! End-to-end verification of the unified visual production substrate in
//! `tofu-media-studio`:
//! 1. `slides_plan` exemplar packs, normalized creative plans, and 314-icon catalog
//! 2. Shared `{{MATH:...}}` (Computer Modern SVG) & `{{ICON:...}}` (314 flat duotone icons)
//!    inside slide HTML rendering
//! 3. Freeform `html_diagram` slides compiled through single-pass Chromium CDP into
//!    100% native editable OOXML `<a:tbl>`, `<p:cxnSp>`, `<p:sp>`, math SVGs, and
//!    `data-region` PowerPoint `motion.reveal` animations
//! 4. Lossless Paper-to-Slide Bridge (`figure_embed`) importing a paper figure `.pptd.json`
//!    into a dark `midnight_tech` deck with semantic theme-token remapping + live restyle
//! 5. Single-pass Chromium CDP `layout_qa` + deterministic zero-LLM auto-repair +
//!    shared `ExactDecimal` numeric grounding.

use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use tofu_media_studio::slides::deck_composer::{
    export_deck_with_sidecar, inspect_deck_manifest, plan_slide_deck, restyle_deck_from_payload,
    run_deck_cdp_layout_qa_and_repair, sidecar_path_for_pptx,
};
use tofu_media_studio::slides::figure_pptx::export_figure_scene_to_pptx;
use tofu_media_studio::slides::render_html::render_page_html;

fn temp_dir(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tofu-unified-slides-{tag}-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn slides_plan_exposes_exemplar_pack_creative_plan_and_unified_macros() {
    let plan = plan_slide_deck(&json!({
        "topic": "Unified Rust Visual Architecture for Papers and Presentations",
        "page_count": 8,
        "scenario": "academic-research conference keynote",
        "material": "Single-pass CDP reduced Chromium cold boots by 67.5% and raised contrast compliance to 100%."
    }))
    .expect("plan_slide_deck");

    assert_eq!(plan["ok"], true);
    assert_eq!(plan["exemplar_pack"]["id"], "academic_keynote");
    assert!(
        plan["exemplar_guide"]
            .as_str()
            .unwrap_or("")
            .contains("Academic Keynote"),
        "expected formatted exemplar guide"
    );
    assert!(
        plan["creative_plan"]["pages"]
            .as_array()
            .is_some_and(|p| p.len() == 8),
        "creative_plan should normalize all 8 planned pages"
    );
    assert!(
        plan["icon_catalog_count"].as_u64().unwrap_or(0) >= 300,
        "slides must expose the full 300+ flat duotone icon catalog"
    );
    let layouts = plan["supported_layouts"].as_array().expect("layouts");
    assert!(layouts.iter().any(|v| v == "html_diagram"));
    assert!(layouts.iter().any(|v| v == "figure_embed"));
}

#[test]
fn slides_render_html_expands_math_and_314_flat_duotone_icons() {
    let theme = json!({
        "colors": {
            "bg": "#FFFFFF",
            "ink": "#1E293B",
            "muted": "#64748B",
            "primary": "#1D4E6E",
            "accent": "#A83E30",
            "hairline": "#CBD5E1"
        }
    });
    let page = json!({
        "pageType": "content",
        "elements": [
            {
                "elementId": "title-math",
                "elementType": "text",
                "bounds": [64, 48, 960, 84],
                "content": {
                    "text": "{{ICON:cpu:#1D4E6E:26}} Scaling Law: {{MATH:\\mathcal{L}(N) = A N^{-\\alpha}}}",
                    "fontSize": 24,
                    "color": "$ink"
                }
            },
            {
                "elementId": "standalone-icon",
                "elementType": "icon",
                "bounds": [64, 180, 64, 64],
                "iconName": "transformer",
                "fill": {"type": "solid", "color": "$primary"}
            }
        ]
    });
    let rendered = render_page_html(1280, 720, "", &theme, &page, &HashMap::new(), "MiSans", "");
    let html = rendered["html"].as_str().expect("html output");
    assert!(
        html.contains("<svg"),
        "both inline {{ICON}} and standalone icon element should emit flat duotone SVGs"
    );
    assert!(
        !html.contains("{{ICON:"),
        "inline {{ICON:cpu:#1D4E6E:26}} must expand into inline SVG: {html}"
    );
    assert!(
        html.contains("stroke=\"#1D4E6E\"") && html.contains("rgba(29,78,110,0.16)"),
        "standalone slide icon should render shared 314-icon duotone SVG: {html}"
    );
    assert!(
        !html.contains("{{MATH:"),
        "expected Computer Modern SVG or Unicode expansion for {{MATH:...}}, got {html}"
    );
}

#[test]
fn html_diagram_slide_exports_native_editable_tables_connectors_and_region_reveals() {
    if tofu_visual::session::discover_chromium(None).is_none() {
        eprintln!("skipping Chromium-backed html_diagram test (no headless Chromium found)");
        return;
    }
    let dir = temp_dir("html-diagram");
    let out_pptx = dir.join("arch_deck.pptx");

    let diagram_html = r##"
    <div style="width:100%;height:100%;display:flex;flex-direction:column;gap:14px;padding:10px;">
      <div style="display:flex;align-items:center;justify-content:space-between;gap:24px;">
        <div data-region="stage_1" style="flex:1;padding:14px;border-radius:10px;background:#F8FAFC;border:1.5px solid #1D4E6E;">
          <div style="font-weight:700;color:#1D4E6E;font-size:15px;">{{ICON:database:#1D4E6E:18}} Unified Scene</div>
          <div style="font-size:12px;color:#475569;margin-top:4px;">Single-pass CDP extraction</div>
        </div>
        <svg width="80" height="36" viewBox="0 0 80 36">
          <defs><marker id="arr" markerWidth="8" markerHeight="8" refX="7" refY="4" orient="auto"><path d="M0,0 L8,4 L0,8 Z" fill="#1D4E6E"/></marker></defs>
          <line x1="4" y1="18" x2="72" y2="18" stroke="#1D4E6E" stroke-width="2" marker-end="url(#arr)"/>
        </svg>
        <div data-region="stage_2" style="flex:1;padding:14px;border-radius:10px;background:#FEF2F2;border:1.5px solid #A83E30;">
          <div style="font-weight:700;color:#A83E30;font-size:15px;">{{ICON:sparkle:#A83E30:18}} Native OOXML</div>
          <div style="font-size:12px;color:#475569;margin-top:4px;">Editable tables &amp; connectors</div>
        </div>
      </div>
      <div data-region="stage_3">
        <table style="width:100%;border-collapse:collapse;font-size:13px;">
          <thead>
            <tr style="background:#1D4E6E;color:#FFFFFF;">
              <th style="padding:8px;text-align:left;">Pipeline</th>
              <th style="padding:8px;text-align:right;">Cold Boots</th>
              <th style="padding:8px;text-align:right;">Editability</th>
            </tr>
          </thead>
          <tbody>
            <tr style="background:#FFFFFF;border-bottom:1px solid #CBD5E1;">
              <td style="padding:8px;">Unified Substrate</td>
              <td style="padding:8px;text-align:right;">1</td>
              <td style="padding:8px;text-align:right;">100%</td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
    "##;

    let receipt = export_deck_with_sidecar(&json!({
        "out_path": out_pptx.to_string_lossy(),
        "root": dir.to_string_lossy(),
        "title": "Unified Architecture Keynote",
        "theme_preset": "editorial_ink",
        "source_evidence": "Unified Substrate requires 1 cold boot and preserves 100% editability.",
        "slides": [
            {
                "layout": "cover",
                "title": "Unified Visual Substrate",
                "subtitle": "Paper Figures & Conference Slides on One Vector Engine"
            },
            {
                "layout": "html_diagram",
                "title": "One Single-Pass CDP Substrate Emits Native OOXML",
                "html": diagram_html,
                "takeaway": "Every box, arrow, and table cell stays editable in PowerPoint and Keynote."
            }
        ]
    }))
    .expect("export deck with html_diagram");

    assert_eq!(receipt["ok"], true, "receipt: {receipt}");
    assert_eq!(receipt["pptx_qa"]["ok"], true);
    assert_eq!(receipt["layout_qa"]["active"], true);
    assert!(
        receipt["native_tables"].as_u64().unwrap_or(0) >= 1,
        "HTML <table> inside html_diagram must become a native OOXML <a:tbl>: {receipt}"
    );
    assert_eq!(
        receipt["layout_qa"]["numeric_grounding"]["passed"], true,
        "all numbers in the deck are grounded in source_evidence: {}",
        receipt["layout_qa"]["numeric_grounding"]
    );

    let manifest = inspect_deck_manifest(&out_pptx).expect("manifest");
    let page2 = &manifest["pages"][1];
    let has_connector = page2["elements"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["elementType"] == "line" || e["elementType"] == "connector");
    let has_table = page2["elements"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["elementType"] == "table");
    assert!(
        has_connector,
        "SVG arrow must map to native OOXML connector"
    );
    assert!(has_table, "HTML table must map to native OOXML table");

    // Region-driven reveal animation should be auto-populated from data-region="stage_1..3".
    let reveals = page2["motion"]["reveal"]
        .as_array()
        .expect("data-region auto reveal list");
    assert!(
        reveals.len() >= 3,
        "expected >= 3 region reveal targets from stage_1/stage_2/stage_3, got {reveals:?}"
    );

    // Live restyle after export must still find the generated SVG icon media assets cleanly!
    let restyled = restyle_deck_from_payload(&json!({
        "path": out_pptx.to_string_lossy(),
        "theme_preset": "midnight_tech"
    }))
    .expect("restyle deck containing html_diagram SVG assets");
    assert_eq!(restyled["ok"], true, "restyle failed: {restyled}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn paper_figure_embed_imports_lossless_vector_figure_into_dark_slide_deck() {
    let dir = temp_dir("figure-embed");
    let fig_pptx = dir.join("paper_fig1.pptx");

    // 1. Export a paper figure with palette_tokens, native table, connector, and data-regions.
    let fig_scene = json!({
        "width_pt": 500.0,
        "height_pt": 220.0,
        "palette_tokens": {
            "bg": "#FFFFFF",
            "ink": "#1E293B",
            "muted": "#64748B",
            "primary": "#1D4E6E",
            "accent": "#A83E30",
            "hairline": "#CBD5E1"
        },
        "elements": [
            {
                "kind": "shape",
                "shape_name": "roundRect",
                "bounds_pt": [16.0, 20.0, 170.0, 72.0],
                "fill_hex": "#FFFFFF", "fill_token": "$bg",
                "stroke_hex": "#1D4E6E", "stroke_token": "$primary",
                "stroke_width_pt": 1.5, "corner_radius_pt": 8.0, "region": "encoder"
            },
            {
                "kind": "text",
                "bounds_pt": [28.0, 40.0, 146.0, 30.0],
                "text": "Encoder Backbone", "font_size_pt": 13.0, "bold": true,
                "color_hex": "#1E293B", "color_token": "$ink", "align": "center", "region": "encoder"
            },
            {
                "kind": "connector",
                "points_pt": [[188.0, 56.0], [292.0, 56.0]],
                "stroke_hex": "#1D4E6E", "stroke_token": "$primary",
                "stroke_width_pt": 1.8, "arrow_end": "triangle", "region": "bridge"
            },
            {
                "kind": "shape",
                "shape_name": "roundRect",
                "bounds_pt": [296.0, 20.0, 180.0, 72.0],
                "fill_hex": "#A83E30", "fill_token": "$accent",
                "corner_radius_pt": 8.0, "region": "decoder"
            },
            {
                "kind": "text",
                "bounds_pt": [308.0, 40.0, 156.0, 30.0],
                "text": "Vector Scene Head", "font_size_pt": 13.0, "bold": true,
                "color_hex": "#FFFFFF", "align": "center", "region": "decoder"
            },
            {
                "kind": "table",
                "bounds_pt": [16.0, 116.0, 460.0, 84.0],
                "headers": ["Model", "F1", "Latency"],
                "rows": [["Baseline", "84.2", "18 ms"], ["Unified", "91.6", "6 ms"]],
                "region": "results"
            }
        ]
    });
    let fig_sidecar = sidecar_path_for_pptx(&fig_pptx);
    let fig_receipt = export_figure_scene_to_pptx(
        &fig_scene,
        &fig_pptx,
        Some(&fig_sidecar),
        1.0,
        Some("Paper Fig 1"),
    )
    .expect("export figure");
    assert_eq!(fig_receipt["ok"], true);

    // 2. Embed the paper figure directly into a dark `midnight_tech` conference talk deck!
    let deck_pptx = dir.join("conference_talk.pptx");
    let deck_receipt = export_deck_with_sidecar(&json!({
        "out_path": deck_pptx.to_string_lossy(),
        "root": dir.to_string_lossy(),
        "title": "Conference Oral Presentation",
        "theme_preset": "midnight_tech",
        "skip_layout_qa": true,
        "slides": [
            {
                "layout": "figure_embed",
                "title": "Paper Figure 1 Embedded Losslessly in Dark Theme",
                "figure_path": fig_sidecar.to_string_lossy(),
                "bullets": [
                    "Vector shapes, connectors & tables stay 100% editable",
                    "Paper light colors automatically remap onto midnight_tech tokens"
                ]
            }
        ]
    }))
    .expect("export deck with figure_embed");

    assert_eq!(deck_receipt["ok"], true, "deck_receipt: {deck_receipt}");
    assert_eq!(deck_receipt["native_tables"], 1);
    let manifest = inspect_deck_manifest(&deck_pptx).expect("manifest");
    let page = &manifest["pages"][0];
    let els = page["elements"].as_array().expect("elements");
    // Verify theme-token remapping preserved semantic tokens (`$ink`/`$primary`/`$accent`)
    // instead of baking hardcoded white-paper hex colors onto the dark midnight_tech canvas!
    let has_token_bound_text = els
        .iter()
        .any(|e| e["text"] == "Encoder Backbone" && e["style"]["color"].as_str() == Some("$ink"));
    assert!(
        has_token_bound_text,
        "embedded paper text should bind to $ink so dark theme adapts cleanly: {els:?}"
    );
    let has_embedded_shape = els.iter().any(|e| {
        e["elementId"]
            .as_str()
            .is_some_and(|s| s.starts_with("s01-vis-"))
            && e["elementType"] == "shape"
    });
    assert!(has_embedded_shape, "expected embedded vector shapes");
    let has_embedded_line = els.iter().any(|e| {
        e["elementId"]
            .as_str()
            .is_some_and(|s| s.starts_with("s01-vis-"))
            && e["elementType"] == "line"
    });
    assert!(has_embedded_line, "expected embedded vector connector line");
    let reveals = page["motion"]["reveal"].as_array().expect("reveals");
    assert!(
        reveals.len() >= 4,
        "expected region reveal targets from paper figure + side bullets, got {reveals:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cdp_layout_qa_detects_ungrounded_numbers_and_measures_real_dom_whitespace() {
    if tofu_visual::session::discover_chromium(None).is_none() {
        eprintln!("skipping Chromium-backed layout_qa test (no headless Chromium found)");
        return;
    }
    let dir = temp_dir("cdp-qa");
    let mut deck = json!({
        "title": "QA Verification Deck",
        "width": 1280,
        "height": 720,
        "root": dir.to_string_lossy(),
        "theme": {
            "colors": {
                "bg": "#FFFFFF",
                "ink": "#1E293B",
                "muted": "#64748B",
                "primary": "#1D4E6E",
                "accent": "#A83E30",
                "hairline": "#CBD5E1"
            }
        },
        "pages": [
            {
                "path": "pages/01.page",
                "pageType": "content",
                "title": "Grounded Numbers Check",
                "background": {"type": "solid", "color": "$bg"},
                "elements": [
                    {
                        "elementId": "h1",
                        "elementType": "text",
                        "bounds": [70, 60, 1140, 80],
                        "content": {
                            "text": "Throughput Improved by 99.7% Under Single-Pass CDP",
                            "fontSize": 32,
                            "bold": true,
                            "color": "$ink"
                        }
                    },
                    {
                        "elementId": "body1",
                        "elementType": "text",
                        "bounds": [70, 180, 1140, 120],
                        "content": {
                            "text": "Measured on 42 benchmark slides with 12.4ms median latency.",
                            "fontSize": 20,
                            "color": "$ink"
                        }
                    }
                ]
            }
        ]
    });

    // Source evidence has 42 and 12.4ms, but NOT 99.7% -> ExactDecimal grounding must catch 99.7%!
    let qa = run_deck_cdp_layout_qa_and_repair(
        &mut deck,
        &dir.to_string_lossy(),
        true,
        Some("Evaluated on 42 benchmark slides achieving 12.4ms median latency and 67.5% faster boots."),
    );
    assert_eq!(qa["active"], true);
    assert_eq!(qa["pages_measured"], 1);
    assert_eq!(qa["numeric_grounding"]["passed"], false);
    let ungrounded = qa["numeric_grounding"]["ungrounded_tokens"]
        .as_array()
        .expect("ungrounded list");
    assert!(
        ungrounded
            .iter()
            .any(|u| u.as_str().is_some_and(|s| s.contains("99.7"))),
        "ExactDecimal grounding must flag hallucinated 99.7%: {ungrounded:?}"
    );
    let ws = qa["pages"][0]["whitespace_ratio"].as_f64().unwrap_or(0.0);
    assert!(
        ws > 0.25 && ws < 0.99,
        "expected real measured DOM whitespace ratio in (0.25, 0.99), got {ws}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
