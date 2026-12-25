use super::*;

#[test]
fn decodes_gbk_and_meta_charsets() {
    let gbk_bytes: &[u8] = &[0xd6, 0xd0, 0xce, 0xc4]; // "中文" in GBK
    let (decoded, enc) = decode_html_bytes(gbk_bytes, None);
    assert_eq!(decoded, "中文");
    assert!(enc.contains("gb"));
}

#[test]
fn extracts_publish_date_from_meta_jsonld_and_time() {
    let html_meta = r#"<html><head><meta property="article:published_time" content="2024-06-15T12:30:00Z"></head></html>"#;
    assert_eq!(extract_html_publish_date(html_meta), "2024-06-15");

    let html_ld = r#"<html><head><script type="application/ld+json">{"datePublished":"2025-03-01"}</script></head></html>"#;
    assert_eq!(extract_html_publish_date(html_ld), "2025-03-01");

    let html_time = r#"<html><body><time datetime="2023-11-20">Nov 20, 2023</time></body></html>"#;
    assert_eq!(extract_html_publish_date(html_time), "2023-11-20");
}

#[test]
fn readability_preserves_headings_tables_code_and_strips_nav() {
    let html = r#"<html><head><title>Rust Async Guide</title></head><body>
            <nav><a href="/home">Home</a><a href="/login">Sign in</a></nav>
            <main>
                <h1>Async Rust Overview</h1>
                <p>Tokio provides a multi-threaded runtime for asynchronous Rust programs with structured concurrency.</p>
                <pre><code>async fn run() {
    println!("hello");
}</code></pre>
                <table><tr><th>Crate</th><th>Role</th></tr><tr><td>tokio</td><td>runtime</td></tr></table>
            </main>
            <div class="cookie-banner">Accept cookies</div>
        </body></html>"#;
    let doc = extract_readable_document(html, "https://docs.example.test/async", None, true);
    let text = doc.text.unwrap();
    assert!(text.contains("# Async Rust Overview"));
    assert!(text.contains("async fn run()"));
    assert!(text.contains("| tokio | runtime |"));
    assert!(!text.contains("Accept cookies"));
    assert_eq!(doc.metadata.title, "Rust Async Guide");
    assert!(doc.quality.word_count >= 10);
}

#[test]
fn readability_keeps_merged_cells_in_their_original_row_groups() {
    let html = r#"<main><h1>震度階級</h1>
            <table>
            <thead><tr><th colspan="3">Observation</th></tr></thead>
            <tbody><tr><th>６強</th><td rowspan="2">立っていられない &amp; &lt; Caution</td><td>室内</td></tr>
            <tr><th>７</th><td>家具が移動する</td></tr></tbody>
            </table></main>"#;
    let doc = extract_readable_document(html, "https://jma.example.test/table", None, false);
    let text = doc.text.unwrap();
    assert!(
        text.contains("<th colspan=\"3\">Observation</th>"),
        "{text}"
    );
    assert!(
        text.contains("<td rowspan=\"2\">立っていられない &amp; &lt; Caution</td>"),
        "{text}"
    );
    assert!(
        text.contains("<tr><th>７</th><td>家具が移動する</td></tr>"),
        "{text}"
    );
}

#[test]
fn parses_bing_ddg_and_brave_serps() {
    let bing = r#"<html><body><ol><li class="b_algo"><h2><a href="https://www.bing.com/ck/a?u=a1aHR0cHM6Ly90b2tpby5ycy8">Tokio Runtime</a></h2><p>Async runtime for Rust</p></li></ol></body></html>"#;
    let b_rows = parse_bing_html(bing, 5, "Bing");
    assert_eq!(b_rows.len(), 1);
    assert_eq!(b_rows[0].url, "https://tokio.rs/");
    assert_eq!(b_rows[0].title, "Tokio Runtime");

    let ddg = r#"<html><body><div class="result"><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F">Rust Lang</a><div class="result__snippet">Systems language</div></div></body></html>"#;
    let d_rows = parse_ddg_html(ddg, Some(5), "DuckDuckGo");
    assert_eq!(d_rows.len(), 1);
    assert_eq!(d_rows[0].url, "https://rust-lang.org/");

    let brave = r#"<html><body><div data-pos="0"><a href="https://serde.rs/"><span class="title">Serde</span></a><div class="snippet-content">2 days ago - Fast Rust serialization</div></div></body></html>"#;
    let br_rows = parse_brave_html(brave, 5);
    assert_eq!(br_rows.len(), 1);
    assert_eq!(br_rows[0].url, "https://serde.rs/");
    assert_eq!(br_rows[0].snippet, "Fast Rust serialization");
}

#[test]
fn yahoo_japan_uses_only_the_organic_web_list() {
    let html = r#"<a href="https://unrelated.example/">Navigation</a>
            <div id="web"><h2>ウェブ</h2><ol>
            <li><a href="javascript:alert(1)">Bad result</a></li>
            <li><a href="https://www.jma.go.jp/jma/kishou/know/shindo/kaisetsu.html" ping="/tracking"><b>気象庁震度階級関連解説表</b></a>
                <div>地震動について</div><em>Display URL</em></li>
            </ol></div>"#;
    let rows = parse_yahoo_japan_html(html, 1).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].title, "気象庁震度階級関連解説表");
    assert_eq!(rows[0].snippet, "地震動について");
    assert!(rows[0].url.ends_with("/shindo/kaisetsu.html"));
    assert_eq!(
        parse_yahoo_japan_html("<h1>Verify you are human</h1>", 5).unwrap_err(),
        "Yahoo Japan response lacks the web results section"
    );
}

#[test]
fn restores_react_fizz_streams_and_selects_fragments() {
    let html = r#"<html><body><!--$?--><template id="B:0"></template><p>Loading...</p><!--/$--><div hidden id="S:0"><p>Loaded Content Here</p></div><script>$RC("B:0","S:0")</script></body></html>"#;
    let restored = restore_completed_streams(html);
    assert!(restored.contains("Loaded Content Here"));
    assert!(!restored.contains("Loading..."));

    let frag_html = r#"<html><body><main><h2 id="install">Install</h2><p>Run cargo build.</p><h2 id="usage">Usage</h2><p>Run CLI.</p></main></body></html>"#;
    let (scoped, _) = select_fragment_from_html(frag_html, "install");
    let scoped = scoped.unwrap();
    assert!(scoped.contains("Run cargo build."));
    assert!(!scoped.contains("Run CLI."));
}

#[test]
fn deeply_nested_html_does_not_stack_overflow_in_readability_or_serialization() {
    const DEPTH: usize = 6_000;

    // 1. 6,000 nested <div> + nested inline <span> + nested <ul><li><pre>
    let mut div_html = String::with_capacity(DEPTH * 11 + 512);
    div_html.push_str("<html><head><title>Deep Page</title></head><body>");
    for _ in 0..DEPTH {
        div_html.push_str("<div>");
    }
    div_html.push_str(
        "<h1>Deep Heading</h1><p>This deeply nested article body must survive iterative extraction without stack overflow and without truncation.</p>\
         <ul><li><pre>let x = 42;</pre></li><li>Second item with <a href=\"/ref\">link text</a></li></ul>",
    );
    for _ in 0..DEPTH {
        div_html.push_str("</div>");
    }
    div_html.push_str("</body></html>");

    // 2. 6,000 nested inline <span> tags inside a paragraph
    let mut inline_html = String::with_capacity(DEPTH * 13 + 256);
    inline_html.push_str("<html><body><main><p>");
    for _ in 0..DEPTH {
        inline_html.push_str("<span>");
    }
    inline_html
        .push_str("<strong>Deep inline content preserved intact without stack overflow.</strong>");
    for _ in 0..DEPTH {
        inline_html.push_str("</span>");
    }
    inline_html.push_str("</p></main></body></html>");

    // 3. 6,000 nested <div> inside a React/Fizz stream (exercises iterative serialize_node)
    let mut stream_html = String::with_capacity(DEPTH * 11 + 512);
    stream_html.push_str(
        "<html><body><!--$?--><template id=\"B:0\"></template><p>Loading...</p><!--/$--><div hidden id=\"S:0\">",
    );
    for _ in 0..DEPTH {
        stream_html.push_str("<div>");
    }
    stream_html.push_str("<p>Restored deep stream payload.</p>");
    for _ in 0..DEPTH {
        stream_html.push_str("</div>");
    }
    stream_html.push_str("</div><script>$RC(\"B:0\",\"S:0\")</script></body></html>");

    // Run on a bounded 2 MiB thread stack (same size as Tokio worker threads)
    let handle = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            let doc =
                extract_readable_document(&div_html, "https://docs.example.test/deep", None, true);
            let text = doc.text.expect("deep <div> document must extract");
            assert!(text.contains("# Deep Heading"), "{text}");
            assert!(text.contains("must survive iterative extraction"), "{text}");
            assert!(text.contains("let x = 42;"), "{text}");
            assert!(
                text.contains("[link text](https://docs.example.test/ref)"),
                "{text}"
            );

            let inline_md =
                extract_readability_markdown(&inline_html, "https://docs.example.test/inline")
                    .expect("deep inline document must extract");
            assert!(
                inline_md
                    .contains("**Deep inline content preserved intact without stack overflow.**"),
                "{inline_md}"
            );

            let restored = restore_completed_streams(&stream_html);
            assert!(restored.contains("Restored deep stream payload."));
            assert!(!restored.contains("Loading..."));
        })
        .expect("spawn bounded-stack worker");
    handle
        .join()
        .expect("deep HTML must never stack-overflow readability or serialize_node");
}
