#![deny(warnings)]

use std::collections::BTreeSet;
use std::time::Duration;

use tofu_search_native::{
    authority::{brand_tokens, classify_authority, host_brand_labels},
    bm25::bm25_scores,
    citations::{extract_citations_from_text, extract_identifiers, parse_bibtex, strip_doi},
    core::{dispatch_op, is_async_op},
    html::entities::{bs4_entity, bs4_numeric_reference, html_unescape, parse_reference_number},
    json_lite::{self, JsonValue},
    providers_api::{build_provider_request, parse_provider_response, SUPPORTED_PROVIDERS},
    public_job_boards::ashby_feed_url,
    pyre,
    pyurl::{self, ValueError},
    safety::{
        blocked_url, host_is_allowlisted, ip_str_is_blocked, is_teredo_str, same_blocklist_entry,
        url_is_blocked, valid_blocklist_entry, DomainCircuitBreaker,
    },
    urlkey::canonical_url_key,
};

#[test]
fn json_lite_roundtrip_duplicate_keys_surrogates_and_depth_limits() {
    // Duplicate keys: last key wins (Python json.loads parity).
    let dup = json_lite::parse(r#"{"k": 1, "k": 2, "f": 3.5}"#).unwrap();
    assert_eq!(dup.get_i64("k"), Some(2));
    assert_eq!(dup.get_f64("k"), Some(2.0));
    assert_eq!(dup.get_i64("f"), Some(3));
    assert_eq!(dup.get_f64("f"), Some(3.5));

    // Non-finite floats serialize to JSON null and return None from numeric accessors.
    assert_eq!(JsonValue::Float(f64::NAN).to_json_string(), "null");
    assert_eq!(JsonValue::Float(f64::INFINITY).to_json_string(), "null");
    assert_eq!(JsonValue::Float(f64::NAN).as_f64(), None);
    assert_eq!(JsonValue::Float(f64::NEG_INFINITY).as_i64(), None);

    // Lone high surrogate decodes to replacement char; valid pair decodes scalar value.
    let lone = json_lite::parse(r#""\ud83d""#).unwrap();
    assert_eq!(lone.as_str(), Some("\u{FFFD}"));
    let pair = json_lite::parse(r#""\ud83e\udd80""#).unwrap();
    assert_eq!(pair.as_str(), Some("🦀"));

    // Control byte escaping round-trips cleanly.
    let ctrl = JsonValue::Str("a\x01\x08\x0c\n\r\t\"\\b".into());
    let encoded = ctrl.to_json_string();
    assert_eq!(json_lite::parse(&encoded).unwrap(), ctrl);

    // Exact recursion depth boundary (MAX_DEPTH = 128):
    // 129 empty nested arrays close on `]` before calling parse_value(129),
    // while a value at depth 129 or 130 nested arrays hits the depth guard.
    let ok_129_empty = "[".repeat(129) + &"]".repeat(129);
    assert!(json_lite::parse(&ok_129_empty).is_ok());
    let err_129_val = "[".repeat(129) + "1" + &"]".repeat(129);
    assert_eq!(
        json_lite::parse(&err_129_val).unwrap_err(),
        "JSON nesting depth exceeded"
    );
    let err_130 = "[".repeat(130) + &"]".repeat(130);
    assert_eq!(
        json_lite::parse(&err_130).unwrap_err(),
        "JSON nesting depth exceeded"
    );

    // Unescaped ASCII control bytes, empty input, and bad exponents rejected.
    assert!(json_lite::parse("").is_err());
    assert!(json_lite::parse("\"line\nbreak\"").is_err());
    assert!(json_lite::parse("1e+").is_err());
    assert!(json_lite::parse(r#"{"a": 1,}"#).is_err());
}

#[test]
fn urlkey_pyurl_and_authority_canonicalization_boundaries() {
    // Tracking params stripped case-insensitively; non-tracking params sorted; default ports dropped.
    assert_eq!(
        canonical_url_key(
            "HTTP://Example.COM.:80/docs/%7Eme/page/?UTM_MEDIUM=email&fbclid=1&_hsenc=2&z=1&a=&a=0#sec"
        ),
        "example.com/docs/~me/page?a=&a=0&z=1"
    );
    // Non-default port kept (http:443 and https:80 are non-default for their respective schemes).
    assert_eq!(
        canonical_url_key("http://example.com:443/"),
        "example.com:443/"
    );
    assert_eq!(
        canonical_url_key("https://example.com:80/"),
        "example.com:80/"
    );
    // Reserved percent-escape uppercased; unreserved decoded.
    assert_eq!(
        canonical_url_key("https://example.com/%61%2f%3f"),
        "example.com/a%2F%3F"
    );

    // pyurl query round-trip and validation errors
    let pairs = vec![
        ("q".into(), "rust async/await".into()),
        ("empty".into(), String::new()),
    ];
    let qs = pyurl::urlencode(&pairs);
    assert_eq!(qs, "q=rust+async%2Fawait&empty=");
    assert_eq!(pyurl::parse_qsl_keep_blank(&qs), pairs);
    assert_eq!(pyurl::port("example.com:65535"), Ok(Some(65535)));
    assert_eq!(pyurl::port("example.com:65536"), Err(ValueError));
    assert_eq!(pyurl::urlsplit("http://[::1]:80/a", "").unwrap().path, "/a");

    // authority classification & DNS label boundary checks
    assert_eq!(
        brand_tokens("Rust-Lang 2026 a ab"),
        BTreeSet::from(["2026".to_owned(), "lang".to_owned(), "rust".to_owned()])
    );
    // Compound ccSLD (co.uk) extracts registrable brand and detects aggregator words on it.
    assert_eq!(
        classify_authority("https://best-pricing.co.uk/plans", ""),
        Some("aggregator_hint")
    );
    // query_match takes precedence over reference_host when brand matches query.
    assert_eq!(
        classify_authority("https://docs.python.org/3/", "python asyncio"),
        Some("query_match")
    );
    assert_eq!(
        classify_authority("https://learn.example.com/guide", "unrelated"),
        Some("reference_host")
    );
    // Label > 63 bytes or leading/trailing hyphen rejected -> neutral & empty brand labels.
    let label_63 = "a".repeat(63);
    let label_64 = "a".repeat(64);
    assert_eq!(
        host_brand_labels(&format!("https://{label_63}.com/")),
        Some(BTreeSet::from([label_63]))
    );
    assert_eq!(
        host_brand_labels(&format!("https://{label_64}.com/")),
        Some(BTreeSet::new())
    );
    assert_eq!(
        classify_authority("https://-bad.example.com/", "bad"),
        Some("neutral")
    );
    assert_eq!(
        classify_authority("https://bad-.example.com/", "bad"),
        Some("neutral")
    );
    // Non-ASCII host defers (returns None).
    assert_eq!(host_brand_labels("https://例え.jp/"), None);
}

#[test]
fn bm25_lexical_and_html_entities_characterization() {
    // Empty inputs return zero vectors of matching length without NaN.
    assert_eq!(bm25_scores(&[], &["doc".to_owned()]), vec![0.0]);
    assert!(bm25_scores(&["rust".to_owned()], &[]).is_empty());

    // Length normalization: shorter doc matching same term beats padded doc.
    let terms = vec!["sqlite".to_owned()];
    let docs = vec![
        "sqlite wal".to_owned(),
        "sqlite wal ".to_owned() + &"padding ".repeat(40),
        "unrelated postgres".to_owned(),
    ];
    let scores = bm25_scores(&terms, &docs);
    assert!(scores[0] > scores[1]);
    assert!(scores[1] > 0.0);
    assert_eq!(scores[2], 0.0);

    // Rarer term contributes higher IDF than universal term.
    let idf_terms = vec!["common".to_owned(), "rare".to_owned()];
    let idf_docs = vec![
        "common rare".to_owned(),
        "common other".to_owned(),
        "common third".to_owned(),
    ];
    let idf_scores = bm25_scores(&idf_terms, &idf_docs);
    assert!(idf_scores[0] > idf_scores[1]);
    assert!((idf_scores[1] - idf_scores[2]).abs() < 1e-12);

    // HTML entity & numeric reference boundaries
    assert_eq!(parse_reference_number("999999999999999", 10), 0x11_0000);
    assert_eq!(parse_reference_number("10FFFF", 16), 0x10_FFFF);
    assert_eq!(bs4_numeric_reference(0), "\u{FFFD}");
    assert_eq!(bs4_numeric_reference(0xD800), "\u{FFFD}");
    assert_eq!(bs4_numeric_reference(0x11_0000), "\u{FFFD}");
    assert_eq!(bs4_numeric_reference(0x80), "€");
    assert_eq!(bs4_entity("copy"), "©");
    assert_eq!(bs4_entity("unknown_ent"), "&unknown_ent");
    assert_eq!(
        html_unescape("plain text no entities"),
        "plain text no entities"
    );
    assert_eq!(
        html_unescape("&#x1F980;&lt;tag&gt;&#x110000;&unknown;"),
        "🦀<tag>\u{FFFD}&unknown;"
    );
}

#[test]
fn safety_ssrf_ip_ranges_blocklist_allowlist_and_circuit_breaker() {
    // IPv4 private/loopback/CGNAT/metadata/test-net/multicast/reserved must be blocked.
    for blocked in [
        "0.0.0.0",
        "10.0.0.1",
        "100.64.0.1",
        "100.127.255.254",
        "127.0.0.1",
        "169.254.169.254",
        "172.16.0.1",
        "172.31.255.254",
        "192.0.0.1",
        "192.0.2.1",
        "192.168.1.1",
        "198.18.0.1",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.1",
        "240.0.0.1",
        "255.255.255.255",
        "::",
        "::1",
        "fc00::1",
        "fd12::1",
        "fe80::1",
        "ff02::1",
        "2001:db8::1",
        "2001::1",
        "[::ffff:127.0.0.1]",
        "::ffff:10.0.0.1",
        "",
        "not-an-ip",
        "127.0.0.1%eth0",
        "0177.0.0.1",
    ] {
        assert!(
            ip_str_is_blocked(blocked),
            "expected SSRF block for {blocked}"
        );
    }

    // Global unicast addresses (and documented RFC exceptions) are not blocked.
    for allowed in [
        "1.1.1.1",
        "8.8.8.8",
        "100.63.255.255",
        "172.32.0.1",
        "192.0.0.9",
        "192.0.0.10",
        "2606:4700:4700::1111",
        "::ffff:8.8.8.8",
    ] {
        assert!(
            !ip_str_is_blocked(allowed),
            "expected global IP allowance for {allowed}"
        );
    }

    assert!(is_teredo_str("[2001:0000:4136:e378:8000:63bf:3fff:fdd2]"));
    assert!(!is_teredo_str("2001:db8::1"));
    assert!(!is_teredo_str("127.0.0.1"));

    // Allowlist dot-boundary prevents suffix-spoofing.
    let allow = ["internal.corp", ".svc.local."];
    assert!(host_is_allowlisted("internal.corp", &allow));
    assert!(host_is_allowlisted("API.INTERNAL.CORP.", &allow));
    assert!(host_is_allowlisted("db.svc.local", &allow));
    assert!(!host_is_allowlisted("evilinternal.corp", &allow));
    assert!(!host_is_allowlisted("", &allow));

    // Blocklist entry validation, equivalence, and URL matching.
    assert!(valid_blocklist_entry("example.com"));
    assert!(valid_blocklist_entry("example.com/private/*"));
    assert!(!valid_blocklist_entry(""));
    assert!(same_blocklist_entry("HTTPS://Example.COM/", "example.com"));
    let blocklist = ["blocked.example/secret", "spam.invalid"];
    assert_eq!(
        blocked_url("https://sub.blocked.example/secret/page", &blocklist).as_deref(),
        Some("blocked.example/secret")
    );
    assert!(!url_is_blocked(
        "https://blocked.example/public",
        &blocklist
    ));
    assert!(url_is_blocked("https://a.spam.invalid/x", &blocklist));

    // DomainCircuitBreaker trips deterministically at threshold and resets on success.
    let cb = DomainCircuitBreaker::new(2, Duration::from_secs(60), Duration::from_secs(60));
    let url_a = "https://flaky.example/path1";
    let url_b = "https://healthy.example/path1";
    assert!(!cb.is_open(url_a));
    cb.record_failure(url_a);
    assert!(!cb.is_open(url_a));
    cb.record_failure(url_a);
    assert!(cb.is_open(url_a));
    assert!(!cb.is_open(url_b));
    assert!(cb.open_domains().contains_key("flaky.example"));
    cb.record_success(url_a);
    assert!(!cb.is_open(url_a));
}

#[test]
fn providers_api_job_boards_citations_pyre_and_core_dispatch() {
    // All 5 providers clamp max_results into [1, 20] and fail on blank API key.
    assert_eq!(SUPPORTED_PROVIDERS.len(), 5);
    for &provider in SUPPORTED_PROVIDERS {
        let low = build_provider_request(provider, "rust", 0, "year", false, "key-1").unwrap();
        let high = build_provider_request(provider, "rust", 99, "invalid", true, "key-1").unwrap();
        assert!(!low.url.is_empty());
        assert!(!high.headers.is_empty());
        assert!(build_provider_request(provider, "rust", 5, "", false, "   ").is_err());
        assert!(parse_provider_response(provider, "{}", 5).is_err());
    }
    assert!(parse_provider_response("unknown", "{}", 5).is_err());

    // Brave caps extra_snippets at 2 and filters invalid URLs/empty titles.
    let brave_rows = parse_provider_response(
        "brave_api",
        r#"{"web":{"results":[
            {"title":"   ","url":"https://a.example","description":"skip empty title"},
            {"title":"Bad URL","url":"ftp://a.example","description":"skip ftp"},
            {"title":"Valid","url":"https://a.example/1","description":"Base","extra_snippets":["one","two","three"],"age":"2h"}
        ]}}"#,
        5,
    )
    .unwrap();
    assert_eq!(brave_rows.len(), 1);
    assert_eq!(brave_rows[0].snippet, "Base one two");
    assert_eq!(brave_rows[0].published_date, "2h");

    // Ashby public board URL builder rejects path traversal and non-slug chars.
    assert_eq!(
        ashby_feed_url("acme-ai_1").as_deref(),
        Some("https://api.ashbyhq.com/posting-api/job-board/acme-ai_1")
    );
    for bad in ["", "../etc", "acme/sub", "acme co", "acme?x=1"] {
        assert_eq!(ashby_feed_url(bad), None, "expected None for {bad:?}");
    }

    // Citations identifier extraction, legacy arXiv with subject class, and case-insensitive dedup.
    assert_eq!(strip_doi("10.1000/xyz.).,"), "10.1000/xyz");
    assert_eq!(
        extract_identifiers("ref arXiv:math.AG/0601001v2 and doi:10.1000/abc;"),
        ("10.1000/abc".into(), "math.AG/0601001v2".into())
    );
    let extracted = extract_citations_from_text(
        "DOI 10.1000/AbC. Also 10.1000/abc and arXiv:2401.12345 and ARXIV:2401.12345",
    );
    assert_eq!(extracted.len(), 2);
    assert_eq!(parse_bibtex("no entries here").len(), 0);

    // pyre Unicode/word-boundary characterization
    assert!(pyre::is_decimal('9'));
    assert!(pyre::letter_ci('\u{017F}', 's')); // Latin small letter long s
    let chars: Vec<char> = "hi, world".chars().collect();
    assert!(pyre::word_boundary(&chars, 0));
    assert!(pyre::word_boundary(&chars, 2));
    assert!(!pyre::word_boundary(&chars, 1));
    assert!(pyre::starts_with_ci(&chars, 4, "world"));

    // core dispatch_op & is_async_op contract boundaries
    for async_op in ["search", "fetch", "vertical", "verify"] {
        assert!(is_async_op(async_op));
    }
    assert!(!is_async_op("authority"));
    assert_eq!(
        dispatch_op("nonexistent-op", &JsonValue::Object(vec![])).unwrap_err(),
        "unknown operation: nonexistent-op"
    );
    let plan = dispatch_op(
        "query-plan",
        &JsonValue::Object(vec![
            ("query".into(), JsonValue::Str("site:docs.rs tokio".into())),
            ("language".into(), JsonValue::Str("en".into())),
        ]),
    )
    .unwrap();
    assert_eq!(plan.get_str("trimmed_query"), Some("site:docs.rs tokio"));
    assert_eq!(plan.get_array("site_scopes").unwrap().len(), 1);
}
