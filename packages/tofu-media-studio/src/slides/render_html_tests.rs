use super::*;
use crate::slides::html_sanitize::{sanitize_css_color, sanitize_css_media_url, sanitize_href_url};

#[test]
fn preview_preserves_blank_paragraphs() {
    assert_eq!(rich_html("A\n\nB", &Value::Null), "<p>A</p><p></p><p>B</p>");
    assert_eq!(
        rich_html("\r\nA & B\r\n  \r\n\r\n", &Value::Null),
        "<p></p><p>A &amp; B</p><p>  </p><p></p><p></p>"
    );
    let rich = "<ul><li>One<br/>continued</li><li>Two</li></ul>\n<p></p><p>• Three</p>";
    assert_eq!(rich_html(rich, &Value::Null), rich);

    let page = json!({"elements": [
        {"elementId": "box", "elementType": "text", "bounds": [0, 0, 200, 40],
         "content": {"text": "A\n\nB", "fontSize": 20, "fit": "shrink"}},
        {"elementId": "grid", "elementType": "table", "bounds": [0, 80, 200, 80],
         "rows": [[{"text": "<p>A</p><p></p><p>B</p>"}]]}
    ]});
    let rendered = render_page_html(320, 200, "", &Value::Null, &page, &HashMap::new(), "", "");
    let html = rendered["html"].as_str().unwrap();
    assert!(html.contains("min-block-size:1lh"));
    assert_eq!(html.matches("<p>A</p><p></p><p>B</p>").count(), 2);
}

#[test]
fn rich_html_escapes_plain_text_xss_and_resolves_theme_tokens() {
    let theme = json!({"colors": {"accent": "#C0652B"}});

    // Plain text with script payload has no allowed rich markup -> escaped safely.
    let escaped = rich_html("<script>alert(\"xss\")</script>\nLine & 2", &theme);
    assert_eq!(
        escaped,
        "<p>&lt;script&gt;alert(&quot;xss&quot;)&lt;/script&gt;</p><p>Line &amp; 2</p>"
    );

    // Rich markup preserves allowed tags and resolves $accent token inline.
    let rich = rich_html(
        "<p>Gain <span style=\"color:$accent\">+12%</span></p>",
        &theme,
    );
    assert_eq!(
        rich,
        "<p>Gain <span style=\"color:#C0652B\">+12%</span></p>"
    );
}

#[test]
fn rich_html_strips_stored_xss_event_handlers_and_javascript_urls() {
    let theme = json!({"colors": {"accent": "#C0652B"}});

    // Stored XSS smuggled alongside an allowed tag (<p> / <b> / <br/>).
    let payload = "<p onclick=\"alert(1)\">Hello <b>world</b><script>alert('xss')</script><img src=x onerror=alert(2)><a href=\"javascript:alert(3)\" onmouseover=\"evil()\">link</a><span class=\"hi 'bad'\" style=\"color:$accent;background:url(javascript:alert(4));font-weight:bold\">ok</span><code>x &lt; y</code></p>";
    let clean = rich_html(payload, &theme);
    assert!(!clean.contains("<script"), "{clean}");
    assert!(!clean.contains("alert("), "{clean}");
    assert!(!clean.contains("onerror"), "{clean}");
    assert!(!clean.contains("onclick"), "{clean}");
    assert!(!clean.contains("onmouseover"), "{clean}");
    assert!(!clean.contains("javascript:"), "{clean}");
    assert!(!clean.contains("<img"), "{clean}");
    assert_eq!(
        clean,
        "<p>Hello <b>world</b><a>link</a><span class=\"hi\" style=\"color:#C0652B;font-weight:bold\">ok</span><code>x &lt; y</code></p>"
    );

    // Safe https / mailto / relative hrefs survive; data: / vbscript: hrefs are stripped.
    assert_eq!(
        rich_html(
            "<p><a href=\"https://example.test/a?b=1&c=2\">ok</a> <a href=\"data:text/html,<script>1</script>\">bad</a></p>",
            &theme
        ),
        "<p><a href=\"https://example.test/a?b=1&amp;c=2\">ok</a> <a>bad</a></p>"
    );
    assert_eq!(sanitize_href_url("vbscript:msgbox(1)"), None);
    assert_eq!(sanitize_href_url("  JaVaScRiPt:alert(1)"), None);
    assert_eq!(
        sanitize_href_url("https://example.test/doc"),
        Some("https://example.test/doc".to_string())
    );
    assert_eq!(sanitize_href_url("#sec-1"), Some("#sec-1".to_string()));
    assert_eq!(
        sanitize_href_url("slides/02.html"),
        Some("slides/02.html".to_string())
    );

    // Unclosed tags are balanced cleanly and stray `<` in rich mode is escaped.
    assert_eq!(
        rich_html("<p>3 < 5 and <strong>bold", &theme),
        "<p>3 &lt; 5 and <strong>bold</strong></p>"
    );
}

#[test]
fn css_color_and_media_url_reject_css_and_scheme_injection() {
    assert_eq!(
        sanitize_css_color("red; background:url(javascript:alert(1))", "#000000"),
        "#000000"
    );
    assert_eq!(
        sanitize_css_color("#fff\" onload=\"alert(1)", "transparent"),
        "transparent"
    );
    assert_eq!(sanitize_css_color("#16283C", "#000000"), "#16283C");
    assert_eq!(
        sanitize_css_color("rgba(10, 20, 30, 0.5)", "#000000"),
        "rgba(10, 20, 30, 0.5)"
    );

    assert!(sanitize_css_media_url("javascript:alert(1)").is_err());
    assert!(sanitize_css_media_url("data:text/html;base64,PHNjcmlwdD4=").is_err());
    assert!(sanitize_css_media_url("data:image/svg+xml,<svg onload=alert(1)>").is_err());
    assert!(sanitize_css_media_url("data:image/png;base64,iVBORw0KGgo=").is_ok());

    // Quotes/parens in remote URLs are percent-encoded so they cannot break out of CSS url("...").
    let encoded =
        sanitize_css_media_url("https://example.test/img\"');background:red;.png").unwrap();
    assert!(!encoded.contains('"'), "{encoded}");
    assert!(!encoded.contains('\''), "{encoded}");
    assert!(!encoded.contains(')'), "{encoded}");

    // End-to-end fill_css / shadow_css reject injected CSS values.
    let theme = json!({"colors": {"bad": "#111; } </style><script>alert(1)</script>"}});
    let fill = fill_css(&json!({"type": "solid", "color": "$bad"}), &theme, "").unwrap();
    assert_eq!(fill, "transparent");
    let bad_img = fill_css(
        &json!({"type": "image", "src": "data:text/html,<script>alert(1)</script>"}),
        &theme,
        "",
    );
    assert!(bad_img.is_err());
}

#[test]
fn css_hygiene_rejects_injected_font_names_and_formats_gradients_cleanly() {
    let font_map = HashMap::from([("Inter".to_string(), "InterDisplay".to_string())]);
    assert_eq!(lookup_canonical_font("Inter", &font_map), "InterDisplay");
    // CSS injection attempt falls back to MiSans.
    assert_eq!(
        lookup_canonical_font("Arial'; background:url(evil)", &font_map),
        "MiSans"
    );

    let theme = json!({"colors": {"primary": "#16283C", "accent": "#C0652B80"}});
    let grad = gradient_css(
        &json!({
            "gradientType": "linear",
            "angle": 45,
            "stops": [
                {"color": "$primary", "position": 0.0},
                {"color": "$accent", "position": 1.0}
            ]
        }),
        &theme,
    );
    assert_eq!(
        grad,
        "linear-gradient(135.0deg, #16283C 0.0%, rgba(192,101,43,0.502) 100.0%)"
    );

    let radial = gradient_css(
        &json!({"gradientType": "radial", "stops": [{"color": "#000000", "position": 0.5}]}),
        &theme,
    );
    assert_eq!(radial, "radial-gradient(circle, #000000 50.0%)");
}

#[test]
fn collect_raw_families_and_render_page_html_handle_elements_and_refuse_media_escape() {
    let deck = json!({
        "theme": {
            "colors": {"bg": "#FFFFFF", "ink": "#111111"},
            "textStyles": {
                "title": {"fontFamily": "Source Han Sans"},
                "evil": {"fontFamily": "Bad\"; } body { display:none"}
            }
        },
        "pages": [{
            "elements": [
                {
                    "elementId": "t1",
                    "elementType": "text",
                    "bounds": [40, 40, 500, 80],
                    "content": {
                        "text": "<p><span style=\"font-family:'JetBrains Mono'\">x</span></p>",
                        "fontFamily": {"ea": "Noto Sans SC", "latin": "Inter"}
                    }
                }
            ]
        }]
    });
    let families = collect_raw_families(&deck);
    assert_eq!(
        families,
        vec![
            "JetBrains Mono",
            "MiSans",
            "Noto Sans SC",
            "Source Han Sans"
        ]
    );

    let page = json!({
        "background": {"type": "solid", "color": "$bg"},
        "elements": [
            {
                "elementId": "txt\"<x>",
                "elementType": "text",
                "bounds": [40, 40, 400, 60],
                "content": {"text": "Safe <img src=x onerror=alert(1)>"}
            },
            {
                "elementId": "bad-img",
                "elementType": "image",
                "bounds": [40, 120, 200, 200],
                "src": "../../etc/passwd"
            }
        ]
    });
    let deck_root = std::env::temp_dir().to_string_lossy().to_string();
    let rendered = render_page_html(
        1280,
        720,
        &deck_root,
        &deck["theme"],
        &page,
        &HashMap::new(),
        "MiSans",
        "",
    );
    let html = rendered["html"].as_str().expect("html");
    assert!(
        html.contains("data-element-id=\"txt&quot;&lt;x&gt;\""),
        "{html}"
    );
    assert!(
        html.contains("&lt;img src=x onerror=alert(1)&gt;"),
        "{html}"
    );
    assert!(!html.contains("<img src=x onerror=alert(1)>"), "{html}");
    let warnings = rendered["warnings"].as_array().expect("warnings");
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("escapes the deck directory"),
        "{warnings:?}"
    );
}
