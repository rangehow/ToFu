//! Unit tests for `stream`.

use super::*;

fn minimax_acc() -> Accumulator {
    Accumulator::new("minimax-m1", "test-mm", Translator::Chat)
}

#[test]
fn feed_minimax_handles_split_open_and_close_think_tags_across_chunks() {
    // Split closing tag `</thi` + `nk>hello` must not swallow reply into thinking.
    let mut acc = minimax_acc();
    for chunk in ["<think>reasoning</thi", "nk>hello"] {
        acc.feed_minimax(chunk);
    }
    let finished = acc.finalize().unwrap();
    assert_eq!(finished.message["reasoning_content"], json!("reasoning"));
    assert_eq!(finished.message["content"], json!("hello"));

    // Split opening tag `<thi` + `nk>thought</think>answer`.
    let mut acc = minimax_acc();
    for chunk in ["<thi", "nk>thought</think>answer"] {
        acc.feed_minimax(chunk);
    }
    let finished = acc.finalize().unwrap();
    assert_eq!(finished.message["reasoning_content"], json!("thought"));
    assert_eq!(finished.message["content"], json!("answer"));

    // Character-by-character split including UTF-8 prefix and false `<` angle bracket.
    let mut acc = minimax_acc();
    let full = "你好<x><think>深思</think>答案";
    for ch in full.chars() {
        let mut buf = [0u8; 4];
        acc.feed_minimax(ch.encode_utf8(&mut buf));
    }
    let finished = acc.finalize().unwrap();
    assert_eq!(finished.message["reasoning_content"], json!("深思"));
    assert_eq!(finished.message["content"], json!("你好<x>答案"));
}

#[test]
fn feed_translated_trips_consecutive_parse_error_circuit_breaker() {
    let mut acc = Accumulator::new(
        "claude-opus-4",
        "test-anth",
        Translator::Anthropic(Box::default()),
    );
    for _ in 0..(MAX_CONSECUTIVE_PARSE_ERRORS - 1) {
        assert!(!acc.feed_payload("not-json").unwrap());
    }
    let err = acc
        .feed_payload("not-json")
        .expect_err("10th consecutive parse error on translated stream must trip breaker");
    assert!(matches!(err, Stop::Raise(_)));
}

#[test]
fn usage_and_gemini_saturating_math_and_tool_index_caps_do_not_overflow() {
    // Extreme token counts saturate instead of panicking on i64 overflow.
    let mut gemini = GeminiTranslator::default();
    let ev = json!({
        "usageMetadata": {
            "promptTokenCount": i64::MAX,
            "candidatesTokenCount": i64::MAX,
            "thoughtsTokenCount": 100
        }
    });
    let items = gemini.translate(ev.as_object().unwrap()).unwrap();
    assert_eq!(items.len(), 1);

    let anth_usage = json!({
        "input_tokens": i64::MAX,
        "output_tokens": 10,
        "cache_creation_input_tokens": 100,
        "cache_read_input_tokens": 200
    });
    let converted = usage::convert_anthropic_usage(anth_usage.as_object().unwrap()).unwrap();
    assert_eq!(converted["prompt_tokens"], json!(i64::MAX));
    assert_eq!(converted["total_tokens"], json!(i64::MAX));

    // Gemini tool call index cap rejects calls beyond MAX_TOOL_CALL_INDEX.
    let mut g_cap = GeminiTranslator::default();
    for _ in 0..=MAX_TOOL_CALL_INDEX {
        let call = json!({
            "candidates": [{"content": {"parts": [{"functionCall": {"name": "ping", "args": {}}}]}}]
        });
        let _ = g_cap.translate(call.as_object().unwrap()).unwrap();
    }
    let over = json!({
        "candidates": [{"content": {"parts": [{"functionCall": {"name": "ping", "args": {}}}]}}]
    });
    let over_items = g_cap.translate(over.as_object().unwrap()).unwrap();
    assert!(matches!(
        over_items.first(),
        Some(Translated::Chunk(v)) if v.get("error").is_some()
    ));

    // Responses tool call index cap rejects calls beyond MAX_OUTPUT_INDEX.
    let mut r_cap = ResponsesTranslator::default();
    for i in 0..=MAX_TOOL_CALL_INDEX {
        let ev = json!({
            "type": "response.output_item.added",
            "output_index": i,
            "item": {
                "type": "function_call",
                "id": format!("fc_{i}"),
                "call_id": format!("call_{i}"),
                "name": "ping",
                "arguments": "{}"
            }
        });
        let _ = r_cap.translate(ev.as_object().unwrap()).unwrap();
    }
    let over_r = json!({
        "type": "response.output_item.added",
        "item": {
            "type": "function_call",
            "id": "fc_over",
            "call_id": "call_over",
            "name": "ping",
            "arguments": "{}"
        }
    });
    let over_r_items = r_cap.translate(over_r.as_object().unwrap()).unwrap();
    assert!(matches!(
        over_r_items.first(),
        Some(Translated::Chunk(v)) if v.get("error").is_some()
    ));
}

#[test]
fn gemini_wire_thought_signature_on_part_per_part_preserved_and_only_stop_promotes_to_tool_calls() {
    use crate::engine::provider_wire::{prepare, RequestOptions};
    use crate::engine::types::{Message, ReasoningBlock, Role, ToolCall};
    use crate::route::RouteSpec;
    use crate::wire::Protocol;

    // 1. provider_wire::prepare places `thoughtSignature` as sibling on Part, NOT inside functionCall.
    let mut assistant = Message::text(Role::Assistant, "");
    assistant.tool_calls = vec![
        ToolCall {
            id: "tc_1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"a.rs"}"#.into(),
        },
        ToolCall {
            id: "tc_2".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"b.rs"}"#.into(),
        },
    ];
    assistant.reasoning_blocks = vec![
        ReasoningBlock {
            text: None,
            signature: None,
            redacted_data: Some(json!({"google":{"thought_signature":"c2lnMQ=="}}).to_string()),
            provider_hint: Some("tool-call-extra:tc_1".into()),
        },
        ReasoningBlock {
            text: None,
            signature: None,
            redacted_data: Some(json!({"google":{"thought_signature":"c2lnMg=="}}).to_string()),
            provider_hint: Some("tool-call-extra:tc_2".into()),
        },
    ];
    let req = crate::engine::ports::ProviderRequest::new(
        "gemini-2.5-pro".into(),
        vec![
            Message::text(Role::User, "hi"),
            assistant,
            Message::tool_result("tc_1", "a"),
            Message::tool_result("tc_2", "b"),
        ],
        1,
        true,
    );
    let opts = RequestOptions {
        protocol: Protocol::Gemini,
        route: RouteSpec {
            base_url: "https://generativelanguage.googleapis.com/v1beta",
            api_key: "key",
            gateway_profiles: &[],
            inference_profile: None,
            extended_cache_ttl: false,
            lineage: "",
            working_dir: "",
        },
        max_tokens: 1024,
        temperature: None,
        tools: None,
        reasoning: None,
    };
    let prepared = prepare(&req, &opts).expect("prepare gemini");
    let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
    let parts = payload["contents"][1]["parts"].as_array().unwrap();
    assert_eq!(parts[0]["thoughtSignature"], json!("c2lnMQ=="));
    assert!(parts[0]["functionCall"].get("thoughtSignature").is_none());
    assert_eq!(parts[1]["thoughtSignature"], json!("c2lnMg=="));
    assert!(parts[1]["functionCall"].get("thoughtSignature").is_none());

    // 2. GeminiTranslator preserves per-Part signatures (no base64 concatenation) and
    //    promotes ONLY STOP (not MAX_TOKENS) to tool_calls.
    let mut acc = Accumulator::new(
        "gemini-2.5-pro",
        "t-gem-sig",
        Translator::Gemini(Box::default()),
    );
    let ev1 = json!({
        "candidates": [{
            "content": {"parts": [
                {"functionCall": {"name": "read_file", "args": {"path": "a.rs"}}, "thoughtSignature": "c2lnMQ=="},
                {"functionCall": {"name": "read_file", "args": {"path": "b.rs"}}, "thoughtSignature": "c2lnMg=="}
            ]},
            "finishReason": "MAX_TOKENS"
        }],
        "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 5}
    });
    assert!(acc.feed_payload(&ev1.to_string()).unwrap());
    let done = acc.finalize().unwrap();
    assert_eq!(
        done.finish_reason(),
        "length",
        "MAX_TOKENS must stay length, not tool_calls"
    );
    let calls = done.message["tool_calls"].as_array().unwrap();
    assert_eq!(
        calls[0]["extra_content"]["google"]["thought_signature"],
        json!("c2lnMQ==")
    );
    assert_eq!(
        calls[1]["extra_content"]["google"]["thought_signature"],
        json!("c2lnMg==")
    );
    assert_ne!(
        done.message
            .get("thinking_signature")
            .and_then(Value::as_str),
        Some("c2lnMQ==c2lnMg=="),
        "must never concatenate opaque base64 signatures across parts"
    );
}

#[test]
fn interleaved_parallel_tool_calls_gate_explicit_close_and_validate_chat_json() {
    // 1a. Responses placeholder `{}` on slot 0 while slot 1 opens MUST NOT emit early!
    let mut placeholder_parser =
        StreamParser::new(Protocol::Responses, "gpt-5.4", None, "t-resp-placeholder");
    let mut placeholder_early: Vec<(String, String)> = Vec::new();
    for ev in [
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_p0","call_id":"cp0","name":"ping","arguments":"{}"}}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_p1","call_id":"cp1","name":"ping","arguments":""}}),
    ] {
        placeholder_parser
            .feed(format!("data: {ev}\n\n").as_bytes(), &mut |delta| {
                if let IncrementalDelta::ToolCall { id, arguments, .. } = delta {
                    placeholder_early.push((id, arguments));
                }
            })
            .unwrap();
    }
    assert!(
        placeholder_early.is_empty(),
        "Responses placeholder {{}} must stay gated until explicit close: {placeholder_early:?}"
    );
    let mut placeholder_closed: Vec<(String, String)> = Vec::new();
    let done_p0 = json!({"type":"response.function_call_arguments.done","item_id":"fc_p0","output_index":0,"arguments":"{}"});
    placeholder_parser
        .feed(format!("data: {done_p0}\n\n").as_bytes(), &mut |delta| {
            if let IncrementalDelta::ToolCall { id, arguments, .. } = delta {
                placeholder_closed.push((id, arguments));
            }
        })
        .unwrap();
    assert_eq!(placeholder_closed.len(), 1);
    assert_eq!(placeholder_closed[0].0, "cp0");
    assert_eq!(placeholder_closed[0].1, "{}");

    // 1b. Responses streamed JSON on slot 0 while slot 1 opens MUST stay gated until explicit close!
    let mut parser = StreamParser::new(Protocol::Responses, "gpt-5.4", None, "t-resp-par");
    let mut emitted: Vec<(String, String)> = Vec::new();
    for ev in [
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_0","call_id":"c0","name":"read_file","arguments":""}}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_1","call_id":"c1","name":"read_file","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"fc_0","output_index":0,"delta":"{\"path\":\"a.rs\"}"}),
    ] {
        let chunk = format!("data: {ev}\n\n");
        parser
            .feed(chunk.as_bytes(), &mut |delta| {
                if let IncrementalDelta::ToolCall { id, arguments, .. } = delta {
                    emitted.push((id, arguments));
                }
            })
            .unwrap();
    }
    assert!(
        emitted.is_empty(),
        "slot 0 must stay gated until explicit close: {emitted:?}"
    );
    let done_ev = json!({"type":"response.function_call_arguments.done","item_id":"fc_0","output_index":0,"arguments":"{\"path\":\"a.rs\"}"});
    let mut closed: Vec<(String, String)> = Vec::new();
    parser
        .feed(format!("data: {done_ev}\n\n").as_bytes(), &mut |delta| {
            if let IncrementalDelta::ToolCall { id, arguments, .. } = delta {
                closed.push((id, arguments));
            }
        })
        .unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].1, r#"{"path":"a.rs"}"#);

    // 2. OpenAI Chat interleaved incomplete JSON on slot 0 while slot 1 deltas arrive MUST NOT flush early.
    let mut chat = StreamParser::new(Protocol::OpenAi, "gpt-4o", None, "t-chat-par");
    let mut chat_early: Vec<(String, String)> = Vec::new();
    for ev in [
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c0","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c1","function":{"name":"read_file","arguments":"{\"path\":\"b.rs\"}"}}]}}]}),
    ] {
        chat.feed(format!("data: {ev}\n\n").as_bytes(), &mut |delta| {
            if let IncrementalDelta::ToolCall { id, arguments, .. } = delta {
                chat_early.push((id, arguments));
            }
        })
        .unwrap();
    }
    assert!(
        !chat_early.iter().any(|(id, _)| id == "c0"),
        "incomplete JSON on slot 0 must not flush on max_slot > idx: {chat_early:?}"
    );
    let mut chat_ready: Vec<(String, String)> = Vec::new();
    let ev_finish_slot0 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]}}]});
    chat.feed(
        format!("data: {ev_finish_slot0}\n\n").as_bytes(),
        &mut |delta| {
            if let IncrementalDelta::ToolCall { id, arguments, .. } = delta {
                chat_ready.push((id, arguments));
            }
        },
    )
    .unwrap();
    assert_eq!(chat_ready.len(), 1);
    assert_eq!(chat_ready[0].0, "c0");
    assert_eq!(chat_ready[0].1, r#"{"path":"a.rs"}"#);
}

#[test]
fn responses_content_filter_incomplete_and_refusal_map_to_model_refusal_and_usage_details() {
    // 1. Responses incomplete(content_filter) maps to finish_reason="content_filter" + model_refusal (not 450).
    let mut acc = Accumulator::new(
        "gpt-5.4",
        "t-resp-cf",
        Translator::Responses(Box::default()),
    );
    acc.feed_payload(
        &json!({"type":"response.refusal.delta","delta":"Cannot comply."}).to_string(),
    )
    .unwrap();
    let done_flag = acc
        .feed_payload(
            &json!({
                "type":"response.incomplete",
                "response":{
                    "status":"incomplete",
                    "incomplete_details":{"reason":"content_filter"},
                    "usage":{
                        "input_tokens":100,
                        "output_tokens":20,
                        "input_tokens_details":{"cached_tokens":40,"cache_write_tokens":10},
                        "output_tokens_details":{"reasoning_tokens":7}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
    assert!(done_flag);
    let finished = acc.finalize().unwrap();
    assert_eq!(finished.finish_reason(), "content_filter");
    assert!(finished.model_refusal.is_some());

    // 2. normalize_usage supports nested input_tokens_details / output_tokens_details.
    let norm = usage::normalize_usage(
        json!({
            "input_tokens": 100,
            "output_tokens": 20,
            "input_tokens_details": {"cached_tokens": 40, "cache_write_tokens": 10},
            "output_tokens_details": {"reasoning_tokens": 7}
        })
        .as_object()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(norm.cache_read, 40);
    assert_eq!(norm.cache_write, 10);
    assert_eq!(norm.thinking, 7);

    // 3. Anthropic output_tokens merges monotonically (late 0 never zeroes prior count)
    //    and convert_anthropic_usage applies .max(top_inp/top_out) uniformly.
    let mut anth = Accumulator::new(
        "claude-sonnet-4",
        "t-anth-u",
        Translator::Anthropic(Box::default()),
    );
    anth.feed_payload(&json!({"type":"message_start","message":{"id":"m1","usage":{"input_tokens":50,"output_tokens":30}}}).to_string()).unwrap();
    anth.feed_payload(
        &json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}})
            .to_string(),
    )
    .unwrap();
    anth.feed_payload(&json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":0}}).to_string()).unwrap();
    anth.feed_payload(&json!({"type":"message_stop"}).to_string())
        .unwrap();
    let anth_done = anth.finalize().unwrap();
    assert_eq!(anth_done.usage["completion_tokens"], json!(30));
    let conv = usage::convert_anthropic_usage(
        json!({
            "input_tokens": 80,
            "output_tokens": 42,
            "iterations": [{"type": "message", "input_tokens": 10, "output_tokens": 5}]
        })
        .as_object()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(conv["prompt_tokens"], json!(80));
    assert_eq!(conv["completion_tokens"], json!(42));
}
