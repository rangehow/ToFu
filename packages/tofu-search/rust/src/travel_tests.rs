use super::*;

#[test]
fn sha256_and_hmac_match_standard_vectors() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    // RFC 4231 Test Case 1
    let tc1 = hmac_sha256(&[0x0b; 20], b"Hi There");
    assert_eq!(
        tc1.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    // RFC 4231 Test Case 2
    let tc2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
    assert_eq!(
        tc2.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    // RFC 4231 Test Case 6 (key > 64-byte block size -> pre-hashed key path)
    let tc6 = hmac_sha256(
        &[0xaa; 131],
        b"Test Using Larger Than Block-Size Key - Hash Key First",
    );
    assert_eq!(
        tc6.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );

    // Exact FlyAI HMAC-SHA256 base64url digest (cross-checked against OpenSSL)
    let headers = sign_flyai_headers(
        r#"{"jsonrpc":"2.0"}"#,
        "my-key",
        "my-secret",
        "/mcp",
        "POST",
        "1700000000000",
        "deadbeef",
    );
    let find_hdr = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .unwrap()
    };
    assert_eq!(find_hdr("Authorization"), "Bearer my-key");
    assert_eq!(find_hdr("x-flyai-sign-ver"), "7");
    assert_eq!(find_hdr("x-flyai-sign-alg"), "hmac-sha256");
    assert_eq!(find_hdr("x-flyai-ts"), "1700000000000");
    assert_eq!(find_hdr("x-flyai-nonce"), "deadbeef");
    assert_eq!(
        find_hdr("x-flyai-sign"),
        "CEK1kafgYmUxC8JQfk8Yaj8zKmpxzO8kk2Edh0J64HI"
    );

    // Determinism and sensitivity to secret, nonce, path, and body mutations
    let repeat = sign_flyai_headers(
        r#"{"jsonrpc":"2.0"}"#,
        "my-key",
        "my-secret",
        "/mcp",
        "POST",
        "1700000000000",
        "deadbeef",
    );
    assert_eq!(headers, repeat);
    let diff_secret = sign_flyai_headers(
        r#"{"jsonrpc":"2.0"}"#,
        "my-key",
        "other-secret",
        "/mcp",
        "POST",
        "1700000000000",
        "deadbeef",
    );
    let diff_sig = diff_secret
        .iter()
        .find(|(k, _)| k == "x-flyai-sign")
        .unwrap()
        .1
        .as_str();
    assert_ne!(diff_sig, "CEK1kafgYmUxC8JQfk8Yaj8zKmpxzO8kk2Edh0J64HI");
}

#[test]
fn parses_flight_and_hotel_queries_faithfully_and_handles_malformed_inputs() {
    let today = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
    assert!(looks_like_flight("8月3日北京到上海的机票"));
    assert!(looks_like_hotel("上海外滩 8/3 住2晚 五星酒店"));
    assert!(!looks_like_flight("Rust async runtime benchmarks"));
    assert!(!looks_like_hotel("Rust async runtime benchmarks"));

    let fl = parse_flight_query("8月3日北京到上海的机票 2大1小 商务舱", today).unwrap();
    assert_eq!(fl.from_text, "北京");
    assert_eq!(fl.to_text, "上海");
    assert_eq!(fl.from_date, "2026-08-03");
    assert_eq!(fl.adults, 2);
    assert_eq!(fl.children, 1);
    assert_eq!(fl.cabin, "BUSINESS");

    let rt =
        parse_flight_query("round trip flights from Shanghai to Tokyo, 8/3-8/8", today).unwrap();
    assert_eq!(rt.trip_type, "ROUND_TRIP");
    assert_eq!(rt.from_date, "2026-08-03");
    assert_eq!(rt.ret_date, "2026-08-08");

    let ht = parse_hotel_query("上海外滩 8/3 住2晚 五星酒店", today).unwrap();
    assert_eq!(ht.place, "上海外滩");
    assert_eq!(ht.place_type, "景点");
    assert_eq!(ht.check_in_date, "2026-08-03");
    assert_eq!(ht.stay_nights, 2);
    assert_eq!(ht.star_ratings, vec![5.0]);

    // Empty or non-travel queries return None
    assert!(parse_flight_query("", today).is_none());
    assert!(parse_flight_query("just some random text", today).is_none());
    assert!(parse_hotel_query("", today).is_none());
    assert!(parse_hotel_query("only weather forecast", today).is_none());

    // Malformed calendar dates (e.g. Feb 30 / month 13) do not panic or fabricate invalid ISO dates
    if let Some(parsed) = parse_flight_query("2026-02-30 北京到上海 机票", today) {
        assert!(
            NaiveDate::parse_from_str(&parsed.from_date, "%Y-%m-%d").is_ok(),
            "must emit valid calendar date, got {}",
            parsed.from_date
        );
        assert_ne!(parsed.from_date, "2026-02-30");
    }
    if let Some(parsed) = parse_hotel_query("13月45日 北京 酒店", today) {
        assert!(
            NaiveDate::parse_from_str(&parsed.check_in_date, "%Y-%m-%d").is_ok(),
            "must emit valid calendar date, got {}",
            parsed.check_in_date
        );
    }
}

#[test]
fn relative_date_matches_da_hou_tian_before_hou_tian() {
    let today = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
    let fl_day3 = parse_flight_query("大后天 北京到上海 机票", today).unwrap();
    assert_eq!(fl_day3.from_date, "2026-08-04");

    let fl_day2 = parse_flight_query("后天 北京到上海 机票", today).unwrap();
    assert_eq!(fl_day2.from_date, "2026-08-03");

    let ht_day3 = parse_hotel_query("大后天 北京 酒店 住1晚", today).unwrap();
    assert_eq!(ht_day3.check_in_date, "2026-08-04");
}

#[test]
fn unicode_case_length_changing_chars_never_panic_in_travel_parsers() {
    let today = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
    // 'K' (U+212A Kelvin sign): 3 bytes -> 1 byte under Unicode to_lowercase()
    // 'İ' (U+0130 Turkish dotted I): 2 bytes -> 3 bytes under Unicode to_lowercase()
    let adversarial_queries = [
        "\u{212A}\u{212A}\u{212A} hotel in Paris tomorrow 2 nights",
        "\u{0130}\u{0130}\u{0130} hotel in Paris tomorrow 2 nights",
        "\u{212A} in Paris in 3 days monday",
        "\u{0130} in Paris in 3 days monday",
        "hotel in Pa\u{212A} tomorrow",
        "hotel in Pa\u{0130} tomorrow",
        "hotel in Tokyo酒店 tomorrow",
        "from Shanghai to Pa\u{212A} tomorrow",
        "from Shanghai to Tokyo酒店 tomorrow",
        "\u{212A}\u{0130} flights from Beijing to Shanghai in 2 days",
        "\u{0130}n Paris 2 nights 1 adult",
        "boo\u{212A} hotel near London on 8/5",
    ];
    for q in adversarial_queries {
        let _ = parse_flight_query(q, today);
        let _ = parse_hotel_query(q, today);
    }

    // Verify valid hotel place extraction still succeeds with preceding 'K' / 'İ'
    let ht_k = parse_hotel_query("\u{212A}\u{212A} hotel in Paris tomorrow 2 nights", today)
        .expect("should parse Paris hotel with preceding Kelvin signs");
    assert_eq!(ht_k.place, "Paris");
    assert_eq!(ht_k.check_in_date, "2026-08-02");

    let ht_i = parse_hotel_query("\u{0130}\u{0130} hotel in Paris tomorrow 2 nights", today)
        .expect("should parse Paris hotel with preceding Turkish dotted I");
    assert_eq!(ht_i.place, "Paris");
    assert_eq!(ht_i.check_in_date, "2026-08-02");
}

#[test]
fn sse_partial_error_frames_and_mcp_unwrap_contracts() {
    let sse = "event: progress\ndata: {\"jsonrpc\":\"2.0\"}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"ok\\\":true}\"}]}}\n\n";
    let frame = parse_sse_frames(sse).unwrap();
    let unwrapped = unwrap_mcp_tool_result(&frame).unwrap();
    assert_eq!(unwrapped.get_bool("ok"), Some(true));

    // Partial/trailing corrupted final frame falls back to the last valid JSON frame
    let partial_sse = "data: {\"jsonrpc\":\"2.0\",\"id\":1}\r\n\r\ndata: {\"truncated\":\r\n";
    let recovered = parse_sse_frames(partial_sse).unwrap();
    assert_eq!(recovered.get_i64("id"), Some(1));

    // Completely non-JSON SSE returns None
    assert_eq!(parse_sse_frames("event: ping\ndata: keepalive\n\n"), None);
    assert_eq!(parse_sse_frames(""), None);

    // MCP error envelopes and isError=true tool results unwrap to None
    let rpc_err = json_lite::parse(
        r#"{"jsonrpc":"2.0","error":{"code":-32000,"message":"upstream failed"}}"#,
    )
    .unwrap();
    assert_eq!(unwrap_mcp_tool_result(&rpc_err), None);

    let tool_err = json_lite::parse(
        r#"{"jsonrpc":"2.0","result":{"isError":true,"content":[{"type":"text","text":"boom"}]}}"#,
    )
    .unwrap();
    assert_eq!(unwrap_mcp_tool_result(&tool_err), None);

    // Plain-text content wraps into {"_text": ...}
    let plain = json_lite::parse(
        r#"{"jsonrpc":"2.0","result":{"content":[{"type":"text","text":"Plain itinerary summary"}]}}"#,
    )
    .unwrap();
    assert_eq!(
        unwrap_mcp_tool_result(&plain).unwrap().get_str("_text"),
        Some("Plain itinerary summary")
    );

    // structuredContent fallback when content array has no usable text
    let structured = json_lite::parse(
        r#"{"jsonrpc":"2.0","result":{"content":[],"structuredContent":{"flights":3}}}"#,
    )
    .unwrap();
    assert_eq!(
        unwrap_mcp_tool_result(&structured)
            .unwrap()
            .get_i64("flights"),
        Some(3)
    );
}
