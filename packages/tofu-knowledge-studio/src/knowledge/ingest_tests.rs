use super::*;

#[test]
fn test_rtf_unicode_and_paragraph() {
    let rtf = br"{\rtf1\ansi Policy: submit in \u19971? days.\par Owner: Alice}";
    let res = extract_rtf_bytes(rtf, 10_000);
    assert_eq!(res["text"], "Policy: submit in 七 days.\nOwner: Alice");
    assert_eq!(res["method"], "rtf-local");
}

#[test]
fn test_strip_repeated_pdf_margins() {
    let text = "# Shared onboarding guide\nPage one unique printer setup\nConfidential internal use\n\n---\n\n\
        # Shared onboarding guide\nPage two unique Zoom setup\nConfidential internal use\n\n---\n\n\
        # Shared onboarding guide\nPage three unique mailbox setup\nConfidential internal use";
    let cleaned = strip_repeated_pdf_margins(text);
    assert!(!cleaned.contains("Shared onboarding guide"));
    assert!(!cleaned.contains("Confidential internal use"));
    assert!(cleaned.contains("printer setup"));
    assert!(cleaned.contains("Zoom setup"));
    assert!(cleaned.contains("mailbox setup"));
    assert_eq!(cleaned.matches("---").count(), 2);
}

#[test]
fn test_html_fallback_stripper() {
    let out = html_fallback_text("<p>kept</p><script>hidden</script><p>tail</p>");
    assert_eq!(out, "kept\n\ntail");
}

#[test]
fn test_html_fallback_preserves_text_after_self_closing_hidden_tags() {
    assert_eq!(
        html_fallback_text("<p>Before</p><script/><p>After script</p>"),
        "Before\n\nAfter script"
    );
    assert_eq!(
        html_fallback_text(
            r#"<p>One</p><script src="app.js" /><style type="text/css" /><template/><noscript /><p>Two</p>"#
        ),
        "One\n\nTwo"
    );
    // Quoted attribute ending in `/` must NOT be misclassified as self-closing.
    assert_eq!(
        html_fallback_text(r#"<script src="https://example.com/">secret()</script><p>Kept</p>"#),
        "Kept"
    );
}

#[test]
fn test_semicolon_csv_with_preamble() {
    let csv = "Q3 onboarding inventory;;\nGenerated for Beijing;;\nEmployee;Required software;Owner\nAlice;Zoom;IT Service Desk\nBob;Printer driver;Workplace Support\n";
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, csv.as_bytes());
    let res =
        op_delimited_text(&json!({"bytes_b64": b64, "kind": ".csv", "limit": 100000})).unwrap();
    let text = res["text"].as_str().unwrap();
    assert!(text.contains("Table context: Q3 onboarding inventory"));
    assert!(text.contains("| Employee | Required software | Owner |"));
    assert!(text.contains("| Alice | Zoom | IT Service Desk |"));
}

#[test]
fn test_pdf_ocr_sections() {
    let text = "## Page 1\n\nAlpha\n## Page 2\n\nBeta\nLine 2";
    let res = op_pdf_ocr_sections(&json!({"text": text})).unwrap();
    assert_eq!(res["1"], "Alpha");
    assert_eq!(res["2"], "Beta\nLine 2");
}

#[test]
fn test_detect_document_kind_formats_and_malformed_rejections() {
    use crate::zip_util::test_zip::{build_zip, SpecEntry};
    use std::io::Cursor;

    // PDF & image magic bytes override misleading filenames
    assert_eq!(
        detect_document_kind(
            "report.unknown",
            &mut Cursor::new(b"%PDF-1.7\n...".to_vec())
        )
        .unwrap(),
        ".pdf"
    );
    assert_eq!(
        detect_document_kind(
            "blob",
            &mut Cursor::new(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec())
        )
        .unwrap(),
        ".png"
    );

    // Office ZIP containers (DOCX, XLSX, PPTX, ODT, EPUB)
    let docx = build_zip(&[SpecEntry::stored("word/document.xml", b"<w:document/>")]);
    assert_eq!(
        detect_document_kind("noext", &mut Cursor::new(docx)).unwrap(),
        ".docx"
    );
    let xlsx = build_zip(&[SpecEntry::stored("xl/workbook.xml", b"<workbook/>")]);
    assert_eq!(
        detect_document_kind("sheet", &mut Cursor::new(xlsx)).unwrap(),
        ".xlsx"
    );
    let pptx = build_zip(&[SpecEntry::stored(
        "ppt/presentation.xml",
        b"<p:presentation/>",
    )]);
    assert_eq!(
        detect_document_kind("deck", &mut Cursor::new(pptx)).unwrap(),
        ".pptx"
    );
    let odt = build_zip(&[SpecEntry::stored(
        "mimetype",
        b"application/vnd.oasis.opendocument.text",
    )]);
    assert_eq!(
        detect_document_kind("doc", &mut Cursor::new(odt)).unwrap(),
        ".odt"
    );
    let epub = build_zip(&[SpecEntry::stored("META-INF/container.xml", b"<container/>")]);
    assert_eq!(
        detect_document_kind("book", &mut Cursor::new(epub)).unwrap(),
        ".epub"
    );

    // Generic ZIP is rejected as not a knowledge document
    let plain_zip = build_zip(&[SpecEntry::stored("hello.txt", b"hi")]);
    let zip_err = detect_document_kind("archive.zip", &mut Cursor::new(plain_zip)).unwrap_err();
    assert_eq!(zip_err.error_type, "KnowledgeIngestError");
    assert_eq!(zip_err.message, "ZIP archives are not knowledge documents");

    // Corrupt ZIP (local header magic, no EOCD) rejected
    let corrupt_zip =
        detect_document_kind("bad.docx", &mut Cursor::new(b"PK\x03\x04broken".to_vec()))
            .unwrap_err();
    assert_eq!(corrupt_zip.error_type, "KnowledgeIngestError");
    assert!(corrupt_zip.message.contains("Invalid ZIP/Office container"));

    // OLE2 magic with known ext vs unrecognized truncated OLE2
    let mut ole = Vec::from(OLE_MAGIC);
    ole.resize(512, 0);
    assert_eq!(
        detect_document_kind("legacy.doc", &mut Cursor::new(ole.clone())).unwrap(),
        ".doc"
    );
    let bad_ole = detect_document_kind("mystery.bin", &mut Cursor::new(ole)).unwrap_err();
    assert_eq!(bad_ole.message, "Unrecognized legacy Office document");

    // BOM + RTF + empty + binary rejection
    assert_eq!(
        detect_document_kind(
            "notes.md",
            &mut Cursor::new(b"\xef\xbb\xbf# Title".to_vec())
        )
        .unwrap(),
        ".md"
    );
    assert_eq!(
        detect_document_kind("doc.bin", &mut Cursor::new(b"  \n{\\rtf1 hello}".to_vec())).unwrap(),
        ".rtf"
    );
    assert_eq!(
        detect_document_kind("empty.bin", &mut Cursor::new(Vec::<u8>::new()))
            .unwrap_err()
            .message,
        "Empty file"
    );
    let bin_err = detect_document_kind("blob.exe", &mut Cursor::new(vec![0u8; 64])).unwrap_err();
    assert_eq!(bin_err.message, "Unsupported or binary file type: .exe");
}

#[test]
fn test_extract_word_document_text_valid_and_malformed() {
    use crate::zip_util::test_zip::{build_zip, SpecEntry};
    use std::io::Cursor;

    let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:r><w:t>Hello</w:t><w:tab/><w:t>World</w:t></w:r>
      <w:del><w:r><w:t>DELETED</w:t></w:r></w:del>
      <w:moveFrom><w:r><w:t>MOVED</w:t></w:r></w:moveFrom>
    </w:p>
    <w:p>
      <w:r><w:t>Line 1</w:t><w:br/><w:t>Line 2</w:t></w:r>
    </w:p>
  </w:body>
</w:document>"#;
    let docx = build_zip(&[SpecEntry::deflated("word/document.xml", xml)]);
    let text = extract_word_document_text(Cursor::new(&docx), 64 * 1024).unwrap();
    assert_eq!(text, "Hello\tWorld\nLine 1\nLine 2");

    // Budget exceeded
    let budget_err = extract_word_document_text(Cursor::new(&docx), 16).unwrap_err();
    assert!(budget_err.message.contains("exceeds byte budget"));

    // Missing word/document.xml
    let no_doc = build_zip(&[SpecEntry::stored("other.xml", b"<a/>")]);
    assert_eq!(
        extract_word_document_text(Cursor::new(&no_doc), 4096)
            .unwrap_err()
            .message,
        "Invalid Word document: main document part missing"
    );

    // Unexpected root element
    let wrong_root = build_zip(&[SpecEntry::stored("word/document.xml", b"<workbook/>")]);
    assert_eq!(
        extract_word_document_text(Cursor::new(&wrong_root), 4096)
            .unwrap_err()
            .message,
        "Invalid Word document: unexpected main document part"
    );

    // Missing body element
    let no_body = build_zip(&[SpecEntry::stored("word/document.xml", b"<w:document/>")]);
    assert_eq!(
        extract_word_document_text(Cursor::new(&no_body), 4096)
            .unwrap_err()
            .message,
        "Invalid Word document: document body missing"
    );
}

#[test]
fn test_open_document_and_epub_extraction_and_malformed_fallbacks() {
    use crate::zip_util::test_zip::{build_zip, SpecEntry};
    use base64::Engine as _;

    // ODT with heading, list item, table with attribute value fallback & column repeat cap
    let content_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
                         xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
                         xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:body>
    <office:text>
      <text:h>Overview</text:h>
      <text:p>Intro paragraph</text:p>
      <text:list-item><text:p>Item one</text:p></text:list-item>
      <table:table table:name="Metrics">
        <table:table-row>
          <table:table-cell><text:p>Metric</text:p></table:table-cell>
          <table:table-cell office:value="42"/>
        </table:table-row>
        <table:table-row>
          <table:table-cell table:number-columns-repeated="500"><text:p>Val</text:p></table:table-cell>
        </table:table-row>
      </table:table>
    </office:text>
  </office:body>
</office:document-content>"#;
    let odt_bytes = build_zip(&[SpecEntry::deflated("content.xml", content_xml)]);
    let odt_b64 = base64::engine::general_purpose::STANDARD.encode(&odt_bytes);
    let odt_res = op_open_document_text(&json!({
        "bytes_b64": odt_b64,
        "kind": ".odt",
        "limit": 100_000,
    }))
    .unwrap();
    let odt_text = odt_res["text"].as_str().unwrap();
    assert!(odt_text.contains("## Overview"));
    assert!(odt_text.contains("Intro paragraph"));
    assert!(odt_text.contains("- Item one"));
    assert!(odt_text.contains("## Table: Metrics"));
    assert!(odt_text.contains("42"));
    assert!(odt_res["warnings"].as_array().unwrap().iter().any(|w| w
        .as_str()
        .unwrap()
        .contains("number-columns-repeated was capped")));

    // ODT missing content.xml
    let empty_odt = build_zip(&[SpecEntry::stored(
        "mimetype",
        b"application/vnd.oasis.opendocument.text",
    )]);
    let empty_b64 = base64::engine::general_purpose::STANDARD.encode(&empty_odt);
    let err = op_open_document_text(&json!({"bytes_b64": empty_b64})).unwrap_err();
    assert!(err.message.contains("no item named content.xml"));

    // EPUB with explicit spine order (ch2 before ch1)
    let container_xml = br#"<container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#;
    let opf_xml = br#"<package>
      <manifest>
        <item id="c1" href="ch1.xhtml"/>
        <item id="c2" href="sub/../ch2.xhtml"/>
      </manifest>
      <spine>
        <itemref idref="c2"/>
        <itemref idref="c1"/>
      </spine>
    </package>"#;
    let epub = build_zip(&[
        SpecEntry::stored("META-INF/container.xml", container_xml),
        SpecEntry::stored("OEBPS/content.opf", opf_xml),
        SpecEntry::stored("OEBPS/ch1.xhtml", b"<p>First file</p>"),
        SpecEntry::stored("OEBPS/ch2.xhtml", b"<p>Spine first</p>"),
    ]);
    let epub_b64 = base64::engine::general_purpose::STANDARD.encode(&epub);
    let epub_res =
        op_epub_extract_chapters(&json!({"bytes_b64": epub_b64, "limit": 10_000})).unwrap();
    assert_eq!(epub_res["warnings"].as_array().unwrap().len(), 0);
    let chs = epub_res["chapters"].as_array().unwrap();
    assert_eq!(chs.len(), 2);
    assert_eq!(chs[0]["name"], "OEBPS/ch2.xhtml");
    assert_eq!(chs[0]["index"], 1);
    assert_eq!(chs[1]["name"], "OEBPS/ch1.xhtml");

    // EPUB without container.xml falls back to archive HTML order with warning
    let fallback_epub = build_zip(&[SpecEntry::stored("chap.html", b"<p>Fallback</p>")]);
    let fb_b64 = base64::engine::general_purpose::STANDARD.encode(&fallback_epub);
    let fb_res = op_epub_extract_chapters(&json!({"bytes_b64": fb_b64, "limit": 10_000})).unwrap();
    assert_eq!(
        fb_res["warnings"][0],
        "EPUB spine metadata was incomplete; used archive order"
    );
    assert_eq!(fb_res["chapters"][0]["name"], "chap.html");
}

#[test]
fn test_zip_bounds_enforced_across_detect_docx_odf_and_epub() {
    use crate::knowledge::indexed_document::MAX_OFFICE_XML_MEMBER_BYTES;
    use crate::skills::zip_safe::{MAX_ARCHIVE_ENTRIES, MAX_CENTRAL_DIRECTORY_BYTES};
    use crate::zip_util::test_zip::{
        build_zip, build_zip_with_options, SpecEntry, ZipBuildOptions,
    };
    use base64::Engine as _;
    use std::io::Cursor;

    let too_many_entries = build_zip_with_options(
        &[SpecEntry::stored("word/document.xml", b"<w:document/>")],
        &ZipBuildOptions {
            override_total_entries: Some((MAX_ARCHIVE_ENTRIES + 1) as u16),
            ..Default::default()
        },
    );
    let huge_cd = build_zip_with_options(
        &[SpecEntry::stored(
            "content.xml",
            b"<office:document-content/>",
        )],
        &ZipBuildOptions {
            override_cd_size: Some((MAX_CENTRAL_DIRECTORY_BYTES + 1) as u32),
            ..Default::default()
        },
    );

    // 1. safe_package_kind (detect_document_kind) rejects over-limit entry counts & CD sizes.
    let err =
        detect_document_kind("doc.docx", &mut Cursor::new(too_many_entries.clone())).unwrap_err();
    assert!(
        err.message.contains("exceeds entry limit"),
        "unexpected error: {}",
        err.message
    );
    let err = detect_document_kind("doc.odt", &mut Cursor::new(huge_cd.clone())).unwrap_err();
    assert!(
        err.message.contains("exceeds byte limit"),
        "unexpected error: {}",
        err.message
    );

    // 2. extract_word_document_text rejects over-limit entry counts & CD sizes.
    let err = extract_word_document_text(Cursor::new(&too_many_entries), 64 * 1024).unwrap_err();
    assert!(err.message.contains("exceeds entry limit"));
    let err = extract_word_document_text(Cursor::new(&huge_cd), 64 * 1024).unwrap_err();
    assert!(err.message.contains("exceeds byte limit"));

    // 3. op_open_document_text bounds ZIP open + content.xml decompression (including default 8 MiB bomb).
    let huge_cd_b64 = base64::engine::general_purpose::STANDARD.encode(&huge_cd);
    let err = op_open_document_text(&json!({"bytes_b64": huge_cd_b64})).unwrap_err();
    assert!(err.message.contains("exceeds byte limit"));

    let mut bomb_xml = b"<office:document-content><text:p>".to_vec();
    bomb_xml.resize((MAX_OFFICE_XML_MEMBER_BYTES as usize) + 4096, b'A');
    bomb_xml.extend_from_slice(b"</text:p></office:document-content>");
    let odt_bomb = build_zip(&[SpecEntry::deflated("content.xml", &bomb_xml)]);
    let odt_bomb_b64 = base64::engine::general_purpose::STANDARD.encode(&odt_bomb);
    let err =
        op_open_document_text(&json!({"bytes_b64": odt_bomb_b64, "limit": 1000})).unwrap_err();
    assert!(
        err.message.contains("exceeds byte budget"),
        "unexpected ODF bomb error: {}",
        err.message
    );

    // 4. op_epub_extract_chapters enforces ZIP open caps, member cap, cumulative byte & char caps, and spine dedup.
    let err = op_epub_extract_chapters(&json!({"bytes_b64": huge_cd_b64})).unwrap_err();
    assert!(err.message.contains("exceeds byte limit"));

    // Single-chapter bomb rejected
    let epub_bomb = build_zip(&[SpecEntry::deflated("bomb.xhtml", &bomb_xml)]);
    let epub_bomb_b64 = base64::engine::general_purpose::STANDARD.encode(&epub_bomb);
    let err =
        op_epub_extract_chapters(&json!({"bytes_b64": epub_bomb_b64, "limit": 1000})).unwrap_err();
    assert!(
        err.message.contains("exceeds byte budget"),
        "unexpected EPUB bomb error: {}",
        err.message
    );

    // Cumulative character budget stops before later chapters & duplicate spine itemrefs are deduplicated
    let container_xml =
        br#"<container><rootfiles><rootfile full-path="content.opf"/></rootfiles></container>"#;
    let opf_xml = br#"<package>
      <manifest>
        <item id="c1" href="ch1.xhtml"/>
        <item id="c2" href="ch2.xhtml"/>
        <item id="c3" href="ch3.xhtml"/>
      </manifest>
      <spine>
        <itemref idref="c1"/>
        <itemref idref="c1"/>
        <itemref idref="c2"/>
        <itemref idref="c3"/>
      </spine>
    </package>"#;
    let multi_epub = build_zip(&[
        SpecEntry::stored("META-INF/container.xml", container_xml),
        SpecEntry::stored("content.opf", opf_xml),
        SpecEntry::stored("ch1.xhtml", b"0123456789"),
        SpecEntry::stored("ch2.xhtml", b"abcdefghij"),
        SpecEntry::stored("ch3.xhtml", b"ABCDEFGHIJ"),
    ]);
    let multi_b64 = base64::engine::general_purpose::STANDARD.encode(&multi_epub);
    let char_limited =
        op_epub_extract_chapters(&json!({"bytes_b64": multi_b64, "limit": 15})).unwrap();
    let chs = char_limited["chapters"].as_array().unwrap();
    assert_eq!(chs.len(), 2);
    assert_eq!(chs[0]["name"], "ch1.xhtml");
    assert_eq!(chs[0]["html"], "0123456789");
    assert_eq!(chs[1]["name"], "ch2.xhtml");
    assert_eq!(chs[1]["html"], "abcde");
    assert!(char_limited["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap_or("").contains("character limit")));

    // Cumulative byte budget across chapters stops cleanly after exhausting max_total_bytes
    let byte_limited = op_epub_extract_chapters(&json!({
        "bytes_b64": multi_b64,
        "limit": 100_000,
        "max_total_bytes": (container_xml.len() + opf_xml.len() + 12) as u64,
    }))
    .unwrap();
    let bchs = byte_limited["chapters"].as_array().unwrap();
    assert_eq!(bchs.len(), 1);
    assert_eq!(bchs[0]["name"], "ch1.xhtml");
    assert!(byte_limited["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap_or("").contains("byte budget")));
}

#[test]
fn test_odf_table_repetition_stops_at_budget_and_skips_trailing_empty_cells() {
    use crate::zip_util::test_zip::{build_zip, SpecEntry};
    use base64::Engine as _;

    // 1. Adversarial repetition bomb: 20 rows x 1000 row repeats x 256 col repeats x 200-char cell
    // would materialize ~1 GB of cloned Strings without budget-aware early exit.
    let big_cell = "X".repeat(200);
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
                         xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
                         xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:body><office:text><table:table table:name="Bomb">"#,
    );
    for _ in 0..20 {
        xml.push_str(&format!(
            r#"<table:table-row table:number-rows-repeated="1000"><table:table-cell table:number-columns-repeated="256"><text:p>{big_cell}</text:p></table:table-cell></table:table-row>"#
        ));
    }
    xml.push_str("</table:table></office:text></office:body></office:document-content>");

    let odt_bytes = build_zip(&[SpecEntry::deflated("content.xml", xml.as_bytes())]);
    let odt_b64 = base64::engine::general_purpose::STANDARD.encode(&odt_bytes);

    let res = op_open_document_text(&json!({
        "bytes_b64": odt_b64,
        "kind": ".ods",
        "limit": 1_500,
    }))
    .unwrap();
    assert!(res["text"].as_str().unwrap().chars().count() <= 1_500);
    assert!(res["warnings"].as_array().unwrap().iter().any(|w| w
        .as_str()
        .unwrap_or("")
        .contains("Text was truncated to 1,500")));

    // Also bounded when caller omits `limit` (uses max_xml_bytes cap).
    let res_unbounded_limit = op_open_document_text(&json!({
        "bytes_b64": odt_b64,
        "kind": ".ods",
        "max_xml_bytes": 16_384,
    }))
    .unwrap();
    assert!(res_unbounded_limit["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap_or("").contains("table expansion")));

    // 2. Trailing empty cells (LibreOffice Calc style) do not emit warnings or bloat,
    // while interior empty cells preserve column alignment.
    let sparse_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
                         xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
                         xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
  <office:body><office:text><table:table table:name="Sheet1">
    <table:table-row>
      <table:table-cell><text:p>A</text:p></table:table-cell>
      <table:table-cell table:number-columns-repeated="2"/>
      <table:table-cell><text:p>D</text:p></table:table-cell>
      <table:table-cell table:number-columns-repeated="16384"/>
    </table:table-row>
    <table:table-row table:number-rows-repeated="100000">
      <table:table-cell table:number-columns-repeated="16384"/>
    </table:table-row>
  </table:table></office:text></office:body>
</office:document-content>"#;
    let sparse_odt = build_zip(&[SpecEntry::deflated("content.xml", sparse_xml)]);
    let sparse_b64 = base64::engine::general_purpose::STANDARD.encode(&sparse_odt);
    let sparse_res = op_open_document_text(&json!({
        "bytes_b64": sparse_b64,
        "kind": ".ods",
        "limit": 10_000,
    }))
    .unwrap();
    let sparse_text = sparse_res["text"].as_str().unwrap();
    assert!(sparse_text.contains('A') && sparse_text.contains('D'));
    assert!(
        sparse_res["warnings"].as_array().unwrap().is_empty(),
        "unexpected warnings for trailing empty cells: {:?}",
        sparse_res["warnings"]
    );
}

#[test]
fn test_rtf_encodings_csv_html_pdf_scanned_and_finalize_doc_parser() {
    // RTF: ignorable destinations, negative \u, cp1252 hex, escaped braces, truncation warning
    let rtf =
        br"{\rtf1{\fonttbl{Arial}}{\*\ignoreme secret}Hi\tab\{a\}\~b \'80 \'81 \u-25000? trailing}";
    let rtf_full = extract_rtf_bytes(rtf, 100);
    assert_eq!(
        rtf_full["text"],
        "Hi\t{a} b \u{20AC} \u{FFFD} \u{9E58} trailing"
    );
    assert_eq!(rtf_full["warnings"], json!([]));
    let rtf_res = extract_rtf_bytes(rtf, 12);
    assert_eq!(rtf_res["text"].as_str().unwrap().chars().count(), 12);
    assert_eq!(
        rtf_res["warnings"][0],
        "Text was truncated to 12 characters"
    );

    // BOM multi-encoding decoding (UTF-16LE, UTF-32BE, Latin-1 fallback warning)
    let utf16le = [0xFFu8, 0xFE, b'A', 0x00, b'B', 0x00];
    let (dec16, w16) = decode_plaintext_bytes(&utf16le, 100);
    assert_eq!(dec16, "AB");
    assert!(w16.is_empty());

    let utf32be = [0x00u8, 0x00, 0xFE, 0xFF, 0x00, 0x00, 0x00, b'Z'];
    let (dec32, w32) = decode_plaintext_bytes(&utf32be, 100);
    assert_eq!(dec32, "Z");
    assert!(w32.is_empty());

    let invalid_utf8_gbk = [0x80u8, 0xFF, 0xFE];
    let (_, w_latin) = decode_plaintext_bytes(&invalid_utf8_gbk, 100);
    assert!(w_latin.iter().any(|w| w.contains("decoded as latin-1")));

    // CSV with RFC-4180 quotes, embedded newline, and blank-line multi-block split
    let csv = "Col1,Col2\n\"a,b\",\"c\"\"d\"\n\nK,V\n1,2\n";
    let csv_res = delimited_text_bytes(csv.as_bytes(), ".csv", 10_000);
    let csv_text = csv_res["text"].as_str().unwrap();
    assert!(csv_text.contains("## Table block 1"));
    assert!(csv_text.contains("## Table block 2"));
    assert!(csv_text.contains("a,b"));
    assert!(csv_text.contains("c\"d"));

    // Uninferrable delimiter produces explicit warning
    let single_col = delimited_text_bytes(b"onlyonecolumn\nanotherline\n", ".tsv", 10_000);
    assert!(single_col["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap().contains("parsed as tab")));

    // HTML entities, comments, hidden tags, and quoted '>' in attributes
    let html = r#"<!-- comment --><div data-x="a>b"><style>.x{color:red}</style><p>A &amp; B &#65; &#x42; &unknown;</p></div>"#;
    assert_eq!(html_fallback_text(html), "A & B A B &unknown;");

    // PDF scanned detector ignores [error] markers and scales threshold by page count
    let scanned =
        op_pdf_is_scanned(&json!({"text": "[OCR error: timeout] short", "pages": 3})).unwrap();
    assert_eq!(scanned["is_scanned"], true);
    assert_eq!(scanned["visible_len"], 5);
    let digital = op_pdf_is_scanned(&json!({"text": "a".repeat(200), "pages": 3})).unwrap();
    assert_eq!(digital["is_scanned"], false);

    // Finalize doc parser: pre_assets failure vs .pptx empty allowed -> post_assets pptx-visual-local
    let pre_err = op_finalize_doc_parser(&json!({
        "kind": ".docx",
        "text": "   ",
        "method": "text",
        "warnings": ["corrupt stream"],
        "stage": "pre_assets"
    }))
    .unwrap_err();
    assert_eq!(pre_err.message, "corrupt stream");

    let pre_pptx = op_finalize_doc_parser(&json!({
        "kind": ".pptx",
        "text": "",
        "method": "pptx",
        "stage": "pre_assets"
    }))
    .unwrap();
    assert_eq!(pre_pptx["extract_assets"], true);

    let post_visual = op_finalize_doc_parser(&json!({
        "kind": ".pptx",
        "text": "",
        "method": "pptx",
        "stage": "post_assets",
        "has_assets": true,
        "total_pages": 4,
        "visual_warnings": ["slide 2 low res"]
    }))
    .unwrap();
    assert_eq!(post_visual["method"], "pptx-visual-local");
    assert_eq!(post_visual["pages"], 4);
    assert_eq!(post_visual["warnings"], json!(["slide 2 low res"]));

    let post_empty = op_finalize_doc_parser(&json!({
        "kind": ".pptx",
        "text": "",
        "method": "pptx",
        "stage": "post_assets",
        "has_assets": false
    }))
    .unwrap_err();
    assert_eq!(
        post_empty.message,
        "No searchable text or visuals could be extracted"
    );
}

#[cfg(unix)]
#[test]
fn test_op_delimited_text_and_op_extract_rtf_read_bounded_with_limit() {
    use std::io::Write;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    struct DirGuard(std::path::PathBuf);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let dir = DirGuard(
        std::env::temp_dir().join(format!("tofu-ingest-bounded-{}", uuid::Uuid::new_v4())),
    );
    std::fs::create_dir_all(&dir.0).unwrap();

    let write_large = |name: &str, prefix: &[u8], fill_byte: u8, total_fill: usize| {
        let path = dir.0.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(prefix).unwrap();
        let chunk = vec![fill_byte; 4096];
        let mut left = total_fill;
        while left > 0 {
            let n = left.min(chunk.len());
            f.write_all(&chunk[..n]).unwrap();
            left -= n;
        }
        path
    };

    let total_fill = 4 * 1024 * 1024usize;

    let csv_path = write_large("sample.csv", b"a,b\n1,2\n3,4\n", b'x', total_fill);
    let csv_res = op_delimited_text(&json!({
        "path": csv_path.to_str().unwrap(),
        "kind": ".csv",
        "limit": 20
    }))
    .unwrap();
    assert!(csv_res["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap_or("").contains("Text truncated")));

    let rtf_path = write_large(
        "sample.rtf",
        br"{\rtf1{\fonttbl{Arial}}Hello world ",
        b'a',
        total_fill,
    );
    let rtf_res = op_extract_rtf(&json!({
        "path": rtf_path.to_str().unwrap(),
        "limit": 11
    }))
    .unwrap();
    assert_eq!(rtf_res["text"], "Hello world");
    assert_eq!(
        rtf_res["warnings"],
        json!(["Text was truncated to 11 characters"])
    );

    let fifo = dir.0.join("stream");
    let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(status.success(), "mkfifo failed");

    let assert_rejects_fifo = |label: &str, f: fn(&Value) -> StudioResult<Value>, body: Value| {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f(&body));
        });
        let err = rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| panic!("{label} blocked opening writerless FIFO"))
            .expect_err("FIFO payload path must be rejected");
        let _ = handle.join();
        assert_eq!(err.error_type, "OSError", "{label}");
        assert!(
            err.message.contains("not a regular file"),
            "{label}: {}",
            err.message
        );
    };

    assert_rejects_fifo(
        "op_delimited_text",
        op_delimited_text,
        json!({"path": fifo.to_str().unwrap(), "kind": ".csv", "limit": 20}),
    );
    assert_rejects_fifo(
        "op_extract_rtf",
        op_extract_rtf,
        json!({"path": fifo.to_str().unwrap(), "limit": 11}),
    );
}

#[test]
fn test_bounded_delimited_and_rtf_reader_edge_cases() {
    struct CountingReader {
        data: Vec<u8>,
        pos: usize,
        max_chunk: usize,
        bytes_read: usize,
    }
    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let n = buf
                .len()
                .min(self.max_chunk)
                .min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            self.bytes_read += n;
            Ok(n)
        }
    }

    let mut utf8_csv = b"a,".to_vec();
    for _ in 0..40 {
        utf8_csv.extend_from_slice("七".as_bytes());
    }
    let mut r = CountingReader {
        data: utf8_csv,
        pos: 0,
        max_chunk: 4096,
        bytes_read: 0,
    };
    let raw = read_bounded_delimited(&mut r, 10).unwrap();
    assert_eq!(r.bytes_read, 53);
    let (decoded, warnings) = decode_plaintext_bytes(&raw, 10);
    assert_eq!(decoded, format!("a,{}", "七".repeat(8)));
    assert!(
        !warnings.iter().any(|w| w.contains("latin-1")),
        "{warnings:?}"
    );
    assert!(warnings.iter().any(|w| w.contains("Text truncated")));

    let mut utf16 = vec![0xFFu8, 0xFE, b'A', 0x00, b',', 0x00];
    for _ in 0..40 {
        utf16.extend_from_slice(&[0x3D, 0xD8, 0x00, 0xDE]);
    }
    let mut r16 = CountingReader {
        data: utf16,
        pos: 0,
        max_chunk: 4096,
        bytes_read: 0,
    };
    let raw16 = read_bounded_delimited(&mut r16, 10).unwrap();
    assert_eq!(r16.bytes_read, 53);
    let (dec16, w16) = decode_plaintext_bytes(&raw16, 10);
    assert_eq!(dec16, format!("A,{}", "😀".repeat(8)));
    assert!(!w16.iter().any(|w| w.contains("latin-1")), "{w16:?}");

    let rtf = br"{\rtf1  \par\par\par {\fonttbl{Arial}}a\par\par\par\par b   \u19971?  }";
    let expected_full = extract_rtf_bytes(rtf, 100);
    let mut rr = CountingReader {
        data: rtf.to_vec(),
        pos: 0,
        max_chunk: 1,
        bytes_read: 0,
    };
    assert_eq!(extract_rtf_reader(&mut rr, 100).unwrap(), expected_full);
    assert_eq!(expected_full["text"], "a\n\nb   七");
    assert_eq!(expected_full["warnings"], json!([]));

    let rtf_ws = br"{\rtf1 Hello          \par\par\par}";
    let mut rws = CountingReader {
        data: rtf_ws.to_vec(),
        pos: 0,
        max_chunk: 3,
        bytes_read: 0,
    };
    let ws_res = extract_rtf_reader(&mut rws, 5).unwrap();
    assert_eq!(ws_res["text"], "Hello");
    assert_eq!(ws_res["warnings"], json!([]));

    assert_eq!(extract_rtf_bytes(br"{\rtf1   }", 0)["warnings"], json!([]));
    assert_eq!(
        extract_rtf_bytes(br"{\rtf1  x}", 0)["warnings"],
        json!(["Text was truncated to 0 characters"])
    );

    let mut big_rtf = br"{\rtf1 Hello world ".to_vec();
    big_rtf.resize(128 * 1024, b'z');
    let mut rbig = CountingReader {
        data: big_rtf,
        pos: 0,
        max_chunk: 4096,
        bytes_read: 0,
    };
    let big_res = extract_rtf_reader(&mut rbig, 5).unwrap();
    assert_eq!(rbig.bytes_read, 4096);
    assert_eq!(big_res["text"], "Hello");
    assert_eq!(
        big_res["warnings"],
        json!(["Text was truncated to 5 characters"])
    );
}
