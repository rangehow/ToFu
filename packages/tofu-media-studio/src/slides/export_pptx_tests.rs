use super::*;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tofu-media-studio-export-{tag}-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn emu_rounds_points_at_12700_per_point() {
    assert_eq!(emu(0.0), 0);
    assert_eq!(emu(1.0), 12_700);
    assert_eq!(emu(0.5), 6_350);
    assert_eq!(emu(12.34), 156_718);
}

#[test]
fn bounds_require_four_finite_numbers() {
    assert_eq!(
        bounds_from_el(&json!({"bounds": [1, 2, 3, 4]})),
        Ok([1.0, 2.0, 3.0, 4.0])
    );
    assert_eq!(
        bounds_from_el(&json!({})),
        Err("element missing bounds".to_string())
    );
    assert_eq!(
        bounds_from_el(&json!({"bounds": [1, 2, 3]})),
        Err("element bounds must have 4 numbers".to_string())
    );
}

#[test]
fn missing_required_payload_fields_fail_closed() {
    let missing_both = write_pptx_package(&json!({})).unwrap_err();
    assert_eq!(missing_both.error_type, "ValueError");
    assert_eq!(missing_both.message, "out_path is required");

    let missing_deck = write_pptx_package(&json!({"out_path": "x.pptx"})).unwrap_err();
    assert_eq!(missing_deck.error_type, "ValueError");
    assert_eq!(missing_deck.message, "deck is required");

    let missing_path = write_pptx_package(&json!({"deck": {}})).unwrap_err();
    assert_eq!(missing_path.error_type, "ValueError");
    assert_eq!(missing_path.message, "out_path is required");

    let missing_pages = write_pptx_package(&json!({"out_path": "x.pptx", "deck": {}})).unwrap_err();
    assert_eq!(missing_pages.error_type, "ValueError");
    assert_eq!(missing_pages.message, "deck.pages must be an array");
}

#[test]
fn blank_paragraphs_keep_their_positions_in_reveals() {
    for text in [
        "<p>第一行<br/>続き</p><p></p><p>Next</p>",
        "第一行\r\n\r\nNext",
    ] {
        let (_, visible) = build_tx_body(
            "p:txBody",
            &json!({"text": text}),
            &Value::Null,
            &HashMap::new(),
            &mut SlideRelAlloc::new("../slideLayouts/slideLayout1.xml"),
        );
        assert_eq!(visible, [0, 2], "{text}");
    }
}

#[test]
fn straight_connectors_survive_import_and_page_preview() {
    use super::super::{
        import_pptx::{import_pptx, import_pptx_preview},
        ooxml::{clark, parse_xml_strict, parse_zip_directory, read_zip_entry, NS_A, NS_P},
        pptd::validate_deck,
        pptx_qa::inspect_pptx_package,
        render_html::render_page_html,
    };

    let dir = temp_dir("connectors");
    let source = dir.join("source.pptx");
    write_pptx_package(&json!({
        "out_path": source,
        "deck": {"pages": [{"elements": [
            {"elementId": "timeline--rail", "elementType": "line",
             "bounds": [40,99,400,2], "viewBox": [400,2], "points": "0,1 400,1",
             "border": {"width": 2, "color": "#16283C", "style": "solid"}},
            {"elementId": "return", "elementType": "line", "arrow": [false, true],
             "bounds": [40,150,180,80], "viewBox": [180,80], "points": "180,0 0,80",
             "border": {"width": 3, "color": "#B04010", "style": "dash"}},
            {"elementId": "return", "elementType": "line", "arrow": [true, false],
             "bounds": [300,150,1.5,80], "viewBox": [1.5,80], "points": "0.75,80 0.75,0",
             "border": {"width": 1.5, "color": "#123456", "style": "dot"}}
        ]}]}
    }))
    .unwrap();
    let root = dir.to_str().unwrap();
    let path = source.to_str().unwrap();
    let imported = import_pptx(path, root, "", None).unwrap();
    let preview = import_pptx_preview(path, root, 1).unwrap();
    let page = &imported["pages"][0]["data"];
    let preview_page = &preview["pages"][0]["data"];
    let rendered = render_page_html(
        1280,
        720,
        root,
        &preview["theme"],
        preview_page,
        &HashMap::new(),
        "MiSans",
        "",
    );
    let deck = json!({"pages": [page]});
    let out = dir.join("roundtrip.pptx");
    write_pptx_package(&json!({"out_path": out, "deck": deck})).unwrap();
    let qa = inspect_pptx_package(out.to_str().unwrap(), Some(1));
    let bytes = std::fs::read(out).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(qa["ok"], true, "{qa}");
    assert_eq!(validate_deck(&deck), Vec::<String>::new());
    assert_eq!(page, preview_page);
    let elements = &page["elements"];
    assert_eq!(elements.as_array().unwrap().len(), 3, "{elements}");
    // PowerPoint display names can repeat, but edits require distinct IDs.
    assert_eq!(elements[1]["elementId"], "return");
    assert_eq!(elements[2]["elementId"], "return-2");
    assert_eq!(elements[0]["elementId"], "timeline--rail");
    assert_eq!(elements[0]["elementType"], "line");
    assert_eq!(elements[0]["bounds"], json!([40.0, 99.0, 400.0, 2.0]));
    assert_eq!(elements[2]["bounds"], json!([300.0, 150.0, 1.5, 80.0]));
    let html = rendered["html"].as_str().unwrap();
    assert!(html.contains(r#"d="M0.0,1.0 L400.0,1.0""#), "{html}");
    assert!(
        html.contains(r##"stroke="#B04010" stroke-width="3.0" stroke-dasharray="8,5""##),
        "{html}"
    );
    assert!(html.contains(r#"marker-end="url(#ah1)""#), "{html}");
    assert!(html.contains(r#"marker-start="url(#ah2)""#), "{html}");
    assert!(html.contains(r#"orient="auto-start-reverse""#), "{html}");

    let entry = parse_zip_directory(&bytes)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "ppt/slides/slide1.xml")
        .unwrap();
    let raw = read_zip_entry(&bytes, &entry, entry.uncompressed_size).unwrap();
    let slide = parse_xml_strict(&raw).unwrap();
    let lines = slide.findall_path(&[
        &clark(NS_P, "cSld"),
        &clark(NS_P, "spTree"),
        &clark(NS_P, "cxnSp"),
    ]);
    assert_eq!(lines.len(), 3);
    let attr = |idx: usize, tag: &str, key: &str| {
        lines[idx]
            .find_descendant(&clark(NS_A, tag))
            .unwrap()
            .get_attr(key)
            .unwrap()
    };
    assert_eq!(attr(0, "off", "y"), "1270000");
    assert_eq!(attr(0, "ext", "cy"), "0");
    assert_eq!(attr(1, "xfrm", "flipH"), "1");
    assert_eq!(attr(1, "tailEnd", "type"), "triangle");
    assert_eq!(attr(2, "ext", "cx"), "0");
    assert_eq!(attr(2, "xfrm", "flipV"), "1");
    assert_eq!(attr(2, "headEnd", "type"), "triangle");
    assert_eq!(attr(2, "prstDash", "val"), "sysDot");
}

#[test]
fn picture_crop_survives_import_and_page_preview() {
    use super::super::import_pptx::{import_pptx, import_pptx_preview};
    use super::super::ooxml::{
        clark, parse_xml_strict, parse_zip_directory, read_zip_entry, NS_A, NS_P,
    };
    use super::super::render_html::render_page_html;

    let dir = temp_dir("picture-crop");
    let source = dir.join("source.pptx");
    image::RgbImage::from_fn(8, 8, |x, y| image::Rgb([x as u8, y as u8, 0]))
        .save(dir.join("grid.png"))
        .unwrap();
    let crop = json!({"left": 0.375, "right": 0.125, "top": 0.25, "bottom": 0.5});
    write_pptx_package(&json!({
        "out_path": source,
        "deck": {"root": dir, "pages": [{"elements": [
            {"elementId": "detail", "elementType": "image", "bounds": [20,30,400,200],
             "src": "grid.png", "crop": crop},
            {"elementId": "whole", "elementType": "image", "bounds": [440,30,400,200],
             "src": "grid.png", "fit": {"mode": "fill"}}
        ]}]}
    }))
    .expect("export cropped picture");
    let root = dir.to_str().unwrap();
    let path = source.to_str().unwrap();
    let imported = import_pptx(path, root, "", None).unwrap();
    let preview = import_pptx_preview(path, root, 1).unwrap();
    for report in [&imported, &preview] {
        let pictures = &report["pages"][0]["data"]["elements"];
        assert_eq!(pictures[0]["crop"], crop);
        assert_eq!(pictures[0]["fit"]["mode"], "fill");
        assert_eq!(pictures[1]["fit"]["mode"], "fill");
        assert!(pictures[1].get("crop").is_none());
    }

    // Resizing the frame must not add a new center crop.
    let mut page = imported["pages"][0]["data"].clone();
    page["elements"][0]["bounds"][2] = json!(200);
    let out = dir.join("edited.pptx");
    write_pptx_package(&json!({"out_path": out, "deck": {"root": dir, "pages": [page]}}))
        .expect("export edited picture");
    let qa = crate::slides::pptx_qa::inspect_pptx_package(out.to_str().unwrap(), Some(1));
    assert_eq!(qa["ok"], true, "{qa}");
    let bytes = std::fs::read(&out).unwrap();
    let entries = parse_zip_directory(&bytes).unwrap();
    let read_part = |name| {
        let entry = entries.iter().find(|e| e.name == name).unwrap();
        read_zip_entry(&bytes, entry, entry.uncompressed_size).unwrap()
    };
    assert_eq!(
        read_part("ppt/media/image1.png"),
        std::fs::read(dir.join("grid.png")).unwrap()
    );
    let doc = parse_xml_strict(&read_part("ppt/slides/slide1.xml")).unwrap();
    let mut pictures = Vec::new();
    doc.iter_tag(&clark(NS_P, "pic"), &mut pictures);
    let src: [&str; 2] = [&clark(NS_P, "blipFill"), &clark(NS_A, "srcRect")];
    let rect = pictures[0]
        .find_path(&src)
        .expect("edited source rectangle");
    assert_eq!(
        ["l", "t", "r", "b"].map(|side| rect.get_attr(side).unwrap()),
        ["37500", "25000", "12500", "50000"]
    );
    assert!(pictures[1].find_path(&src).is_none());

    let rendered = render_page_html(
        1280,
        720,
        root,
        &preview["theme"],
        &preview["pages"][0]["data"],
        &HashMap::new(),
        "MiSans",
        "",
    );
    std::fs::remove_dir_all(&dir).unwrap();
    let html = rendered["html"].as_str().unwrap();
    assert!(
        html.contains(
            "object-fit:fill;transform-origin:0 0;transform:scale(2,4) translate(-37.5%,-25%)"
        ),
        "{html}"
    );
}

#[test]
fn solid_backgrounds_survive_import_and_page_preview() {
    use super::super::{
        import_pptx::{import_pptx, import_pptx_preview},
        render_html::render_page_html,
    };

    let dir = temp_dir("dark-background");
    let source = dir.join("source.pptx");
    write_pptx_package(&json!({
        "out_path": source,
        "deck": {"width": 960, "height": 540, "theme": {"colors": {"bg": "#16283C"}},
            "pages": [
                {"background": {"type": "solid", "color": "#F1F5F980"}, "elements": []},
                {"background": {"type": "solid", "color": "$bg"}, "elements": [
                    {"elementId": "title", "elementType": "text", "bounds": [40,40,600,100],
                     "content": {"text": "Night shift", "color": "#FFFFFF"}}
                ]}
            ]}
    }))
    .expect("export dark slide");
    let root = dir.to_str().unwrap();
    let path = source.to_str().unwrap();
    let imported = import_pptx(path, root, "", None).unwrap();
    let report = import_pptx_preview(path, root, 2).unwrap();
    let page = &report["pages"][0]["data"];
    let rendered = render_page_html(
        960,
        540,
        root,
        &report["theme"],
        page,
        &HashMap::new(),
        "MiSans",
        "",
    );
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(
        imported["pages"][0]["data"]["background"]["color"],
        "#F1F5F980"
    );
    assert_eq!(
        imported["pages"][1]["data"]["background"]["color"],
        "#16283C"
    );
    let html = rendered["html"].as_str().unwrap();
    assert!(
        html.contains("Night shift") && html.contains("color:#FFFFFF"),
        "{html}"
    );
    assert!(html.contains("background:#16283C"), "{html}");
}

#[test]
fn grouped_heading_survives_import_and_page_preview() {
    use super::super::{
        import_pptx::{import_pptx, import_pptx_preview},
        pptx_qa::inspect_pptx_package,
        render_html::render_page_html,
    };

    let dir = temp_dir("grouped-heading");
    let source = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/golden_documents/inputs/public/pptx_cjk_tables_charts_zenodo5089075.pptx"
    );
    let root = dir.to_str().unwrap();
    let preview = import_pptx_preview(source, root, 3).unwrap();
    let imported = import_pptx(source, root, "", None).unwrap();
    // Of 28 grouped headings, only the one on slide 8 is rotated.
    let headings = imported["pages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|p| p["data"]["elements"].as_array().unwrap().windows(2))
        .filter(|pair| {
            pair[0]["shapeName"] == "roundRect"
                && pair[1]["elementType"] == "text"
                && matches!(pair[1]["elementId"].as_str(), Some("矩形 9" | "矩形 14"))
        })
        .count();
    assert_eq!(headings, 27);
    let skipped = imported["skipped"].as_array().unwrap();
    let on_slide = |n: usize| {
        skipped.iter().find(|s| s["slide"] == n).unwrap()["shapes"]
            .as_array()
            .unwrap()
    };
    assert!(on_slide(8).contains(&json!("组合 7(GROUP)")));
    assert_eq!(
        on_slide(9)
            .iter()
            .filter(|v| v.as_str().unwrap().ends_with("(custom geometry)"))
            .count(),
        62
    );
    let page = &preview["pages"][0]["data"];
    assert_eq!(page, &imported["pages"][2]["data"]);
    assert_eq!(preview["skipped"], json!([]));
    // The background spans the entire group. The text is inset in child coordinates.
    let background = &page["elements"][0];
    assert_eq!(background["shapeName"], "roundRect");
    assert_eq!(background["bounds"], json!([31.17, 14.92, 231.47, 60.88]));
    let heading = &page["elements"][1];
    assert_eq!(heading["bounds"], json!([35.74, 26.3, 209.89, 37.98]));
    assert!(heading["content"]["text"]
        .as_str()
        .unwrap()
        .contains("先行研究"));
    let rendered = render_page_html(
        960,
        540,
        root,
        &preview["theme"],
        page,
        &HashMap::new(),
        "MiSans",
        "",
    );
    let html = rendered["html"].as_str().unwrap();
    assert!(html.contains("left:35.74px;top:26.3px;width:209.89px;height:37.98px"));
    assert!(html.contains("先行研究"));

    // Editing the heading must leave its backing shape in place.
    let mut edited = page.clone();
    edited["elements"][1]["content"]["text"] = json!("Updated title");
    let out = dir.join("roundtrip.pptx");
    write_pptx_package(&json!({
        "out_path": out, "deck": {"width": 960, "height": 540, "pages": [edited]}
    }))
    .unwrap();
    let path = out.to_str().unwrap();
    let qa = inspect_pptx_package(path, Some(1));
    let roundtrip = import_pptx_preview(path, root, 1).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(qa["ok"], true, "{qa}");
    let elements = &roundtrip["pages"][0]["data"]["elements"];
    assert_eq!(elements[0]["bounds"], background["bounds"]);
    assert_eq!(elements[1]["bounds"], heading["bounds"]);
    assert!(elements[1]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("Updated title"));
}

#[test]
fn nested_groups_project_small_coordinates_and_preserve_paint_order() {
    use super::super::{
        import_pptx::import_pptx_preview,
        ooxml::{NS_A, NS_P, NS_R, NS_REL},
    };

    let mut zip = ZipWriter::new();
    let mut add = |name: &str, xml: String| zip.add_file(name, xml.as_bytes()).unwrap();
    add(
        "ppt/presentation.xml",
        format!(
            r#"<p:presentation xmlns:p="{NS_P}" xmlns:r="{NS_R}">
            <p:sldIdLst><p:sldId r:id="a"/></p:sldIdLst></p:presentation>"#
        ),
    );
    add(
        "ppt/_rels/presentation.xml.rels",
        format!(
            r#"<Relationships xmlns="{NS_REL}">
            <Relationship Id="a" Type="{NS_R}/slide" Target="slide.xml"/></Relationships>"#
        ),
    );
    let inner = r#"<p:grpSp><p:nvGrpSpPr><p:cNvPr name="inner"/></p:nvGrpSpPr>
        <p:grpSpPr><a:xfrm><a:off x="102" y="201"/><a:ext cx="8" cy="6"/>
            <a:chOff x="3" y="-2"/><a:chExt cx="4" cy="2"/></a:xfrm></p:grpSpPr>
        <p:sp><p:nvSpPr><p:cNvPr name="box"/></p:nvSpPr><p:spPr>
            <a:xfrm><a:off x="4" y="-1"/><a:ext cx="2" cy="1"/></a:xfrm>
            <a:prstGeom prst="rect"/></p:spPr></p:sp>
        <p:cxnSp><p:spPr><a:xfrm flipH="1"><a:off x="3" y="-2"/><a:ext cx="4" cy="0"/></a:xfrm>
            <a:prstGeom prst="line"/><a:ln w="25400"><a:solidFill><a:srgbClr val="112233"/>
            </a:solidFill></a:ln></p:spPr></p:cxnSp></p:grpSp>"#;
    let rotated = inner.replacen("<a:xfrm>", r#"<a:xfrm rot="5400000">"#, 1);
    let collapsed = inner.replace("<a:chExt cx=\"4\"", "<a:chExt cx=\"0\"");
    let hidden = inner.replace("name=\"inner\"", "hidden=\"1\"");
    add(
        "ppt/slide.xml",
        format!(
            r#"<p:sld xmlns:p="{NS_P}" xmlns:a="{NS_A}"><p:cSld><p:spTree>
        <p:grpSp><p:grpSpPr><a:xfrm><a:off x="127000" y="254000"/><a:ext cx="508000" cy="381000"/>
            <a:chOff x="100" y="200"/><a:chExt cx="20" cy="10"/></a:xfrm></p:grpSpPr>
            {inner}{rotated}{collapsed}{hidden}
            <p:sp><p:nvSpPr><p:cNvPr name="box"/></p:nvSpPr><p:spPr>
                <a:xfrm><a:off x="101" y="205"/><a:ext cx="6" cy="2"/></a:xfrm>
                <a:prstGeom prst="ellipse"/></p:spPr></p:sp>
        </p:grpSp></p:spTree></p:cSld></p:sld>"#
        ),
    );
    let dir = temp_dir("nested-groups");
    let path = dir.join("source.pptx");
    std::fs::write(&path, zip.finish().unwrap()).unwrap();
    let deck = import_pptx_preview(path.to_str().unwrap(), dir.to_str().unwrap(), 1).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let elements = deck["pages"][0]["data"]["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 3);
    assert_eq!(elements[0]["bounds"], json!([18.0, 32.0, 8.0, 9.0]));
    assert_eq!(elements[1]["bounds"], json!([14.0, 22.0, 16.0, 2.0]));
    assert_eq!(elements[1]["points"], "16,1 0,1");
    assert_eq!(elements[2]["elementId"], "box-2");
    assert_eq!(elements[2]["bounds"], json!([12.0, 35.0, 12.0, 6.0]));
    assert_eq!(
        deck["skipped"][0]["shapes"],
        json!(["inner(GROUP)", "inner(GROUP)"])
    );
}

#[test]
fn placeholder_bounds_survive_import_and_page_preview() {
    use super::super::{
        import_pptx::{import_pptx, import_pptx_preview},
        pptx_qa::inspect_pptx_package,
        render_html::render_page_html,
    };

    let dir = temp_dir("placeholder");
    let source = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/golden_documents/inputs/synthetic/pptx_200_slides.pptx"
    );
    let root = dir.to_str().unwrap();
    let preview = import_pptx_preview(source, root, 200).unwrap();
    let page = &preview["pages"][0]["data"];
    // Both the slide and its title-only layout defer the title bounds to the master.
    let expected = json!([36.0, 21.63, 648.0, 90.0]);
    assert_eq!(page["elements"][0]["bounds"], expected);
    let imported = import_pptx(source, root, "", None).unwrap();
    let pages = imported["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 200);
    for slide in pages {
        let elements = slide["data"]["elements"].as_array().unwrap();
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0]["bounds"], expected);
    }
    assert_eq!(page, &pages[199]["data"]);
    let rendered = render_page_html(
        720,
        540,
        root,
        &preview["theme"],
        page,
        &HashMap::new(),
        "MiSans",
        "",
    );
    let html = rendered["html"].as_str().unwrap();
    assert!(html.contains("left:36.0px;top:21.63px;width:648.0px;height:90.0px"));
    assert!(html.contains("Slide 199"));
    assert!(!html.contains("Click to edit Master"));

    // Re-export uses a blank layout, so this box now needs its own transform.
    let out = dir.join("roundtrip.pptx");
    write_pptx_package(&json!({
        "out_path": out, "deck": {"width": 720, "height": 540, "pages": [page]}
    }))
    .unwrap();
    let path = out.to_str().unwrap();
    let qa = inspect_pptx_package(path, Some(1));
    let roundtrip = import_pptx_preview(path, root, 1).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(qa["ok"], true, "{qa}");
    assert_eq!(qa["editableTextBoxes"], 1);
    assert_eq!(
        roundtrip["pages"][0]["data"]["elements"][0]["bounds"],
        expected
    );
}

#[test]
fn placeholder_bounds_follow_internal_links_and_respect_slide_overrides() {
    use super::super::{
        import_pptx::import_pptx,
        ooxml::{NS_A, NS_P, NS_R, NS_REL},
    };

    let shape =
        |idx: u32, x: Option<i32>| {
            let transform = x.map(|x| format!(
            r#"<a:xfrm><a:off x="{x}" y="0"/><a:ext cx="1270000" cy="254000"/></a:xfrm>"#
        )).unwrap_or_default();
            format!(
                r#"<p:sp><p:nvSpPr><p:nvPr><p:ph idx="{idx}"/></p:nvPr></p:nvSpPr>
            <p:spPr>{transform}</p:spPr>
            <p:txBody><a:p><a:r><a:t>Label {idx}</a:t></a:r></a:p></p:txBody></p:sp>"#
            )
        };
    let part = |tag: &str, shapes: String| {
        format!(
            r#"<p:{tag} xmlns:p="{NS_P}" xmlns:a="{NS_A}"><p:cSld><p:spTree>{shapes}</p:spTree></p:cSld></p:{tag}>"#
        )
    };
    let mut zip = ZipWriter::new();
    let mut add = |name: &str, xml: String| zip.add_file(name, xml.as_bytes()).unwrap();
    add(
        "ppt/presentation.xml",
        format!(
            r#"<p:presentation xmlns:p="{NS_P}" xmlns:r="{NS_R}">
        <p:sldIdLst><p:sldId r:id="a"/><p:sldId r:id="b"/></p:sldIdLst></p:presentation>"#
        ),
    );
    add(
        "ppt/_rels/presentation.xml.rels",
        format!(
            r#"<Relationships xmlns="{NS_REL}">
        <Relationship Id="a" Type="{NS_R}/slide" Target="a.xml"/>
        <Relationship Id="b" Type="{NS_R}/slide" Target="b.xml"/></Relationships>"#
        ),
    );
    add(
        "ppt/layout.xml",
        part(
            "sldLayout",
            shape(4, Some(12700)) + &shape(7, Some(25400)) + &shape(9, None),
        ),
    );
    add(
        "ppt/_rels/layout.xml.rels",
        format!(
            r#"<Relationships xmlns="{NS_REL}">
        <Relationship Id="m" Type="{NS_R}/slideMaster" Target="master.xml"/></Relationships>"#
        ),
    );
    add(
        "ppt/master.xml",
        part(
            "sldMaster",
            shape(1, Some(38100)).replace("<p:ph ", r#"<p:ph type="body" "#),
        ),
    );
    // Both targets resolve to the same ZIP entry if the importer ignores TargetMode.
    for (slide, mode, target) in [
        ("a", "Internal", "layout.xml"),
        ("b", "External", "ppt/layout.xml"),
    ] {
        add(
            &format!("ppt/{slide}.xml"),
            part("sld", shape(7, None) + &shape(4, Some(0)) + &shape(9, None)),
        );
        add(
            &format!("ppt/_rels/{slide}.xml.rels"),
            format!(
                r#"<Relationships xmlns="{NS_REL}">
            <Relationship Id="l" Type="{NS_R}/slideLayout" Target="{target}" TargetMode="{mode}"/></Relationships>"#
            ),
        );
    }
    let dir = temp_dir("placeholder-links");
    let path = dir.join("source.pptx");
    std::fs::write(&path, zip.finish().unwrap()).unwrap();
    let deck = import_pptx(path.to_str().unwrap(), dir.to_str().unwrap(), "", None).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let bounds = |page: usize, i: usize| &deck["pages"][page]["data"]["elements"][i]["bounds"];
    assert_eq!(bounds(0, 0), &json!([2.0, 0.0, 100.0, 20.0]));
    assert_eq!(bounds(0, 1), &json!([0.0, 0.0, 100.0, 20.0]));
    assert_eq!(bounds(0, 2), &json!([3.0, 0.0, 100.0, 20.0]));
    let unresolved = json!([0.0, 0.0, 0.0, 0.0]);
    assert_eq!(bounds(1, 0), &unresolved);
    assert_eq!(bounds(1, 1), bounds(0, 1));
    assert_eq!(bounds(1, 2), &unresolved);
}

#[test]
fn text_box_layout_survives_import_and_page_preview() {
    use super::super::{
        import_pptx::{import_pptx, import_pptx_preview},
        ooxml::{clark, parse_xml_strict, parse_zip_directory, read_zip_entry, NS_A, NS_P},
        patch::apply_ops,
        pptx_qa::inspect_pptx_package,
        render_html::render_page_html,
    };

    let dir = temp_dir("text-layout");
    let source = dir.join("source.pptx");
    write_pptx_package(&json!({
        "out_path": source,
        "deck": {"pages": [{"elements": [
            {"elementId": "label", "elementType": "text", "bounds": [40,40,240,120],
             "content": {"text": "Quarterly results", "align": ["right", "middle"],
                         "wrap": false, "fit": "shrink"}},
            {"elementId": "footer", "elementType": "text", "bounds": [40,480,600,120],
             "content": {"text": "<p style=\"text-align:center\">Source</p><p>Annual report</p>",
                         "align": ["left", "bottom"], "fit": "resize"}}
        ]}]}
    }))
    .unwrap();
    let path = source.to_str().unwrap();
    let root = dir.to_str().unwrap();
    let imported = import_pptx(path, root, "", None).unwrap();
    let preview = import_pptx_preview(path, root, 1).unwrap();
    let page = &imported["pages"][0]["data"];
    assert_eq!(page, &preview["pages"][0]["data"]);
    let label = &page["elements"][0]["content"];
    assert_eq!(label["align"], json!(["right", "middle"]));
    assert_eq!(label["wrap"], false);
    assert_eq!(label["fit"], "shrink");

    let rendered = render_page_html(
        1280,
        720,
        root,
        &preview["theme"],
        page,
        &HashMap::new(),
        "MiSans",
        "",
    );
    let html = rendered["html"].as_str().unwrap();
    assert!(html.contains("align-items:center"));
    assert!(html.contains("white-space:nowrap"));
    assert!(html.contains("align-items:flex-end"));

    // An alignment edit must reach the paragraph without moving the label vertically.
    let edited = apply_ops(
        root,
        page,
        &[json!({
            "op": "set_style", "target": "label", "props": {"align": "center"}
        })],
    );
    assert_eq!(edited["errors"], json!([]));
    let out = dir.join("edited.pptx");
    write_pptx_package(&json!({"out_path": out, "deck": {"pages": [edited["raw"]]}})).unwrap();
    let qa = inspect_pptx_package(out.to_str().unwrap(), Some(1));
    let bytes = std::fs::read(out).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(qa["ok"], true, "{qa}");
    let entry = parse_zip_directory(&bytes)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "ppt/slides/slide1.xml")
        .unwrap();
    let raw = read_zip_entry(&bytes, &entry, entry.uncompressed_size).unwrap();
    let slide = parse_xml_strict(&raw).unwrap();
    let mut bodies = Vec::new();
    slide.iter_tag(&clark(NS_P, "txBody"), &mut bodies);
    assert_eq!(bodies.len(), 2);
    let label_pr = bodies[0].find_direct(&clark(NS_A, "bodyPr")).unwrap();
    assert_eq!(label_pr.get_attr("anchor"), Some("ctr"));
    assert_eq!(label_pr.get_attr("wrap"), Some("none"));
    assert!(label_pr.find_direct(&clark(NS_A, "normAutofit")).is_some());
    let footer_pr = bodies[1].find_direct(&clark(NS_A, "bodyPr")).unwrap();
    assert_eq!(footer_pr.get_attr("anchor"), Some("b"));
    assert_eq!(footer_pr.get_attr("wrap"), Some("square"));
    assert!(footer_pr.find_direct(&clark(NS_A, "spAutoFit")).is_some());
    let mut paragraphs = Vec::new();
    slide.iter_tag(&clark(NS_A, "pPr"), &mut paragraphs);
    let alignments: Vec<_> = paragraphs
        .iter()
        .map(|p| p.get_attr("algn").unwrap())
        .collect();
    assert_eq!(alignments, ["ctr", "ctr", "l"]);
}

#[test]
fn multiline_text_roundtrips_in_text_boxes_and_table_cells() {
    use super::super::import_pptx::import_pptx;
    use super::super::ooxml::{
        clark, parse_xml_strict, parse_zip_directory, read_zip_entry, NS_A, NS_P,
    };

    let dir = temp_dir("multiline");
    let source = dir.join("source.pptx");
    let text =
        "<p></p><p><strong>東京</strong> <em>R&amp;D</em><br/>続き</p><p></p><p>Next</p><p></p>";
    write_pptx_package(&json!({
        "out_path": source,
        "deck": {"pages": [{"elements": [
            {"elementId": "title", "elementType": "text", "bounds": [40,40,600,200],
             "content": {"text": text}},
            {"elementId": "cell", "elementType": "table", "bounds": [40,300,600,200],
             "rows": [[{"text": text}]]}
        ]}]}
    }))
    .expect("write source");
    let imported = import_pptx(source.to_str().unwrap(), dir.to_str().unwrap(), "", None)
        .expect("import source");
    let mut page = imported["pages"][0]["data"].clone();
    let elements = &page["elements"];
    for content in [&elements[0]["content"], &elements[1]["rows"][0][0]] {
        assert!(content["text"].as_str().unwrap().contains("<br/>"));
    }
    page["motion"] = json!({"reveal": ["title"]});
    let out = dir.join("roundtrip.pptx");
    let result = write_pptx_package(&json!({"out_path": out, "deck": {"pages": [page]}}))
        .expect("write imported page");
    let qa = crate::slides::pptx_qa::inspect_pptx_package(out.to_str().unwrap(), Some(1));
    let bytes = std::fs::read(&out).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(qa["ok"], true, "{qa}");
    let entry = parse_zip_directory(&bytes)
        .unwrap()
        .into_iter()
        .find(|e| e.name == "ppt/slides/slide1.xml")
        .unwrap();
    let raw = read_zip_entry(&bytes, &entry, entry.uncompressed_size).unwrap();
    let slide = parse_xml_strict(&raw).unwrap();
    for ns in [NS_P, NS_A] {
        let body = slide.find_descendant(&clark(ns, "txBody")).unwrap();
        let paragraphs = body.findall_direct(&clark(NS_A, "p"));
        let lines: Vec<_> = paragraphs
            .iter()
            .map(|p| {
                let mut line = String::new();
                for child in &p.children {
                    if child.tag == clark(NS_A, "br") {
                        line.push('\n');
                    } else if let Some(t) = child.find_direct(&clark(NS_A, "t")) {
                        line.push_str(&t.text);
                    }
                }
                line
            })
            .collect();
        assert_eq!(lines, ["", "東京 R&D\n続き", "", "Next", ""], "{ns}");
        assert_eq!(paragraphs[1].findall_direct(&clark(NS_A, "br")).len(), 1);
    }
    assert_eq!(result["motion"]["buildSteps"], 2);
    let mut ranges = Vec::new();
    slide.iter_tag(&clark(NS_P, "pRg"), &mut ranges);
    let targets: BTreeSet<_> = ranges.iter().map(|r| r.get_attr("st").unwrap()).collect();
    assert_eq!(targets, BTreeSet::from(["1", "3"]));
}

#[test]
fn writes_qa_valid_package_and_roundtrips_through_import_and_geometry() {
    use super::super::import_pptx::{import_pptx, pptx_geometry, pptx_template_metadata};
    use super::super::ooxml::{
        clark, parse_xml_strict, parse_zip_directory, read_zip_entry, NS_A, NS_P,
    };

    let dir = temp_dir("roundtrip");
    let media_dir = dir.join("media");
    std::fs::create_dir_all(&media_dir).expect("media dir");
    // Write a real 2x2 PNG image on disk to verify media embedding & extraction roundtrip.
    let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([22, 40, 60, 255]));
    let img_path = media_dir.join("badge.png");
    img.save(&img_path).expect("save png");

    let out = dir.join("deck.pptx");
    let payload = json!({
        "out_path": out.to_string_lossy(),
        "transition": "fade",
        "chart_font": "MiSans",
        "deck": {
            "width": 1280,
            "height": 720,
            "root": dir.to_string_lossy(),
            "theme": {"colors": {"bg": "#FFFFFF", "ink": "#111111", "primary": "#16283C"}},
            "pages": [{
                "path": "pages/1.page",
                "pageType": "content",
                "background": {"type": "solid", "color": "#FFFFFF"},
                "elements": [
                    {
                        "elementId": "headline",
                        "elementType": "text",
                        "bounds": [80, 80, 800, 120],
                        "content": {"text": "Editable &amp; <strong style=\"color:#16283C\">Verified</strong>"}
                    },
                    {
                        "elementId": "cells",
                        "elementType": "table",
                        "bounds": [80, 240, 600, 160],
                        "columnWidths": [0.5, 0.5],
                        "rowHeights": [0.5, 0.5],
                        "rows": [
                            [{"text": "Metric"}, {"text": "Value"}],
                            [{"text": "Recall"}, {"text": "94.2%"}]
                        ]
                    },
                    {
                        "elementId": "badge",
                        "elementType": "image",
                        "bounds": [760, 240, 200, 200],
                        "src": "media/badge.png"
                    }
                ],
                "notes": "Speaker note: 94.2% recall"
            }]
        }
    });

    let res = write_pptx_package(&payload).expect("write package");
    assert_eq!(res["font"]["typefaces"], json!(0));

    // Parse real ZIP directory and XML parts (not lossy UTF-8 substring scanning).
    let bytes = std::fs::read(&out).expect("package bytes");
    let entries = parse_zip_directory(&bytes).expect("valid zip");
    let entry_map: std::collections::HashMap<&str, &super::super::ooxml::ZipEntry> =
        entries.iter().map(|e| (e.name.as_str(), e)).collect();
    for part in [
        "[Content_Types].xml",
        "_rels/.rels",
        "ppt/presentation.xml",
        "ppt/slides/slide1.xml",
        "ppt/slides/_rels/slide1.xml.rels",
        "ppt/notesSlides/notesSlide1.xml",
    ] {
        let entry = entry_map
            .get(part)
            .unwrap_or_else(|| panic!("missing OOXML part {part}"));
        let raw = read_zip_entry(&bytes, entry, 8 * 1024 * 1024).expect("read part");
        let doc = parse_xml_strict(&raw).expect("valid strict XML");
        if part == "ppt/slides/slide1.xml" {
            assert_eq!(doc.tag, clark(NS_P, "sld"));
        } else if part == "ppt/notesSlides/notesSlide1.xml" {
            assert_eq!(doc.tag, clark(NS_P, "notes"));
            let mut nodes = Vec::new();
            doc.iter_tag(&clark(NS_A, "t"), &mut nodes);
            let note_texts: Vec<String> = nodes.into_iter().map(|n| n.text.clone()).collect();
            assert!(
                note_texts
                    .iter()
                    .any(|t| t.contains("Speaker note: 94.2% recall")),
                "notes XML missing speaker note: {note_texts:?}"
            );
        }
    }
    assert!(
        entries
            .iter()
            .any(|e| e.name.starts_with("ppt/media/") && e.name.ends_with(".png")),
        "expected embedded png part in ZIP"
    );

    // Full QA inspection passes with exact editable counts.
    let out_str = out.to_str().expect("utf-8 path");
    let qa = crate::slides::pptx_qa::inspect_pptx_package(out_str, Some(1));
    assert_eq!(qa["ok"], json!(true), "QA findings: {qa}");
    assert_eq!(qa["slides"], json!(1));
    assert_eq!(qa["editableTextBoxes"], json!(1));
    assert_eq!(qa["nativeTables"], json!(1));

    // Roundtrip through import_pptx, pptx_geometry, and pptx_template_metadata.
    let import_dir = dir.join("imported");
    let imported = import_pptx(
        out_str,
        import_dir.to_str().expect("utf-8"),
        "Roundtrip Deck",
        None,
    )
    .expect("import_pptx");
    assert_eq!(imported["manifest"]["title"], json!("Roundtrip Deck"));
    assert_eq!(imported["manifest"]["size"], json!([1280, 720]));
    let pages = imported["pages"].as_array().expect("pages array");
    assert_eq!(pages.len(), 1);
    let elements = pages[0]["data"]["elements"].as_array().expect("elements");
    let text_el = elements
        .iter()
        .find(|e| e["elementType"] == "text")
        .expect("imported textbox");
    let text_html = text_el["content"]["text"].as_str().expect("text string");
    assert!(text_html.contains("Editable &amp;"), "{text_html}");
    assert!(text_html.contains("Verified"), "{text_html}");
    assert_eq!(text_el["bounds"], json!([80.0, 80.0, 800.0, 120.0]));

    let table_el = elements
        .iter()
        .find(|e| e["elementType"] == "table")
        .expect("imported table");
    assert_eq!(table_el["rows"][0][0]["text"], json!("Metric"));
    assert_eq!(table_el["rows"][1][1]["text"], json!("94.2%"));

    let image_el = elements
        .iter()
        .find(|e| e["elementType"] == "image")
        .expect("imported image");
    let extracted_rel = image_el["src"].as_str().expect("image src");
    assert!(
        import_dir.join(extracted_rel).is_file(),
        "extracted image missing: {extracted_rel}"
    );

    let geom = pptx_geometry(out_str).expect("pptx_geometry");
    assert_eq!(geom["pageCount"], json!(1));
    assert_eq!(geom["width"], json!(1280.0));
    assert_eq!(geom["height"], json!(720.0));

    let meta = pptx_template_metadata(out_str).expect("pptx_template_metadata");
    assert_eq!(meta["source_pages"], json!(1));
    assert_eq!(meta["size"], json!([1280, 720]));

    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn parse_rgb_alpha_handles_multibyte_utf8_without_panicking() {
    // 7-byte and 9-byte UTF-8 strings starting with '#' previously panicked on byte slicing.
    assert_eq!(parse_rgb_alpha("#中中"), ("000000".to_string(), 1.0));
    assert_eq!(parse_rgb_alpha("#中中ab"), ("000000".to_string(), 1.0));
    assert_eq!(parse_rgb_alpha("#🔥🔥"), ("000000".to_string(), 1.0));
    assert_eq!(parse_rgb_alpha("#1a2b3c"), ("1A2B3C".to_string(), 1.0));
    let (rgb, alpha) = parse_rgb_alpha("#1a2b3c80");
    assert_eq!(rgb, "1A2B3C");
    assert!((alpha - (128.0 / 255.0)).abs() < 1e-6);
}

#[test]
fn embedded_font_slot_tag_rejects_ooxml_xml_injection() {
    let dir = temp_dir("font-slot-injection");
    let fake_font = dir.join("fake.fntdata");
    std::fs::write(&fake_font, b"FAKEFONT").unwrap();
    let out = dir.join("deck.pptx");
    let payload = json!({
        "out_path": out.to_string_lossy(),
        "embedded_fonts": [{
            "family": "CustomFont",
            "slots": [{
                "tag": "regular/><evil attr=\"1\"",
                "path": fake_font.to_string_lossy()
            }]
        }],
        "deck": {
            "pages": [{"elements": []}]
        }
    });
    let err = write_pptx_package(&payload).expect_err("malicious slot tag must be rejected");
    assert_eq!(err.error_type, "ValueError");
    assert!(
        err.message.contains("invalid OOXML embedded font slot tag"),
        "{err:?}"
    );
    assert!(!out.exists());

    // Valid OOXML slot tag succeeds and produces strict XML.
    let valid_payload = json!({
        "out_path": out.to_string_lossy(),
        "embedded_fonts": [{
            "family": "CustomFont",
            "slots": [{
                "tag": "boldItalic",
                "path": fake_font.to_string_lossy()
            }]
        }],
        "deck": {
            "pages": [{"elements": []}]
        }
    });
    let res = write_pptx_package(&valid_payload).expect("valid boldItalic slot must succeed");
    assert_eq!(res["font"]["parts"], json!(1));
    std::fs::remove_dir_all(&dir).expect("cleanup");
}
