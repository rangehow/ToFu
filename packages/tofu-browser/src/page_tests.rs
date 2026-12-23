use super::*;

#[test]
fn snapshot_tool_output_keeps_detailed_controls_through_redaction() {
    let elements: Vec<_> = (0..140)
        .map(|index| json!({"ref":format!("item-{index}"), "text":"token=private-value"}))
        .collect();
    let receipt = json!({"elements":elements, "count":140, "truncated":false,
        "documentIdentity":{"tabId":7,"frameId":0,"documentId":"document-1"},
        "extra":{"elements":vec!["nested"; 140]}});

    let output = snapshot_tool_output(receipt.clone(), 250);
    let elements = output["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 140);
    assert_eq!(elements.last().unwrap()["ref"], "item-139");
    assert_eq!(elements.last().unwrap()["text"], "token=[redacted]");
    assert_eq!(output["count"], 140);
    assert_eq!(output["truncated"], false);
    assert_eq!(output["documentIdentity"], receipt["documentIdentity"]);
    assert_eq!(output["extra"]["elements"].as_array().unwrap().len(), 100);

    let bounded = snapshot_tool_output(receipt, 125);
    assert_eq!(bounded["elements"].as_array().unwrap().len(), 125);
    assert_eq!(bounded["count"], 125);
    assert_eq!(bounded["truncated"], true);
}

#[test]
fn snapshot_tool_output_keeps_headers_and_complete_rows_at_the_redaction_budget() {
    let element = json!({
        "ref":"a1","tag":"button","role":"","text":"Open","type":"","href":"","name":"",
        "disabled":false,"rect":{"x":0,"y":0,"width":16,"height":16},
    });
    let receipt = json!({
        "elements": vec![element.clone(); 1000],
        "count": 1000, "truncated": false, "url": "https://example.test/",
        "title": "Test controls",
    });
    let output = snapshot_tool_output(receipt, 1000);
    let elements = output["elements"].as_array().unwrap();
    assert!(elements.len() > 100 && elements.len() < 1000);
    assert!(elements.iter().all(|row| row == &element));
    assert_eq!(output["count"], elements.len());
    assert_eq!(output["truncated"], true);
    assert_eq!(output["url"], "https://example.test/");
    assert_eq!(output["title"], "Test controls");
}

#[test]
fn snapshot_tool_output_reports_complete_compact_lines_and_extension_truncation() {
    let label = "雪".repeat(300);
    let lines: Vec<_> = (0..220)
        .map(|index| format!(r#"t{index} [button] "{label}""#))
        .collect();
    let output = snapshot_tool_output(
        json!({"format":"compact","text":lines.join("\n"),"count":220,"truncated":false}),
        250,
    );
    let kept: Vec<_> = output["text"].as_str().unwrap().lines().collect();
    assert!(!kept.is_empty() && kept.len() < lines.len());
    assert_eq!(kept, &lines[..kept.len()]);
    assert_eq!(output["count"], kept.len());
    assert_eq!(output["truncated"], true);

    let output = snapshot_tool_output(
        json!({"format":"compact","text":"[heading] Test","count":1,"truncated":true}),
        1,
    );
    assert_eq!(output["count"], 1);
    assert_eq!(output["truncated"], true);
}

#[test]
fn test_validate_frame_state() {
    let frame = validate_frame_state(
        &json!({"frame": {"frameId": 3, "url": "https://a.test/f", "documentId": "doc1"}}),
        3,
    )
    .unwrap();
    assert_eq!(frame["frameId"], 3);
    assert_eq!(frame["url"], "https://a.test/f");
    assert_eq!(frame["documentId"], "doc1");

    for (bad_state, expected_id) in [
        (
            json!({"frame": {"frameId": true, "url": "https://a.test/f", "documentId": "doc1"}}),
            1,
        ),
        (
            json!({"stateError": "boom", "frame": {"frameId": 3, "url": "https://a.test/f", "documentId": "doc1"}}),
            3,
        ),
        (
            json!({"frame": {"frameId": 3, "url": "javascript:alert(1)", "documentId": "doc1"}}),
            3,
        ),
        (
            json!({"frame": {"frameId": 3, "url": "https://a.test/f", "documentId": ""}}),
            3,
        ),
        (
            json!({"frame": {"frameId": 4, "url": "https://a.test/f", "documentId": "doc1"}}),
            3,
        ),
        (json!("not-an-object"), 3),
    ] {
        let err = validate_frame_state(&bad_state, expected_id).unwrap_err();
        assert_eq!(err.error_type, "BrowserCommandError");
        assert_eq!(err.message, "Cannot verify target frame document");
    }
}

#[test]
fn snapshot_observation_options_preserve_the_read_contract() {
    let default = build_page_command("snapshot", &json!({})).unwrap();
    assert_eq!(default["params"], json!({"maxElements": 250}));
    let compact = build_page_command(
        "snapshot",
        &json!({"format": "compact", "scope": "viewport", "frame_id": 3}),
    )
    .unwrap();
    assert_eq!(compact["command"], "page_snapshot");
    assert_eq!(compact["capability"], "snapshot");
    assert_eq!(compact["access"], "read");
    assert_eq!(
        compact["params"],
        json!({"maxElements": 250, "format": "compact", "scope": "viewport", "frameId": 3})
    );
    for (malformed, expected_msg) in [
        (json!({"format": "html"}), "Invalid snapshot format"),
        (json!({"scope": "all_frames"}), "Invalid snapshot scope"),
        (json!({"format": false}), "Invalid snapshot format"),
    ] {
        let err = build_page_command("snapshot", &malformed).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert_eq!(err.message, expected_msg);
    }
}

#[test]
fn test_build_page_command_and_active_tab() {
    let click = build_page_command("click", &json!({"ref": "r1", "frame_id": 2})).unwrap();
    assert_eq!(click["command"], "page_click");
    assert_eq!(click["params"]["ref"], "r1");
    assert_eq!(click["params"]["frameId"], 2);
    let click_err = build_page_command("click", &json!({})).unwrap_err();
    assert_eq!(click_err.error_type, "ValueError");
    assert_eq!(click_err.message, "selector or ref is required");

    let tab = pick_active_tab(
        &json!([{"id": 1, "active": false}, {"id": 9, "active": true, "url": "https://a.test"}]),
    )
    .unwrap();
    assert_eq!(tab["id"], 9);
    let no_tab = pick_active_tab(&json!([{"id": 1, "active": false}])).unwrap_err();
    assert_eq!(no_tab.error_type, "BrowserCommandError");
    assert_eq!(no_tab.message, "Browser has no active page tab");

    let cross = validate_research_result(
        &json!({"url": "https://a.test", "research": {"stopReason": "cross_origin_redirect"}}),
    )
    .unwrap_err();
    assert_eq!(cross.error_type, "AdapterExecutionError");
    assert_eq!(
        cross.message,
        "Browser research crossed its requested origin"
    );
    let cross_extra = cross.extra.as_ref().unwrap();
    assert_eq!(cross_extra.code.as_deref(), Some("access_denied"));
    assert_eq!(cross_extra.retryable, Some(false));

    let missing_url = validate_research_result(&json!({"title": "Only title"})).unwrap_err();
    assert_eq!(missing_url.error_type, "BrowserCommandError");
    assert_eq!(
        missing_url.message,
        "Browser did not return a valid deep-research result"
    );

    let prep = prepare_page_run(
        "page_click",
        &json!({"ref": "r1"}),
        Some(5),
        Some("write"),
        false,
        "https://a.test/p",
    )
    .unwrap();
    assert_eq!(prep["payload"]["tabId"], 5);
    assert_eq!(prep["payload"]["expectedDomain"], "a.test");
    assert_eq!(prep["need_before_state"], true);
    assert_eq!(prep["page_authorize"], "write");

    let frame_prep = prepare_page_run(
        "page_click",
        &json!({"frameId": 1}),
        None,
        Some("write"),
        false,
        "",
    )
    .unwrap_err();
    assert_eq!(frame_prep.error_type, "BrowserCommandError");
    assert_eq!(frame_prep.message, "A frame action requires a bound tab");

    // Trusted read overrides write access; frame actions downgrade page_authorize to read.
    let trusted = prepare_page_run(
        "page_click",
        &json!({"frameId": 4}),
        Some(9),
        Some("write"),
        true,
        "https://www.sub.test/a",
    )
    .unwrap();
    assert_eq!(trusted["actual_access"], "read");
    assert_eq!(trusted["page_authorize"], "read");
    assert_eq!(trusted["payload"]["expectedDomain"], "sub.test");

    let nav_prep = prepare_page_run(
        "navigate",
        &json!({"url": "https://next.test"}),
        Some(9),
        Some("read"),
        false,
        "https://old.test",
    )
    .unwrap();
    assert_eq!(nav_prep["need_before_state"], false);
    assert!(nav_prep["payload"].get("expectedDomain").is_none());

    assert_eq!(
        validate_created_tab(&json!({"id": 7}), "https://a.test").unwrap()["url"],
        "https://a.test"
    );
    let bad_tab = validate_created_tab(&json!({"url": "https://a.test"}), "").unwrap_err();
    assert_eq!(bad_tab.error_type, "BrowserCommandError");
    assert_eq!(bad_tab.message, "Browser did not return the created tab id");

    let coord_click = build_page_command("click", &json!({"x": 120.5, "y": 240.0})).unwrap();
    assert_eq!(coord_click["command"], "page_click");
    assert_eq!(coord_click["params"]["x"], 120.5);
    assert_eq!(coord_click["params"]["y"], 240.0);

    let drag = build_page_command(
        "drag",
        &json!({"from_x": 10, "from_y": 20, "to_x": 210, "to_y": 220, "steps": 12}),
    )
    .unwrap();
    assert_eq!(drag["command"], "page_drag");
    assert_eq!(drag["params"]["steps"], 12);
    let drag_err = build_page_command(
        "drag",
        &json!({"from_x": -1, "from_y": 0, "to_x": 1, "to_y": 1}),
    )
    .unwrap_err();
    assert_eq!(drag_err.error_type, "ValueError");
    assert_eq!(
        drag_err.message,
        "from_x, from_y, to_x and to_y must be non-negative finite coordinates"
    );

    let som =
        build_page_command("som_overlay", &json!({"show": true, "max_elements": 80})).unwrap();
    assert_eq!(som["command"], "page_som_overlay");
    assert_eq!(som["access"], "read");
    assert_eq!(som["params"]["maxElements"], 80);
}

#[test]
fn build_page_command_covers_remaining_methods_and_unknown_rejection() {
    let nav =
        build_page_command("navigate", &json!({"url": "https://a.test", "wait": false})).unwrap();
    assert_eq!(nav["command"], "navigate");
    assert_eq!(
        nav["params"],
        json!({"url": "https://a.test", "waitForLoad": false})
    );

    let fill = build_page_command("fill", &json!({"selector": "#q", "value": "rust"})).unwrap();
    assert_eq!(fill["command"], "page_fill");
    assert_eq!(fill["access"], "write");
    assert_eq!(fill["params"]["selector"], "#q");
    assert_eq!(fill["params"]["value"], "rust");

    let wait =
        build_page_command("wait", &json!({"selector": ".ready", "timeout": 100.0})).unwrap();
    assert_eq!(wait["command"], "wait_for_element");
    assert_eq!(wait["timeout"], 65);
    assert_eq!(wait["params"]["timeout"], 100_000);

    let research = build_page_command(
        "research",
        &json!({"url": "https://a.test", "max_chars": 10, "max_scrolls": 99, "max_pages": 99}),
    )
    .unwrap();
    assert_eq!(research["command"], "research_url");
    assert_eq!(research["params"]["maxChars"], 1_000);
    assert_eq!(research["params"]["maxScrolls"], 8);
    assert_eq!(research["params"]["maxPages"], 5);

    let upload = build_page_command(
        "upload",
        &json!({"ref": "f1", "data_base64": "QQ==", "filename": "a.txt"}),
    )
    .unwrap();
    assert_eq!(upload["command"], "page_upload");
    assert_eq!(upload["params"]["mimeType"], "application/octet-stream");

    let unknown = build_page_command("teleport", &json!({})).unwrap_err();
    assert_eq!(unknown.error_type, "ValueError");
    assert_eq!(unknown.message, "Unknown page method: teleport");
}

#[test]
fn wait_and_wait_download_clamp_extreme_and_negative_timeouts_without_overflow() {
    let huge_wait =
        build_page_command("wait", &json!({"selector": ".ready", "timeout": 1e300})).unwrap();
    assert_eq!(huge_wait["timeout"], 65);
    assert!(huge_wait["params"]["timeout"].as_i64().unwrap() > 0);

    let neg_wait =
        build_page_command("wait", &json!({"selector": ".ready", "timeout": -50.0})).unwrap();
    assert_eq!(neg_wait["timeout"], 5);
    assert_eq!(neg_wait["params"]["timeout"], 0);

    let huge_dl = build_page_command("wait_download", &json!({"timeout": 1e300})).unwrap();
    assert!(huge_dl["timeout"].as_i64().unwrap() >= 5);
    assert!(huge_dl["params"]["timeoutMs"].as_i64().unwrap() > 0);

    let neg_dl = build_page_command("wait_download", &json!({"timeout": -10.0})).unwrap();
    assert_eq!(neg_dl["timeout"], 5);
    assert_eq!(neg_dl["params"]["timeoutMs"], 0);
}
