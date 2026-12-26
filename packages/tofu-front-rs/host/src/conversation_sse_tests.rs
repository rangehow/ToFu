use super::*;

const EPOCH: &str = "0123456789abcdef";
const DIGEST: &str = "fedcba9876543210";

#[test]
fn broker_close_all_ends_every_subscriber_once() {
    let broker = ConversationWakeBroker::new();
    let first = broker.subscribe(7, "conv-1", "page-a", "", 1);
    let second = broker.subscribe(7, "conv-2", "page-a", "", 1);
    assert_eq!(broker.active_count(), 2);

    assert_eq!(broker.close_all("server_shutdown"), 2);
    assert!(first.is_closed());
    assert!(second.is_closed());
    assert_eq!(first.close_reason(), "server_shutdown");
    assert_eq!(second.close_reason(), "server_shutdown");
    assert_eq!(broker.active_count(), 0);

    // Closing again is a no-op: the first reason stands.
    assert_eq!(broker.close_all("server_shutdown"), 0);
}

#[test]
fn broker_supports_multiple_scope_listeners_and_inactive_only_eviction() {
    use std::sync::atomic::AtomicUsize;

    let broker = ConversationWakeBroker::new();
    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));
    let a_clone = Arc::clone(&hits_a);
    let b_clone = Arc::clone(&hits_b);
    broker.add_scope_listener(Arc::new(move |_| {
        a_clone.fetch_add(1, Ordering::Relaxed);
    }));
    broker.add_scope_listener(Arc::new(move |_| {
        b_clone.fetch_add(1, Ordering::Relaxed);
    }));
    broker.committed_scopes(Some(&[(7, "conv-1".to_owned())]));
    assert_eq!(hits_a.load(Ordering::Relaxed), 1);
    assert_eq!(hits_b.load(Ordering::Relaxed), 1);

    // Active owner is never tracked in `inactive_owner_order`; disconnecting
    // moves it there so trimming stays O(1) without scanning active owners.
    let active = broker.subscribe(7, "conv-1", "p", "client-a", 1);
    {
        let shard = broker.owner_shard(7).unwrap();
        let state = shard.lock().unwrap();
        assert!(state.inactive_owner_order.is_empty());
    }
    active.close("done");
    {
        let shard = broker.owner_shard(7).unwrap();
        let state = shard.lock().unwrap();
        assert_eq!(state.inactive_owner_order.len(), 1);
    }
    // Re-subscribing with newer generation removes it from inactive order.
    let active2 = broker.subscribe(7, "conv-1", "p", "client-a", 2);
    assert!(!active2.is_closed());
    {
        let shard = broker.owner_shard(7).unwrap();
        let state = shard.lock().unwrap();
        assert!(state.inactive_owner_order.is_empty());
    }
    // Stale generation is still rejected after active/inactive transitions.
    let stale = broker.subscribe(7, "conv-1", "p", "client-a", 1);
    assert!(stale.is_closed());
    assert_eq!(stale.close_reason(), "stale_generation");
    active2.close("done");
}

#[test]
fn sse_frame_bytes_match_reference_layout() {
    let event = json!({"type": "turn.completed", "value": 1});
    assert_eq!(
        format_sse_frame(FrameMode::Single, &event, Some("cur_1")).as_ref(),
        b"id: cur_1\nevent: turn.completed\ndata: {\"type\":\"turn.completed\",\"value\":1}\n\n"
    );
    assert_eq!(
        format_sse_frame(FrameMode::Multiplexed(12), &event, None).as_ref(),
        b"event: turn.completed\ndata: 12\ndata: {\"type\":\"turn.completed\",\"value\":1}\n\n"
    );
    assert_eq!(
        format_sse_frame(FrameMode::Single, &json!({"x": 1}), Some("")).as_ref(),
        b"event: message\ndata: {\"x\":1}\n\n"
    );
}

#[test]
fn cursor_codec_matches_python_and_enforces_owner_scope() {
    let pos = ReplayPosition {
        sequence: 42,
        epoch: EPOCH.to_owned(),
        digest: DIGEST.to_owned(),
    };
    let encoded = encode_cursor("conv-1", 7, &pos).unwrap();
    assert!(encoded.starts_with("c2."));
    assert_eq!(decode_cursor("conv-1", 7, Some(&encoded)), Ok(pos));
    // Wrong user or wrong conversation fails closed.
    assert_eq!(
        decode_cursor("conv-1", 8, Some(&encoded)),
        Err("cursor_invalid")
    );
    assert_eq!(
        decode_cursor("conv-2", 7, Some(&encoded)),
        Err("cursor_invalid")
    );
    // Empty/omitted cursor is stream start.
    assert_eq!(
        decode_cursor("conv-1", 7, None),
        Ok(ReplayPosition::start())
    );
    assert_eq!(
        decode_cursor("conv-1", 7, Some("")),
        Ok(ReplayPosition::start())
    );
    // Legacy c1 cursor decodes with empty epoch (triggering protocol_mismatch if seq > 0).
    let start = stream_start_cursor("conv-1", 7);
    assert_eq!(
        decode_cursor("conv-1", 7, Some(&start)),
        Ok(ReplayPosition::start())
    );
}

#[test]
fn proxy_double_encoded_streams_query_decodes_cleanly() {
    let raw = r#"[{"conversationId":"alpha","streamGeneration":1}]"#;
    let once = url::form_urlencoded::byte_serialize(raw.as_bytes()).collect::<String>();
    let twice = url::form_urlencoded::byte_serialize(once.as_bytes()).collect::<String>();
    let query = format!("streamClientId=page-a&streams={twice}&diagnosticPayload=none");
    let parsed = parse_multiplexed_request(Some(&query)).unwrap();
    assert_eq!(parsed.stream_client_id, "page-a");
    assert!(parsed.options.diagnostic_none);
    assert_eq!(parsed.streams.len(), 1);
    assert_eq!(parsed.streams[0].conversation_id, "alpha");
    assert_eq!(parsed.streams[0].stream_generation, 1);
}

#[tokio::test]
async fn malformed_multiplexed_queries_fail_with_400_fault() {
    let oversized_client = format!("streamClientId={}&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D", "a".repeat(65));
    let oversized_conv_raw = format!(
        r#"[{{"conversationId":"{}","streamGeneration":1}}]"#,
        "c".repeat(257)
    );
    let oversized_conv_query = format!(
        "streamClientId=page-a&streams={}",
        url::form_urlencoded::byte_serialize(oversized_conv_raw.as_bytes()).collect::<String>()
    );
    let max_gen_plus_one = format!(
        "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A{}%7D%5D",
        MAX_STREAM_GENERATION + 1
    );
    let max_window_plus_one = format!(
        "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%2C%22windowBytes%22%3A{}%7D%5D",
        WINDOW_BYTES_MAX + 1
    );

    let cases: Vec<(&str, &str, Option<&str>)> = vec![
        (
            "",
            "Invalid conversation stream client id",
            Some("streamClientId"),
        ),
        (
            "streamClientId=&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D",
            "Invalid conversation stream client id",
            Some("streamClientId"),
        ),
        (
            "streamClientId=-bad&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D",
            "Invalid conversation stream client id",
            Some("streamClientId"),
        ),
        (
            oversized_client.as_str(),
            "Invalid conversation stream client id",
            Some("streamClientId"),
        ),
        (
            "streamClientId=page-a",
            "streams must be supplied exactly once",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D&streams=%5B%7B%22conversationId%22%3A%22b%22%2C%22streamGeneration%22%3A1%7D%5D",
            "streams must be supplied exactly once",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=not-json",
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%25zz",
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%7B%7D",
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%5B%5D",
            "At least one conversation stream is required",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22%22%2C%22streamGeneration%22%3A1%7D%5D",
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            oversized_conv_query.as_str(),
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%7D%5D",
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A0%7D%5D",
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            max_gen_plus_one.as_str(),
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%2C%22windowBytes%22%3A1024%7D%5D",
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            max_window_plus_one.as_str(),
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%2C%22unknown%22%3Atrue%7D%5D",
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%2C%22after%22%3A123%7D%5D",
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%2C%22cursorSource%22%3A%22live%22%7D%5D",
            "Invalid conversation stream subscriptions",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%2C%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A2%7D%5D",
            "Each conversation may be streamed once per response",
            Some("streams"),
        ),
        (
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D&diagnosticPayload=partial",
            "Invalid conversation diagnostic payload",
            Some("diagnosticPayload"),
        ),
        (
            "streamClientId=page-a&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D&providerReplayPayload=partial",
            "Invalid conversation provider replay payload",
            Some("providerReplayPayload"),
        ),
    ];

    let sse = ConversationSse::new(Arc::new(EmptySyncStore));
    let principal = AuthContext {
        key_id: "key-sse".to_owned(),
        name: "SSE Test".to_owned(),
        scopes: BTreeSet::from(["chat".to_owned()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(7),
        account_user_id: "acct-sse".to_owned(),
        tenant_id: None,
    };

    for (query, expected_message, expected_field) in cases {
        let fault = parse_multiplexed_request(Some(query))
            .expect_err(&format!("expected ClientFault for query: {query}"));
        assert_eq!(
            fault,
            ClientFault::new(expected_message, expected_field),
            "unexpected ClientFault for query: {query}"
        );

        let response = sse
            .handle_multiplexed(Some(query), Some(&principal), "req-mux-400")
            .await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 Bad Request for query: {query}"
        );
        assert_eq!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(
            response
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("json error body");
        let mut expected_body = json!({
            "ok": false,
            "error": expected_message,
            "request_id": "req-mux-400",
        });
        if let Some(field) = expected_field {
            expected_body["field"] = json!(field);
        }
        assert_eq!(
            body, expected_body,
            "unexpected 400 body for query: {query}"
        );
    }

    // Single-stream bad cursor returns HTTP 400 with exact error detail.
    let single_bad_cursor = sse
        .handle_single(
            "conv-1",
            &HeaderMap::new(),
            Some("after=not-a-valid-cursor"),
            Some(&principal),
            "req-single-cursor-400",
        )
        .await;
    assert_eq!(single_bad_cursor.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        single_bad_cursor
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let single_bytes = single_bad_cursor
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&single_bytes).unwrap(),
        json!({
            "ok": false,
            "error": "Invalid conversation sync cursor",
            "request_id": "req-single-cursor-400",
        })
    );

    // Multiplexed stream with malformed cursor emits a 400 invalid_cursor stream.closed frame.
    let mux_bad_cursor_raw =
        r#"[{"conversationId":"conv-1","streamGeneration":1,"after":"not-a-valid-cursor"}]"#;
    let mux_bad_cursor_query = format!(
        "streamClientId=page-a&streams={}",
        url::form_urlencoded::byte_serialize(mux_bad_cursor_raw.as_bytes()).collect::<String>()
    );
    let mux_resp = sse
        .handle_multiplexed(Some(&mux_bad_cursor_query), Some(&principal), "req-mux-cur")
        .await;
    assert_eq!(mux_resp.status(), StatusCode::OK);
    let mux_bytes = mux_resp.into_body().collect().await.unwrap().to_bytes();
    let mux_text = std::str::from_utf8(&mux_bytes).expect("utf-8 sse frames");
    assert!(
        mux_text.contains("event: stream.closed\n"),
        "expected stream.closed event: {mux_text}"
    );
    let data_lines: Vec<&str> = mux_text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect();
    assert_eq!(
        data_lines.len(),
        2,
        "expected index + JSON lines: {mux_text}"
    );
    assert_eq!(data_lines[0], "0");
    let closed_payload: Value = serde_json::from_str(data_lines[1]).expect("json frame data");
    assert_eq!(
        closed_payload,
        json!({
            "contract": "tofu.conversation-sync.stream-closed/v1",
            "type": "stream.closed",
            "conversationId": "conv-1",
            "status": 400,
            "code": "invalid_cursor",
        })
    );
}

#[test]
fn single_events_path_matcher_extracts_conversation_id_only() {
    assert_eq!(
        match_single_events_path("/api/v4/conversations/abc-123/events"),
        Some("abc-123".to_owned())
    );
    assert_eq!(
        match_single_events_path("/api/v4/conversations/a%20b/events"),
        Some("a b".to_owned())
    );
    assert_eq!(
        match_single_events_path("/api/v4/conversations//events"),
        None
    );
    assert_eq!(
        match_single_events_path("/api/v4/conversations/a/b/events"),
        None
    );
    assert_eq!(
        match_single_events_path("/api/v4/conversations/abc/sync"),
        None
    );
}

#[test]
fn provider_replay_stripping_removes_only_declared_private_keys() {
    let mut change = json!({
        "type": "attempt.event",
        "payload": {
            "event": {
                "payload": {
                    "projection": {
                        "toolRounds": [
                            {"id": "r1", "_responsesItems": [1], "_responses_items": [3], "_anthropicContentBlocks": [2], "_anthropic_content_blocks": [4], "thinkingSignature": "sig"}
                        ],
                        "segments": [
                            {"type": "thinking", "text": "hi", "signature": "secret"}
                        ]
                    },
                    "projectionPatch": {
                        "operations": [
                            {"op": "set", "path": ["toolRounds", 0, "_responsesItems"], "value": [1]},
                            {"op": "set", "path": ["toolRounds", 0, "_responses_items"], "value": [3]},
                            {"op": "set", "path": ["toolRounds", 0, "_anthropic_content_blocks"], "value": [4]},
                            {"op": "set", "path": ["segments", 0, "signature"], "value": "x"},
                            {"op": "set", "path": ["segments", 0], "value": {"type": "thinking", "text": "ok", "signature": "drop"}},
                            {"op": "set", "path": ["text"], "value": "keep"}
                        ]
                    }
                }
            }
        }
    });
    strip_provider_replay(&mut change);
    let body = &change["payload"]["event"]["payload"];
    assert_eq!(body["projection"]["toolRounds"][0], json!({"id": "r1"}));
    assert_eq!(
        body["projection"]["segments"][0],
        json!({"type": "thinking", "text": "hi"})
    );
    let ops = body["projectionPatch"]["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[0]["value"], json!({"type": "thinking", "text": "ok"}));
    assert_eq!(ops[1]["value"], json!("keep"));
}

struct EmptySyncStore;
impl ConversationSyncStore for EmptySyncStore {
    fn changes(
        &self,
        _request: &ChangesRequest,
        _cancellation: Option<&Cancellation>,
    ) -> Result<Option<Value>, SyncStorageError> {
        Ok(None)
    }
}

#[test]
fn build_changes_page_folds_legacy_initiator_in_turn_upsert_and_attempt_events() {
    let stored = json!({
        "head": 2,
        "authorityEpoch": EPOCH,
        "headDigest": DIGEST,
        "anchorDigest": Value::Null,
        "hasMore": false,
        "changeDigests": [DIGEST, DIGEST],
        "events": [
            {
                "type": "turn.upsert",
                "syncSeq": 1,
                "payload": {
                    "turns": [{
                        "turnId": "t-1",
                        "projection": {
                            "content": "operator notice",
                            "initiator": "operator"
                        }
                    }]
                }
            },
            {
                "type": "attempt.event",
                "syncSeq": 2,
                "payload": {
                    "event": {
                        "payload": {
                            "projection": {
                                "content": "proactive update",
                                "initiator": "proactive",
                                "_proactiveTaskId": "sched-1"
                            },
                            "projectionPatch": {
                                "version": 1,
                                "baseRevision": 1,
                                "targetRevision": 2,
                                "operations": [
                                    {"op": "set", "path": ["initiator"], "value": "operator"},
                                    {"op": "set", "path": ["content"], "value": "updated"}
                                ]
                            }
                        }
                    }
                }
            }
        ]
    });
    let page = build_changes_page(
        "conv-1",
        7,
        &ReplayPosition::start(),
        &stored,
        PayloadOptions::default(),
        &EmptySyncStore,
    )
    .expect("builds page");
    let upsert_proj = &page.events[0]["payload"]["turns"][0]["projection"];
    assert!(
        upsert_proj.get("initiator").is_none(),
        "turn.upsert must not emit top-level initiator: {upsert_proj}"
    );
    assert_eq!(
        upsert_proj["origin"],
        json!({"blockId": "origin", "initiator": "operator"})
    );

    let attempt_body = &page.events[1]["payload"]["event"]["payload"];
    assert!(
        attempt_body["projection"].get("initiator").is_none(),
        "attempt.event projection must not emit top-level initiator: {}",
        attempt_body["projection"]
    );
    assert_eq!(
        attempt_body["projection"]["origin"],
        json!({
            "blockId": "origin",
            "initiator": "proactive",
            "scheduledTaskId": "sched-1"
        })
    );
    let ops = attempt_body["projectionPatch"]["operations"]
        .as_array()
        .unwrap();
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[0]["path"], json!(["origin"]));
    assert_eq!(
        ops[0]["value"],
        json!({"blockId": "origin", "initiator": "operator"})
    );
    assert_eq!(ops[1]["path"], json!(["content"]));
}

#[test]
fn build_changes_page_enforces_wire_hygiene_across_upserts_and_patches() {
    let long_attempted = "x".repeat(320);
    let stored = json!({
        "head": 2,
        "authorityEpoch": EPOCH,
        "headDigest": DIGEST,
        "anchorDigest": Value::Null,
        "hasMore": false,
        "changeDigests": [DIGEST, DIGEST],
        "events": [
            {
                "type": "turn.upsert",
                "syncSeq": 1,
                "payload": {
                    "turns": [{
                        "turnId": "t-legacy",
                        "projection": {
                            "text": "steer fallback",
                            "author": {"actor": "virtual_user"},
                            "_steerFallback": true,
                            "origin": {"blockId": "origin", "initiator": "coordinator_wake"},
                            "_userSteerInjects": [{
                                "blockId": "user-steer:cmd-1",
                                "commandId": "cmd-1",
                                "count": 1,
                                "previews": [{"text": "redirect"}],
                                "author": {"actor": "human", "origin": {"initiator": "coordinator_wake"}}
                            }],
                            "toolRounds": [{
                                "id": "r1",
                                "_rejected": {
                                    "toolName": "edit_file",
                                    "reason": "no match",
                                    "attempted": long_attempted
                                }
                            }]
                        }
                    }]
                }
            },
            {
                "type": "attempt.event",
                "syncSeq": 2,
                "payload": {
                    "event": {
                        "payload": {
                            "projectionPatch": {
                                "version": 1,
                                "baseRevision": 1,
                                "targetRevision": 2,
                                "operations": [
                                    {"op": "set", "path": ["text"], "value": "legacy"},
                                    {"op": "set", "path": ["author"], "value": {"actor": "human"}},
                                    {"op": "set", "path": ["_steerFallback"], "value": true},
                                    {"op": "set", "path": ["origin", "initiator"], "value": "coordinator_wake"},
                                    {"op": "set", "path": ["toolRounds", 0, "_rejected", "attempted"], "value": "z".repeat(400)},
                                    {"op": "set", "path": ["_userSteerInjects", 0], "value": {
                                        "blockId": "user-steer:cmd-2",
                                        "commandId": "cmd-2",
                                        "count": 1,
                                        "previews": [{"text": "patch steer"}],
                                        "author": {"actor": "human"}
                                    }}
                                ]
                            }
                        }
                    }
                }
            }
        ]
    });
    let page = build_changes_page(
        "conv-1",
        7,
        &ReplayPosition::start(),
        &stored,
        PayloadOptions::default(),
        &EmptySyncStore,
    )
    .expect("builds page");
    let upsert_proj = &page.events[0]["payload"]["turns"][0]["projection"];
    assert_eq!(upsert_proj["content"], json!("steer fallback"));
    assert!(upsert_proj.get("text").is_none());
    assert!(upsert_proj.get("author").is_none());
    assert!(upsert_proj.get("_steerFallback").is_none());
    assert_eq!(upsert_proj["origin"]["initiator"], json!("proactive"));
    assert_eq!(
        upsert_proj["_userSteerInjects"][0]["author"]["text"],
        json!("redirect")
    );
    assert_eq!(
        upsert_proj["_userSteerInjects"][0]["author"]["origin"]["initiator"],
        json!("proactive")
    );
    assert_eq!(
        upsert_proj["toolRounds"][0]["_rejected"]["attempted"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        tofu_contracts::turn_steer::TOOL_REJECTION_ATTEMPTED_MAX_CHARS
    );

    let ops = page.events[1]["payload"]["event"]["payload"]["projectionPatch"]["operations"]
        .as_array()
        .unwrap();
    assert_eq!(
        ops.len(),
        3,
        "undeclared text/author/_steerFallback ops must be dropped: {ops:?}"
    );
    assert_eq!(ops[0]["path"], json!(["origin", "initiator"]));
    assert_eq!(ops[0]["value"], json!("proactive"));
    assert_eq!(
        ops[1]["path"],
        json!(["toolRounds", 0, "_rejected", "attempted"])
    );
    assert_eq!(
        ops[1]["value"].as_str().unwrap().chars().count(),
        tofu_contracts::turn_steer::TOOL_REJECTION_ATTEMPTED_MAX_CHARS
    );
    assert_eq!(ops[2]["value"]["author"]["text"], json!("patch steer"));
}

#[test]
fn build_changes_page_strips_undeclared_origin_source_turn_id_without_top_level_initiator() {
    let stored = json!({
        "head": 2,
        "authorityEpoch": EPOCH,
        "headDigest": DIGEST,
        "anchorDigest": Value::Null,
        "hasMore": false,
        "changeDigests": [DIGEST, DIGEST],
        "events": [
            {
                "type": "turn.upsert",
                "syncSeq": 1,
                "payload": {
                    "turns": [{
                        "turnId": "t-corrupt-origin",
                        "projection": {
                            "content": "router relay wake",
                            "origin": {
                                "initiator": "peer",
                                "sourceTurnId": "relay-task-123",
                                "sourceConversationId": "conv-src"
                            }
                        }
                    }]
                }
            },
            {
                "type": "attempt.event",
                "syncSeq": 2,
                "payload": {
                    "event": {
                        "payload": {
                            "projectionPatch": {
                                "version": 1,
                                "baseRevision": 1,
                                "targetRevision": 2,
                                "operations": [
                                    {
                                        "op": "set",
                                        "path": ["origin"],
                                        "value": {
                                            "initiator": "peer",
                                            "sourceTurnId": "relay-task-456"
                                        }
                                    },
                                    {
                                        "op": "set",
                                        "path": ["origin", "sourceTurnId"],
                                        "value": "relay-task-789"
                                    }
                                ]
                            }
                        }
                    }
                }
            }
        ]
    });
    let page = build_changes_page(
        "conv-1",
        7,
        &ReplayPosition::start(),
        &stored,
        PayloadOptions::default(),
        &EmptySyncStore,
    )
    .expect("builds page");
    let upsert_origin = &page.events[0]["payload"]["turns"][0]["projection"]["origin"];
    assert_eq!(
        upsert_origin,
        &json!({
            "blockId": "origin",
            "initiator": "peer",
            "sourceConversationId": "conv-src"
        })
    );
    let ops = page.events[1]["payload"]["event"]["payload"]["projectionPatch"]["operations"]
        .as_array()
        .unwrap();
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0]["path"], json!(["origin"]));
    assert_eq!(
        ops[0]["value"],
        json!({"blockId": "origin", "initiator": "peer"})
    );
}

#[tokio::test]
async fn handle_multiplexed_batches_initial_changes_into_one_query_many_across_15_conversations() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::atomic::AtomicUsize;

    struct CountingMuxSyncStore {
        use_async_batch: bool,
        single_calls: AtomicUsize,
        batch_calls: AtomicUsize,
        batch_sizes: Mutex<Vec<usize>>,
    }

    impl CountingMuxSyncStore {
        fn eval_one(&self, req: &ChangesRequest) -> Result<Option<Value>, SyncStorageError> {
            assert_eq!(req.user_id, 7);
            if req.conversation_id == "conv-missing" {
                return Ok(None);
            }
            if req.conversation_id == "conv-forbidden" {
                return Err(SyncStorageError::new(
                    "database_forbidden",
                    "owner mismatch",
                    false,
                ));
            }
            Ok(Some(json!({
                "head": 1,
                "authorityEpoch": EPOCH,
                "headDigest": DIGEST,
                "anchorDigest": Value::Null,
                "hasMore": false,
                "changeDigests": [DIGEST],
                "events": [{
                    "type": "turn.upsert",
                    "syncSeq": 1,
                    "conversationId": req.conversation_id,
                    "payload": {
                        "turns": [{
                            "turnId": format!("t-{}", req.conversation_id),
                            "projection": {"content": format!("hello-{}", req.conversation_id)}
                        }]
                    }
                }]
            })))
        }
    }

    impl ConversationSyncStore for CountingMuxSyncStore {
        fn changes(
            &self,
            request: &ChangesRequest,
            _cancellation: Option<&Cancellation>,
        ) -> Result<Option<Value>, SyncStorageError> {
            self.single_calls.fetch_add(1, Ordering::SeqCst);
            self.eval_one(request)
        }

        fn changes_batch(
            &self,
            requests: &[ChangesRequest],
            _cancellation: Option<&Cancellation>,
        ) -> Vec<Result<Option<Value>, SyncStorageError>> {
            self.batch_calls.fetch_add(1, Ordering::SeqCst);
            self.batch_sizes.lock().unwrap().push(requests.len());
            requests.iter().map(|req| self.eval_one(req)).collect()
        }

        fn changes_async<'a>(
            &'a self,
            request: &'a ChangesRequest,
            _cancellation: Option<Arc<Cancellation>>,
        ) -> Option<
            std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<Option<Value>, SyncStorageError>>
                        + Send
                        + 'a,
                >,
            >,
        > {
            if !self.use_async_batch {
                return None;
            }
            Some(Box::pin(async move {
                self.single_calls.fetch_add(1, Ordering::SeqCst);
                self.eval_one(request)
            }))
        }

        fn changes_batch_async<'a>(
            &'a self,
            requests: &'a [ChangesRequest],
            _cancellation: Option<Arc<Cancellation>>,
        ) -> Option<
            std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Vec<Result<Option<Value>, SyncStorageError>>>
                        + Send
                        + 'a,
                >,
            >,
        > {
            if !self.use_async_batch {
                return None;
            }
            Some(Box::pin(async move {
                self.batch_calls.fetch_add(1, Ordering::SeqCst);
                self.batch_sizes.lock().unwrap().push(requests.len());
                requests.iter().map(|req| self.eval_one(req)).collect()
            }))
        }
    }

    let principal = AuthContext {
        key_id: "k-mux".to_owned(),
        name: "mux-test".to_owned(),
        scopes: BTreeSet::from(["conversations".to_owned()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(7),
        account_user_id: "7".to_owned(),
        tenant_id: Some("default".to_owned()),
    };

    let mut streams_spec = Vec::new();
    for i in 0..13 {
        streams_spec.push(json!({
            "conversationId": format!("conv-{i:02}"),
            "streamGeneration": 1,
        }));
    }
    streams_spec.push(json!({
        "conversationId": "conv-missing",
        "streamGeneration": 1,
    }));
    streams_spec.push(json!({
        "conversationId": "conv-forbidden",
        "streamGeneration": 1,
    }));
    assert_eq!(streams_spec.len(), 15);
    let raw_streams = serde_json::to_string(&streams_spec).unwrap();
    let query = format!(
        "streamClientId=client-mux&streams={}",
        url::form_urlencoded::byte_serialize(raw_streams.as_bytes()).collect::<String>()
    );

    for use_async_batch in [true, false] {
        let store = Arc::new(CountingMuxSyncStore {
            use_async_batch,
            single_calls: AtomicUsize::new(0),
            batch_calls: AtomicUsize::new(0),
            batch_sizes: Mutex::new(Vec::new()),
        });
        let sse = ConversationSse::with_config(
            store.clone(),
            ConversationSseConfig {
                heartbeat_interval: Duration::from_secs(60),
                watch_backoff: Duration::from_millis(50),
                server_boot_id: "boot-test".to_owned(),
            },
        );

        let resp = sse
            .handle_multiplexed(Some(&query), Some(&principal), "req-mux-15")
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.into_body();

        let mut seen_upserts: BTreeMap<usize, Value> = BTreeMap::new();
        let mut seen_closed: BTreeMap<usize, Value> = BTreeMap::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while seen_upserts.len() + seen_closed.len() < 15 {
            let frame = tokio::time::timeout_at(deadline, body.frame())
                .await
                .expect("timed out waiting for multiplexed SSE frames")
                .expect("stream ended early")
                .expect("frame ok");
            let bytes = frame.into_data().expect("data frame");
            let text = std::str::from_utf8(&bytes).unwrap();
            let event_type = text
                .lines()
                .find_map(|line| line.strip_prefix("event: "))
                .unwrap_or("");
            let data_lines: Vec<&str> = text
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .collect();
            if data_lines.len() < 2 {
                continue;
            }
            let index: usize = data_lines[0].parse().unwrap();
            let payload: Value = serde_json::from_str(data_lines[1]).unwrap();
            match event_type {
                "turn.upsert" => {
                    seen_upserts.insert(index, payload);
                }
                "stream.closed" => {
                    seen_closed.insert(index, payload);
                }
                _ => {}
            }
        }
        drop(body);

        assert_eq!(
            store.batch_calls.load(Ordering::SeqCst),
            1,
            "use_async_batch={use_async_batch}: expected exactly 1 initial batch read"
        );
        assert_eq!(*store.batch_sizes.lock().unwrap(), vec![15]);
        assert_eq!(
            store.single_calls.load(Ordering::SeqCst),
            0,
            "use_async_batch={use_async_batch}: expected 0 uncoalesced single changes RPCs"
        );
        assert_eq!(seen_upserts.len(), 13);
        for i in 0..13 {
            let ev = &seen_upserts[&i];
            assert_eq!(
                ev["payload"]["turns"][0]["projection"]["content"],
                json!(format!("hello-conv-{i:02}"))
            );
        }
        assert_eq!(seen_closed[&13]["status"], json!(404));
        assert_eq!(seen_closed[&13]["code"], json!("not_found"));
        assert_eq!(seen_closed[&14]["status"], json!(403));
        assert_eq!(seen_closed[&14]["code"], json!("database_forbidden"));
    }
}

#[test]
fn wake_broker_invalidate_clears_latest_sequence_and_close_all_drains() {
    let broker = ConversationWakeBroker::new();
    let sub = broker.subscribe(7, "conv-reset", "p1", "", 0);
    // Advance watermark to sequence 10.
    broker.wake(7, "conv-reset", Some(10));
    assert!(sub.wake_pending.swap(false, Ordering::AcqRel));
    // Lower sequence is suppressed before invalidation.
    broker.wake(7, "conv-reset", Some(2));
    assert!(!sub.wake_pending.load(Ordering::Acquire));

    // Invalidation clears latest_sequence so post-epoch sequence 1 wakes cleanly.
    broker.invalidate(Some(&[(7, "conv-reset".to_owned())]));
    assert!(sub.wake_pending.swap(false, Ordering::AcqRel));
    broker.wake(7, "conv-reset", Some(1));
    assert!(sub.wake_pending.swap(false, Ordering::AcqRel));

    // Closing the last subscription prunes the empty owner shard.
    sub.close("done");
    assert!(!broker.owners.read().unwrap().contains_key(&7));

    // `close_all` engages the draining fence so late subscribers close immediately.
    broker.close_all("server_shutdown");
    let late = broker.subscribe(7, "conv-late", "p1", "", 0);
    assert!(late.is_closed());
    assert_eq!(late.close_reason(), "server_shutdown");
}

#[test]
fn prepare_changes_page_rejects_missing_and_non_monotonic_sync_seq_and_decodes_percent_once() {
    let after = ReplayPosition {
        sequence: 5,
        epoch: "epoch-1".to_owned(),
        digest: "a".repeat(32),
    };
    let stored_missing = json!({
        "head": 6,
        "authorityEpoch": "epoch-1",
        "headDigest": "b".repeat(32),
        "anchorDigest": "a".repeat(32),
        "events": [{"type": "turn.upsert"}],
        "changeDigests": ["b".repeat(32)],
    });
    assert!(prepare_changes_page(
        "conv-1",
        7,
        &after,
        stored_missing.as_object().unwrap(),
        PayloadOptions::default()
    )
    .is_err());

    let stored_non_mono = json!({
        "head": 6,
        "authorityEpoch": "epoch-1",
        "headDigest": "b".repeat(32),
        "anchorDigest": "a".repeat(32),
        "events": [{"type": "turn.upsert", "syncSeq": 5}],
        "changeDigests": ["b".repeat(32)],
    });
    assert!(prepare_changes_page(
        "conv-1",
        7,
        &after,
        stored_non_mono.as_object().unwrap(),
        PayloadOptions::default()
    )
    .is_err());

    // Percent-decoding runs at most once and rejects invalid UTF-8 strictly.
    assert_eq!(decode_proxy_json_value("%5B%7B%7D%5D").unwrap(), "[{}]");
    // Double-encoded `%255B` is decoded only once to `%5B`, never looped O(N^2).
    assert_eq!(decode_proxy_json_value("%255B").unwrap(), "%5B");
    assert!(decode_proxy_json_value("%FF%FE").is_err());
    assert!(decode_proxy_json_value("%ZZ").is_err());
}
