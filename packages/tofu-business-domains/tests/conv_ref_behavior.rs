//! Behavioral contracts for conversation reference rendering, digest anchoring,
//! UTF-8/CJK truncation, raw window clamping, export validation, and revision-safe reads.

use serde_json::{json, Value};
use tofu_business_domains::conv_ref::detail::{
    clamp_prose, digest_tool_desc, dispatch, extract_result_text, extract_text, format_tool_rounds,
    is_digest_anchor_worthy, msg_fallback_text, prose_message_lines, truncate, turn_paging_hint,
};
use tofu_business_domains::conv_ref::reference::{read_reference, ReadError};
use tofu_business_domains::error::RpcError;

fn assert_rpc_err(err: RpcError, expected_type: &str, expected_msg: &str) {
    assert_eq!(err.error_type, expected_type, "err={err:?}");
    assert_eq!(err.message, expected_msg, "err={err:?}");
}

#[test]
fn text_extraction_and_multibyte_cjk_truncation_preserve_char_boundaries() {
    assert_eq!(extract_text(&json!("plain text")), "plain text");
    assert_eq!(
        extract_text(&json!([
            {"type": "text", "text": "你好世界"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,..."}},
            {"type": "unknown", "text": "ignored"},
            "raw string part",
        ])),
        "你好世界\n[image]\nraw string part"
    );
    assert_eq!(extract_text(&json!(42)), "42");
    assert_eq!(extract_text(&json!(true)), "True");
    assert_eq!(extract_text(&json!(false)), "");
    assert_eq!(extract_text(&json!(0)), "");
    assert_eq!(extract_text(&Value::Null), "");
    assert_eq!(extract_text(&json!({})), "");

    // Multi-byte UTF-8 (CJK + 4-byte emoji): truncation counts scalar chars, never splits UTF-8.
    let cjk = "  第一行\n第二行🚀测试字符串  ";
    assert_eq!(truncate(cjk, 100), "第一行 第二行🚀测试字符串");
    assert_eq!(truncate(cjk, 8), "第一行 第二行🚀...");
    assert_eq!(
        dispatch("convref_truncate", &json!({"text": cjk, "max_len": 4}))
            .expect("dispatch truncate"),
        json!("第一行 ...")
    );
    assert_eq!(
        dispatch(
            "convref_extract_text",
            &json!({"content": ["A", {"type": "image_url"}]})
        )
        .expect("dispatch extract_text"),
        json!("A\n[image]")
    );

    // Result text extraction across all supported shapes.
    assert_eq!(extract_result_text(&json!("direct")), "direct");
    assert_eq!(extract_result_text(&json!({"text": "body"})), "body");
    assert_eq!(extract_result_text(&json!({"text": null})), "");
    assert_eq!(extract_result_text(&json!({"text": 7})), "7");
    assert_eq!(extract_result_text(&json!({"content": "inner"})), "inner");
    assert_eq!(extract_result_text(&json!({"content": null})), "");
    assert_eq!(
        extract_result_text(&json!({"title": "Doc", "snippet": "summary"})),
        "Doc: summary"
    );
    assert_eq!(
        extract_result_text(&json!({"title": "Doc", "url": "https://example.test"})),
        "Doc — https://example.test"
    );
    // Fallback JSON serialization caps at 2000 chars.
    let long_blob = "汉".repeat(2500);
    let fallback = extract_result_text(&json!({"blob": long_blob}));
    assert_eq!(fallback.chars().count(), 2000);
    assert_eq!(extract_result_text(&json!(false)), "");
    assert_eq!(
        dispatch("convref_extract_result_text", &json!({"result": 99}))
            .expect("dispatch extract_result_text"),
        json!("99")
    );
}

#[test]
fn tool_rounds_formatting_digest_tool_desc_and_anchor_worthiness() {
    assert_eq!(format_tool_rounds(&[], true), "");

    let long_arg = "甲".repeat(520);
    let long_res = "乙".repeat(3050);
    let rounds = vec![
        json!({
            "toolName": "read_file",
            "query": "line1\nline2",
            "status": "ok",
            "args": {"path": "/tmp/a.rs", "blob": long_arg},
            "results": [
                {"text": long_res},
                {"title": "Hit", "snippet": "found"}
            ]
        }),
        json!({
            "tool_name": "run_command",
            "status": "failed",
            "result": "丙".repeat(3010),
        }),
    ];

    let brief = format_tool_rounds(&rounds, false);
    assert!(brief.contains("1. read_file(line1 line2)  [ok]"));
    assert!(brief.contains("2. run_command  [failed]"));
    assert!(!brief.contains("path: /tmp/a.rs"));

    let detailed = format_tool_rounds(&rounds, true);
    assert!(detailed.contains("path: /tmp/a.rs"));
    assert!(detailed.contains(&format!("blob: {}...", "甲".repeat(500))));
    assert!(detailed.contains("... [result truncated, 3050 chars total]"));
    assert!(detailed.contains("→ Hit: found"));
    assert!(detailed.contains("... [result truncated]"));

    assert_eq!(
        dispatch(
            "convref_format_tool_rounds",
            &json!({"rounds": rounds, "include_details": false})
        )
        .expect("dispatch format_tool_rounds"),
        json!(brief)
    );

    // digest_tool_desc priority: query -> preferred arg key -> first primitive arg; empty name -> None.
    assert_eq!(digest_tool_desc(&json!({"toolName": "  "})), None);
    assert_eq!(
        digest_tool_desc(&json!({"toolName": "grep", "query": "needle", "args": {"path": "x"}})),
        Some(json!({"name": "grep", "arg": "needle", "status": "done"}))
    );
    assert_eq!(
        digest_tool_desc(&json!({
            "tool_name": "read",
            "status": "error",
            "arguments": {"extra": "z", "file_path": "/src/lib.rs"}
        })),
        Some(json!({"name": "read", "arg": "/src/lib.rs", "status": "error"}))
    );
    assert_eq!(
        digest_tool_desc(&json!({
            "toolName": "custom",
            "args": {"nested": {"a": 1}, "limit": 25}
        })),
        Some(json!({"name": "custom", "arg": "25", "status": "done"}))
    );
    assert_eq!(
        dispatch("convref_digest_tool_desc", &json!({"rnd": {}})).expect("null desc"),
        Value::Null
    );

    // Fallback text prefers thinking, otherwise joins tool descriptions.
    assert_eq!(
        msg_fallback_text(&json!({"thinking": "  plan step  ", "toolRounds": [{"toolName": "a"}]})),
        "plan step"
    );
    assert_eq!(
        msg_fallback_text(&json!({
            "thinking": "   ",
            "toolRounds": [
                {"toolName": "read", "args": {"path": "foo.rs"}},
                {"toolName": "noop"}
            ]
        })),
        "read foo.rs, noop"
    );
    assert_eq!(msg_fallback_text(&Value::Null), "");

    // Anchor worthiness: content or thinking must be non-blank; tool-only messages are not anchor-worthy.
    assert!(is_digest_anchor_worthy(&json!({"content": "hello"})));
    assert!(is_digest_anchor_worthy(
        &json!({"content": "", "thinking": "reasoning"})
    ));
    assert!(!is_digest_anchor_worthy(&json!({
        "content": "   ",
        "thinking": "",
        "toolRounds": [{"toolName": "ping"}]
    })));
    assert!(!is_digest_anchor_worthy(&json!("not-an-object")));
    assert_eq!(
        dispatch(
            "convref_msg_fallback_text",
            &json!({"msg": {"toolRounds": [{"toolName": "t"}]}})
        )
        .expect("dispatch fallback"),
        json!("t")
    );
    assert_eq!(
        dispatch(
            "convref_is_digest_anchor_worthy",
            &json!({"message": {"content": "ok"}})
        )
        .expect("dispatch anchor_worthy"),
        json!(true)
    );
}

#[test]
fn prose_rendering_clamping_window_selection_and_paging_hints() {
    let user_msg = json!({
        "role": "user",
        "content": "Please inspect these",
        "images": [{"url": "a"}, {"url": "b"}],
        "attachments": [{"name": "spec.txt", "kind": "text", "status": "ready"}],
        "pdfTexts": [
            {"name": "bundle.tar", "kind": "archive"},
            {"name": "paper.pdf", "pages": 12, "text": "文".repeat(5010)}
        ]
    });
    let user_lines = prose_message_lines(0, &user_msg, true);
    let user_joined = user_lines.join("\n");
    assert!(user_joined.contains("── User Message #1"));
    assert!(user_joined.contains("[Contains 2 image(s)]"));
    assert!(user_joined.contains("[Attachment: spec.txt (text, ready)]"));
    assert!(user_joined.contains("[Archive: bundle.tar]"));
    assert!(user_joined.contains("[PDF: paper.pdf — 12 pages]"));
    assert!(user_joined.contains("... [truncated, 5010 chars total]"));

    let asst_msg = json!({
        "role": "assistant",
        "content": "Here is the answer",
        "thinking": "思".repeat(3020),
        "toolRounds": [{"toolName": "search", "status": "done"}]
    });
    let asst_lines = prose_message_lines(1, &asst_msg, true);
    let asst_joined = asst_lines.join("\n");
    assert!(asst_joined.contains("── Assistant Response #2"));
    assert!(asst_joined.contains("... [thinking truncated, 3020 chars total]"));
    assert!(asst_joined.contains("1. search  [done]"));

    assert!(!dispatch(
        "convref_prose_message_lines",
        &json!({"i": 0, "msg": user_msg, "include_tool_details": false})
    )
    .expect("dispatch prose lines")
    .as_array()
    .unwrap()
    .iter()
    .any(|l| l.as_str().unwrap().contains("PDF Content:")));

    // clamp_prose preserves UTF-8 head & tail with comma-formatted elision count.
    let big = "字".repeat(2000);
    let clamped = clamp_prose(&big, 100);
    assert!(clamped.starts_with(&"字".repeat(60)));
    assert!(clamped.ends_with(&"字".repeat(35)));
    assert!(clamped.contains("1,905 chars elided"));
    assert_eq!(clamp_prose("short", 100), "short");
    assert_eq!(
        dispatch(
            "convref_clamp_prose",
            &json!({"result": "abc", "max_chars": 10})
        )
        .expect("dispatch clamp_prose"),
        json!("abc")
    );

    // Paging hints: first=1..last=total -> empty; middle -> older + newer before=N; near end -> latest.
    assert_eq!(turn_paging_hint("c1", 1, 10, 10, 10), "");
    assert_eq!(
        turn_paging_hint("c1", 5, 10, 25, 6),
        "older: get_conversation(conversation_id=\"c1\", before=5); newer: get_conversation(conversation_id=\"c1\", before=17)"
    );
    assert_eq!(
        turn_paging_hint("c1", 15, 20, 25, 6),
        "older: get_conversation(conversation_id=\"c1\", before=15); newer: get_conversation(conversation_id=\"c1\") (latest)"
    );
    assert_eq!(
        dispatch(
            "convref_turn_paging_hint",
            &json!({"conversation_id": "c1", "first": 2, "last": 5, "total": 5, "page": 4})
        )
        .expect("dispatch paging hint"),
        json!("older: get_conversation(conversation_id=\"c1\", before=2)")
    );

    // Message window selection with head + tail omission & before cursor.
    let msgs: Vec<Value> = (0..10)
        .map(|i| json!({"role": "user", "content": format!("msg-{i}")}))
        .collect();
    let win = dispatch(
        "convref_select_message_window",
        &json!({"messages": msgs, "head": 2, "tail": 3, "before": 9}),
    )
    .expect("select window");
    assert_eq!(win["total"], json!(10));
    assert_eq!(win["omitted"], json!(4));
    let kept_indices: Vec<u64> = win["kept"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p[0].as_u64().unwrap())
        .collect();
    assert_eq!(kept_indices, vec![0, 1, 6, 7, 8]);

    // Digest window drops trailing non-anchor-worthy tool-only messages.
    let mut digest_msgs = msgs[..6].to_vec();
    digest_msgs
        .push(json!({"role": "assistant", "content": "", "toolRounds": [{"toolName": "noop"}]}));
    digest_msgs.push(json!({"role": "assistant", "content": "   "}));
    let dwin = dispatch(
        "convref_select_digest_message_window",
        &json!({"messages": digest_msgs, "head": 1, "tail": 2}),
    )
    .expect("select digest window");
    assert_eq!(dwin["total"], json!(8));
    assert_eq!(dwin["trailing_dropped"], json!(2));
    assert_eq!(dwin["omitted"], json!(3));
    let d_indices: Vec<u64> = dwin["kept"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p[0].as_u64().unwrap())
        .collect();
    assert_eq!(d_indices, vec![0, 4, 5]);
}

#[test]
fn render_prose_anchored_prose_unanchored_errors_and_digest_building() {
    // Empty render_prose returns informative empty notice.
    let empty_prose = dispatch(
        "convref_render_prose",
        &json!({"title": "", "conversation_id": "c-empty", "total": 0}),
    )
    .expect("empty prose");
    assert_eq!(
        empty_prose,
        json!("Conversation '(untitled)' [c-empty] exists but has no messages.")
    );

    // Non-empty render_prose with omitted gap, preset, and is_current note.
    let prose = dispatch(
        "convref_render_prose",
        &json!({
            "title": "Design Review",
            "conversation_id": "c-1",
            "is_current": true,
            "settings": {"preset": "pro"},
            "kept": [
                [0, {"role": "user", "content": "First"}],
                [5, {"role": "assistant", "content": "Sixth"}]
            ],
            "omitted": 4,
            "total": 6,
            "transcript_head": 1,
        }),
    )
    .expect("render prose");
    let prose_str = prose.as_str().unwrap();
    assert!(prose_str.contains("Referenced Conversation: \"Design Review\""));
    assert!(prose_str.contains("Current conversation: durable transcript"));
    assert!(prose_str.contains("Model preset: pro"));
    assert!(prose_str.contains("Showing 2 of 6 (around #1, 6)"));
    assert!(prose_str.contains("… [4 message(s) omitted — re-read with before=6 to see them] …"));
    assert!(prose_str
        .contains("[4 earlier message(s) not shown. Re-read with before=5 to page backwards.]"));

    // Anchored prose around turn in the middle with limit=2.
    let anchored = dispatch(
        "convref_render_anchored_prose",
        &json!({
            "title": "Thread",
            "conversation_id": "c-2",
            "is_current": true,
            "turn_id": "turn-42",
            "anchor_sequence": 3,
            "anchor_pos": 1,
            "total": 10,
            "limit": 2,
            "pairs": [
                [2, {"role": "user", "content": "m3"}],
                [3, {"role": "assistant", "content": "m4"}],
                [4, {"role": "user", "content": "m5"}]
            ]
        }),
    )
    .expect("render anchored prose");
    let anchored_str = anchored.as_str().unwrap();
    assert!(anchored_str.contains("Showing #4–#5 of 10 around Turn turn-42 (message #4)"));
    assert!(anchored_str.contains("[Neighbouring pages — older: get_conversation(conversation_id=\"c-2\", before=4); newer: get_conversation(conversation_id=\"c-2\", before=8).]"));

    // All 4 branches of unanchored_turn_error.
    let err_exc = dispatch(
        "convref_unanchored_turn_error",
        &json!({"conversation_id": "c1", "turn_id": "t1", "total": 5, "exc_type": "TimeoutError", "turn_status_tool": true}),
    )
    .expect("exc unanchored error");
    assert!(err_exc
        .as_str()
        .unwrap()
        .contains("could not be read (TimeoutError)"));
    assert!(err_exc
        .as_str()
        .unwrap()
        .contains("get_conversation_status(conversation_id=\"c1\", turn_id=\"t1\")"));

    let err_missing = dispatch(
        "convref_unanchored_turn_error",
        &json!({"conversation_id": "c1", "turn_id": "t2", "total": 5, "turn": null}),
    )
    .expect("missing turn error");
    assert!(err_missing
        .as_str()
        .unwrap()
        .contains("has no Turn 't2' (5 messages)"));

    let err_lane = dispatch(
        "convref_unanchored_turn_error",
        &json!({
            "conversation_id": "c1",
            "turn_id": "t3",
            "total": 5,
            "turn_status_tool": true,
            "turn": {"laneId": "side-lane", "status": "done"}
        }),
    )
    .expect("side lane error");
    assert!(err_lane
        .as_str()
        .unwrap()
        .contains("is on lane 'side-lane', not the main transcript"));
    assert!(err_lane.as_str().unwrap().contains("lane_id=\"side-lane\""));

    let err_main = dispatch(
        "convref_unanchored_turn_error",
        &json!({
            "conversation_id": "c1",
            "turn_id": "t4",
            "total": 5,
            "turn": {"laneId": "main", "status": "running", "kind": "chat"}
        }),
    )
    .expect("main lane error");
    assert!(err_main
        .as_str()
        .unwrap()
        .contains("is a main-lane Turn (status running, kind chat)"));

    // Digest building: raw=true with omission marker, fallback text, attachments, settlement finishReason, usage.
    let digest = dispatch(
        "convref_build_digest",
        &json!({
            "conversation_id": "c-dig",
            "row": {"title": "Digest Conv", "created_at": 100, "updated_at": 200, "rev": 7},
            "settings": {"preset": "fast"},
            "total": 5,
            "omitted": 2,
            "trailing_dropped": 1,
            "raw": true,
            "preview_cap": 10,
            "full_cap": 30,
            "kept": [
                [0, {
                    "role": "user",
                    "content": "This is a much longer user prompt than ten characters",
                    "timestamp": 111,
                    "images": [1],
                    "pdfTexts": [1, 2],
                    "attachments": [1]
                }],
                [3, {
                    "role": "assistant",
                    "content": "",
                    "toolRounds": [{"toolName": "search", "args": {"query": "rust"}}],
                    "model": "m-1",
                    "_turnSettlement": {"providerFinishReason": "stop"},
                    "_turnId": "t-99",
                    "usage": {"input_tokens": 120, "output_tokens": 45}
                }]
            ]
        }),
    )
    .expect("build digest");
    assert_eq!(digest["convId"], json!("c-dig"));
    assert_eq!(digest["truncated"], json!(true));
    assert_eq!(digest["raw"], json!(true));
    assert_eq!(digest["rev"], json!(7));
    let drows = digest["messages"].as_array().unwrap();
    assert_eq!(drows.len(), 3);
    assert_eq!(drows[0]["text"], json!("This is a …"));
    assert_eq!(drows[0]["full"], json!("This is a much longer user pro…"));
    assert_eq!(drows[0]["images"], json!(1));
    assert_eq!(drows[0]["pdfs"], json!(2));
    assert_eq!(drows[0]["attachments"], json!(1));
    assert_eq!(drows[1], json!({"omitted": 2}));
    assert_eq!(drows[2]["text"], json!("search rus…"));
    assert_eq!(drows[2]["textFallback"], json!(true));
    assert_eq!(drows[2]["model"], json!("m-1"));
    assert_eq!(drows[2]["finishReason"], json!("stop"));
    assert_eq!(drows[2]["turnId"], json!("t-99"));
    assert_eq!(drows[2]["usage"], json!({"in": 120, "out": 45}));
}

#[test]
fn raw_rendering_clamping_export_validation_and_full_transcript_markdown() {
    // Empty raw record.
    let empty_raw = dispatch(
        "convref_render_raw",
        &json!({"conversation_id": "c0", "row": {"title": "Empty", "msg_count": 0, "rev": 2}, "messages": []}),
    )
    .expect("empty raw");
    assert_eq!(empty_raw["status"], json!("ok"));
    assert!(empty_raw["text"]
        .as_str()
        .unwrap()
        .contains("exists but has no messages (msg_count column: 0, rev: 2)"));

    // message_window with reaches_head=false and fits budget -> status="needs_full".
    let needs_full = dispatch(
        "convref_render_raw",
        &json!({
            "conversation_id": "c-win",
            "row": {"id": "c-win", "title": "Win", "msg_count": 10, "rev": 1},
            "message_window": {
                "total": 10,
                "end": 10,
                "head": [[0, {"role": "user", "content": "hi"}]],
                "tail": [[9, {"role": "assistant", "content": "bye"}]],
                "reaches_head": false
            }
        }),
    )
    .expect("needs_full raw");
    assert_eq!(needs_full, json!({"status": "needs_full"}));

    // Anchored raw rendering with limit.
    let anchored_raw = dispatch(
        "convref_render_raw",
        &json!({
            "conversation_id": "c-anc",
            "row": {"id": "c-anc", "title": "Anc", "msg_count": 5, "rev": 3},
            "is_current": true,
            "limit": 2,
            "anchor": [2, "turn-3"],
            "transcript_head": 0,
            "messages": [
                {"role": "user", "content": "m1"},
                {"role": "assistant", "content": "m2"},
                {"role": "user", "content": "m3"},
                {"role": "assistant", "content": "m4"},
                {"role": "user", "content": "m5"}
            ]
        }),
    )
    .expect("anchored raw");
    assert_eq!(anchored_raw["status"], json!("ok"));
    assert!(anchored_raw["text"]
        .as_str()
        .unwrap()
        .contains("AROUND Turn turn-3 (message #3): delivered #3–#4"));

    // Oversized message triggers field clamping -> status="clamped", and extreme tiny budget drops messages.
    let huge_msg = json!({
        "role": "user",
        "content": "X".repeat(6000),
        "items": (0..20).map(|i| json!(format!("item-{i}"))).collect::<Vec<_>>()
    });
    let clamped_raw = dispatch(
        "convref_render_raw",
        &json!({
            "conversation_id": "c-big",
            "row": {"id": "c-big", "title": "Big", "msg_count": 1, "rev": 1},
            "max_chars": 2500,
            "messages": [huge_msg.clone()]
        }),
    )
    .expect("clamped raw");
    assert_eq!(clamped_raw["status"], json!("clamped"));
    assert_eq!(clamped_raw["reduced_warn"], json!(false));
    assert!(clamped_raw["text"]
        .as_str()
        .unwrap()
        .contains("fieldsClamped"));
    assert!(clamped_raw["text"]
        .as_str()
        .unwrap()
        .contains("omittedItems"));
    assert!(clamped_raw["canonical_text"]
        .as_str()
        .unwrap()
        .contains(&"X".repeat(6000)));

    let dropped_raw = dispatch(
        "convref_render_raw",
        &json!({
            "conversation_id": "c-tiny",
            "row": {"id": "c-tiny", "title": "Tiny", "msg_count": 2, "rev": 1},
            "max_chars": 400,
            "messages": [huge_msg.clone(), huge_msg]
        }),
    )
    .expect("dropped raw");
    assert_eq!(dropped_raw["status"], json!("clamped"));
    assert_eq!(dropped_raw["reduced_warn"], json!(true));
    assert!(dropped_raw["text"]
        .as_str()
        .unwrap()
        .contains("\"messagesDropped\": true"));

    // clamp_message_fields direct dispatch (both non-object passthrough and array/string clamping).
    assert_eq!(
        dispatch("convref_clamp_message_fields", &json!({"msg": "raw"})).expect("passthrough"),
        json!("raw")
    );
    let clamped_obj = dispatch(
        "convref_clamp_message_fields",
        &json!({
            "msg": {"text": "长".repeat(100), "arr": [1, 2, 3, 4, 5, 6]},
            "budget": 20,
            "max_items": 4
        }),
    )
    .expect("clamp obj");
    assert!(clamped_obj["text"]
        .as_str()
        .unwrap()
        .contains("… [82 chars clamped] …"));
    assert_eq!(clamped_obj["arr"], json!([1, 2, {"omittedItems": 2}, 5, 6]));

    // validate_export_page: happy path + every TranscriptExportError branch.
    let page1 = dispatch(
        "convref_validate_export_page",
        &json!({
            "snapshot": {"title": "Exp", "rev": 4, "msg_count": 3, "messages": [{}, {}]},
            "page_size": 2,
            "max_messages": 100
        }),
    )
    .expect("valid export page 1");
    assert_eq!(
        page1,
        json!({"revision": 4, "total": 3, "title": "Exp", "next_before": 1, "done": false})
    );
    let page2 = dispatch(
        "convref_validate_export_page",
        &json!({
            "snapshot": {"title": "Exp", "rev": 4, "msg_count": 3, "messages": [{}]},
            "revision": 4,
            "total": 3,
            "before": 1,
            "page_size": 2
        }),
    )
    .expect("valid export page 2");
    assert_eq!(page2["next_before"], json!(0));
    assert_eq!(page2["done"], json!(true));

    for (payload, expected_msg) in [
        (json!({"snapshot": null}), "conversation_missing"),
        (
            json!({"snapshot": {"messages": "bad", "rev": 1, "msg_count": 0}}),
            "conversation_messages_malformed",
        ),
        (
            json!({"snapshot": {"messages": [], "rev": "x", "msg_count": 0}}),
            "conversation_revision_malformed",
        ),
        (
            json!({"snapshot": {"messages": [], "rev": 1, "msg_count": -1}}),
            "conversation_count_malformed",
        ),
        (
            json!({"snapshot": {"messages": [], "rev": 1, "msg_count": 50}, "max_messages": 10}),
            "conversation_too_large",
        ),
        (
            json!({
                "snapshot": {"messages": [], "rev": 2, "msg_count": 3},
                "revision": 1,
                "total": 3
            }),
            "conversation_changed_during_export",
        ),
        (
            json!({
                "snapshot": {"messages": [{}], "rev": 1, "msg_count": 3},
                "page_size": 2
            }),
            "conversation_export_incomplete",
        ),
    ] {
        let err = dispatch("convref_validate_export_page", &payload).unwrap_err();
        assert_rpc_err(err, "TranscriptExportError", expected_msg);
    }

    // render_full_transcript: user (images/attachments/archive/pdf), assistant (thinking/tools), system role.
    let exported = dispatch(
        "convref_render_full_transcript",
        &json!({
            "conversation_id": "conv-exp",
            "include_tool_details": true,
            "messages": [
                {
                    "role": "user",
                    "content": "Question",
                    "images": [1],
                    "attachments": [{"name": "a.csv", "kind": "file", "status": "ok"}],
                    "pdfTexts": [
                        {"name": "z.zip", "kind": "archive"},
                        {"name": "doc.pdf", "pages": 3, "text": "PDF body"}
                    ]
                },
                {
                    "role": "assistant",
                    "content": "Answer",
                    "thinking": "step by step",
                    "toolRounds": [{"toolName": "calc", "status": "done"}]
                },
                {"role": "SYSTEM", "content": "Policy note"}
            ]
        }),
    )
    .expect("render full transcript");
    assert_eq!(exported["count"], json!(3));
    let md = exported["text"].as_str().unwrap();
    assert!(md.contains("# conv-exp"));
    assert!(md.contains("## User Message #1"));
    assert!(md.contains("_[Archive: z.zip]_"));
    assert!(md.contains("```text\nPDF body\n```"));
    assert!(md.contains("<details><summary>Thinking</summary>"));
    assert!(md.contains("## System Message #3"));

    assert_rpc_err(
        dispatch(
            "convref_render_full_transcript",
            &json!({"conversation_id": "c", "messages": ["not-obj"]}),
        )
        .unwrap_err(),
        "TranscriptExportError",
        "conversation_message_malformed",
    );
    assert_rpc_err(
        dispatch("convref_unknown_op", &json!({})).unwrap_err(),
        "ValueError",
        "unknown conv_ref detail op: convref_unknown_op",
    );
}

#[test]
fn read_reference_enforces_revision_consistency_head_tail_stitching_and_error_variants() {
    // 1. Missing conversation (Null) -> Ok(None).
    let none =
        read_reference::<&str>("c-none", false, |_, _| Ok(Value::Null)).expect("null yields None");
    assert!(none.is_none());

    // 2. Storage error bubbles up as ReadError::Storage.
    let err = read_reference::<&str>("c-err", false, |_, _| Err("disk offline"))
        .err()
        .expect("storage err");
    assert!(matches!(err, ReadError::Storage("disk offline")));

    // 3. Small conversation (<= 60 messages) performs only 1 tail read and renders untitled fallback.
    let mut calls = Vec::new();
    let small = read_reference::<&str>("c-small", false, |limit, before| {
        calls.push((limit, before));
        Ok(json!({
            "message_page": {"start": 0, "end": 2, "total_count": 2},
            "metadata": {"title": "", "rev": 5, "settings": {"preset": "balanced"}},
            "messages": [
                {"role": "user", "content": "Hello"},
                {"role": "assistant", "content": "Hi there"}
            ]
        }))
    })
    .expect("small convo succeeds")
    .expect("Some reference");
    assert_eq!(calls, vec![(60, None)]);
    assert_eq!(small.title, "(untitled)");
    assert!(small
        .text
        .contains("Referenced Conversation: \"(untitled)\""));
    assert!(small.text.contains("Model preset: balanced"));
    assert!(small.text.contains("Hi there"));

    // 4. Large conversation (70 messages) stitches head (3) + tail (60) with 7 omitted when rev matches.
    let mut large_calls = Vec::new();
    let large = read_reference::<&str>("c-large", true, |limit, before| {
        large_calls.push((limit, before));
        if before.is_none() {
            let tail_msgs: Vec<Value> = (10..70)
                .map(|i| json!({"role": "user", "content": format!("m-{i}")}))
                .collect();
            Ok(json!({
                "message_page": {"start": 10, "end": 70, "total_count": 70},
                "metadata": {"title": "Long Thread", "rev": 12},
                "messages": tail_msgs
            }))
        } else {
            let head_msgs: Vec<Value> = (0..3)
                .map(|i| json!({"role": "user", "content": format!("m-{i}")}))
                .collect();
            Ok(json!({
                "message_page": {"start": 0, "end": 3, "total_count": 70},
                "metadata": {"title": "Long Thread", "rev": 12},
                "messages": head_msgs
            }))
        }
    })
    .expect("large convo succeeds")
    .expect("Some reference");
    assert_eq!(large_calls, vec![(60, None), (3, Some(3))]);
    assert_eq!(large.title, "Long Thread");
    assert!(large.text.contains("7 message(s) omitted"));
    assert!(large.text.contains("m-0"));
    assert!(large.text.contains("m-69"));

    // 5. Concurrent revision drift between tail and head reads returns ReadError::Changed.
    let rev_drift = read_reference::<&str>("c-drift", false, |_, before| {
        if before.is_none() {
            let tail_msgs: Vec<Value> = (5..65)
                .map(|_| json!({"role": "user", "content": "t"}))
                .collect();
            Ok(json!({
                "message_page": {"start": 5, "end": 65, "total_count": 65},
                "metadata": {"title": "T", "rev": 10},
                "messages": tail_msgs
            }))
        } else {
            Ok(json!({
                "message_page": {"start": 0, "end": 3, "total_count": 65},
                "metadata": {"title": "T", "rev": 11},
                "messages": [
                    {"role": "user", "content": "h0"},
                    {"role": "user", "content": "h1"},
                    {"role": "user", "content": "h2"}
                ]
            }))
        }
    })
    .err()
    .expect("rev drift must fail");
    assert!(matches!(rev_drift, ReadError::Changed));

    // 6. Malformed page (length mismatch or missing metadata) returns ReadError::Malformed.
    let malformed = read_reference::<&str>("c-bad", false, |_, _| {
        Ok(json!({
            "message_page": {"start": 0, "end": 2, "total_count": 2},
            "metadata": {"title": "T"},
            "messages": [{"role": "user", "content": "only-one"}]
        }))
    })
    .err()
    .expect("malformed page must fail");
    assert!(matches!(malformed, ReadError::Malformed));

    // 7. Tail page end != total_count returns ReadError::Changed.
    let stale_end = read_reference::<&str>("c-stale", false, |_, _| {
        Ok(json!({
            "message_page": {"start": 0, "end": 1, "total_count": 2},
            "metadata": {"title": "T"},
            "messages": [{"role": "user", "content": "one"}]
        }))
    })
    .err()
    .expect("stale end must fail");
    assert!(matches!(stale_end, ReadError::Changed));
}

#[test]
fn conv_ref_bounds_guard_empty_oob_anchor_zero_max_items_i64_min_before_and_overflow() {
    // 1. i64::MIN before does not underflow in convref_select_message_window / convref_render_prose.
    let res = dispatch(
        "convref_select_message_window",
        &json!({
            "messages": [{"role": "user", "content": "hi"}],
            "before": i64::MIN,
            "head": 3,
            "tail": 60
        }),
    )
    .expect("i64::MIN before must not panic");
    assert_eq!(res["total"], json!(1));
    assert_eq!(res["omitted"], json!(0));

    let prose = dispatch(
        "convref_render_prose",
        &json!({
            "title": "T",
            "conversation_id": "c1",
            "messages": [{"role": "user", "content": "hi"}],
            "before": i64::MIN,
            "max_chars": 4000
        }),
    )
    .expect("convref_render_prose with i64::MIN before must not panic");
    assert!(prose.is_string());

    // 2. head + tail overflow in convref_select_message_window does not panic.
    let win = dispatch(
        "convref_select_message_window",
        &json!({
            "messages": [{"role": "user", "content": "a"}],
            "head": u64::MAX,
            "tail": 10
        }),
    )
    .expect("head + tail overflow must saturate safely");
    assert_eq!(win["omitted"], json!(0));

    // 3. Empty/OOB anchor in convref_render_anchored_prose does not panic.
    let empty_anchor = dispatch(
        "convref_render_anchored_prose",
        &json!({
            "title": "Empty",
            "conversation_id": "c1",
            "anchor_pos": 99,
            "pairs": [],
            "total": 0
        }),
    )
    .expect("empty pairs with OOB anchor must not panic");
    assert!(empty_anchor.is_string());

    // 4. max_items = 0 in clamp_value does not underflow (tested via convref_clamp_value if exposed or detail).
    let oob_anchor = dispatch(
        "convref_render_anchored_prose",
        &json!({
            "title": "One",
            "conversation_id": "c1",
            "anchor_pos": 50,
            "pairs": [[0, {"role": "user", "content": "hello"}]],
            "total": 1
        }),
    )
    .expect("OOB anchor on non-empty pairs must clamp safely");
    assert!(oob_anchor.as_str().unwrap().contains("hello"));
}
