use super::*;
use crate::slides::render_html::rich_html;

#[test]
fn contrast_shortfall_and_cell_contrast_enforce_wcag_normal_and_large_thresholds() {
    // #777777 on white is ~4.48:1 -> fails normal 4.5:1, passes large 24px (3.0:1).
    let normal_fail = contrast_shortfall(
        &json!("rgb(119, 119, 119)"),
        &json!("rgb(255, 255, 255)"),
        16.0,
        false,
    )
    .expect("fails normal WCAG 4.5:1");
    assert!(normal_fail.0 < 4.5);
    assert_eq!(normal_fail.1, 4.5);

    assert_eq!(
        contrast_shortfall(
            &json!("rgb(119, 119, 119)"),
            &json!("rgb(255, 255, 255)"),
            24.0,
            false,
        ),
        None
    );

    // Semi-transparent background cannot be judged statically -> None.
    assert_eq!(
        contrast_shortfall(
            &json!("rgb(200, 200, 200)"),
            &json!("rgba(255, 255, 255, 0.5)"),
            14.0,
            false,
        ),
        None
    );

    // cell_contrast picks the worst-contrast cell per table.
    let cells = vec![
        json!({"table": "tbl1", "color": "rgb(140, 140, 140)", "background": "rgb(255, 255, 255)", "size": 14, "bold": false, "text": "medium"}),
        json!({"table": "tbl1", "color": "rgb(220, 220, 220)", "background": "rgb(255, 255, 255)", "size": 14, "bold": false, "text": "faint"}),
        json!({"table": "tbl2", "color": "rgb(10, 10, 10)", "background": "rgb(255, 255, 255)", "size": 14, "bold": false, "text": "clear"}),
    ];
    let findings = cell_contrast(&cells, 0);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["type"], json!("text_contrast"));
    assert_eq!(findings[0]["elements"], json!(["tbl1"]));
    assert!(findings[0]["message"].as_str().unwrap().contains("faint"));
}

#[test]
fn table_overflow_text_over_table_and_sketched_plots_detect_geometry_defects() {
    let tables = vec![json!({
        "id": "t1",
        "outer": {"left": 80.0, "top": 200.0, "right": 580.0, "bottom": 360.0},
        "grid": {"left": 80.0, "top": 200.0, "right": 580.0, "bottom": 430.0}
    })];
    let ov = table_overflow(&tables, 1, 2.0);
    assert_eq!(ov.len(), 1);
    assert_eq!(ov[0]["type"], json!("table_overflow"));
    assert_eq!(ov[0]["page"], json!(2));

    let records = vec![json!({
        "id": "caption",
        "visible": true,
        "allowOverlap": false,
        "rects": [{"left": 100.0, "top": 380.0, "right": 400.0, "bottom": 410.0}]
    })];
    let coll = text_over_table(&records, &tables, 1, 2.0);
    assert_eq!(coll.len(), 1);
    assert_eq!(coll[0]["type"], json!("text_table_collision"));
    assert_eq!(coll[0]["elements"], json!(["caption", "t1"]));

    // Diagonal polyline without arrows flags sketched_plot; orthogonal connector or arrow does not.
    let page = json!({
        "elements": [
            {"elementId": "curve", "elementType": "line", "points": "0,100 50,20 100,90"},
            {"elementId": "axis", "elementType": "line", "points": "0,100 100,100 100,0"},
            {"elementId": "arrow", "elementType": "line", "points": "0,100 50,20 100,90", "arrow": [false, true]}
        ]
    });
    let plots = sketched_plots(&page, 2);
    assert_eq!(plots.len(), 1);
    assert_eq!(plots[0]["type"], json!("sketched_plot"));
    assert_eq!(plots[0]["elements"], json!(["curve"]));
}

#[test]
fn trailing_blank_paragraph_requires_room_even_with_shrink_fit() {
    let page = json!({"elements": [{
        "elementId": "t", "elementType": "text", "bounds": [0, 0, 200, 50],
        "content": {"text": "A\nB\n", "fit": "shrink", "fontSize": 20}
    }]});
    let mut measurement = json!({"texts": [{
        "id": "t", "visible": true, "fontSize": 20, "lineHeight": 20,
        "outer": {"left": 0, "top": 0, "right": 200, "bottom": 50},
        "rects": [
            {"left": 0, "top": 0, "right": 12, "bottom": 20},
            {"left": 0, "top": 20, "right": 12, "bottom": 40}
        ],
        "blankRects": [{"left": 0, "top": 40, "right": 200, "bottom": 60}]
    }, {
        "id": "label", "visible": true,
        "outer": {"left": 80, "top": 40, "right": 180, "bottom": 60},
        "rects": [{"left": 80, "top": 40, "right": 120, "bottom": 60}]
    }]});
    let analysis = analyze_page_measurement(&measurement, &page, 0, 2.0);
    let findings = analysis["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 1, "{analysis}");
    assert_eq!(findings[0]["type"], "text_overflow");
    let repairs = relayout_repairs(&page, findings, 720, "lower");
    let updated = apply_relayout(&page, &Value::Object(repairs));
    assert_eq!(updated["elements"][0]["bounds"][3], 70.0);
    assert_eq!(
        updated["elements"][0]["content"],
        page["elements"][0]["content"]
    );
    // The label only intersects the blank line. Growing the box clears QA.
    measurement["texts"][0]["outer"]["bottom"] = updated["elements"][0]["bounds"][3].clone();
    let recheck = analyze_page_measurement(&measurement, &updated, 0, 2.0);
    assert_eq!(recheck["ok"], true, "{recheck}");
}

#[test]
fn with_line_breaks_relayout_repairs_and_findings_text_preserve_markup_and_fix_layout() {
    let broken = with_line_breaks("<strong>核心</strong> 判断 结论", &[2]);
    assert_eq!(broken, "<strong>核心<br/></strong>判断 结论");

    let page = json!({
        "elements": [
            {
                "elementId": "h1",
                "elementType": "text",
                "bounds": [80.0, 60.0, 500.0, 40.0],
                "content": {"text": "Long heading text that overflows vertically", "align": ["left", "top"]}
            },
            {
                "elementId": "body",
                "elementType": "text",
                "bounds": [80.0, 100.0, 500.0, 80.0],
                "content": {"text": "Body text", "align": ["left", "top"]}
            }
        ]
    });
    let measurement = json!({
        "pageBackground": "rgb(255, 255, 255)",
        "texts": [
            {
                "id": "h1",
                "z": 0,
                "visible": true,
                "fontSize": 24.0,
                "lineHeight": 28.0,
                "opacity": 1.0,
                "color": "rgb(17, 24, 39)",
                "colors": [{"color": "rgb(17, 24, 39)", "size": 24.0, "bold": true}],
                "outer": {"left": 80.0, "top": 60.0, "right": 580.0, "bottom": 100.0},
                "rects": [
                    {"left": 80.0, "top": 60.0, "right": 560.0, "bottom": 88.0},
                    {"left": 80.0, "top": 90.0, "right": 420.0, "bottom": 118.0}
                ],
                "ink": [],
                "widow": true,
                "split": false,
                "painted": false,
                "innerWidth": 500.0,
                "balancedWidth": 440.0,
                "cleanWidth": 450.0,
                "phraseBreaks": []
            }
        ]
    });
    let analysis = analyze_page_measurement(&measurement, &page, 0, 2.0);
    assert_eq!(analysis["ok"], json!(false));
    let findings = analysis["findings"].as_array().expect("findings");
    assert_eq!(findings[0]["type"], json!("text_overflow"));
    assert_eq!(analysis["line_breaks"][0]["type"], json!("text_line_break"));

    let repairs = relayout_repairs(&page, findings, 720, "lower");
    assert!(repairs.contains_key("h1"), "{repairs:?}");
    let updated = apply_relayout(&page, &Value::Object(repairs));
    let new_h = updated["elements"][0]["bounds"][3].as_f64().unwrap();
    assert!(new_h >= 70.0, "expected grown box height, got {new_h}");

    let prose = findings_text(findings, Some(&page));
    assert!(prose.contains("PowerPoint reserve"), "{prose}");
    assert!(prose.contains("cut this text to about"), "{prose}");
}

#[test]
fn with_line_breaks_escapes_plain_text_angle_brackets_preventing_xss_promotion() {
    // Plain text containing `<script>` and `<img onerror=...>` must remain escaped
    // even after inserting `<br/>` flips the string into rich-markup mode.
    let plain = "x < y <script>alert(1)</script> & <img src=x onerror=alert(2)>";
    let broken = with_line_breaks(plain, &[3]);
    assert!(broken.contains("<br/>"), "{broken}");
    assert!(!broken.contains("<script>"), "{broken}");
    assert!(!broken.contains("<img"), "{broken}");
    assert!(broken.contains("&lt;script&gt;"), "{broken}");

    let rendered = rich_html(&broken, &Value::Null);
    assert!(!rendered.contains("<script"), "{rendered}");
    assert!(!rendered.contains("<img"), "{rendered}");
    assert!(
        rendered.contains("&lt;img src=x onerror=alert(2)&gt;"),
        "{rendered}"
    );
    assert!(rendered.contains("<br/>"), "{rendered}");
    assert!(
        rendered.contains("x &lt; y<br/>&lt;script&gt;"),
        "{rendered}"
    );

    // When no break is inserted, plain text is returned unchanged.
    assert_eq!(with_line_breaks("a < b", &[99]), "a < b");
    assert_eq!(with_line_breaks("a < b", &[]), "a < b");
}
