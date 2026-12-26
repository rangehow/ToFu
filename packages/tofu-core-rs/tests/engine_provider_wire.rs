use serde_json::{json, Value};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::ports::{ProviderPort, ProviderRequest, StreamItem};
use tofu_core_rs::engine::provider_wire::*;
use tofu_core_rs::engine::types::{Message, ProviderOutcome, Role, ToolCall};
use tofu_core_rs::route::RouteSpec;
use tofu_core_rs::stream::StreamOutcome;
use tofu_core_rs::wire::{Protocol, SealedRequest};

fn options(protocol: Protocol) -> RequestOptions<'static> {
    RequestOptions {
        protocol,
        route: RouteSpec::plain("http://127.0.0.1:1/v1", "scratch-key"),
        max_tokens: 64,
        temperature: None,
        tools: None,
        reasoning: None,
    }
}

fn request() -> ProviderRequest {
    ProviderRequest::new(
        "gpt-4.1".into(),
        vec![Message::text(Role::User, "hello")],
        1,
        true,
    )
}

#[test]
fn summary_wire_omits_the_sessions_tool_catalog() {
    let tools = [json!({"type":"function","function":{
        "name":"lookup","description":"Find a fixture","parameters":{"type":"object"}
    }})];
    let mut options = options(Protocol::OpenAi);
    options.tools = Some(&tools);
    let mut request = request();
    let reply = prepare(&request, &options).unwrap();
    let reply: Value = serde_json::from_slice(&reply.sealed.payload).unwrap();
    assert_eq!(reply["tools"][0]["function"]["name"], "lookup");

    request.allow_tools = false;
    let summary = prepare(&request, &options).unwrap();
    let summary: Value = serde_json::from_slice(&summary.sealed.payload).unwrap();
    assert!(summary.get("tools").is_none());
}

fn frame(value: Value) -> String {
    format!("data: {value}\n\n")
}
fn text_frame(text: &str) -> String {
    frame(json!({"choices":[{"delta":{"content":text}}]}))
}
fn finish_frame(reason: &str) -> String {
    frame(json!({"choices":[{"delta":{},"finish_reason":reason}]}))
}
fn response(body: impl Into<Vec<u8>>) -> TransportResponse {
    TransportResponse {
        status: Some(200),
        body: body.into(),
        failure: None,
    }
}
fn decoded(body: String) -> ProviderReport {
    decode(
        &prepare(&request(), &options(Protocol::OpenAi)).unwrap(),
        response(body),
        "trace",
    )
}

#[test]
fn openai_round_preserves_the_resolved_chat_endpoint() {
    for (protocol, base, expected) in [
        (
            Protocol::OpenAi,
            "http://127.0.0.1:1/v1/",
            "http://127.0.0.1:1/v1/chat/completions",
        ),
        (
            Protocol::OpenAi,
            "http://127.0.0.1:1/v1/?profile=local",
            "http://127.0.0.1:1/v1/chat/completions?profile=local",
        ),
        (
            Protocol::OpenAi,
            "http://127.0.0.1:1/v1/chat/completions",
            "http://127.0.0.1:1/v1/chat/completions",
        ),
        (
            Protocol::OpenAi,
            "http://127.0.0.1:1/v1/chat/completions/?profile=local",
            "http://127.0.0.1:1/v1/chat/completions/?profile=local",
        ),
        (
            Protocol::Anthropic,
            "http://127.0.0.1:1/v1/",
            "http://127.0.0.1:1/v1/messages",
        ),
        (
            Protocol::Anthropic,
            "http://127.0.0.1:1/v1/messages",
            "http://127.0.0.1:1/v1/messages",
        ),
    ] {
        let mut options = options(protocol);
        options.route = RouteSpec::plain(base, "scratch-key");
        assert_eq!(prepare(&request(), &options).unwrap().sealed.url, expected);
    }
}

#[test]
fn seals_canonical_history_and_selected_protocol() {
    let mut req = request();
    req.messages
        .push(std::sync::Arc::new(Message::text(Role::User, "world")));
    for (protocol, suffix) in [
        (Protocol::OpenAi, "chat/completions"),
        (Protocol::Anthropic, "messages"),
        (Protocol::Responses, "responses"),
    ] {
        let prepared = prepare(&req, &options(protocol)).unwrap();
        assert!(prepared.sealed.url.ends_with(suffix));
        let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
        assert_eq!(payload["model"], "gpt-4.1");
        assert_eq!(payload["stream"], true);
        if protocol == Protocol::OpenAi {
            assert_eq!(
                payload["messages"],
                json!([{"role":"user","content":"hello\n\nworld"}])
            );
        }
    }
    let call = ToolCall {
        id: "call-1".into(),
        name: "lookup".into(),
        arguments: "{\"q\":1}".into(),
    };
    let mut message = Message::text(Role::Assistant, String::new());
    message.tool_calls = vec![call.clone()];
    req.messages.push(std::sync::Arc::new(message));
    req.messages
        .push(std::sync::Arc::new(Message::tool_result(&call.id, "found")));
    let prepared = prepare(&req, &options(Protocol::OpenAi)).unwrap();
    let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
    assert_eq!(
        payload["messages"][1]["tool_calls"][0]["function"]["arguments"],
        call.arguments
    );
    assert_eq!(payload["messages"][2]["tool_call_id"], call.id);
}

#[test]
fn completion_preserves_tool_arguments_finish_and_usage() {
    let usage = json!({"prompt_tokens":17,"completion_tokens":4,"prompt_tokens_details":{"cached_tokens":8}});
    let body = text_frame("checking")
        + &frame(
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"lookup","arguments":"{\"q\":"}}]}}]}),
        )
        + &frame(
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]},"finish_reason":"tool_calls"}]}),
        )
        + &frame(json!({"choices":[],"usage":usage}))
        + "data: [DONE]\n\n";
    let report = decoded(body);
    match report.outcome {
        ProviderOutcome::Completed {
            text,
            tool_calls,
            finish_reason,
            usage: actual,
            ..
        } => {
            assert_eq!(text, "checking");
            assert_eq!(finish_reason, "tool_calls");
            assert_eq!(
                tool_calls,
                vec![ToolCall {
                    id: "c".into(),
                    name: "lookup".into(),
                    arguments: "{\"q\":1}".into()
                }]
            );
            assert_eq!(actual["prompt_tokens"], 17);
            assert_eq!(actual["completion_tokens"], 4);
            assert_eq!(actual["prompt_tokens_details"]["cached_tokens"], 8);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn refuses_malformed_unfinished_done_only_and_unknown_finishes() {
    for body in [
        text_frame("partial"),
        text_frame("partial") + "data: [DONE]\n\n",
        text_frame("partial") + "data: not-json\n\n" + &finish_frame("stop"),
    ] {
        let report = decoded(body);
        assert!(
            matches!(report.outcome, ProviderOutcome::Dropped {partial_text, ..} if partial_text == "partial")
        );
        assert!(matches!(
            report.parsed,
            Some(Ok(StreamOutcome::Finished(_)))
        ));
    }
    assert!(matches!(
        decoded(text_frame("x") + &finish_frame("invented")).outcome,
        ProviderOutcome::Internal { .. }
    ));
}

#[test]
fn preserves_refusal_raised_and_http_error_evidence() {
    assert!(
        matches!(decoded(text_frame("unsafe")+&finish_frame("content_filter")).outcome,ProviderOutcome::ContentFilter {partial_text,..} if partial_text=="unsafe")
    );
    let report = decoded(
        text_frame("partial")
            + &frame(json!({"error":{"code":429,"message":"rate limit exceeded"}})),
    );
    assert!(
        matches!(
            report.outcome,
            ProviderOutcome::HttpError { status: 429, .. }
        ),
        "{:?}",
        report.outcome
    );
    assert!(matches!(report.parsed, Some(Ok(StreamOutcome::Raised(_)))));
    assert!(String::from_utf8(report.response.body)
        .unwrap()
        .contains("partial"));
    let prepared = prepare(&request(), &options(Protocol::OpenAi)).unwrap();
    let report = decode(
        &prepared,
        TransportResponse {
            status: Some(503),
            body: b"unavailable".to_vec(),
            failure: None,
        },
        "trace",
    );
    assert_eq!(
        report.outcome,
        ProviderOutcome::HttpError {
            status: 503,
            detail: "unavailable".into(),
            partial_text: String::new()
        }
    );
}

struct Script(TransportResponse);
impl TransportPort for Script {
    fn exchange(&self, _: &SealedRequest, _: &str, _: &CancelToken) -> TransportResponse {
        self.0.clone()
    }
}

#[test]
fn callbacks_are_buffered_and_cancellation_never_emits_tools() {
    let adapter = WireProvider {
        model: "gpt-4.1",
        transport: Script(response(text_frame("ok") + &finish_frame("stop"))),
        options: options(Protocol::OpenAi),
        trace_id: "trace".into(),
    };
    let mut items = Vec::new();
    assert!(matches!(
        adapter.stream(
            &request(),
            &mut |item| items.push(item),
            &CancelToken::new()
        ),
        ProviderOutcome::Completed { .. }
    ));
    assert_eq!(items, vec![StreamItem::Text("ok".into())]);
    let cancel = CancelToken::new();
    cancel.cancel("user_stop");
    items.clear();
    assert!(matches!(
        adapter.stream(&request(), &mut |item| items.push(item), &cancel),
        ProviderOutcome::Cancelled { .. }
    ));
    assert!(items.is_empty());
}

#[test]
fn scratch_provider_midstream_disconnect_is_not_retried_or_completed() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let mut line = String::new();
        let mut length = 0;
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["model"], "gpt-4.1");
        let partial = text_frame("before fault");
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            partial.len() + 500,
            partial
        )
        .unwrap();
    });
    struct Scratch(std::net::SocketAddr);
    impl TransportPort for Scratch {
        fn exchange(&self, request: &SealedRequest, _: &str, _: &CancelToken) -> TransportResponse {
            let mut socket = TcpStream::connect(self.0).unwrap();
            write!(socket,"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",request.payload.len()).unwrap();
            socket.write_all(&request.payload).unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = Vec::new();
            reader.read_to_end(&mut body).unwrap();
            TransportResponse {
                status: Some(200),
                body,
                failure: Some(TransportFailure::DeliveryUnknown(
                    "Content-Length body truncated".into(),
                )),
            }
        }
    }
    let adapter = WireProvider {
        model: "gpt-4.1",
        transport: Scratch(address),
        options: options(Protocol::OpenAi),
        trace_id: "scratch".into(),
    };
    let mut items = Vec::new();
    assert_eq!(
        adapter.stream(
            &request(),
            &mut |item| items.push(item),
            &CancelToken::new()
        ),
        ProviderOutcome::Dropped {
            partial_text: "before fault".into(),
            detail: delivery_unknown_outcome_detail("Content-Length body truncated"),
        }
    );
    assert!(items.is_empty());
    server.join().unwrap();
}

#[test]
fn adapter_retains_every_python_stream_oracle_result() {
    let golden: Value = serde_json::from_str(include_str!("fixtures/stream_golden.json")).unwrap();
    for case in golden["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut req = request();
        req.model = case["model"].as_str().unwrap().into();
        let mut opts = options(Protocol::parse(case["protocol"].as_str().unwrap()).unwrap());
        opts.max_tokens = golden["max_tokens"].as_u64().unwrap_or(0);
        // Preparing every fixture model would also exercise unrelated reasoning
        // admission; here the oracle isolates the parser binding contract.
        let prepared = PreparedRequest {
            sealed: prepare(&request(), &opts).unwrap().sealed,
            protocol: opts.protocol,
            model: req.model,
            max_tokens: opts.max_tokens as i64,
            claude_tool_name_map: std::collections::HashMap::new(),
            responses_account_hint: None,
        };
        let report = decode(
            &prepared,
            response(case["sse"].as_str().unwrap()),
            golden["trace_id"].as_str().unwrap(),
        );
        let actual = report.parsed.unwrap().unwrap().to_json();
        assert_eq!(actual, case["expected"], "{name}");
        if let Some(state) = actual["state"].as_str() {
            if state != "provider_finished" {
                assert!(
                    matches!(report.outcome, ProviderOutcome::Dropped { .. }),
                    "{name}: {:?}",
                    report.outcome
                );
            } else if actual["is_model_refusal"] == true {
                assert!(
                    matches!(report.outcome, ProviderOutcome::ContentFilter { .. }),
                    "{name}: {:?}",
                    report.outcome
                );
            }
        }
    }
}

#[test]
fn refuses_unrepresentable_replay_and_checks_late_cancellation() {
    let reasoning =
        frame(json!({"choices":[{"delta":{"reasoning_content":"private","content":"answer"}}]}))
            + &finish_frame("stop");
    let report = decoded(reasoning);
    assert!(matches!(report.outcome, ProviderOutcome::Internal { .. }));
    assert!(report.parsed.unwrap().unwrap().to_json()["message"]
        .get("reasoning_content")
        .is_some());
    struct CancelDuringRead;
    impl TransportPort for CancelDuringRead {
        fn exchange(&self, _: &SealedRequest, _: &str, cancel: &CancelToken) -> TransportResponse {
            cancel.cancel("user_stop");
            response(text_frame("partial") + &finish_frame("stop"))
        }
    }
    let adapter = WireProvider {
        model: "gpt-4.1",
        transport: CancelDuringRead,
        options: options(Protocol::OpenAi),
        trace_id: "trace".into(),
    };
    let mut items = Vec::new();
    assert_eq!(
        adapter.stream(
            &request(),
            &mut |item| items.push(item),
            &CancelToken::new()
        ),
        ProviderOutcome::Cancelled {
            partial_text: "partial".into()
        }
    );
    assert!(items.is_empty());
}

#[test]
fn per_call_wire_extras_complete_and_replay_the_gemini_signature() {
    // `caller` (programmatic callers) and `extra_content.google.
    // thought_signature` (Gemini) are fields the stream parser itself
    // converges into the finished message; refusing the round for them
    // settled a live Turn as `internal`. They must complete, and the
    // signature must fold into the reasoning channel prepare() already
    // replays onto the first tool call.
    let body = frame(json!({"choices":[{"delta":{"tool_calls":[
        {"index":"1","id":"call_s","type":"function",
         "function":{"name":"read_files","arguments":"{}"},
         "caller":{"type":"program"},
         "extra_content":{"google":{"thought_signature":"sig"}}}]},"finish_reason":null}]}))
        + &finish_frame("tool_calls");
    let report = decoded(body);
    let ProviderOutcome::Completed {
        tool_calls,
        reasoning_blocks,
        ..
    } = &report.outcome
    else {
        panic!(
            "per-call wire extras must complete, got {:?}",
            report.outcome
        );
    };
    assert_eq!(
        tool_calls,
        &[ToolCall {
            id: "call_s".into(),
            name: "read_files".into(),
            arguments: "{}".into()
        }]
    );
    assert_eq!(reasoning_blocks.len(), 1);
    assert_eq!(reasoning_blocks[0].signature.as_deref(), Some("sig"));

    // The folded signature replays onto the first tool call for Gemini.
    let mut next = request();
    let mut assistant = Message::text(Role::Assistant, "");
    assistant.tool_calls = tool_calls.clone();
    assistant.reasoning_blocks = reasoning_blocks.clone();
    next.messages.push(std::sync::Arc::new(assistant));
    next.messages.push(std::sync::Arc::new(Message::tool_result(
        "call_s", "result",
    )));
    let prepared = prepare(&next, &options(Protocol::Gemini)).unwrap();
    let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
    let first_call_part = payload["contents"][1]["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part.get("functionCall").is_some())
        .expect("functionCall part");
    assert_eq!(first_call_part["thoughtSignature"], "sig");
    assert!(first_call_part["functionCall"]
        .get("thoughtSignature")
        .is_none());
}

#[test]
fn replay_refusal_names_the_offending_finish_reason() {
    let report = decoded(text_frame("x") + &finish_frame("invented"));
    assert!(
        matches!(
            &report.outcome,
            ProviderOutcome::Internal { detail }
                if detail.contains("finish_reason=invented")
                    && detail.contains("message_keys=[role,content]")
        ),
        "{:?}",
        report.outcome
    );
}

#[test]
fn fixed_route_rejects_model_switch_before_transport() {
    struct NoSend;
    impl TransportPort for NoSend {
        fn exchange(&self, _: &SealedRequest, _: &str, _: &CancelToken) -> TransportResponse {
            panic!("unsupported model must never reach this route")
        }
    }
    let adapter = WireProvider {
        model: "gpt-4.1",
        transport: NoSend,
        options: options(Protocol::OpenAi),
        trace_id: "trace".into(),
    };
    let mut req = request();
    req.model = "other-provider-model".into();
    assert!(matches!(
        adapter.exchange(&req, &CancelToken::new()),
        Err(tofu_core_rs::canonical::Error::Unsupported(_))
    ));
}

#[test]
fn gateway_450_is_not_a_model_refusal() {
    let report = decoded(frame(
        json!({"error":{"code":450,"message":"blocked by gateway policy"}}),
    ));
    assert!(
        matches!(
            report.outcome,
            ProviderOutcome::HttpError { status: 450, .. }
        ),
        "{:?}",
        report.outcome
    );
    assert_eq!(
        report.parsed.unwrap().unwrap().to_json()["error"]["class"],
        "ContentFilterError"
    );
}

fn read_http_post_request(socket: &mut std::net::TcpStream) -> Value {
    use std::io::{BufRead, BufReader, Read};
    let mut reader = BufReader::new(socket.try_clone().unwrap());
    let mut line = String::new();
    let mut length = 0usize;
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn write_http_chunk(socket: &mut std::net::TcpStream, payload: &str) {
    use std::io::Write;
    write!(socket, "{:x}\r\n{}\r\n", payload.len(), payload).unwrap();
    socket.flush().unwrap();
}

#[test]
fn metered_openai_stream_requires_exact_complete_wire_usage() {
    let prepared = prepare(&request(), &options(Protocol::OpenAi)).unwrap();
    let usage = json!({
        "prompt_tokens":91,"completion_tokens":7,"total_tokens":98,
        "prompt_tokens_details":{"cached_tokens":17}
    });
    let terminal = finish_frame("tool_calls");
    let usage_frame = frame(json!({"choices":[],"usage":usage}));
    let different_usage = frame(json!({"choices":[],"usage":{
        "prompt_tokens":92,"completion_tokens":7,"total_tokens":99
    }}));
    let done = "data: [DONE]\n\n";
    let tool_call = frame(json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0,"id":"tool-1","type":"function","function":{"name":"lookup","arguments":"{}"}
    }]}}]}));
    for (case, tail, expected) in [
        ("complete", format!("{terminal}{usage_frame}{done}"), true),
        (
            "identical usage",
            format!("{terminal}{usage_frame}{usage_frame}{done}"),
            true,
        ),
        ("missing usage", format!("{terminal}{done}"), false),
        ("missing stop", format!("{terminal}{usage_frame}"), false),
        ("inferred finish", format!("{usage_frame}{done}"), false),
        (
            "changed usage",
            format!("{terminal}{usage_frame}{different_usage}{done}"),
            false,
        ),
        (
            "late usage",
            format!("{terminal}{done}{usage_frame}"),
            false,
        ),
        (
            "provider error",
            format!(
                "{terminal}{usage_frame}{}{done}",
                frame(json!({"error":{"message":"failed"}}))
            ),
            false,
        ),
    ] {
        let body = format!("{tool_call}{tail}");
        let mut stream_items = Vec::new();
        let report = stream_decode(
            &prepared,
            StreamingHttpBody {
                status: 200,
                retry_after_secs: None,
                response_meta: Default::default(),
                reader: Box::new(std::io::Cursor::new(body.into_bytes())),
            },
            "metered-tool",
            &mut |item| stream_items.push(item),
            &CancelToken::new(),
        );
        assert_eq!(
            report.verified_openai_chat_usage(Protocol::OpenAi),
            expected.then(|| usage.clone()),
            "{case}",
        );
        if expected {
            assert_eq!(report.verified_openai_chat_usage(Protocol::Responses), None);
            assert!(
                matches!(report.outcome, ProviderOutcome::Completed { tool_calls, .. }
                if tool_calls.len() == 1 && tool_calls[0].id == "tool-1")
            );
            assert!(stream_items
                .iter()
                .any(|item| matches!(item, StreamItem::ToolCall(call) if call.id == "tool-1")));
        }
    }
}

#[test]
fn one_metered_model_exchange_reports_entry_and_original_usage() {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ProviderFixture {
        attempts: AtomicUsize,
        body: Option<String>,
    }

    impl StreamingTransportPort for ProviderFixture {
        fn open_stream(
            &self,
            request: &SealedRequest,
            _: &str,
            _: &CancelToken,
        ) -> Result<StreamingHttpBody, TransportFailure> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let body: Value = serde_json::from_slice(&request.payload).unwrap();
            assert_eq!(body["stream_options"]["include_usage"], true);
            assert_eq!(body["model"], "gpt-4.1");
            assert_eq!(
                body.get("max_completion_tokens")
                    .or_else(|| body.get("max_tokens")),
                Some(&json!(16)),
            );
            let bytes = self
                .body
                .clone()
                .ok_or_else(|| TransportFailure::NotDelivered("socket lost".into()))?;
            Ok(StreamingHttpBody {
                status: 200,
                retry_after_secs: None,
                response_meta: Default::default(),
                reader: Box::new(std::io::Cursor::new(bytes.into_bytes())),
            })
        }
    }

    let usage = json!({"prompt_tokens":104,"completion_tokens":11,"total_tokens":115});
    let body = text_frame("certified") + &finish_frame("stop");
    let valid = body.clone() + &frame(json!({"choices":[],"usage":usage})) + "data: [DONE]\n\n";
    let missing_usage = body + "data: [DONE]\n\n";
    for (case, body, output_cap, entered, expected) in [
        ("complete", Some(valid), 16, true, Some(usage)),
        ("pending usage", Some(missing_usage), 16, true, None),
        ("lost after transport entry", None, 16, true, None),
        ("refused before transport", None, 0, false, None),
    ] {
        let provider = ResilientStreamingProvider {
            routes: HashMap::from([(
                "gpt-4.1".into(),
                vec![WireEndpointTarget {
                    wire_model_id: "gpt-4.1".into(),
                    base_url: "http://127.0.0.1:1/v1".into(),
                    api_key: "scratch-key".into(),
                    protocol: Protocol::OpenAi,
                    extra_headers: vec![],
                    inference_profile: None,
                    max_tokens: 64,
                    provider_id: String::new(),
                    credential_id: String::new(),
                    key_tail: String::new(),
                    ..WireEndpointTarget::default()
                }],
            )]),
            transport: ProviderFixture {
                attempts: AtomicUsize::new(0),
                body,
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "metered-chat".into(),
            sleep_fn: None,
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let mut wallet_entries = 0;
        let port: &dyn ProviderPort = &provider;
        let (_, evidence) = port.stream_authorized_metered_chat(
            &request(),
            &mut |_| {},
            &CancelToken::new(),
            output_cap,
            &mut || {
                assert_eq!(provider.transport.attempts.load(Ordering::SeqCst), 0);
                wallet_entries += 1;
                Ok(())
            },
        );
        assert_eq!(wallet_entries, usize::from(output_cap > 0), "{case}");
        assert_eq!(evidence.entered_transport, entered, "{case}");
        assert_eq!(evidence.usage, expected, "{case}");
        let attempts = provider.transport.attempts.load(Ordering::SeqCst);
        let (refused, evidence) = port.stream_authorized_metered_chat(
            &request(),
            &mut |_| {},
            &CancelToken::new(),
            16,
            &mut || Err("wallet refused".into()),
        );
        assert!(
            matches!(refused, ProviderOutcome::Internal { detail } if detail == "wallet refused")
        );
        assert!(!evidence.entered_transport);
        assert!(evidence.usage.is_none());
        assert_eq!(provider.transport.attempts.load(Ordering::SeqCst), attempts);
        assert_eq!(
            provider.transport.attempts.load(Ordering::SeqCst),
            usize::from(entered),
            "{case}"
        );
    }
}

#[test]
fn streaming_tcp_emits_first_delta_before_upstream_pause_releases() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let body = read_http_post_request(&mut socket);
        assert_eq!(body["model"], "gpt-4.1");
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .unwrap();
        // Send first SSE chunk and flush, then BLOCK until the client's on_item
        // callback proves it ALREADY received the first delta.
        write_http_chunk(&mut socket, &text_frame("first-delta "));
        release_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("client must emit first delta before server releases second chunk");
        write_http_chunk(
            &mut socket,
            &(text_frame("second-delta") + &finish_frame("stop") + "data: [DONE]\n\n"),
        );
        socket.write_all(b"0\r\n\r\n").unwrap();
        socket.flush().unwrap();
    });

    let url = format!("http://{addr}/v1");
    let adapter = StreamingWireProvider {
        model: "gpt-4.1",
        transport: Http1LoopbackTransport::new(addr).unwrap(),
        options: RequestOptions {
            protocol: Protocol::OpenAi,
            route: RouteSpec::plain(&url, "scratch-key"),
            max_tokens: 64,
            temperature: None,
            tools: None,
            reasoning: None,
        },
        trace_id: "stream-causal".into(),
    };

    let mut items = Vec::new();
    let mut released = false;
    let outcome = adapter.stream(
        &request(),
        &mut |item| {
            if !released && matches!(&item, StreamItem::Text(t) if t == "first-delta ") {
                released = true;
                release_tx.send(()).unwrap();
            }
            items.push(item);
        },
        &CancelToken::new(),
    );

    server.join().unwrap();
    assert!(
        released,
        "first delta must have arrived during upstream pause"
    );
    assert_eq!(
        items,
        vec![
            StreamItem::Text("first-delta ".into()),
            StreamItem::Text("second-delta".into()),
        ]
    );
    match outcome {
        ProviderOutcome::Completed {
            text,
            tool_calls,
            finish_reason,
            ..
        } => {
            assert_eq!(text, "first-delta second-delta");
            assert!(tool_calls.is_empty());
            assert_eq!(finish_reason, "stop");
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
fn streaming_tcp_emits_tool_call_delta_before_upstream_finishes() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let _ = read_http_post_request(&mut socket);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .unwrap();
        let chunk1 = frame(
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-stream-1","function":{"name":"lookup","arguments":"{\"q\":"}}]}}]}),
        ) + &frame(
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ok\"}"}}]}}]}),
        );
        write_http_chunk(&mut socket, &chunk1);
        release_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("client must emit completed tool call before server finishes");
        write_http_chunk(
            &mut socket,
            &(finish_frame("tool_calls") + "data: [DONE]\n\n"),
        );
        socket.write_all(b"0\r\n\r\n").unwrap();
        socket.flush().unwrap();
    });

    let url = format!("http://{addr}/v1");
    let adapter = StreamingWireProvider {
        model: "gpt-4.1",
        transport: Http1LoopbackTransport::new(addr).unwrap(),
        options: RequestOptions {
            protocol: Protocol::OpenAi,
            route: RouteSpec::plain(&url, "scratch-key"),
            max_tokens: 64,
            temperature: None,
            tools: None,
            reasoning: None,
        },
        trace_id: "stream-tool".into(),
    };

    let mut items = Vec::new();
    let mut released = false;
    let outcome = adapter.stream(
        &request(),
        &mut |item| {
            if !released
                && matches!(&item, StreamItem::ToolCall(call) if call.id == "call-stream-1")
            {
                released = true;
                release_tx.send(()).unwrap();
            }
            items.push(item);
        },
        &CancelToken::new(),
    );

    server.join().unwrap();
    assert!(released);
    assert_eq!(
        items,
        vec![StreamItem::ToolCall(ToolCall {
            id: "call-stream-1".into(),
            name: "lookup".into(),
            arguments: "{\"q\":\"ok\"}".into(),
        })]
    );
    assert!(matches!(
        outcome,
        ProviderOutcome::Completed {
            ref finish_reason,
            ref tool_calls,
            ..
        } if finish_reason == "tool_calls" && tool_calls.len() == 1
    ));
}

#[test]
fn streaming_tcp_unblocks_and_closes_cleanly_on_cancel_while_upstream_stalls() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (done_tx, done_rx) = mpsc::channel::<()>();

    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let _ = read_http_post_request(&mut socket);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .unwrap();
        write_http_chunk(&mut socket, &text_frame("before cancel"));
        // Hold socket open until the client proves it cancelled and exited.
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });

    let cancel = CancelToken::new();
    let cancel_for_cb = cancel.clone();
    let url = format!("http://{addr}/v1");
    let adapter = StreamingWireProvider {
        model: "gpt-4.1",
        transport: Http1LoopbackTransport::new(addr).unwrap(),
        options: RequestOptions {
            protocol: Protocol::OpenAi,
            route: RouteSpec::plain(&url, "scratch-key"),
            max_tokens: 64,
            temperature: None,
            tools: None,
            reasoning: None,
        },
        trace_id: "stream-cancel".into(),
    };

    let mut items = Vec::new();
    let outcome = adapter.stream(
        &request(),
        &mut |item| {
            items.push(item);
            cancel_for_cb.cancel("user_stop");
        },
        &cancel,
    );
    let _ = done_tx.send(());
    server.join().unwrap();

    assert_eq!(items, vec![StreamItem::Text("before cancel".into())]);
    assert_eq!(
        outcome,
        ProviderOutcome::Cancelled {
            partial_text: "before cancel".into()
        }
    );
}

#[test]
fn streaming_tcp_reports_midstream_chunked_disconnect_with_partial_text() {
    use std::io::Write;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let _ = read_http_post_request(&mut socket);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .unwrap();
        write_http_chunk(&mut socket, &text_frame("partial chunk"));
        // Drop connection without terminating 0\r\n\r\n chunk.
    });

    let url = format!("http://{addr}/v1");
    let adapter = StreamingWireProvider {
        model: "gpt-4.1",
        transport: Http1LoopbackTransport::new(addr).unwrap(),
        options: RequestOptions {
            protocol: Protocol::OpenAi,
            route: RouteSpec::plain(&url, "scratch-key"),
            max_tokens: 64,
            temperature: None,
            tools: None,
            reasoning: None,
        },
        trace_id: "stream-drop".into(),
    };

    let mut items = Vec::new();
    let outcome = adapter.stream(
        &request(),
        &mut |item| items.push(item),
        &CancelToken::new(),
    );
    server.join().unwrap();

    assert_eq!(items, vec![StreamItem::Text("partial chunk".into())]);
    assert!(
        matches!(
            outcome,
            ProviderOutcome::Dropped { ref partial_text, ref detail }
                if partial_text == "partial chunk"
                    && !is_delivery_unknown_detail(detail)
                    && !detail.is_empty()
        ),
        "expected non-delivery-unknown StreamAborted Dropped with partial text, got {outcome:?}"
    );
}

#[test]
fn incremental_stream_parser_matches_buffered_golden_across_tiny_chunks() {
    let golden: Value = serde_json::from_str(include_str!("fixtures/stream_golden.json")).unwrap();
    let trace_id = golden["trace_id"].as_str().unwrap();
    let max_tokens = golden["max_tokens"].as_u64().map(|v| v as i64);

    for case in golden["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let protocol = Protocol::parse(case["protocol"].as_str().unwrap()).unwrap();
        let model = case["model"].as_str().unwrap();
        let sse = case["sse"].as_str().unwrap().as_bytes();

        let mut parser =
            tofu_core_rs::stream::StreamParser::new(protocol, model, max_tokens, trace_id);
        for chunk in sse.chunks(7) {
            let status = parser.feed(chunk, &mut |_| {}).unwrap();
            if matches!(status, tofu_core_rs::stream::FeedResult::Raised(_)) {
                break;
            }
        }
        let actual = parser.finish(&mut |_| {}).unwrap().to_json();
        assert_eq!(
            actual, case["expected"],
            "chunked golden mismatch for {name}"
        );
    }
}

#[test]
fn loopback_streaming_transport_refuses_non_loopback_addresses() {
    let remote: std::net::SocketAddr = "203.0.113.10:8080".parse().unwrap();
    assert!(matches!(
        Http1LoopbackTransport::new(remote),
        Err(TransportFailure::Internal(_))
    ));
}

// ── Real HTTPS/TLS streaming transport tests (rustls + ring + webpki-roots) ──

// Test Root CA (CA:TRUE) and signed leaf cert (CA:FALSE, SAN: DNS:localhost, IP:127.0.0.1),
// valid 2020-2099, exercising strict RFC 5280 rustls-webpki chain verification.
const TEST_TLS_CA_CERT_B64: &str = "MIIBazCCARGgAwIBAgIBATAKBggqhkjOPQQDAjAcMRowGAYDVQQDDBFUb2Z1IFRlc3QgUm9vdCBDQTAgFw0yMDAxMDEwMDAwMDBaGA8yMDk5MTIzMTIzNTk1OVowHDEaMBgGA1UEAwwRVG9mdSBUZXN0IFJvb3QgQ0EwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAARd9X9SBjHwcefCxbF9BQi5s8i79EuAnWdwHV2bnAEJtE05H3LGIU+mfh6N2W2uK1IY9rC/8KsLf3Or0dyk7zExo0IwQDAPBgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIBBjAdBgNVHQ4EFgQU0zzzJJ3OmhejeqJ2c/U1zu09ibQwCgYIKoZIzj0EAwIDSAAwRQIhAOkA9w92N2S1NYelx5ic+EWFG86k2NZVvwI4pgsy2hHvAiAI2ijTo5Mcvul0p9jGf08J6h8VvBjMcWCniAjDP+vnZw==";
const TEST_TLS_LEAF_CERT_B64: &str = "MIIBtDCCAVqgAwIBAgIBAjAKBggqhkjOPQQDAjAcMRowGAYDVQQDDBFUb2Z1IFRlc3QgUm9vdCBDQTAgFw0yMDAxMDEwMDAwMDBaGA8yMDk5MTIzMTIzNTk1OVowFDESMBAGA1UEAwwJbG9jYWxob3N0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEkUdOeFFNFcBGl23eTNriydPqWTU9VlpQjYUqN/sT1hegS5MktgrN1aWDOZwDBz1tpdyheSYKxMkgSJRAQzA/h6OBkjCBjzAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB/wQEAwIHgDATBgNVHSUEDDAKBggrBgEFBQcDATAaBgNVHREEEzARgglsb2NhbGhvc3SHBH8AAAEwHQYDVR0OBBYEFFdA9j4pnwUTG+3ivo/5huDwMNTjMB8GA1UdIwQYMBaAFNM88ySdzpoXo3qidnP1Nc7tPYm0MAoGCCqGSM49BAMCA0gAMEUCIE2g+0LKYAI4DNZHwEoszXQY2SbPgOPsDRCf0zy7dNeoAiEAuHGerFkz8fRojzULWGiCaepYoBreP5K/ylB3Szx2iQc=";
const TEST_TLS_LEAF_KEY_B64: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgOjsAyDF7y/zZnfMUC/BzlCZPiAzRV81Yha3i0mvdQoShRANCAASRR054UU0VwEaXbd5M2uLJ0+pZNT1WWlCNhSo3+xPWF6BLkyS2Cs3VpYM5nAMHPW2l3KF5JgrEySBIlEBDMD+H";

fn test_tls_server_and_roots() -> (std::sync::Arc<rustls::ServerConfig>, rustls::RootCertStore) {
    use base64::Engine as _;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    let ca_der = base64::engine::general_purpose::STANDARD
        .decode(TEST_TLS_CA_CERT_B64)
        .unwrap();
    let leaf_der = base64::engine::general_purpose::STANDARD
        .decode(TEST_TLS_LEAF_CERT_B64)
        .unwrap();
    let key_der = base64::engine::general_purpose::STANDARD
        .decode(TEST_TLS_LEAF_KEY_B64)
        .unwrap();
    let ca_cert = CertificateDer::from(ca_der);
    let leaf_cert = CertificateDer::from(leaf_der);
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der));
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf_cert], key)
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca_cert).unwrap();
    (std::sync::Arc::new(server_cfg), roots)
}

fn read_http_post_over_stream<S: std::io::Read>(stream: &mut S) -> Value {
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        assert_eq!(stream.read(&mut byte).unwrap(), 1);
        raw.push(byte[0]);
    }
    let header_text = String::from_utf8(raw).unwrap();
    let mut length = 0usize;
    for line in header_text.lines() {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
    }
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn write_http_chunk_over_stream<S: std::io::Write>(stream: &mut S, payload: &str) {
    write!(stream, "{:x}\r\n{}\r\n", payload.len(), payload).unwrap();
    stream.flush().unwrap();
}

#[test]
fn parsed_http_url_validates_schemes_hosts_ports_and_rejects_injection() {
    let https = ParsedHttpUrl::parse("https://api.openai.com/v1/chat/completions").unwrap();
    assert_eq!(https.scheme, HttpScheme::Https);
    assert_eq!(https.host, "api.openai.com");
    assert_eq!(https.port, 443);
    assert_eq!(https.path, "/v1/chat/completions");
    assert_eq!(https.host_header(), "api.openai.com");
    assert_eq!(https.authority(), "api.openai.com:443");

    let ipv6 = ParsedHttpUrl::parse("https://[::1]:8443/v1/responses?stream=1").unwrap();
    assert_eq!(ipv6.host, "::1");
    assert_eq!(ipv6.port, 8443);
    assert_eq!(ipv6.host_header(), "[::1]:8443");
    assert_eq!(ipv6.path, "/v1/responses?stream=1");

    for bad in [
        "ftp://example.com/v1",
        "https://user:pass@example.com/v1",
        "https://example.com:0/v1",
        "https://example.com/v1\r\nX-Injected: 1",
        "http://",
    ] {
        assert!(
            ParsedHttpUrl::parse(bad).is_err(),
            "expected URL {bad:?} to fail closed"
        );
    }
}

#[test]
fn https_tls_streaming_emits_incremental_deltas_before_upstream_pause_releases() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    let (server_cfg, roots) = test_tls_server_and_roots();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let server = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(server_cfg).unwrap();
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let body = read_http_post_over_stream(&mut tls);
        assert_eq!(body["model"], "gpt-4.1");
        write!(
            tls,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .unwrap();
        write_http_chunk_over_stream(&mut tls, &text_frame("tls-first "));
        release_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("client must emit first TLS delta before server releases second chunk");
        write_http_chunk_over_stream(
            &mut tls,
            &(text_frame("tls-second") + &finish_frame("stop") + "data: [DONE]\n\n"),
        );
        tls.write_all(b"0\r\n\r\n").unwrap();
        tls.flush().unwrap();
    });

    let url = format!("https://127.0.0.1:{}/v1", addr.port());
    let adapter = StreamingWireProvider {
        model: "gpt-4.1",
        transport: HttpStreamingTransport::with_root_certificates(roots).unwrap(),
        options: RequestOptions {
            protocol: Protocol::OpenAi,
            route: RouteSpec::plain(&url, "tls-test-key"),
            max_tokens: 64,
            temperature: None,
            tools: None,
            reasoning: None,
        },
        trace_id: "tls-stream-causal".into(),
    };

    let mut items = Vec::new();
    let mut released = false;
    let outcome = adapter.stream(
        &request(),
        &mut |item| {
            if !released && matches!(&item, StreamItem::Text(t) if t == "tls-first ") {
                released = true;
                release_tx.send(()).unwrap();
            }
            items.push(item);
        },
        &CancelToken::new(),
    );

    server.join().unwrap();
    assert!(released);
    assert_eq!(
        items,
        vec![
            StreamItem::Text("tls-first ".into()),
            StreamItem::Text("tls-second".into()),
        ]
    );
    assert!(matches!(
        outcome,
        ProviderOutcome::Completed { ref text, ref finish_reason, .. }
            if text == "tls-first tls-second" && finish_reason == "stop"
    ));
}

#[test]
fn https_tls_streaming_cancels_cleanly_while_upstream_stalls() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    let (server_cfg, roots) = test_tls_server_and_roots();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (done_tx, done_rx) = mpsc::channel::<()>();

    let server = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(server_cfg).unwrap();
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let _ = read_http_post_over_stream(&mut tls);
        write!(tls, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        write_http_chunk_over_stream(&mut tls, &text_frame("tls-partial"));
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });

    let cancel = CancelToken::new();
    let cancel_cb = cancel.clone();
    let url = format!("https://localhost:{}/v1", addr.port());
    let adapter = StreamingWireProvider {
        model: "gpt-4.1",
        transport: HttpStreamingTransport::with_root_certificates(roots).unwrap(),
        options: RequestOptions {
            protocol: Protocol::OpenAi,
            route: RouteSpec::plain(&url, "tls-test-key"),
            max_tokens: 64,
            temperature: None,
            tools: None,
            reasoning: None,
        },
        trace_id: "tls-cancel".into(),
    };

    let mut items = Vec::new();
    let outcome = adapter.stream(
        &request(),
        &mut |item| {
            items.push(item);
            cancel_cb.cancel("user_stop");
        },
        &cancel,
    );
    let _ = done_tx.send(());
    server.join().unwrap();

    assert_eq!(items, vec![StreamItem::Text("tls-partial".into())]);
    assert_eq!(
        outcome,
        ProviderOutcome::Cancelled {
            partial_text: "tls-partial".into()
        }
    );
}

#[test]
fn https_tls_transport_fails_closed_against_untrusted_certificate() {
    use std::net::TcpListener;

    let (server_cfg, _self_signed_roots) = test_tls_server_and_roots();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = std::thread::spawn(move || {
        if let Ok((tcp, _)) = listener.accept() {
            let conn = rustls::ServerConnection::new(server_cfg).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            let mut buf = [0u8; 64];
            let _ = std::io::Read::read(&mut tls, &mut buf);
        }
    });

    let url = format!("https://127.0.0.1:{}/v1", addr.port());
    // Default Mozilla webpki-roots MUST reject our self-signed certificate.
    let adapter = StreamingWireProvider {
        model: "gpt-4.1",
        transport: HttpStreamingTransport::new().unwrap(),
        options: RequestOptions {
            protocol: Protocol::OpenAi,
            route: RouteSpec::plain(&url, "tls-test-key"),
            max_tokens: 64,
            temperature: None,
            tools: None,
            reasoning: None,
        },
        trace_id: "tls-untrusted".into(),
    };

    let outcome = adapter.stream(&request(), &mut |_| {}, &CancelToken::new());
    server.join().unwrap();
    assert!(
        matches!(outcome, ProviderOutcome::Dropped { .. }),
        "untrusted TLS cert must fail closed, got {outcome:?}"
    );
}

#[test]
fn https_tls_streaming_through_explicit_http_connect_proxy() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    let (server_cfg, roots) = test_tls_server_and_roots();
    let origin_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();

    let origin = std::thread::spawn(move || {
        let (tcp, _) = origin_listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(server_cfg).unwrap();
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let body = read_http_post_over_stream(&mut tls);
        assert_eq!(body["model"], "gpt-4.1");
        write!(tls, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        write_http_chunk_over_stream(
            &mut tls,
            &(text_frame("via-connect-proxy") + &finish_frame("stop") + "data: [DONE]\n\n"),
        );
        tls.write_all(b"0\r\n\r\n").unwrap();
        tls.flush().unwrap();
    });

    let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy = std::thread::spawn(move || {
        let (mut client, _) = proxy_listener.accept().unwrap();
        let mut raw = Vec::new();
        let mut byte = [0u8; 1];
        while !raw.ends_with(b"\r\n\r\n") {
            assert_eq!(client.read(&mut byte).unwrap(), 1);
            raw.push(byte[0]);
        }
        let req_line = String::from_utf8(raw).unwrap();
        let first_line = req_line.lines().next().unwrap();
        let target = first_line.split_whitespace().nth(1).unwrap();
        assert!(first_line.starts_with("CONNECT "));
        let mut upstream = TcpStream::connect(target).unwrap();
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .unwrap();
        client.flush().unwrap();
        let mut client_r = client.try_clone().unwrap();
        let mut upstream_w = upstream.try_clone().unwrap();
        let c2u = std::thread::spawn(move || {
            let _ = std::io::copy(&mut client_r, &mut upstream_w);
            let _ = upstream_w.shutdown(std::net::Shutdown::Write);
        });
        let _ = std::io::copy(&mut upstream, &mut client);
        let _ = client.shutdown(std::net::Shutdown::Write);
        c2u.join().unwrap();
    });

    let url = format!("https://127.0.0.1:{}/v1", origin_addr.port());
    let proxy_url = format!("http://{proxy_addr}");
    let transport = HttpStreamingTransport::with_root_certificates(roots)
        .unwrap()
        .with_http_proxy(&proxy_url)
        .unwrap();
    let adapter = StreamingWireProvider {
        model: "gpt-4.1",
        transport,
        options: RequestOptions {
            protocol: Protocol::OpenAi,
            route: RouteSpec::plain(&url, "tls-test-key"),
            max_tokens: 64,
            temperature: None,
            tools: None,
            reasoning: None,
        },
        trace_id: "tls-proxy".into(),
    };

    let outcome = adapter.stream(&request(), &mut |_| {}, &CancelToken::new());
    // Release the transport's keep-alive pool so the CONNECT tunnel closes cleanly before joining the mock proxy.
    drop(adapter);
    origin.join().unwrap();
    proxy.join().unwrap();
    assert!(matches!(
        outcome,
        ProviderOutcome::Completed { ref text, .. } if text == "via-connect-proxy"
    ));
}

#[test]
fn anthropic_ledger_breakpoints_are_capped_and_never_land_on_empty_text() {
    use tofu_core_rs::engine::types::ReasoningBlock;

    let tools = vec![json!({
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "read",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}},
            "cache_control": {"type": "ephemeral"}
        }
    })];
    let mut system = Message::text(Role::System, "SYS");
    system.cache_breakpoint = true;
    let mut archive = Message::text(Role::User, "<archived_conversation_ledger/>");
    archive.is_meta = true;
    archive.cache_breakpoint = true;
    let mut assistant = Message::text(Role::Assistant, "");
    assistant.tool_calls = vec![ToolCall {
        id: "call-1".into(),
        name: "read_file".into(),
        arguments: r#"{"path":"src/lib.rs"}"#.into(),
    }];
    assistant.reasoning_blocks = vec![ReasoningBlock {
        text: Some("private thought".into()),
        signature: Some("sig-1".into()),
        redacted_data: None,
        provider_hint: Some("anthropic".into()),
    }];
    assistant.cache_breakpoint = true;
    let tool = Message::tool_result("call-1", "file body");
    let mut live = Message::text(Role::User, "live question");
    live.cache_breakpoint = true;
    let request = ProviderRequest::new(
        "claude-sonnet-4".into(),
        vec![system, archive, assistant, tool, live],
        1,
        true,
    );
    let options = RequestOptions {
        protocol: Protocol::Anthropic,
        route: RouteSpec::plain("http://127.0.0.1:1/v1", "scratch-key"),
        max_tokens: 4096,
        temperature: None,
        tools: Some(&tools),
        reasoning: None,
    };
    let prepared = prepare(&request, &options).unwrap();
    let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();

    let mut controls = 0usize;
    for key in ["tools", "system"] {
        if let Some(blocks) = payload[key].as_array() {
            controls += blocks
                .iter()
                .filter(|block| block.get("cache_control").is_some())
                .count();
        }
    }
    let messages = payload["messages"].as_array().unwrap();
    let mut assistant_blocks = None;
    for message in messages {
        let blocks = message["content"].as_array().unwrap();
        for block in blocks {
            if block.get("cache_control").is_some() {
                controls += 1;
                assert!(
                    !(block["type"] == "text"
                        && block
                            .get("text")
                            .and_then(Value::as_str)
                            .is_none_or(str::is_empty)),
                    "an empty text block must never carry cache_control"
                );
            }
        }
        if message["role"] == "assistant" {
            assistant_blocks = Some(blocks.clone());
        }
    }
    assert_eq!(controls, 4, "global Anthropic cache_control count");
    let blocks = assistant_blocks.expect("assistant message");
    let last = blocks.last().expect("assistant blocks");
    assert_eq!(last["type"], "tool_use");
    assert!(last.get("cache_control").is_some());
    assert!(blocks
        .iter()
        .any(|block| { block["type"] == "thinking" && block["signature"] == "sig-1" }));
}

#[test]
fn gemini_tool_continuation_keeps_the_thought_signature() {
    use tofu_core_rs::engine::types::ReasoningBlock;
    let mut assistant = Message::text(Role::Assistant, "");
    assistant.tool_calls = vec![ToolCall {
        id: "call-g".into(),
        name: "read_file".into(),
        arguments: r#"{"path":"a.rs"}"#.into(),
    }];
    assistant.reasoning_blocks = vec![ReasoningBlock {
        text: Some("thought".into()),
        signature: Some("sig-gemini".into()),
        redacted_data: None,
        provider_hint: Some("gemini".into()),
    }];
    let request = ProviderRequest::new(
        "gemini-2.5-pro".into(),
        vec![
            Message::text(Role::User, "go"),
            assistant,
            Message::tool_result("call-g", "file body"),
        ],
        1,
        true,
    );
    let prepared = prepare(&request, &options(Protocol::Gemini)).unwrap();
    let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
    let parts = payload["contents"][1]["parts"].as_array().unwrap();
    assert_eq!(parts[0]["thoughtSignature"], "sig-gemini");
    assert!(parts[0]["functionCall"].get("thoughtSignature").is_none());
}

#[test]
fn anthropic_compiler_breakpoints_preserve_tools_under_cap_and_honor_extended_ttl() {
    let tools = vec![json!({
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "read a file",
            "parameters": {"type": "object", "properties": {}}
        }
    })];
    let mut system = Message::text(Role::System, "You are a concise engineer.");
    system.cache_breakpoint = true;
    let mut live = Message::text(Role::User, "hello");
    live.cache_breakpoint = true;
    let request = ProviderRequest::new("claude-sonnet-4".into(), vec![system, live], 1, true);
    let mut route = RouteSpec::plain("http://127.0.0.1:1/v1", "scratch-key");
    route.extended_cache_ttl = true;
    let options = RequestOptions {
        protocol: Protocol::Anthropic,
        route,
        max_tokens: 4096,
        temperature: None,
        tools: Some(&tools),
        reasoning: None,
    };
    let prepared = prepare(&request, &options).unwrap();
    let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
    assert_eq!(
        payload["tools"][0]["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"}),
        "tools keeps its stable 1h cache_control when total blocks <= 4"
    );
    assert_eq!(
        payload["system"][0]["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"}),
        "system keeps its stable 1h cache_control"
    );
    assert_eq!(
        payload["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"}),
        "rolling tail stays 5m ephemeral"
    );
}

#[test]
fn openai_compat_omits_anthropic_cache_control_and_replays_reasoning_content() {
    use tofu_core_rs::engine::types::ReasoningBlock;
    let mut system = Message::text(Role::System, "SYS");
    system.cache_breakpoint = true;
    let mut assistant = Message::text(Role::Assistant, "working");
    assistant.reasoning_blocks = vec![ReasoningBlock {
        text: Some("chain of thought".into()),
        signature: None,
        redacted_data: None,
        provider_hint: None,
    }];
    assistant.tool_calls = vec![ToolCall {
        id: "call-1".into(),
        name: "read_file".into(),
        arguments: r#"{"path":"a.rs"}"#.into(),
    }];
    let mut tool = Message::tool_result("call-1", "body");
    tool.cache_breakpoint = true;
    let request = ProviderRequest::new(
        "deepseek-v4-flash".into(),
        vec![system, Message::text(Role::User, "go"), assistant, tool],
        2,
        false,
    );
    let prepared = prepare(&request, &options(Protocol::OpenAi))
        .expect("OpenAI/DeepSeek reasoning_content replay must succeed");
    let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
    let raw = serde_json::to_string(&payload).unwrap();
    assert!(
        !raw.contains("cache_control"),
        "OpenAI/DeepSeek wire must never inject Anthropic cache_control breakpoints: {raw}"
    );
    let messages = payload["messages"].as_array().unwrap();
    assert_eq!(messages[0]["content"], "SYS");
    assert_eq!(messages[2]["reasoning_content"], "chain of thought");
    assert_eq!(messages[2]["content"], "working");
    assert_eq!(messages[3]["content"], "body");
}

#[test]
fn http_streaming_transport_reuses_keep_alive_tcp_connection() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tofu_core_rs::engine::provider_wire::{HttpStreamingTransport, StreamingTransportPort};
    use tofu_core_rs::wire::SealedRequest;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_srv = Arc::clone(&accepts);
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        accepts_srv.fetch_add(1, Ordering::SeqCst);
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        for idx in 1..=2 {
            let mut req_line = String::new();
            assert!(reader.read_line(&mut req_line).unwrap() > 0);
            let mut content_len = 0usize;
            loop {
                let mut hdr = String::new();
                reader.read_line(&mut hdr).unwrap();
                if hdr == "\r\n" || hdr == "\n" || hdr.is_empty() {
                    break;
                }
                if let Some((k, v)) = hdr.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body).unwrap();
            let resp_body = format!("round-{idx}");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{resp_body}",
                resp_body.len()
            );
            writer.write_all(resp.as_bytes()).unwrap();
            writer.flush().unwrap();
        }
    });

    let transport = HttpStreamingTransport::new().unwrap();
    let req = SealedRequest {
        url: format!("http://{addr}/v1/chat/completions"),
        headers: vec![("Content-Type".into(), "application/json".into())],
        payload: br#"{"ok":true}"#.to_vec(),
        tool_names: Vec::new(),
    };
    let cancel = CancelToken::new();
    for expected in ["round-1", "round-2"] {
        let mut body = transport.open_stream(&req, "trace-ka", &cancel).unwrap();
        assert_eq!(body.status, 200);
        let mut text = String::new();
        body.reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, expected);
        // Drop `body` so the clean EOF connection is returned to the pool.
    }
    server.join().unwrap();
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "2 sequential requests must reuse 1 keep-alive TCP connection"
    );
}

#[test]
fn http_streaming_transport_sends_basic_proxy_authorization_over_authenticated_proxy() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use tofu_core_rs::engine::provider_wire::{HttpStreamingTransport, StreamingTransportPort};
    use tofu_core_rs::wire::SealedRequest;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let mut request_head = String::new();
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            request_head.push_str(&line);
            if line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0u8; content_len];
        reader.read_exact(&mut body).unwrap();
        let resp_body = "via-auth-proxy";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
            resp_body.len()
        );
        writer.write_all(resp.as_bytes()).unwrap();
        writer.flush().unwrap();
        request_head
    });

    let proxy_url = format!("http://alice:s3cr3t@{proxy_addr}");
    let transport = HttpStreamingTransport::new()
        .unwrap()
        .with_http_proxy(&proxy_url)
        .unwrap();
    let req = SealedRequest {
        url: "http://example.invalid/v1/responses".into(),
        headers: vec![("Content-Type".into(), "application/json".into())],
        payload: br#"{"model":"gpt-6.2-sol"}"#.to_vec(),
        tool_names: Vec::new(),
    };
    let mut body = transport
        .open_stream(&req, "trace-proxy-auth", &CancelToken::new())
        .unwrap();
    assert_eq!(body.status, 200);
    let mut text = String::new();
    body.reader.read_to_string(&mut text).unwrap();
    assert_eq!(text, "via-auth-proxy");

    let head = server.join().unwrap();
    assert!(
        head.starts_with("POST http://example.invalid/v1/responses HTTP/1.1\r\n"),
        "expected proxy-form request line, got: {head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("proxy-authorization: basic ywxpy2u6cznjcjn0"),
        "expected Basic Proxy-Authorization header, got: {head}"
    );
}

#[test]
fn provider_does_not_replay_an_accepted_post_after_a_lost_reply() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server_listener = listener.try_clone().unwrap();
    let server = std::thread::spawn(move || {
        let (mut first, _) = server_listener.accept().unwrap();
        let body = read_http_post_request(&mut first);
        assert_eq!(body["model"], "gpt-4.1");
        // Lost reply: close this connection after accepting the complete POST.
        // The request was fully sent, so delivery is unknown and the provider
        // must not replay it on a fresh connection.
    });
    let target = WireEndpointTarget {
        wire_model_id: "gpt-4.1".into(),
        base_url,
        api_key: "scratch-key".into(),
        protocol: Protocol::OpenAi,
        max_tokens: 64,
        ..WireEndpointTarget::default()
    };
    let provider = ResilientStreamingProvider {
        routes: std::collections::HashMap::from([("gpt-4.1".into(), vec![target])]),
        transport: HttpStreamingTransport::new().unwrap(),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: String::new(),
        working_dir: String::new(),
        trace_id: "lost-reply".into(),
        sleep_fn: Some(std::sync::Arc::new(|_, _| true)),
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let (outcome, attempts) =
        provider.stream_with_stats(&request(), &mut |_| {}, &CancelToken::new());
    server.join().unwrap();
    assert_eq!(
        attempts, 1,
        "delivery-unknown must not be replayed: {outcome:?}"
    );
    match outcome {
        ProviderOutcome::Dropped { detail, .. } => {
            assert!(
                detail.contains("Provider request delivery is unknown. Automatic replay stopped."),
                "must surface delivery uncertainty explicitly: {detail}"
            );
            assert!(detail.contains("response head failed"), "{detail}");
        }
        other => panic!("expected dropped delivery-unknown outcome, got {other:?}"),
    }
    listener.set_nonblocking(true).unwrap();
    assert!(
        matches!(listener.accept(), Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock),
        "provider opened a replay connection after delivery was unknown"
    );
}

#[test]
fn pooled_post_discards_an_idle_peer_fin_before_writing() {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let request = SealedRequest {
        url: format!("http://{}/chat", listener.local_addr().unwrap()),
        headers: vec![],
        payload: b"{}".to_vec(),
        tool_names: vec![],
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("server_config.json"), "{}").unwrap();
    let transport = OwnerProviderNetwork::new(1, dir.path().to_owned())
        .unwrap()
        .transport;
    let send = || {
        let mut response = transport
            .open_stream(&request, "idle-fin", &CancelToken::new())
            .unwrap();
        let mut body = Vec::new();
        response.reader.read_to_end(&mut body).unwrap();
        assert_eq!(body, b"OK");
    };
    let respond = || {
        let (mut peer, _) = listener.accept().unwrap();
        assert_eq!(read_http_post_request(&mut peer), json!({}));
        peer.write_all(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nOK\r\n0\r\n\r\n",
        )
        .unwrap();
        peer
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(respond);
        send();
        // Close only the reply direction after the client has pooled the socket.
        // Its read half witnesses any attempted POST, even if the client retries.
        let mut idle_peer = first.join().unwrap();
        idle_peer.shutdown(Shutdown::Write).unwrap();
        let second = scope.spawn(move || {
            assert_eq!(idle_peer.read(&mut [0]).unwrap(), 0, "wrote to stale peer");
            respond()
        });
        send();
        second.join().unwrap();
    });
}

#[test]
fn lost_reply_after_a_pooled_post_does_not_redial_and_replay() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use tofu_core_rs::engine::provider_wire::{
        HttpStreamingTransport, OwnerProviderNetwork, StreamingTransportPort, TransportFailure,
    };
    use tofu_core_rs::wire::SealedRequest;

    for managed in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // A redial would now report connection refused, masking the lost reply.
            drop(listener);
            let mut reader = BufReader::new(stream);
            for reply in [true, false] {
                let mut line = String::new();
                while line != "\r\n" {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                }
                let mut body = [0; 2];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"{}");
                if reply {
                    reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nOK").unwrap();
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("server_config.json"), "{}").unwrap();
        let transport = if managed {
            OwnerProviderNetwork::new(1, dir.path().to_owned())
                .unwrap()
                .transport
        } else {
            std::sync::Arc::new(HttpStreamingTransport::new().unwrap())
        };
        let request = SealedRequest {
            url: format!("http://{addr}/chat"),
            headers: vec![],
            payload: b"{}".to_vec(),
            tool_names: vec![],
        };
        let send = || transport.open_stream(&request, "pooled", &CancelToken::new());
        let mut first = send().unwrap();
        first.reader.read_to_end(&mut Vec::new()).unwrap();
        drop(first);
        let second = send().err().unwrap();
        server.join().unwrap();
        assert!(
            matches!(&second, TransportFailure::DeliveryUnknown(s) if s.contains("response head failed")),
            "{second:?}"
        );
    }
}

#[test]
fn http_streaming_transport_with_route_service_routes_via_admitted_proxy() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use tofu_core_rs::engine::provider_wire::{
        build_engine_route_service_with_env, HttpStreamingTransport, StreamingTransportPort,
    };
    use tofu_core_rs::wire::SealedRequest;
    use tofu_core_utils::network_auth::route_specs::ProxyEnvironment;

    let tmp_dir = std::env::temp_dir().join(format!(
        "tofu-engine-route-svc-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    std::fs::write(tmp_dir.join("server_config.json"), "{}").unwrap();

    // One cold HEAD, one successful POST and a subsequent proxy auth failure.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for attempt in 0..3 {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut head = String::new();
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                head.push_str(&line);
                if line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if content_len > 0 {
                let mut body = vec![0u8; content_len];
                reader.read_exact(&mut body).unwrap();
            }
            let resp = if head.starts_with("HEAD ") {
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
            } else if attempt == 2 {
                "HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK".to_owned()
            };
            writer.write_all(resp.as_bytes()).unwrap();
            writer.flush().unwrap();
            seen.push(head);
        }
        seen
    });

    let proxy_url = format!("http://alice:s3cr3t@{proxy_addr}");
    let env = ProxyEnvironment::from_lookup(|name| match name {
        "http_proxy" | "HTTP_PROXY" | "https_proxy" | "HTTPS_PROXY" => Some(proxy_url.clone()),
        "no_proxy" | "NO_PROXY" => Some("localhost,127.0.0.1,::1".into()),
        _ => None,
    });
    let svc = build_engine_route_service_with_env(1, tmp_dir.clone(), env).unwrap();
    let transport = HttpStreamingTransport::new()
        .unwrap()
        .with_route_service_scope(1, Arc::clone(&svc), "subscription");

    // Use RFC 2606 `.invalid` host so direct DNS fails immediately and the admitted proxy wins.
    let req = SealedRequest {
        url: "http://codex-test.invalid/backend-api/codex/responses".into(),
        headers: vec![("Content-Type".into(), "application/json".into())],
        payload: br#"{"model":"gpt-6.2-sol"}"#.to_vec(),
        tool_names: Vec::new(),
    };
    let mut body = transport
        .open_stream(&req, "trace-route-svc", &CancelToken::new())
        .unwrap();
    assert_eq!(body.status, 200);
    let mut text = String::new();
    body.reader.read_to_string(&mut text).unwrap();
    assert_eq!(text, "OK");

    let denied = transport
        .open_stream(&req, "auth-failed", &CancelToken::new())
        .unwrap();
    assert_eq!(denied.status, 407);
    let delay = svc
        .dispatch(
            1,
            "network.recovery_delay",
            &serde_json::json!({
                "url": req.url, "scope": "subscription"
            }),
        )
        .unwrap();
    assert!(
        delay["delay_ms"].as_u64().is_some_and(|ms| ms > 0),
        "{delay}"
    );
    svc.close();
    let seen = server.join().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(seen
        .iter()
        .any(|h| h.starts_with("HEAD http://codex-test.invalid/ HTTP/1.1")));
    assert!(seen.iter().any(|h| {
        h.starts_with("POST http://codex-test.invalid/backend-api/codex/responses HTTP/1.1")
            && h.to_ascii_lowercase()
                .contains("proxy-authorization: basic ywxpy2u6cznjcjn0")
    }));
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn resilient_provider_retries_without_tools_and_geo_heals_on_location_block() {
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tofu_core_rs::engine::ports::ProviderRequest;
    use tofu_core_rs::engine::provider_wire::{
        ResilientStreamingProvider, RetryBackoffConfig, StreamingHttpBody, StreamingTransportPort,
        TransportFailure, WireEndpointTarget,
    };
    use tofu_core_rs::engine::types::{Message, ProviderOutcome, Role};
    use tofu_core_rs::wire::{Protocol, SealedRequest};

    struct SequenceTransport {
        calls: AtomicUsize,
        healed: AtomicBool,
        bodies: Mutex<Vec<serde_json::Value>>,
    }

    impl StreamingTransportPort for SequenceTransport {
        fn heal_geo_blocked(&self, _url: &str) -> bool {
            self.healed.store(true, Ordering::SeqCst);
            true
        }

        fn open_stream(
            &self,
            request: &SealedRequest,
            _trace_id: &str,
            _cancel: &CancelToken,
        ) -> Result<StreamingHttpBody, TransportFailure> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let parsed: serde_json::Value = serde_json::from_slice(&request.payload).unwrap();
            self.bodies.lock().unwrap().push(parsed);
            match n {
                0 => Ok(StreamingHttpBody {
                    status: 400,
                    retry_after_secs: None,
                response_meta: Default::default(),
                    reader: Box::new(Cursor::new(
                        br#"[{"error":{"code":400,"message":"Function calling is not enabled for models/antigravity-preview-latest","status":"INVALID_ARGUMENT"}}]"#
                            .to_vec(),
                    )),
                }),
                1 => Ok(StreamingHttpBody {
                    status: 400,
                    retry_after_secs: None,
                response_meta: Default::default(),
                    reader: Box::new(Cursor::new(
                        br#"[{"error":{"code":400,"message":"Developer instruction is not enabled for models/antigravity-preview-latest","status":"INVALID_ARGUMENT"}}]"#
                            .to_vec(),
                    )),
                }),
                2 => Ok(StreamingHttpBody {
                    status: 400,
                    retry_after_secs: None,
                response_meta: Default::default(),
                    reader: Box::new(Cursor::new(
                        br#"[{"error":{"code":400,"message":"User location is not supported for the API use.","status":"FAILED_PRECONDITION"}}]"#
                            .to_vec(),
                    )),
                }),
                _ => Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                response_meta: Default::default(),
                    reader: Box::new(Cursor::new(
                        concat!(
                            "data: {\"id\":\"cmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"OK\"},\"finish_reason\":null}]}\n\n",
                            "data: {\"id\":\"cmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                            "data: [DONE]\n\n"
                        )
                        .as_bytes()
                        .to_vec(),
                    )),
                }),
            }
        }
    }

    let transport = Arc::new(SequenceTransport {
        calls: AtomicUsize::new(0),
        healed: AtomicBool::new(false),
        bodies: Mutex::new(Vec::new()),
    });
    let mut routes = std::collections::HashMap::new();
    routes.insert(
        "models/antigravity-preview-latest".to_owned(),
        vec![WireEndpointTarget {
            wire_model_id: "models/antigravity-preview-latest".into(),
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            api_key: "test-key".into(),
            protocol: Protocol::OpenAi,
            extra_headers: vec![],
            inference_profile: None,
            max_tokens: 1024,
            provider_id: String::new(),
            credential_id: String::new(),
            key_tail: String::new(),
            ..WireEndpointTarget::default()
        }],
    );
    let provider = ResilientStreamingProvider {
        routes,
        transport: Arc::clone(&transport),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: Some(vec![serde_json::json!({
            "type": "function",
            "function": {
                "name": "ping",
                "description": "ping tool",
                "parameters": {"type": "object", "properties": {}}
            }
        })]),
        reasoning: None,
        lineage: String::new(),
        working_dir: String::new(),
        trace_id: "trace-ag-heal".into(),
        sleep_fn: None,
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let req = ProviderRequest::new(
        "models/antigravity-preview-latest".into(),
        vec![
            Message::text(Role::System, "Be concise."),
            Message::text(Role::User, "Reply OK"),
        ],
        0,
        true,
    );
    let (outcome, _) = provider.stream_with_stats(&req, &mut |_| {}, &CancelToken::new());
    match outcome {
        ProviderOutcome::Completed { text, .. } => assert_eq!(text, "OK"),
        other => panic!(
            "expected Completed OK after tool-less + system-fold + geo-heal retries, got {other:?}"
        ),
    }
    assert!(transport.healed.load(Ordering::SeqCst));
    let bodies = transport.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 4);
    assert!(bodies[0].get("tools").is_some(), "attempt 0 sent tools");
    assert!(bodies[1].get("tools").is_none(), "attempt 1 omitted tools");
    assert!(
        bodies[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "system"),
        "attempt 1 kept system role before developer instruction error"
    );
    assert!(
        bodies[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["role"] != "system"),
        "attempt 2 folded system role into user message"
    );
    assert!(
        bodies[3].get("tools").is_none()
            && bodies[3]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["role"] != "system"),
        "attempt 3 kept both tools omitted and system folded after geo-heal"
    );
}

#[test]
fn stream_decode_zero_buffers_http200_while_capturing_verified_usage_and_response_id() {
    use std::io::Cursor;

    // 1. OpenAI Chat: 0 bytes retained on HTTP 200, response_id + verified usage captured.
    let oa_usage = json!({"prompt_tokens": 120, "completion_tokens": 24, "total_tokens": 144});
    let oa_body = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"id":"chatcmpl-zero-buf","choices":[{"index":0,"delta":{"content":"hello"}}]}),
        json!({"id":"chatcmpl-zero-buf","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"id":"chatcmpl-zero-buf","choices":[],"usage":oa_usage}),
    );
    let oa_prepared = prepare(&request(), &options(Protocol::OpenAi)).unwrap();
    let oa_report = stream_decode(
        &oa_prepared,
        StreamingHttpBody {
            status: 200,
            retry_after_secs: None,
            response_meta: Default::default(),
            reader: Box::new(Cursor::new(oa_body.into_bytes())),
        },
        "trace-oa-zero",
        &mut |_| {},
        &CancelToken::new(),
    );
    assert!(
        oa_report.response.body.is_empty(),
        "HTTP 200 streaming must not buffer raw SSE bytes"
    );
    assert_eq!(oa_report.response_id(), Some("chatcmpl-zero-buf"));
    assert_eq!(
        oa_report.verified_openai_chat_usage(Protocol::OpenAi),
        Some(oa_usage)
    );

    // 2. Anthropic Messages: 0 bytes retained, verified native usage captured, trailing data rejected.
    let an_start = concat!(
        "event: message_start\r\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_zero_buf\",\"role\":\"assistant\",",
        "\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":50,\"output_tokens\":1,",
        "\"cache_read_input_tokens\":30,\"cache_creation_input_tokens\":10}}}\r\n\r\n",
    );
    let an_text = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
        event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n\
        event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n";
    let an_delta = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":12}}\n\n";
    let an_stop = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let an_req = ProviderRequest::new(
        "claude-sonnet-4-5".into(),
        vec![Message::text(Role::User, "hi")],
        0,
        false,
    );
    let an_prepared = prepare(&an_req, &options(Protocol::Anthropic)).unwrap();
    let an_report = stream_decode(
        &an_prepared,
        StreamingHttpBody {
            status: 200,
            retry_after_secs: None,
            response_meta: Default::default(),
            reader: Box::new(Cursor::new(
                format!("{an_start}{an_text}{an_delta}{an_stop}").into_bytes(),
            )),
        },
        "trace-an-zero",
        &mut |_| {},
        &CancelToken::new(),
    );
    assert!(
        an_report.response.body.is_empty(),
        "HTTP 200 Anthropic streaming must not buffer raw SSE bytes"
    );
    assert_eq!(an_report.response_id(), Some("msg_zero_buf"));
    assert_eq!(
        an_report.verified_anthropic_messages_usage("claude-sonnet-4-5"),
        Some(json!({
            "input_tokens": 50,
            "output_tokens": 12,
            "cache_read_input_tokens": 30,
            "cache_creation_input_tokens": 10,
        }))
    );
    // Trailing garbage in the same chunk after message_stop must still fail billing verification.
    let poisoned = stream_decode(
        &an_prepared,
        StreamingHttpBody {
            status: 200,
            retry_after_secs: None,
            response_meta: Default::default(),
            reader: Box::new(Cursor::new(
                format!("{an_start}{an_text}{an_delta}{an_stop}data: trailing\n\n").into_bytes(),
            )),
        },
        "trace-an-poison",
        &mut |_| {},
        &CancelToken::new(),
    );
    assert!(poisoned.response.body.is_empty());
    assert_eq!(
        poisoned.verified_anthropic_messages_usage("claude-sonnet-4-5"),
        None
    );

    // 3. Non-200 error response MUST still retain its error body.
    let err_report = stream_decode(
        &oa_prepared,
        StreamingHttpBody {
            status: 502,
            retry_after_secs: None,
            response_meta: Default::default(),
            reader: Box::new(Cursor::new(b"upstream bad gateway".to_vec())),
        },
        "trace-502",
        &mut |_| {},
        &CancelToken::new(),
    );
    assert_eq!(err_report.response.body, b"upstream bad gateway");
}

#[test]
fn https_h2_alpn_multiplexes_concurrent_streams_over_single_tls_connection_with_per_stream_cancel()
{
    use bytes::Bytes;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    let (base_server_cfg, roots) = test_tls_server_and_roots();
    let mut h2_server_cfg = (*base_server_cfg).clone();
    h2_server_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(h2_server_cfg));

    let accept_count = Arc::new(AtomicUsize::new(0));
    let accept_count_srv = Arc::clone(&accept_count);
    let concurrent_in_flight = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));
    let peak_srv = Arc::clone(&peak_in_flight);
    let in_flight_srv = Arc::clone(&concurrent_in_flight);
    let release_notify = Arc::new(tokio::sync::Notify::new());
    let release_srv = Arc::clone(&release_notify);
    let (addr_tx, addr_rx) = std::sync::mpsc::sync_channel(1);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let server_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let _ = addr_tx.send(addr);

            let mut shutdown_rx = std::pin::pin!(shutdown_rx);
            loop {
                let accepted = std::future::poll_fn(|cx| {
                    if std::future::Future::poll(shutdown_rx.as_mut(), cx).is_ready() {
                        return std::task::Poll::Ready(None);
                    }
                    match listener.poll_accept(cx) {
                        std::task::Poll::Ready(res) => std::task::Poll::Ready(Some(res)),
                        std::task::Poll::Pending => std::task::Poll::Pending,
                    }
                })
                .await;
                let Some(Ok((tcp, _))) = accepted else {
                    break;
                };
                accept_count_srv.fetch_add(1, Ordering::SeqCst);
                let acceptor = acceptor.clone();
                let in_flight = Arc::clone(&in_flight_srv);
                let peak = Arc::clone(&peak_srv);
                let release = Arc::clone(&release_srv);
                tokio::spawn(async move {
                    let tls = match acceptor.accept(tcp).await {
                        Ok(s) => s,
                        Err(_) => return,
                    };
                    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
                    let mut h2_conn = match h2::server::handshake(tls).await {
                        Ok(c) => c,
                        Err(_) => return,
                    };
                    while let Some(Ok((req, mut respond))) = h2_conn.accept().await {
                        let in_flight = Arc::clone(&in_flight);
                        let peak = Arc::clone(&peak);
                        let release = Arc::clone(&release);
                        tokio::spawn(async move {
                            let mut body = req.into_body();
                            let mut raw = Vec::new();
                            while let Some(Ok(chunk)) = body.data().await {
                                let _ = body.flow_control().release_capacity(chunk.len());
                                raw.extend_from_slice(&chunk);
                            }
                            let parsed: Value = serde_json::from_slice(&raw).unwrap();
                            let prompt = parsed["messages"][0]["content"]
                                .as_str()
                                .unwrap_or("")
                                .to_owned();
                            let resp = http::Response::builder()
                                .status(200)
                                .header("content-type", "text/event-stream")
                                .body(())
                                .unwrap();
                            let Ok(mut send) = respond.send_response(resp, false) else {
                                return;
                            };
                            if prompt == "cancel-me" {
                                let first = format!(
                                    "data: {}\n\n",
                                    json!({"id":"chatcmpl-h2-cancel","choices":[{"index":0,"delta":{"content":"partial-h2"}}]})
                                );
                                let _ = send.send_data(Bytes::from(first), false);
                                // Wait until the client cancels this single stream via RST_STREAM(CANCEL).
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    std::future::poll_fn(|cx| send.poll_reset(cx)),
                                )
                                .await;
                                return;
                            }
                            let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(cur, Ordering::SeqCst);
                            if cur >= 4 {
                                release.notify_waiters();
                            } else {
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    release.notified(),
                                )
                                .await;
                            }
                            let sse = format!(
                                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                                json!({"id":format!("chatcmpl-h2-{prompt}"),"choices":[{"index":0,"delta":{"content":format!("reply-{prompt}")}}]}),
                                json!({"id":format!("chatcmpl-h2-{prompt}"),"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
                            );
                            let _ = send.send_data(Bytes::from(sse), true);
                            in_flight.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                });
            }
        });
    });

    let addr = addr_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let base_url = format!("https://localhost:{}/v1", addr.port());
    let transport = HttpStreamingTransport::with_root_certificates(roots).unwrap();

    // Launch 4 concurrent streaming LLM calls + 1 mid-stream cancelled call simultaneously.
    let start_barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();
    for i in 0..4usize {
        let transport = transport.clone();
        let base_url = base_url.clone();
        let barrier = Arc::clone(&start_barrier);
        handles.push(std::thread::spawn(move || {
            let route = RouteSpec {
                base_url: &base_url,
                api_key: "sk-h2",
                gateway_profiles: &[],
                inference_profile: None,
                extended_cache_ttl: false,
                lineage: "",
                working_dir: "/",
            };
            let provider = StreamingWireProvider {
                model: "gpt-4.1",
                transport,
                options: RequestOptions {
                    protocol: Protocol::OpenAi,
                    route,
                    max_tokens: 128,
                    temperature: None,
                    tools: None,
                    reasoning: None,
                },
                trace_id: format!("trace-h2-{i}"),
            };
            let req = ProviderRequest::new(
                "gpt-4.1".into(),
                vec![Message::text(Role::User, format!("s{i}"))],
                0,
                false,
            );
            barrier.wait();
            let report = provider
                .exchange_streaming(&req, &mut |_| {}, &CancelToken::new())
                .unwrap();
            assert!(
                report.response.body.is_empty(),
                "HTTP 200 H2 stream must not buffer raw SSE body"
            );
            assert_eq!(
                report.response_id(),
                Some(format!("chatcmpl-h2-s{i}").as_str())
            );
            match report.outcome {
                ProviderOutcome::Completed { text, .. } => assert_eq!(text, format!("reply-s{i}")),
                other => panic!("stream {i} failed: {other:?}"),
            }
        }));
    }

    // 5th concurrent stream cancels cleanly mid-stream without disturbing the 4 sibling streams.
    let cancel_handle = {
        let transport = transport.clone();
        let base_url = base_url.clone();
        let barrier = Arc::clone(&start_barrier);
        std::thread::spawn(move || {
            let route = RouteSpec {
                base_url: &base_url,
                api_key: "sk-h2",
                gateway_profiles: &[],
                inference_profile: None,
                extended_cache_ttl: false,
                lineage: "",
                working_dir: "/",
            };
            let provider = StreamingWireProvider {
                model: "gpt-4.1",
                transport,
                options: RequestOptions {
                    protocol: Protocol::OpenAi,
                    route,
                    max_tokens: 128,
                    temperature: None,
                    tools: None,
                    reasoning: None,
                },
                trace_id: "trace-h2-cancel".into(),
            };
            let req = ProviderRequest::new(
                "gpt-4.1".into(),
                vec![Message::text(Role::User, "cancel-me")],
                0,
                false,
            );
            let cancel = CancelToken::new();
            let cancel_cb = cancel.clone();
            barrier.wait();
            let report = provider
                .exchange_streaming(
                    &req,
                    &mut |item| {
                        if matches!(item, StreamItem::Text(_)) {
                            cancel_cb.cancel("cancel_single_h2_stream");
                        }
                    },
                    &cancel,
                )
                .unwrap();
            assert!(
                matches!(
                    report.outcome,
                    ProviderOutcome::Cancelled { ref partial_text } if partial_text == "partial-h2"
                ),
                "expected cancelled stream with partial_text, got {:?}",
                report.outcome
            );
        })
    };

    for h in handles {
        h.join().unwrap();
    }
    cancel_handle.join().unwrap();

    assert_eq!(
        accept_count.load(Ordering::SeqCst),
        1,
        "all 5 concurrent HTTPS streams must multiplex over 1 single TLS connection"
    );
    assert_eq!(
        peak_in_flight.load(Ordering::SeqCst),
        4,
        "all 4 normal streams must be simultaneously in flight over HTTP/2"
    );

    let _ = shutdown_tx.send(());
    server_thread.join().unwrap();
}

#[test]
fn https_h2_early_response_during_request_upload_returns_provider_response() {
    use bytes::Bytes;
    use std::io::Read;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (base_server_cfg, roots) = test_tls_server_and_roots();
    let mut h2_server_cfg = (*base_server_cfg).clone();
    h2_server_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(h2_server_cfg));

    let accept_count = Arc::new(AtomicUsize::new(0));
    let accept_count_srv = Arc::clone(&accept_count);
    let (addr_tx, addr_rx) = std::sync::mpsc::sync_channel(1);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let server_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let _ = addr_tx.send(listener.local_addr().unwrap());
            let (tcp, _) = listener.accept().await.unwrap();
            accept_count_srv.fetch_add(1, Ordering::SeqCst);
            let tls = acceptor.accept(tcp).await.unwrap();
            assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
            let mut h2_conn = h2::server::handshake(tls).await.unwrap();
            let mut shutdown_rx = std::pin::pin!(shutdown_rx);
            loop {
                let accepted = std::future::poll_fn(|cx| {
                    if std::future::Future::poll(shutdown_rx.as_mut(), cx).is_ready() {
                        return std::task::Poll::Ready(None);
                    }
                    match h2_conn.poll_accept(cx) {
                        std::task::Poll::Ready(res) => std::task::Poll::Ready(res),
                        std::task::Poll::Pending => std::task::Poll::Pending,
                    }
                })
                .await;
                let Some(Ok((req, mut respond))) = accepted else {
                    break;
                };
                // Early provider response: reject before consuming the request
                // body. HTTP/2 requires the server to reset the stream with
                // NO_ERROR once the response ends.
                drop(req);
                let resp = http::Response::builder()
                    .status(429)
                    .header("content-type", "application/json")
                    .body(())
                    .unwrap();
                let mut send = respond.send_response(resp, false).unwrap();
                send.send_data(Bytes::from_static(br#"{"error":"rate_limit"}"#), true)
                    .unwrap();
            }
        });
    });

    let addr = addr_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let transport = HttpStreamingTransport::with_root_certificates(roots).unwrap();
    let request = SealedRequest {
        url: format!("https://localhost:{}/v1/chat/completions", addr.port()),
        headers: vec![],
        // Larger than the HTTP/2 initial stream window so the client blocks on
        // send capacity when the early response and stream reset arrive.
        payload: vec![b' '; 1 << 20],
        tool_names: vec![],
    };
    let opened = transport
        .open_stream(&request, "h2-early-response", &CancelToken::new())
        .expect("early HTTP/2 response must surface instead of a delivery error");
    assert_eq!(opened.status, 429);
    let mut body = Vec::new();
    let mut reader = opened.reader;
    reader.read_to_end(&mut body).unwrap();
    assert_eq!(body, br#"{"error":"rate_limit"}"#);
    drop(reader);
    drop(transport);
    let _ = shutdown_tx.send(());

    server_thread.join().unwrap();
    assert_eq!(
        accept_count.load(Ordering::SeqCst),
        1,
        "early response must use the admitted connection without replay"
    );
}

#[derive(Clone, Copy)]
enum H2BodyCloseFailure {
    BeforeFirstData,
    AfterPartialData,
    AfterCompleteBody,
}

/// Loopback TLS/HTTP2 server whose first accepted connection aborts the
/// upload according to `failure`, and whose later connections read the whole
/// request body and return `200 {"ok":true}`.
fn spawn_h2_body_close_server(
    failure: H2BodyCloseFailure,
) -> (
    std::net::SocketAddr,
    rustls::RootCertStore,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::sync::oneshot::Sender<()>,
    std::thread::JoinHandle<()>,
    std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
) {
    use bytes::Bytes;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let (base_server_cfg, roots) = test_tls_server_and_roots();
    let mut h2_server_cfg = (*base_server_cfg).clone();
    h2_server_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(h2_server_cfg));

    let accept_count = Arc::new(AtomicUsize::new(0));
    let accept_count_srv = Arc::clone(&accept_count);
    let received_bodies = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let received_srv = Arc::clone(&received_bodies);
    let (addr_tx, addr_rx) = std::sync::mpsc::sync_channel(1);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let server_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let _ = addr_tx.send(listener.local_addr().unwrap());
            let mut shutdown_rx = std::pin::pin!(shutdown_rx);
            loop {
                let accepted = std::future::poll_fn(|cx| {
                    if std::future::Future::poll(shutdown_rx.as_mut(), cx).is_ready() {
                        return std::task::Poll::Ready(None);
                    }
                    match listener.poll_accept(cx) {
                        std::task::Poll::Ready(res) => std::task::Poll::Ready(Some(res)),
                        std::task::Poll::Pending => std::task::Poll::Pending,
                    }
                })
                .await;
                let Some(Ok((tcp, _))) = accepted else {
                    break;
                };
                let conn_index = accept_count_srv.fetch_add(1, Ordering::SeqCst);
                let acceptor = acceptor.clone();
                let received = Arc::clone(&received_srv);
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
                    let mut h2_conn = match h2::server::handshake(tls).await {
                        Ok(c) => c,
                        Err(_) => return,
                    };
                    while let Some(Ok((req, mut respond))) = h2_conn.accept().await {
                        let received = Arc::clone(&received);
                        let fail = conn_index == 0;
                        tokio::spawn(async move {
                            let mut body = req.into_body();
                            if fail {
                                match failure {
                                    H2BodyCloseFailure::BeforeFirstData => {
                                        respond.send_reset(h2::Reason::CANCEL);
                                    }
                                    H2BodyCloseFailure::AfterPartialData => {
                                        let _first = body.data().await;
                                        respond.send_reset(h2::Reason::CANCEL);
                                    }
                                    H2BodyCloseFailure::AfterCompleteBody => {
                                        let mut raw = Vec::new();
                                        while let Some(Ok(chunk)) = body.data().await {
                                            let _ =
                                                body.flow_control().release_capacity(chunk.len());
                                            raw.extend_from_slice(&chunk);
                                        }
                                        received.lock().unwrap().push(raw);
                                        respond.send_reset(h2::Reason::INTERNAL_ERROR);
                                    }
                                }
                                return;
                            }
                            let mut raw = Vec::new();
                            while let Some(Ok(chunk)) = body.data().await {
                                let _ = body.flow_control().release_capacity(chunk.len());
                                raw.extend_from_slice(&chunk);
                            }
                            received.lock().unwrap().push(raw);
                            let resp = http::Response::builder()
                                .status(200)
                                .header("content-type", "application/json")
                                .body(())
                                .unwrap();
                            let Ok(mut send) = respond.send_response(resp, false) else {
                                return;
                            };
                            let _ = send.send_data(Bytes::from_static(br#"{"ok":true}"#), true);
                        });
                    }
                });
            }
        });
    });
    let addr = addr_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    (
        addr,
        roots,
        accept_count,
        shutdown_tx,
        server_thread,
        received_bodies,
    )
}

#[test]
fn https_h2_close_before_first_data_retries_on_fresh_connection() {
    use std::io::Read;
    use std::sync::atomic::Ordering;

    let (addr, roots, accept_count, shutdown_tx, server_thread, received) =
        spawn_h2_body_close_server(H2BodyCloseFailure::BeforeFirstData);
    let transport = HttpStreamingTransport::with_root_certificates(roots).unwrap();
    let payload = vec![b' '; 1 << 20];
    let request = SealedRequest {
        url: format!("https://localhost:{}/v1/chat/completions", addr.port()),
        headers: vec![],
        payload: payload.clone(),
        tool_names: vec![],
    };
    let opened = transport
        .open_stream(&request, "h2-close-before-data", &CancelToken::new())
        .expect("stream closed before any DATA must retry on a fresh connection");
    assert_eq!(opened.status, 200);
    let mut body = Vec::new();
    let mut reader = opened.reader;
    reader.read_to_end(&mut body).unwrap();
    assert_eq!(body, br#"{"ok":true}"#);
    drop(reader);
    drop(transport);
    let _ = shutdown_tx.send(());
    server_thread.join().unwrap();
    assert_eq!(accept_count.load(Ordering::SeqCst), 2);
    assert_eq!(*received.lock().unwrap(), vec![payload]);
}

#[test]
fn https_h2_close_after_partial_data_retries_on_fresh_connection() {
    use std::io::Read;
    use std::sync::atomic::Ordering;

    let (addr, roots, accept_count, shutdown_tx, server_thread, received) =
        spawn_h2_body_close_server(H2BodyCloseFailure::AfterPartialData);
    let transport = HttpStreamingTransport::with_root_certificates(roots).unwrap();
    let payload = vec![b' '; 1 << 20];
    let request = SealedRequest {
        url: format!("https://localhost:{}/v1/chat/completions", addr.port()),
        headers: vec![],
        payload: payload.clone(),
        tool_names: vec![],
    };
    let opened = transport
        .open_stream(&request, "h2-close-after-partial", &CancelToken::new())
        .expect("stream closed after partial DATA must retry on a fresh connection");
    assert_eq!(opened.status, 200);
    let mut body = Vec::new();
    let mut reader = opened.reader;
    reader.read_to_end(&mut body).unwrap();
    assert_eq!(body, br#"{"ok":true}"#);
    drop(reader);
    drop(transport);
    let _ = shutdown_tx.send(());
    server_thread.join().unwrap();
    assert_eq!(accept_count.load(Ordering::SeqCst), 2);
    assert_eq!(*received.lock().unwrap(), vec![payload]);
}

#[test]
fn https_h2_close_after_complete_body_is_delivery_unknown_not_auto_replayed() {
    use std::io::Read;
    use std::sync::atomic::Ordering;

    let (addr, roots, accept_count, shutdown_tx, server_thread, received) =
        spawn_h2_body_close_server(H2BodyCloseFailure::AfterCompleteBody);
    let transport = HttpStreamingTransport::with_root_certificates(roots).unwrap();
    let payload = vec![b' '; 1 << 20];
    let request = SealedRequest {
        url: format!("https://localhost:{}/v1/chat/completions", addr.port()),
        headers: vec![],
        payload: payload.clone(),
        tool_names: vec![],
    };
    let failure = match transport.open_stream(&request, "h2-close-after-body", &CancelToken::new())
    {
        Ok(_) => panic!("transport-level open_stream must report the lost response head"),
        Err(err) => err,
    };
    match failure {
        TransportFailure::DeliveryUnknown(detail) => assert!(
            detail.contains("h2 response head failed"),
            "expected retryable dropped response-head failure, got {detail:?}"
        ),
        other => panic!("expected retryable dropped response-head failure, got {other:?}"),
    }
    assert_eq!(
        accept_count.load(Ordering::SeqCst),
        1,
        "the transport itself must not replay after delivery is unknown"
    );
    let opened = transport
        .open_stream(&request, "h2-fresh-dial-after-body", &CancelToken::new())
        .expect("an explicit fresh dial after the evicted H2 drop must succeed");
    assert_eq!(opened.status, 200);
    let mut body = Vec::new();
    let mut reader = opened.reader;
    reader.read_to_end(&mut body).unwrap();
    assert_eq!(body, br#"{"ok":true}"#);
    drop(reader);
    drop(transport);
    let _ = shutdown_tx.send(());
    server_thread.join().unwrap();
    assert_eq!(
        accept_count.load(Ordering::SeqCst),
        2,
        "the evicted HTTP/2 connection must be replaced by a fresh dial"
    );
    assert_eq!(*received.lock().unwrap(), vec![payload.clone(), payload]);
}

#[test]
fn https_alpn_falls_back_transparently_to_http1_when_server_declines_h2() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (base_server_cfg, roots) = test_tls_server_and_roots();
    let mut http1_server_cfg = (*base_server_cfg).clone();
    http1_server_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let server_cfg = Arc::new(http1_server_cfg);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_srv = Arc::clone(&accepts);

    let server = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        accepts_srv.fetch_add(1, Ordering::SeqCst);
        let conn = rustls::ServerConnection::new(server_cfg).unwrap();
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        for i in 0..2 {
            let body = read_http_post_over_stream(&mut tls);
            assert_eq!(body["model"], "gpt-4.1");
            let sse = format!(
                "{}{}data: [DONE]\n\n",
                text_frame(&format!("h1-{i}")),
                finish_frame("stop")
            );
            write!(
                tls,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                sse.len(),
                sse
            )
            .unwrap();
            tls.flush().unwrap();
        }
    });

    let transport = HttpStreamingTransport::with_root_certificates(roots).unwrap();
    let base_url = format!("https://localhost:{}/v1", addr.port());
    for i in 0..2 {
        let route = RouteSpec {
            base_url: &base_url,
            api_key: "sk-h1",
            gateway_profiles: &[],
            inference_profile: None,
            extended_cache_ttl: false,
            lineage: "",
            working_dir: "/",
        };
        let provider = StreamingWireProvider {
            model: "gpt-4.1",
            transport: transport.clone(),
            options: RequestOptions {
                protocol: Protocol::OpenAi,
                route,
                max_tokens: 64,
                temperature: None,
                tools: None,
                reasoning: None,
            },
            trace_id: format!("trace-h1-fallback-{i}"),
        };
        let report = provider
            .exchange_streaming(&request(), &mut |_| {}, &CancelToken::new())
            .unwrap();
        match report.outcome {
            ProviderOutcome::Completed { text, .. } => assert_eq!(text, format!("h1-{i}")),
            other => panic!("HTTP/1.1 fallback request {i} failed: {other:?}"),
        }
    }
    server.join().unwrap();
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "HTTP/1.1 ALPN fallback must reuse the handshaken connection via keep-alive without extra dials"
    );
}

#[test]
fn gemini_explicit_cached_contents_creates_reuses_and_falls_back_on_404() {
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tofu_core_rs::engine::provider_wire::{
        gemini_explicit_cache_min_tokens, GeminiExplicitCacheRegistry,
    };
    use tofu_core_rs::wire;

    // 1. Verify documented Google Gemini API minimum token floors (NOT tuning knobs).
    assert_eq!(
        gemini_explicit_cache_min_tokens("gemini-2.5-flash", None),
        Some(1_024)
    );
    assert_eq!(
        gemini_explicit_cache_min_tokens("gemini-2.5-pro", None),
        Some(2_048)
    );
    assert_eq!(
        gemini_explicit_cache_min_tokens("gemini-2.0-flash", None),
        Some(2_048)
    );
    assert_eq!(
        gemini_explicit_cache_min_tokens("gemini-3-pro-preview", None),
        Some(4_096)
    );
    assert_eq!(
        gemini_explicit_cache_min_tokens("gemini-4.0-pro", None),
        None
    );
    assert_eq!(
        gemini_explicit_cache_min_tokens(
            "gemini-custom",
            Some(&json!({"caching": {"explicit_min_tokens": 3072}}))
        ),
        Some(3_072)
    );
    assert_eq!(
        wire::gemini_cached_contents_url("https://generativelanguage.googleapis.com"),
        "https://generativelanguage.googleapis.com/v1beta/cachedContents"
    );
    assert_eq!(
        wire::gemini_cached_contents_url("https://generativelanguage.googleapis.com/v1beta"),
        "https://generativelanguage.googleapis.com/v1beta/cachedContents"
    );

    // 2. Mock Gemini HTTP transport observing create, warm reuse, and 404 expired-cache fallback.
    struct MockGeminiTransport {
        create_calls: AtomicUsize,
        generate_calls: AtomicUsize,
        expire_cache_404: AtomicBool,
        generate_bodies: Mutex<Vec<Vec<u8>>>,
        create_bodies: Mutex<Vec<Vec<u8>>>,
    }

    impl StreamingTransportPort for MockGeminiTransport {
        fn open_stream(
            &self,
            request: &SealedRequest,
            _trace_id: &str,
            _cancel: &CancelToken,
        ) -> Result<StreamingHttpBody, TransportFailure> {
            if request.url.ends_with("/cachedContents") {
                self.create_calls.fetch_add(1, Ordering::SeqCst);
                self.create_bodies
                    .lock()
                    .unwrap()
                    .push(request.payload.clone());
                let resp = json!({
                    "name": "cachedContents/r2a-test-cache-1",
                    "model": "models/gemini-2.5-pro",
                    "expireTime": "2099-01-01T00:00:00Z"
                })
                .to_string();
                return Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: Default::default(),
                    reader: Box::new(Cursor::new(resp.into_bytes())),
                });
            }
            self.generate_calls.fetch_add(1, Ordering::SeqCst);
            self.generate_bodies
                .lock()
                .unwrap()
                .push(request.payload.clone());
            let parsed: Value = serde_json::from_slice(&request.payload).unwrap();
            if self.expire_cache_404.load(Ordering::SeqCst) && parsed.get("cachedContent").is_some()
            {
                return Ok(StreamingHttpBody {
                    status: 404,
                    retry_after_secs: None,
                    response_meta: Default::default(),
                    reader: Box::new(Cursor::new(
                        b"{\"error\":{\"code\":404,\"message\":\"CachedContent not found\"}}"
                            .to_vec(),
                    )),
                });
            }
            let sse = format!(
                "data: {}\n\n",
                json!({
                    "responseId": "resp_gemini_r2a",
                    "candidates": [{
                        "content": {"role": "model", "parts": [{"text": "gemini-ok"}]},
                        "finishReason": "STOP"
                    }],
                    "usageMetadata": {
                        "promptTokenCount": 3000,
                        "cachedContentTokenCount": if parsed.get("cachedContent").is_some() { 2900 } else { 0 },
                        "candidatesTokenCount": 8,
                        "totalTokenCount": 3008
                    }
                })
            );
            Ok(StreamingHttpBody {
                status: 200,
                retry_after_secs: None,
                response_meta: Default::default(),
                reader: Box::new(Cursor::new(sse.into_bytes())),
            })
        }
    }

    let transport = Arc::new(MockGeminiTransport {
        create_calls: AtomicUsize::new(0),
        generate_calls: AtomicUsize::new(0),
        expire_cache_404: AtomicBool::new(false),
        generate_bodies: Mutex::new(Vec::new()),
        create_bodies: Mutex::new(Vec::new()),
    });
    let mut routes = std::collections::HashMap::new();
    routes.insert(
        "gemini-2.5-pro".to_owned(),
        vec![WireEndpointTarget {
            wire_model_id: "gemini-2.5-pro".into(),
            base_url: "https://127.0.0.1:19999/v1beta".into(),
            api_key: "goog-test-key".into(),
            protocol: Protocol::Gemini,
            extra_headers: vec![],
            inference_profile: None,
            max_tokens: 1024,
            provider_id: "google".into(),
            credential_id: "cred-g".into(),
            key_tail: String::new(),
            ..WireEndpointTarget::default()
        }],
    );
    let big_system = "Repository coding rules and system architecture guide. ".repeat(220);
    let big_archive = "Archived file contents from earlier inspection round. ".repeat(120);
    let provider = ResilientStreamingProvider {
        routes,
        transport: Arc::clone(&transport),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: Some(vec![json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read file contents from the workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }
            }
        })]),
        reasoning: None,
        lineage: String::new(),
        working_dir: String::new(),
        trace_id: "trace-gemini-cache".into(),
        sleep_fn: None,
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };

    let registry = GeminiExplicitCacheRegistry::for_test();
    let mut archived_user = Message::text(Role::User, &big_archive);
    archived_user.cache_breakpoint = true;
    let mut archived_asst = Message::text(Role::Assistant, "Acknowledged archived context.");
    archived_asst.cache_breakpoint = true;

    let req_round1 = ProviderRequest::new(
        "gemini-2.5-pro".into(),
        vec![
            Message::text(Role::System, &big_system),
            archived_user.clone(),
            archived_asst.clone(),
            Message::text(Role::User, "Question 1: summarize module A."),
        ],
        1,
        true,
    );

    // Measure uncached reference byte size for exact before/after delta.
    let uncached_prepared = prepare(
        &req_round1,
        &RequestOptions {
            protocol: Protocol::Gemini,
            route: RouteSpec {
                base_url: "https://127.0.0.1:19999/v1beta",
                api_key: "goog-test-key",
                gateway_profiles: &[],
                inference_profile: None,
                extended_cache_ttl: false,
                lineage: "",
                working_dir: "/",
            },
            max_tokens: 1024,
            temperature: None,
            tools: provider.tools.as_deref(),
            reasoning: None,
        },
    )
    .unwrap();
    let uncached_bytes = uncached_prepared.sealed.payload.len();

    // Round 1 (cold): creates cachedContents once, sends slim cachedContent generateContent.
    let (out1, _) = provider.stream_with_gemini_cache_registry(
        &req_round1,
        &mut |_| {},
        &CancelToken::new(),
        &registry,
    );
    assert!(matches!(out1, ProviderOutcome::Completed { ref text, .. } if text == "gemini-ok"));
    assert_eq!(transport.create_calls.load(Ordering::SeqCst), 1);
    assert_eq!(transport.generate_calls.load(Ordering::SeqCst), 1);
    assert_eq!(registry.len(), 1);

    let create_json: Value =
        serde_json::from_slice(&transport.create_bodies.lock().unwrap()[0]).unwrap();
    assert_eq!(create_json["model"], "models/gemini-2.5-pro");
    assert!(create_json.get("systemInstruction").is_some());
    assert!(create_json.get("tools").is_some());
    assert_eq!(create_json["contents"].as_array().unwrap().len(), 2);

    let r1_bytes = transport.generate_bodies.lock().unwrap()[0].len();
    let r1_json: Value =
        serde_json::from_slice(&transport.generate_bodies.lock().unwrap()[0]).unwrap();
    assert_eq!(r1_json["cachedContent"], "cachedContents/r2a-test-cache-1");
    assert!(r1_json.get("systemInstruction").is_none());
    assert!(r1_json.get("tools").is_none());
    assert_eq!(r1_json["contents"].as_array().unwrap().len(), 1);
    assert!(
        r1_bytes * 10 < uncached_bytes,
        "cached generateContent body ({r1_bytes} B) should be >90% smaller than uncached ({uncached_bytes} B)"
    );

    // Round 2 (warm): reuses cachedContents with ZERO create calls.
    let req_round2 = ProviderRequest::new(
        "gemini-2.5-pro".into(),
        vec![
            Message::text(Role::System, &big_system),
            archived_user.clone(),
            archived_asst.clone(),
            Message::text(Role::User, "Question 2: explain module B."),
        ],
        2,
        true,
    );
    let (out2, _) = provider.stream_with_gemini_cache_registry(
        &req_round2,
        &mut |_| {},
        &CancelToken::new(),
        &registry,
    );
    assert!(matches!(out2, ProviderOutcome::Completed { ref text, .. } if text == "gemini-ok"));
    assert_eq!(
        transport.create_calls.load(Ordering::SeqCst),
        1,
        "warm round must reuse cachedContents without recreating"
    );
    assert_eq!(transport.generate_calls.load(Ordering::SeqCst), 2);
    let r2_bytes = transport.generate_bodies.lock().unwrap()[1].len();
    println!(
        "GEMINI_CACHE_MEASURE uncached_bytes={uncached_bytes} cached_r1_bytes={r1_bytes} cached_r2_bytes={r2_bytes}"
    );

    // Round 3 (404 expired server-side): transparently evicts & falls back to uncached body.
    transport.expire_cache_404.store(true, Ordering::SeqCst);
    let (out3, _) = provider.stream_with_gemini_cache_registry(
        &req_round2,
        &mut |_| {},
        &CancelToken::new(),
        &registry,
    );
    assert!(
        matches!(out3, ProviderOutcome::Completed { ref text, .. } if text == "gemini-ok"),
        "404 expired cache must transparently fall back to uncached generateContent: {out3:?}"
    );
    assert!(
        registry.is_empty(),
        "404 fallback must evict the expired cachedContent key"
    );
    let bodies = transport.generate_bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        4,
        "round 3 attempts cached (404) then uncached (200)"
    );
    let fallback_json: Value = serde_json::from_slice(&bodies[3]).unwrap();
    assert!(fallback_json.get("cachedContent").is_none());
    assert!(fallback_json.get("systemInstruction").is_some());
    assert!(fallback_json.get("tools").is_some());
    assert_eq!(fallback_json["contents"].as_array().unwrap().len(), 3);
}

#[test]
fn openai_and_responses_multiturn_wire_prefix_is_100_percent_byte_identical_without_cache_control()
{
    fn contains_cache_control(v: &Value) -> bool {
        match v {
            Value::Object(map) => {
                map.contains_key("cache_control") || map.values().any(contains_cache_control)
            }
            Value::Array(items) => items.iter().any(contains_cache_control),
            _ => false,
        }
    }

    let tools = vec![json!({
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a workspace file.",
            "parameters": {
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }
        }
    })];

    for with_compiler_breakpoints in [false, true] {
        for model in ["deepseek-v4.1-flash", "glm-5.3", "qwen3.5-plus", "gpt-5.6"] {
            let mut sys = Message::text(Role::System, "You are a concise coding agent.");
            let mut u1 = Message::text(Role::User, "Inspect src/lib.rs and fix the bug.");
            let mut a1 = Message::text(Role::Assistant, "");
            a1.tool_calls = vec![ToolCall {
                id: "call_1".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"src/lib.rs"}"#.into(),
            }];
            let mut t1 = Message::tool_result("call_1", "fn add(a: i32, b: i32) -> i32 { a - b }");
            let mut a2 = Message::text(Role::Assistant, "Found subtraction bug.");
            a2.tool_calls = vec![ToolCall {
                id: "call_2".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"tests/basic.rs"}"#.into(),
            }];
            let mut t2 = Message::tool_result("call_2", "assert_eq!(add(2, 2), 4);");

            if with_compiler_breakpoints {
                sys.cache_breakpoint = true;
                u1.cache_breakpoint = true;
                t1.cache_breakpoint = true;
                t2.cache_breakpoint = true;
            }

            let turns = [
                vec![sys.clone(), u1.clone()],
                vec![sys.clone(), u1.clone(), a1.clone(), t1.clone()],
                vec![
                    sys.clone(),
                    u1.clone(),
                    a1.clone(),
                    t1.clone(),
                    a2.clone(),
                    t2.clone(),
                ],
            ];

            let opts = RequestOptions {
                protocol: Protocol::OpenAi,
                route: RouteSpec::plain("http://127.0.0.1:1/v1", "sk-test"),
                max_tokens: 16_384,
                temperature: None,
                tools: Some(&tools),
                reasoning: None,
            };

            let mut prev_msgs: Option<Vec<Vec<u8>>> = None;
            let mut prev_tools_bytes: Option<Vec<u8>> = None;
            for (turn_idx, msgs) in turns.iter().enumerate() {
                let req =
                    ProviderRequest::new(model.into(), msgs.clone(), (turn_idx + 1) as u32, true);
                let prepared = prepare(&req, &opts).expect("prepare OpenAI turn");
                let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
                assert!(
                    !contains_cache_control(&payload),
                    "OpenAI wire payload for {model} (compiler_bp={with_compiler_breakpoints}, turn={turn_idx}) must NEVER contain cache_control: {payload}"
                );
                let cur_tools = serde_json::to_vec(&payload["tools"]).unwrap();
                if let Some(ref pt) = prev_tools_bytes {
                    assert_eq!(*pt, cur_tools, "tools bytes mutated on {model}");
                }
                prev_tools_bytes = Some(cur_tools);

                let cur_msgs: Vec<Vec<u8>> = payload["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| serde_json::to_vec(m).unwrap())
                    .collect();
                if let Some(ref pm) = prev_msgs {
                    for (idx, prev_bytes) in pm.iter().enumerate() {
                        assert_eq!(
                            prev_bytes,
                            &cur_msgs[idx],
                            "OpenAI prefix message[{idx}] mutated between turn {} and {} for {model} (compiler_bp={with_compiler_breakpoints}):\nprev={}\ncur={}",
                            turn_idx,
                            turn_idx + 1,
                            String::from_utf8_lossy(prev_bytes),
                            String::from_utf8_lossy(&cur_msgs[idx]),
                        );
                    }
                }
                prev_msgs = Some(cur_msgs);
            }
        }
    }

    // OpenAI Responses protocol must also emit zero `cache_control` and preserve 100% byte-identical prefix.
    let mut sys = Message::text(Role::System, "Concise responses agent.");
    sys.cache_breakpoint = true;
    let mut u1 = Message::text(Role::User, "Hello");
    u1.cache_breakpoint = true;
    let mut a1 = Message::text(Role::Assistant, "Hi");
    a1.cache_breakpoint = true;
    let u2 = Message::text(Role::User, "Next step");
    let resp_opts = RequestOptions {
        protocol: Protocol::Responses,
        route: RouteSpec::plain("http://127.0.0.1:1/v1", "sk-test"),
        max_tokens: 16_384,
        temperature: None,
        tools: Some(&tools),
        reasoning: None,
    };
    let r1: Value = serde_json::from_slice(
        &prepare(
            &ProviderRequest::new("gpt-4o".into(), vec![sys.clone(), u1.clone()], 1, true),
            &resp_opts,
        )
        .unwrap()
        .sealed
        .payload,
    )
    .unwrap();
    let r2: Value = serde_json::from_slice(
        &prepare(
            &ProviderRequest::new("gpt-4o".into(), vec![sys, u1, a1, u2], 2, true),
            &resp_opts,
        )
        .unwrap()
        .sealed
        .payload,
    )
    .unwrap();
    assert!(!contains_cache_control(&r1));
    assert!(!contains_cache_control(&r2));
    assert_eq!(r1["instructions"], r2["instructions"]);
    assert_eq!(
        serde_json::to_vec(&r1["input"][0]).unwrap(),
        serde_json::to_vec(&r2["input"][0]).unwrap(),
        "Responses input prefix must be 100% byte-identical across turns"
    );

    // Anthropic MUST still retain its native `cache_control` breakpoints.
    let mut a_sys = Message::text(Role::System, "Anthropic agent.");
    a_sys.cache_breakpoint = true;
    let mut a_u1 = Message::text(Role::User, "Check");
    a_u1.cache_breakpoint = true;
    let ant_opts = RequestOptions {
        protocol: Protocol::Anthropic,
        route: RouteSpec::plain("http://127.0.0.1:1/v1", "sk-test"),
        max_tokens: 4096,
        temperature: None,
        tools: Some(&tools),
        reasoning: None,
    };
    let ant: Value = serde_json::from_slice(
        &prepare(
            &ProviderRequest::new("claude-sonnet-4".into(), vec![a_sys, a_u1], 1, true),
            &ant_opts,
        )
        .unwrap()
        .sealed
        .payload,
    )
    .unwrap();
    assert!(
        contains_cache_control(&ant),
        "Protocol::Anthropic MUST preserve cache_control breakpoints: {ant}"
    );
}

#[test]
fn record_quota_exhausted_and_provider_deliver_distinct_owner_user_ids() {
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let now_ms = 1_800_000_000_000u64;
    let reset_a = now_ms + 3_600_000;
    let reset_b = now_ms + 7_200_000;
    let cb =
        ProviderCircuitBreaker::with_clock(3, Duration::from_secs(30), Arc::new(move || now_ms));

    let observed: Arc<Mutex<Vec<(u64, String, u64, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let obs_clone = Arc::clone(&observed);
    let observer: QuotaExhaustedObserver =
        Arc::new(move |owner_user_id, target, until_ms, detail| {
            obs_clone.lock().unwrap().push((
                owner_user_id,
                target.credential_scope_key(),
                until_ms,
                detail.to_owned(),
            ));
        });
    cb.set_quota_observer(Some(observer));

    let make_target = |cred: &str| WireEndpointTarget {
        protocol: Protocol::OpenAi,
        base_url: "https://provider.example/v1".into(),
        wire_model_id: "gpt-test".into(),
        provider_id: "openai".into(),
        credential_id: cred.into(),
        account_id: String::new(),
        ..WireEndpointTarget::default()
    };

    let target_a = make_target("cred-a");
    let target_b = make_target("cred-b");
    cb.record_quota_exhausted(42, &target_a, Some(reset_a), "owner 42 exhausted", None);
    cb.record_quota_exhausted(99, &target_b, Some(reset_b), "owner 99 exhausted", None);

    struct Quota429Transport;
    impl StreamingTransportPort for Quota429Transport {
        fn open_stream(
            &self,
            _request: &SealedRequest,
            _trace_id: &str,
            _cancel: &CancelToken,
        ) -> Result<StreamingHttpBody, TransportFailure> {
            Ok(StreamingHttpBody {
                status: 429,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(Cursor::new(
                    br#"{"error":{"code":"insufficient_quota","message":"Plan exhausted"}}"#
                        .to_vec(),
                )),
            })
        }
    }

    for (owner_user_id, cred) in [(7_u64, "cred-7"), (13_u64, "cred-13")] {
        let provider = ResilientStreamingProvider {
            routes: HashMap::from([("gpt-test".to_owned(), vec![make_target(cred)])]),
            transport: Quota429Transport,
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: format!("lin-{owner_user_id}"),
            working_dir: String::new(),
            trace_id: format!("trace-{owner_user_id}"),
            sleep_fn: None,
            circuit_breaker: Some(Arc::clone(&cb)),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest::new(
            "gpt-test".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let outcome = provider.stream(&req, &mut |_| {}, &CancelToken::new());
        assert!(matches!(
            outcome,
            ProviderOutcome::HttpError { status: 429, .. }
        ));
    }

    let events = observed.lock().unwrap().clone();
    assert_eq!(events.len(), 4);
    assert_eq!(
        events[0],
        (
            42,
            "cred:openai:cred-a:".to_owned(),
            reset_a,
            "owner 42 exhausted".to_owned()
        )
    );
    assert_eq!(
        events[1],
        (
            99,
            "cred:openai:cred-b:".to_owned(),
            reset_b,
            "owner 99 exhausted".to_owned()
        )
    );
    assert_eq!(events[2].0, 7);
    assert_eq!(events[2].1, "cred:openai:cred-7:");
    assert_eq!(events[2].3, "Plan exhausted");
    assert_eq!(events[3].0, 13);
    assert_eq!(events[3].1, "cred:openai:cred-13:");
    assert_eq!(events[3].3, "Plan exhausted");
}

#[test]
fn route_service_unconfigured_and_all_unhealthy_are_distinguishable_typed_failures() {
    use tofu_core_rs::engine::provider_wire::{
        build_engine_route_service_with_env, HttpStreamingTransport, RouteAvailabilityFailure,
        StreamingTransportPort, TransportFailure,
    };
    use tofu_core_rs::wire::SealedRequest;
    use tofu_core_utils::network_auth::route_specs::ProxyEnvironment;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let unconfigured = std::env::temp_dir().join(format!(
        "tofu-engine-route-unconfigured-{}-{stamp}",
        std::process::id()
    ));
    let unhealthy = std::env::temp_dir().join(format!(
        "tofu-engine-route-unhealthy-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&unconfigured).unwrap();
    std::fs::create_dir_all(&unhealthy).unwrap();
    std::fs::write(
        unhealthy.join("server_config.json"),
        serde_json::json!({"proxy_pool":[{"id":"models","scope":"subscription",
            "enabled":true,"url":"http://127.0.0.1:9"}]})
        .to_string(),
    )
    .unwrap();
    let request = SealedRequest {
        url: "https://codex-test.invalid/backend-api/codex/responses".into(),
        headers: vec![("Content-Type".into(), "application/json".into())],
        payload: br#"{"model":"gpt-6.2-sol"}"#.to_vec(),
        tool_names: Vec::new(),
    };
    let attempt = |dir: &std::path::Path, trace: &str| {
        let svc =
            build_engine_route_service_with_env(1, dir.to_path_buf(), ProxyEnvironment::default())
                .unwrap();
        let transport = HttpStreamingTransport::new()
            .unwrap()
            .with_route_service_scope(1, svc, "subscription");
        transport.open_stream(&request, trace, &CancelToken::new())
    };

    let unconfigured_error = match attempt(&unconfigured, "route-unconfigured") {
        Err(error) => error,
        Ok(_) => panic!("an unconfigured route authority must not open a stream"),
    };
    assert!(
        matches!(
            &unconfigured_error,
            TransportFailure::RouteUnavailable(RouteAvailabilityFailure::NotConfigured)
        ),
        "{unconfigured_error:?}"
    );

    let unhealthy_error = match attempt(&unhealthy, "route-unhealthy") {
        Err(error) => error,
        Ok(_) => panic!("a route authority with only dead candidates must not open a stream"),
    };
    assert!(
        matches!(
            &unhealthy_error,
            TransportFailure::RouteUnavailable(RouteAvailabilityFailure::AllUnhealthy)
        ),
        "{unhealthy_error:?}"
    );

    let unconfigured_reason = match &unconfigured_error {
        TransportFailure::RouteUnavailable(reason) => reason,
        other => panic!("expected typed route availability failure, got {other:?}"),
    };
    let unhealthy_reason = match &unhealthy_error {
        TransportFailure::RouteUnavailable(reason) => reason,
        other => panic!("expected typed route availability failure, got {other:?}"),
    };
    assert!(unconfigured_reason.retryable());
    assert!(unhealthy_reason.retryable());
    assert_ne!(unconfigured_reason.reason(), unhealthy_reason.reason());
    assert!(!format!("{unconfigured_error:?}").contains("delivery is unknown"));
    assert!(!format!("{unhealthy_error:?}").contains("delivery is unknown"));

    let _ = std::fs::remove_dir_all(&unconfigured);
    let _ = std::fs::remove_dir_all(&unhealthy);
}

#[test]
fn resilient_provider_does_not_replay_delivery_unknown_lost_response_head() {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tofu_core_rs::engine::ports::{ProviderPort, ProviderRequest};
    use tofu_core_rs::engine::provider_wire::{
        ResilientStreamingProvider, RetryBackoffConfig, StreamingHttpBody, StreamingTransportPort,
        TransportFailure, WireEndpointTarget,
    };
    use tofu_core_rs::engine::types::{Message, ProviderOutcome, Role};
    use tofu_core_rs::wire::{Protocol, SealedRequest};

    struct LostHeadTransport {
        calls: AtomicUsize,
    }
    impl StreamingTransportPort for LostHeadTransport {
        fn open_stream(
            &self,
            _request: &SealedRequest,
            _trace_id: &str,
            _cancel: &CancelToken,
        ) -> Result<StreamingHttpBody, TransportFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            // The full request body was sent but no response head arrived.
            // Delivery is unknown (provider may have processed/billed), so the
            // provider must NOT auto-replay.
            Err(TransportFailure::DeliveryUnknown(
                "h2 response head failed: peer closed connection without close_notify".into(),
            ))
        }
    }
    let provider = ResilientStreamingProvider {
        routes: HashMap::from([(
            "lost-head-model".to_owned(),
            vec![WireEndpointTarget {
                wire_model_id: "lost-head-model".into(),
                base_url: "https://provider.invalid/v1".into(),
                api_key: "sk-test".into(),
                protocol: Protocol::OpenAi,
                max_tokens: 64,
                ..WireEndpointTarget::default()
            }],
        )]),
        transport: LostHeadTransport {
            calls: AtomicUsize::new(0),
        },
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: String::new(),
        working_dir: String::new(),
        trace_id: "lost-head".into(),
        sleep_fn: Some(Arc::new(|_, _| true)),
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let request = ProviderRequest::new(
        "lost-head-model".into(),
        vec![Message::text(Role::User, "ping")],
        1,
        false,
    );
    let mut items = Vec::new();
    let outcome = provider.stream(&request, &mut |item| items.push(item), &CancelToken::new());
    match outcome {
        ProviderOutcome::Dropped { detail, .. } => {
            assert!(
                detail.contains("Provider request delivery is unknown. Automatic replay stopped."),
                "must surface delivery uncertainty explicitly: {detail}"
            );
            assert!(detail.contains("response head failed"), "{detail}");
        }
        other => panic!("expected dropped delivery-unknown outcome, got {other:?}"),
    }
    assert_eq!(
        provider.transport.calls.load(Ordering::SeqCst),
        1,
        "delivery-unknown must not be auto-replayed (double-charge risk)"
    );
    assert!(items.is_empty(), "no output should be emitted");
}

#[test]
fn resilient_provider_replays_not_delivered_failure_on_a_fresh_attempt() {
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tofu_core_rs::engine::ports::ProviderRequest;
    use tofu_core_rs::engine::provider_wire::{
        ResilientStreamingProvider, RetryBackoffConfig, StreamingHttpBody, StreamingTransportPort,
        TransportFailure, WireEndpointTarget,
    };
    use tofu_core_rs::engine::types::{Message, ProviderOutcome, Role};
    use tofu_core_rs::wire::{Protocol, SealedRequest};

    struct NotDeliveredOnceTransport {
        calls: AtomicUsize,
    }
    impl StreamingTransportPort for NotDeliveredOnceTransport {
        fn open_stream(
            &self,
            _request: &SealedRequest,
            _trace_id: &str,
            _cancel: &CancelToken,
        ) -> Result<StreamingHttpBody, TransportFailure> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                // No request byte reached the provider; replay is safe.
                return Err(TransportFailure::NotDelivered(
                    "connect failed: connection refused".into(),
                ));
            }
            let sse = format!(
                "{}{}data: [DONE]\n\n",
                text_frame("recovered-not-delivered"),
                finish_frame("stop")
            );
            Ok(StreamingHttpBody {
                status: 200,
                retry_after_secs: None,
                response_meta: Default::default(),
                reader: Box::new(Cursor::new(sse.into_bytes())),
            })
        }
    }
    let provider = ResilientStreamingProvider {
        routes: HashMap::from([(
            "not-delivered-model".to_owned(),
            vec![WireEndpointTarget {
                wire_model_id: "not-delivered-model".into(),
                base_url: "https://provider.invalid/v1".into(),
                api_key: "sk-test".into(),
                protocol: Protocol::OpenAi,
                max_tokens: 64,
                ..WireEndpointTarget::default()
            }],
        )]),
        transport: NotDeliveredOnceTransport {
            calls: AtomicUsize::new(0),
        },
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: String::new(),
        working_dir: String::new(),
        trace_id: "not-delivered".into(),
        sleep_fn: Some(Arc::new(|_, _| true)),
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let request = ProviderRequest::new(
        "not-delivered-model".into(),
        vec![Message::text(Role::User, "ping")],
        1,
        false,
    );
    let mut items = Vec::new();
    let (outcome, attempts) =
        provider.stream_with_stats(&request, &mut |item| items.push(item), &CancelToken::new());
    assert_eq!(attempts, 2, "{outcome:?}");
    assert!(
        matches!(outcome, ProviderOutcome::Completed { ref text, .. } if text == "recovered-not-delivered"),
        "{outcome:?}"
    );
    assert_eq!(
        provider.transport.calls.load(Ordering::SeqCst),
        2,
        "provably-not-delivered failure must replay once on a fresh attempt"
    );
    assert_eq!(items.len(), 1, "only the replayed attempt emits output");
}

#[test]
fn resilient_provider_retries_typed_route_availability_without_delivery_unknown() {
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tofu_core_rs::engine::ports::{ProviderPort, ProviderRequest};
    use tofu_core_rs::engine::provider_wire::{
        ResilientStreamingProvider, RetryBackoffConfig, RouteAvailabilityFailure,
        StreamingHttpBody, StreamingTransportPort, TransportFailure, WireEndpointTarget,
    };
    use tofu_core_rs::engine::types::{Message, ProviderOutcome, Role};
    use tofu_core_rs::wire::{Protocol, SealedRequest};

    struct AvailabilityTransport {
        calls: AtomicUsize,
        always_unhealthy: bool,
    }
    impl StreamingTransportPort for AvailabilityTransport {
        fn open_stream(
            &self,
            _request: &SealedRequest,
            _trace_id: &str,
            _cancel: &CancelToken,
        ) -> Result<StreamingHttpBody, TransportFailure> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                return Err(TransportFailure::RouteUnavailable(
                    RouteAvailabilityFailure::NotConfigured,
                ));
            }
            if self.always_unhealthy || call == 1 {
                return Err(TransportFailure::RouteUnavailable(
                    RouteAvailabilityFailure::AllUnhealthy,
                ));
            }
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            Ok(StreamingHttpBody {
                status: 200,
                retry_after_secs: None,
                response_meta: Default::default(),
                reader: Box::new(Cursor::new(sse.as_bytes().to_vec())),
            })
        }
    }
    let provider = |transport: AvailabilityTransport| {
        let mut routes = HashMap::new();
        routes.insert(
            "route-availability-test".to_owned(),
            vec![WireEndpointTarget {
                wire_model_id: "route-availability-test".into(),
                base_url: "https://provider.invalid/v1".into(),
                api_key: "sk-test".into(),
                protocol: Protocol::OpenAi,
                max_tokens: 256,
                ..WireEndpointTarget::default()
            }],
        );
        ResilientStreamingProvider {
            routes,
            transport,
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "route-availability".into(),
            sleep_fn: Some(Arc::new(|_, _| true)),
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        }
    };
    let request = ProviderRequest::new(
        "route-availability-test".into(),
        vec![Message::text(Role::User, "ping")],
        1,
        false,
    );

    let retrying = provider(AvailabilityTransport {
        calls: AtomicUsize::new(0),
        always_unhealthy: false,
    });
    let outcome = retrying.stream(&request, &mut |_| {}, &CancelToken::new());
    assert!(
        matches!(outcome, ProviderOutcome::Completed { ref text, .. } if text == "ok"),
        "{outcome:?}"
    );
    assert_eq!(
        retrying.transport.calls.load(Ordering::SeqCst),
        3,
        "pre-dispatch route availability failures are retryable"
    );

    let exhausted = provider(AvailabilityTransport {
        calls: AtomicUsize::new(0),
        always_unhealthy: true,
    });
    let outcome = exhausted.stream(&request, &mut |_| {}, &CancelToken::new());
    let reason = match outcome {
        ProviderOutcome::RouteUnavailable { reason } => reason,
        other => panic!("expected typed route availability outcome, got {other:?}"),
    };
    assert_eq!(reason, RouteAvailabilityFailure::AllUnhealthy);
    assert!(reason.retryable());
    assert_eq!(reason.reason(), "all_unhealthy");
    assert!(
        exhausted.transport.calls.load(Ordering::SeqCst) > 1,
        "typed availability failures retry before exhausting the budget"
    );
}

fn stream_decoded_for(protocol: Protocol, model: &str, body: String) -> ProviderReport {
    let req = ProviderRequest::new(
        model.into(),
        vec![Message::text(Role::User, "hello")],
        1,
        true,
    );
    let prepared = prepare(&req, &options(protocol)).unwrap();
    let stream = StreamingHttpBody {
        status: 200,
        retry_after_secs: None,
        response_meta: Default::default(),
        reader: Box::new(std::io::Cursor::new(body.into_bytes())),
    };
    stream_decode(&prepared, stream, "trace", &mut |_| {}, &CancelToken::new())
}

#[test]
fn stream_decode_classifies_provider_finish_reasons_instead_of_opaque_internal_error() {
    // Canonicalizable completion aliases complete cleanly.
    for (wire_finish, expected) in [
        ("end_turn", "stop"),
        ("stop_sequence", "stop"),
        ("pause_turn", "stop"),
        ("STOP", "stop"),
        ("max_tokens", "length"),
        ("max_output_tokens", "length"),
        ("MAX_TOKENS", "length"),
    ] {
        let report = stream_decoded_for(
            Protocol::OpenAi,
            "deepseek-v4.1-flash-1214",
            text_frame("ok") + &finish_frame(wire_finish),
        );
        assert!(
            matches!(
                report.outcome,
                ProviderOutcome::Completed { ref finish_reason, ref text, .. }
                    if finish_reason == expected && text == "ok"
            ),
            "wire_finish={wire_finish} -> {:?}",
            report.outcome
        );
    }

    // Tool-call aliases (`tool_use`, `function_call`) complete with canonical `tool_calls`.
    for wire_finish in ["tool_use", "function_call"] {
        let tool_chunk = frame(json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "read_files", "arguments": "{\"path\":\"a\"}"}
                    }]
                },
                "finish_reason": null
            }]
        }));
        let report = stream_decoded_for(
            Protocol::OpenAi,
            "deepseek-v4.1-flash-1214",
            tool_chunk + &finish_frame(wire_finish),
        );
        assert!(
            matches!(
                report.outcome,
                ProviderOutcome::Completed { ref finish_reason, ref tool_calls, .. }
                    if finish_reason == "tool_calls" && tool_calls.len() == 1
            ),
            "wire_finish={wire_finish} -> {:?}",
            report.outcome
        );
    }

    // `function_call` with zero tool calls is treated as retryable tool_payload_missing drop.
    let missing_tool = stream_decoded_for(
        Protocol::OpenAi,
        "deepseek-v4.1-flash-1214",
        text_frame("oops") + &finish_frame("function_call"),
    );
    assert!(
        matches!(
            missing_tool.outcome,
            ProviderOutcome::Dropped { ref detail, .. } if detail.contains("tool_payload_missing")
        ),
        "{:?}",
        missing_tool.outcome
    );

    // Context-window finish reasons map to ContextOverflow (both Anthropic & OpenAI-compat).
    let anthropic_overflow = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"model_context_window_exceeded\"},\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    )
    .to_owned();
    let report = stream_decoded_for(Protocol::Anthropic, "claude-sonnet-4-5", anthropic_overflow);
    assert!(
        matches!(
            report.outcome,
            ProviderOutcome::ContextOverflow { ref detail }
                if detail.contains("model_context_window_exceeded")
        ),
        "{:?}",
        report.outcome
    );

    // Refusal/safety aliases map to ContentFilter.
    for refusal_reason in ["sensitive", "refusal", "SAFETY"] {
        let report = stream_decoded_for(
            Protocol::OpenAi,
            "deepseek-v4.1-flash-1214",
            text_frame("blocked") + &finish_frame(refusal_reason),
        );
        assert!(
            matches!(report.outcome, ProviderOutcome::ContentFilter { .. }),
            "refusal_reason={refusal_reason} -> {:?}",
            report.outcome
        );
    }

    // Upstream abnormal/interrupted terminations map to retryable Dropped with reason preserved.
    for drop_reason in [
        "insufficient_system_resource",
        "error",
        "network_error",
        "abort",
        "unknown",
        "OTHER",
    ] {
        let report = stream_decoded_for(
            Protocol::OpenAi,
            "deepseek-v4.1-flash-1214",
            frame(
                json!({"choices":[{"delta":{"reasoning_content":"thinking","content":"partial"}}]}),
            ) + &finish_frame(drop_reason),
        );
        assert!(
            matches!(
                report.outcome,
                ProviderOutcome::Dropped { ref partial_text, ref detail }
                    if partial_text == "partial" && detail.contains(drop_reason)
            ),
            "drop_reason={drop_reason} -> {:?}",
            report.outcome
        );
    }

    // Truly unknown finish reasons still fail closed as Internal, naming the exact finish_reason.
    let unknown = stream_decoded_for(
        Protocol::OpenAi,
        "deepseek-v4.1-flash-1214",
        text_frame("x") + &finish_frame("invented_reason"),
    );
    assert!(
        matches!(
            unknown.outcome,
            ProviderOutcome::Internal { ref detail }
                if detail.contains("finish_reason=invented_reason")
        ),
        "{:?}",
        unknown.outcome
    );
}

#[test]
fn repetition_finish_reason_is_an_abnormal_drop_not_a_replay_refusal() {
    // vLLM repetition detection ends an OpenAI-compatible stream with
    // finish_reason="repetition" (normally in the same chunk as the last text).
    // It is a real non-success provider termination, not a replay-metadata
    // defect: preserve the provider's finish reason and settle it as an
    // abnormal drop instead of an opaque internal refusal.
    let body = frame(json!({
        "choices": [{
            "index": 0,
            "delta": {"content": "looping text"},
            "finish_reason": "repetition"
        }]
    })) + "data: [DONE]\n\n";
    for report in [
        stream_decoded_for(Protocol::OpenAi, "deepseek-v4.1-flash-1214", body.clone()),
        decoded(body),
    ] {
        assert!(
            matches!(
                &report.outcome,
                ProviderOutcome::Dropped { ref partial_text, ref detail }
                    if partial_text == "looping text"
                        && detail.contains("finish_reason=repetition")
            ),
            "{:?}",
            report.outcome
        );
    }
}

#[test]
fn stream_decode_accepts_tool_call_caller_and_replays_gemini_extra_content_without_cross_protocol_leakage(
) {
    // 1. OpenAI-compat tool_calls with `caller: null`, `caller: {"type":"direct"}`, and `caller: {"type":"program"}`.
    for caller in [
        Value::Null,
        json!({"type": "direct"}),
        json!({"type": "program", "program_id": "prog_1"}),
    ] {
        let body = frame(json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "read_files", "arguments": "{\"path\":\"a\"}"},
                        "caller": caller
                    }]
                },
                "finish_reason": null
            }]
        })) + &finish_frame("tool_calls");
        let report = stream_decoded_for(Protocol::OpenAi, "deepseek-v4.1-flash-1214", body);
        assert!(
            matches!(
                report.outcome,
                ProviderOutcome::Completed { ref tool_calls, ref finish_reason, .. }
                    if finish_reason == "tool_calls" && tool_calls.len() == 1 && tool_calls[0].id == "call_1"
            ),
            "{:?}",
            report.outcome
        );
    }

    // 2. OpenAI-compat Gemini stream carrying per-call `extra_content.google.thought_signature`.
    let gemini_openai_body = frame(json!({
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "reasoning_content": "Plan"},
            "finish_reason": null
        }]
    })) + &frame(json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [
                    {
                        "index": 0,
                        "id": "call_g1",
                        "type": "function",
                        "function": {"name": "read_files", "arguments": "{\"path\":\"a\"}"},
                        "extra_content": {"google": {"thought_signature": "CiQB-sig-1"}}
                    },
                    {
                        "index": 1,
                        "id": "call_g2",
                        "type": "function",
                        "function": {"name": "run_command", "arguments": "{\"command\":\"ls\"}"},
                        "extra_content": {"google": {"thought_signature": "CiQB-sig-2"}}
                    }
                ]
            },
            "finish_reason": null
        }]
    })) + &finish_frame("tool_calls");

    let report = stream_decoded_for(Protocol::OpenAi, "gemini-2.5-pro", gemini_openai_body);
    let ProviderOutcome::Completed {
        text,
        tool_calls,
        reasoning_blocks,
        ..
    } = report.outcome
    else {
        panic!("expected Completed, got {:?}", report.outcome);
    };
    assert_eq!(tool_calls.len(), 2);

    let mut assistant = Message::text(Role::Assistant, text);
    assistant.tool_calls = tool_calls;
    assistant.reasoning_blocks = reasoning_blocks;
    let history = vec![
        Message::text(Role::User, "inspect"),
        assistant,
        Message::tool_result("call_g1", "a-content"),
        Message::tool_result("call_g2", "ls-out"),
    ];
    let tools = [
        json!({"type":"function","function":{"name":"read_files","parameters":{"type":"object"}}}),
        json!({"type":"function","function":{"name":"run_command","parameters":{"type":"object"}}}),
    ];

    // Replays both thought signatures onto Gemini over OpenAI Chat Completions.
    let mut openai_opts = options(Protocol::OpenAi);
    openai_opts.tools = Some(&tools);
    let gemini_openai_next = prepare(
        &ProviderRequest::new("gemini-2.5-pro".into(), history.clone(), 2, true),
        &openai_opts,
    )
    .unwrap();
    let payload: Value = serde_json::from_slice(&gemini_openai_next.sealed.payload).unwrap();
    let assistant_wire = payload["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .unwrap();
    assert_eq!(
        assistant_wire["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        "CiQB-sig-1"
    );
    assert_eq!(
        assistant_wire["tool_calls"][1]["extra_content"]["google"]["thought_signature"],
        "CiQB-sig-2"
    );

    // Replays both thought signatures onto native Gemini protocol.
    let mut gemini_opts = options(Protocol::Gemini);
    gemini_opts.tools = Some(&tools);
    let gemini_native_next = prepare(
        &ProviderRequest::new("gemini-2.5-pro".into(), history.clone(), 2, true),
        &gemini_opts,
    )
    .unwrap();
    let gemini_payload: Value = serde_json::from_slice(&gemini_native_next.sealed.payload).unwrap();
    let model_parts = gemini_payload["contents"][1]["parts"].as_array().unwrap();
    assert_eq!(model_parts[0]["thoughtSignature"], "CiQB-sig-1");
    assert!(model_parts[0]["functionCall"]
        .get("thoughtSignature")
        .is_none());
    assert_eq!(model_parts[1]["thoughtSignature"], "CiQB-sig-2");
    assert!(model_parts[1]["functionCall"]
        .get("thoughtSignature")
        .is_none());

    // Cross-model failover to non-Gemini OpenAI (e.g. DeepSeek) never leaks Google extra_content.
    let deepseek_next = prepare(
        &ProviderRequest::new("deepseek-v4.1-flash-1214".into(), history.clone(), 2, true),
        &openai_opts,
    )
    .unwrap();
    let ds_payload: Value = serde_json::from_slice(&deepseek_next.sealed.payload).unwrap();
    let ds_assistant = ds_payload["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .unwrap();
    assert!(ds_assistant["tool_calls"][0].get("extra_content").is_none());
    assert!(ds_assistant["tool_calls"][1].get("extra_content").is_none());

    // Cross-model failover to Anthropic never leaks tool-call-extra as redacted_thinking or signature.
    let mut anthropic_opts = options(Protocol::Anthropic);
    anthropic_opts.tools = Some(&tools);
    let anthropic_next = prepare(
        &ProviderRequest::new("claude-sonnet-4-5".into(), history.clone(), 2, true),
        &anthropic_opts,
    )
    .unwrap();
    let an_payload: Value = serde_json::from_slice(&anthropic_next.sealed.payload).unwrap();
    let an_text = an_payload.to_string();
    assert!(!an_text.contains("CiQB-sig-1"), "{an_text}");
    assert!(!an_text.contains("redacted_thinking"), "{an_text}");

    // Cross-model failover to Responses never leaks tool-call-extra as encrypted_content.
    let mut responses_opts = options(Protocol::Responses);
    responses_opts.tools = Some(&tools);
    let responses_next = prepare(
        &ProviderRequest::new("gpt-5.4".into(), history, 2, true),
        &responses_opts,
    )
    .unwrap();
    let resp_text = String::from_utf8(responses_next.sealed.payload).unwrap();
    assert!(!resp_text.contains("CiQB-sig-1"), "{resp_text}");
    assert!(!resp_text.contains("encrypted_content"), "{resp_text}");
}

#[test]
fn l1_stripped_gemini_signatures_prevent_skip_thought_signature_validator_on_neon() {
    use tofu_core_rs::engine::types::ReasoningBlock;

    // Simulates an older turn compacted to L1Stub after cold-resume: thinking
    // prose was stripped (`text: None`), leaving only the Gemini signature block.
    let mut old_assistant = Message::text(Role::Assistant, "[L1 stub]");
    old_assistant.tool_calls = vec![ToolCall {
        id: "call_neon_1".into(),
        name: "edit_file".into(),
        arguments: r#"{"path":"src/lib.rs","old_str":"a","new_str":"b"}"#.into(),
    }];
    old_assistant.reasoning_blocks = vec![ReasoningBlock {
        text: None,
        signature: Some("CiQB-real-neon-signature".into()),
        redacted_data: None,
        provider_hint: Some("gemini".into()),
    }];
    let history = vec![
        Message::text(Role::User, "Turn 1"),
        old_assistant,
        Message::tool_result("call_neon_1", "ok"),
        Message::text(Role::User, "Turn 2 after cold resume"),
    ];
    let tools =
        [json!({"type":"function","function":{"name":"edit_file","parameters":{"type":"object"}}})];
    let mut openai_opts = options(Protocol::OpenAi);
    openai_opts.tools = Some(&tools);
    let prepared = prepare(
        &ProviderRequest::new("models/gemini-4-neon".into(), history, 2, true),
        &openai_opts,
    )
    .expect("neon openai-compat continuation should compile");
    let payload_str = String::from_utf8(prepared.sealed.payload.clone()).unwrap();
    assert!(
        !payload_str.contains("skip_thought_signature_validator"),
        "real L1-preserved Gemini signature must prevent sentinel fallback: {payload_str}"
    );
    let payload: Value = serde_json::from_str(&payload_str).unwrap();
    let assistant_wire = payload["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .unwrap();
    assert_eq!(
        assistant_wire["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        "CiQB-real-neon-signature"
    );
}

#[test]
fn buffered_decode_names_exact_unsupported_metadata_keys() {
    let reasoning =
        frame(json!({"choices":[{"delta":{"reasoning_content":"private","content":"answer"}}]}))
            + &finish_frame("stop");
    let report = decoded(reasoning);
    assert!(
        matches!(
            report.outcome,
            ProviderOutcome::Internal { ref detail }
                if detail.contains("message_keys=[") && detail.contains("reasoning_content")
        ),
        "{:?}",
        report.outcome
    );
}

#[test]
fn sse_embedded_errors_with_future_resets_at_floats_or_status_zero_fail_over_cleanly() {
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tofu_core_rs::engine::ports::{ProviderPort, ProviderRequest};
    use tofu_core_rs::engine::provider_wire::{
        ResilientStreamingProvider, RetryBackoffConfig, StreamingHttpBody, StreamingTransportPort,
        TransportFailure, WireEndpointTarget,
    };
    use tofu_core_rs::engine::types::{Message, ProviderOutcome, Role};
    use tofu_core_rs::wire::{Protocol, SealedRequest};

    struct SseErrorFailoverTransport {
        primary_sse: String,
        calls: AtomicUsize,
    }
    impl StreamingTransportPort for SseErrorFailoverTransport {
        fn open_stream(
            &self,
            request: &SealedRequest,
            _trace_id: &str,
            _cancel: &CancelToken,
        ) -> Result<StreamingHttpBody, TransportFailure> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            let body = if request.url.contains("primary.invalid") {
                self.primary_sse.clone()
            } else {
                format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"ok-after-{idx}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                )
            };
            Ok(StreamingHttpBody {
                status: 200,
                retry_after_secs: None,
                response_meta: Default::default(),
                reader: Box::new(Cursor::new(body.into_bytes())),
            })
        }
    }

    let future_reset_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_900_000_000, |d| d.as_secs())
        + 7200;

    let cases = [
        (
            "future_resets_at_subscription_quota",
            format!(
                "data: {{\"error\":{{\"type\":\"usage_limit_reached\",\"code\":429,\"resets_at\":{future_reset_s},\"message\":\"You have reached your 5-hour usage limit. resets_at {future_reset_s}\"}}}}\n\n"
            ),
        ),
        (
            "float_field_in_sse_error_json",
            "data: {\"error\":{\"code\":429,\"retry_after\":1.5,\"message\":\"Too many requests\"}}\n\n"
                .to_owned(),
        ),
        (
            "status_zero_sse_rate_limit_message",
            "data: {\"error\":{\"message\":\"Too many tokens, please wait\"}}\n\n".to_owned(),
        ),
    ];

    for (label, primary_sse) in cases {
        let mut routes = HashMap::new();
        routes.insert(
            "sse-resilience-model".to_owned(),
            vec![
                WireEndpointTarget {
                    wire_model_id: "sse-resilience-model".into(),
                    base_url: "https://primary.invalid/v1".into(),
                    api_key: "sk-primary".into(),
                    protocol: Protocol::OpenAi,
                    max_tokens: 256,
                    provider_id: "primary".into(),
                    credential_id: "cred-1".into(),
                    account_id: "acct-1".into(),
                    ..WireEndpointTarget::default()
                },
                WireEndpointTarget {
                    wire_model_id: "sse-resilience-model".into(),
                    base_url: "https://backup.invalid/v1".into(),
                    api_key: "sk-backup".into(),
                    protocol: Protocol::OpenAi,
                    max_tokens: 256,
                    provider_id: "backup".into(),
                    credential_id: "cred-2".into(),
                    account_id: "acct-2".into(),
                    ..WireEndpointTarget::default()
                },
            ],
        );
        let provider = ResilientStreamingProvider {
            routes,
            transport: SseErrorFailoverTransport {
                primary_sse,
                calls: AtomicUsize::new(0),
            },
            retry: RetryBackoffConfig {
                max_retries_per_endpoint: 0,
                ..RetryBackoffConfig::default()
            },
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: format!("sse-resilience-{label}"),
            sleep_fn: Some(Arc::new(|_, _| true)),
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 7,
            lazy_fallback_routes: None,
        };
        let request = ProviderRequest::new(
            "sse-resilience-model".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let outcome = provider.stream(&request, &mut |_| {}, &CancelToken::new());
        assert!(
            matches!(outcome, ProviderOutcome::Completed { ref text, .. } if text.starts_with("ok-after-")),
            "case {label} should fail over to backup instead of returning Internal/status-0 error, got: {outcome:?}"
        );
    }
}

#[derive(Clone, Copy)]
enum H2PostHeadScenario {
    ResetZeroOutputAfter200,
    ResetPartialOutputAfter200,
    ResetTrailingAfterDone200,
    ResetBodyAfter502,
    RefusedStreamPreHead,
    GoAwayPreHead,
}

fn spawn_h2_post_head_scenario_server(
    scenario: H2PostHeadScenario,
) -> (
    std::net::SocketAddr,
    rustls::RootCertStore,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::sync::oneshot::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    use bytes::Bytes;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (base_server_cfg, roots) = test_tls_server_and_roots();
    let mut h2_server_cfg = (*base_server_cfg).clone();
    h2_server_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(h2_server_cfg));

    let request_count = Arc::new(AtomicUsize::new(0));
    let request_count_srv = Arc::clone(&request_count);
    let (addr_tx, addr_rx) = std::sync::mpsc::sync_channel(1);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let server_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let _ = addr_tx.send(listener.local_addr().unwrap());
            let mut shutdown_rx = std::pin::pin!(shutdown_rx);
            loop {
                let accepted = std::future::poll_fn(|cx| {
                    if std::future::Future::poll(shutdown_rx.as_mut(), cx).is_ready() {
                        return std::task::Poll::Ready(None);
                    }
                    match listener.poll_accept(cx) {
                        std::task::Poll::Ready(res) => std::task::Poll::Ready(Some(res)),
                        std::task::Poll::Pending => std::task::Poll::Pending,
                    }
                })
                .await;
                let Some(Ok((tcp, _))) = accepted else {
                    break;
                };
                let acceptor = acceptor.clone();
                let request_count = Arc::clone(&request_count_srv);
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut h2_conn = match h2::server::handshake(tls).await {
                        Ok(c) => c,
                        Err(_) => return,
                    };
                    while let Some(Ok((req, mut respond))) = h2_conn.accept().await {
                        let req_idx = request_count.fetch_add(1, Ordering::SeqCst);
                        if req_idx == 0 && matches!(scenario, H2PostHeadScenario::GoAwayPreHead) {
                            h2_conn.graceful_shutdown();
                            respond.send_reset(h2::Reason::REFUSED_STREAM);
                            // Keep polling `h2_conn` so GOAWAY + RST_STREAM flush cleanly.
                            continue;
                        }
                        tokio::spawn(async move {
                            let mut body = req.into_body();
                            while let Some(Ok(chunk)) = body.data().await {
                                let _ = body.flow_control().release_capacity(chunk.len());
                            }
                            if req_idx == 0 {
                                match scenario {
                                    H2PostHeadScenario::ResetZeroOutputAfter200 => {
                                        let resp = http::Response::builder()
                                            .status(200)
                                            .header("content-type", "text/event-stream")
                                            .body(())
                                            .unwrap();
                                        if let Ok(mut send) = respond.send_response(resp, false) {
                                            tokio::time::sleep(std::time::Duration::from_millis(
                                                30,
                                            ))
                                            .await;
                                            send.send_reset(h2::Reason::INTERNAL_ERROR);
                                        }
                                        return;
                                    }
                                    H2PostHeadScenario::ResetPartialOutputAfter200 => {
                                        let resp = http::Response::builder()
                                            .status(200)
                                            .header("content-type", "text/event-stream")
                                            .body(())
                                            .unwrap();
                                        if let Ok(mut send) = respond.send_response(resp, false) {
                                            let frame = text_frame("partial ");
                                            let _ = send.send_data(Bytes::from(frame), false);
                                            tokio::time::sleep(std::time::Duration::from_millis(
                                                40,
                                            ))
                                            .await;
                                            send.send_reset(h2::Reason::INTERNAL_ERROR);
                                        }
                                        return;
                                    }
                                    H2PostHeadScenario::ResetTrailingAfterDone200 => {
                                        let resp = http::Response::builder()
                                            .status(200)
                                            .header("content-type", "text/event-stream")
                                            .body(())
                                            .unwrap();
                                        if let Ok(mut send) = respond.send_response(resp, false) {
                                            let sse = format!(
                                                "{}{}data: [DONE]\n\n",
                                                text_frame("complete-before-reset"),
                                                finish_frame("stop")
                                            );
                                            let _ = send.send_data(Bytes::from(sse), false);
                                            tokio::time::sleep(std::time::Duration::from_millis(
                                                40,
                                            ))
                                            .await;
                                            send.send_reset(h2::Reason::INTERNAL_ERROR);
                                        }
                                        return;
                                    }
                                    H2PostHeadScenario::ResetBodyAfter502 => {
                                        let resp = http::Response::builder()
                                            .status(502)
                                            .header("content-type", "text/plain")
                                            .body(())
                                            .unwrap();
                                        if let Ok(mut send) = respond.send_response(resp, false) {
                                            tokio::time::sleep(std::time::Duration::from_millis(
                                                30,
                                            ))
                                            .await;
                                            send.send_reset(h2::Reason::INTERNAL_ERROR);
                                        }
                                        return;
                                    }
                                    H2PostHeadScenario::RefusedStreamPreHead => {
                                        respond.send_reset(h2::Reason::REFUSED_STREAM);
                                        return;
                                    }
                                    H2PostHeadScenario::GoAwayPreHead => unreachable!(),
                                }
                            }
                            let resp = http::Response::builder()
                                .status(200)
                                .header("content-type", "text/event-stream")
                                .body(())
                                .unwrap();
                            if let Ok(mut send) = respond.send_response(resp, false) {
                                let sse = format!(
                                    "{}{}data: [DONE]\n\n",
                                    text_frame("recovered-over-h2"),
                                    finish_frame("stop")
                                );
                                let _ = send.send_data(Bytes::from(sse), true);
                            }
                        });
                    }
                });
            }
        });
    });
    let addr = addr_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    (addr, roots, request_count, shutdown_tx, server_thread)
}

#[test]
fn https_h2_stream_reset_after_200_headers_zero_output_retries_cleanly_not_delivery_unknown() {
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use tofu_core_rs::engine::ports::ProviderRequest;
    use tofu_core_rs::engine::provider_wire::{
        is_delivery_unknown_detail, ResilientStreamingProvider, RetryBackoffConfig,
        WireEndpointTarget,
    };

    // 1. Non-metered chat stream: 200 OK headers followed by RST_STREAM(INTERNAL_ERROR)
    //    before any token MUST retry cleanly and succeed (never terminal delivery_unknown).
    let (addr, roots, req_count, shutdown_tx, server_thread) =
        spawn_h2_post_head_scenario_server(H2PostHeadScenario::ResetZeroOutputAfter200);
    let transport = HttpStreamingTransport::with_root_certificates(roots).unwrap();
    let provider = ResilientStreamingProvider {
        routes: HashMap::from([(
            "h2-reset-model".to_owned(),
            vec![WireEndpointTarget {
                wire_model_id: "h2-reset-model".into(),
                base_url: format!("https://localhost:{}/v1", addr.port()),
                api_key: "sk-test".into(),
                protocol: Protocol::OpenAi,
                max_tokens: 64,
                ..WireEndpointTarget::default()
            }],
        )]),
        transport,
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: String::new(),
        working_dir: String::new(),
        trace_id: "h2-reset-zero".into(),
        sleep_fn: Some(Arc::new(|_, _| true)),
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let req = ProviderRequest::new(
        "h2-reset-model".into(),
        vec![Message::text(Role::User, "hello")],
        1,
        false,
    );
    let (outcome, attempts) = provider.stream_with_stats(&req, &mut |_| {}, &CancelToken::new());
    let _ = shutdown_tx.send(());
    server_thread.join().unwrap();
    assert_eq!(
        attempts, 2,
        "expected single retry after zero-output H2 reset"
    );
    assert_eq!(req_count.load(Ordering::SeqCst), 2);
    assert!(
        matches!(outcome, ProviderOutcome::Completed { ref text, .. } if text == "recovered-over-h2"),
        "expected recovered Completed outcome, got {outcome:?}"
    );

    // 2. Metered exchange MUST still perform strictly one request (zero replay) and surface
    //    StreamAborted Dropped without the bogus delivery_unknown marker.
    let (addr2, roots2, req_count2, shutdown_tx2, server_thread2) =
        spawn_h2_post_head_scenario_server(H2PostHeadScenario::ResetZeroOutputAfter200);
    let metered_provider = ResilientStreamingProvider {
        routes: HashMap::from([(
            "h2-reset-model".to_owned(),
            vec![WireEndpointTarget {
                wire_model_id: "h2-reset-model".into(),
                base_url: format!("https://localhost:{}/v1", addr2.port()),
                api_key: "sk-test".into(),
                protocol: Protocol::OpenAi,
                max_tokens: 64,
                ..WireEndpointTarget::default()
            }],
        )]),
        transport: HttpStreamingTransport::with_root_certificates(roots2).unwrap(),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: String::new(),
        working_dir: String::new(),
        trace_id: "h2-reset-metered".into(),
        sleep_fn: Some(Arc::new(|_, _| true)),
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let (metered_out, evidence) = metered_provider.stream_metered_chat_with_evidence(
        &req,
        &mut |_| {},
        &CancelToken::new(),
        64,
    );
    let _ = shutdown_tx2.send(());
    server_thread2.join().unwrap();
    assert_eq!(
        req_count2.load(Ordering::SeqCst),
        1,
        "metered exchange must never retry"
    );
    assert!(evidence.entered_transport);
    assert!(
        matches!(
            metered_out,
            ProviderOutcome::Dropped { ref partial_text, ref detail }
                if partial_text.is_empty()
                    && !is_delivery_unknown_detail(detail)
                    && detail.contains("h2 body read failed")
        ),
        "expected plain Dropped with h2 body read detail, got {metered_out:?}"
    );
}

#[test]
fn https_h2_stream_reset_after_200_partial_output_does_not_replay_in_provider_and_is_not_delivery_unknown(
) {
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use tofu_core_rs::engine::ports::ProviderRequest;
    use tofu_core_rs::engine::provider_wire::{
        is_delivery_unknown_detail, ResilientStreamingProvider, RetryBackoffConfig,
        WireEndpointTarget,
    };

    let (addr, roots, req_count, shutdown_tx, server_thread) =
        spawn_h2_post_head_scenario_server(H2PostHeadScenario::ResetPartialOutputAfter200);
    let provider = ResilientStreamingProvider {
        routes: HashMap::from([(
            "h2-partial-model".to_owned(),
            vec![WireEndpointTarget {
                wire_model_id: "h2-partial-model".into(),
                base_url: format!("https://localhost:{}/v1", addr.port()),
                api_key: "sk-test".into(),
                protocol: Protocol::OpenAi,
                max_tokens: 64,
                ..WireEndpointTarget::default()
            }],
        )]),
        transport: HttpStreamingTransport::with_root_certificates(roots).unwrap(),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: String::new(),
        working_dir: String::new(),
        trace_id: "h2-reset-partial".into(),
        sleep_fn: Some(Arc::new(|_, _| true)),
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let req = ProviderRequest::new(
        "h2-partial-model".into(),
        vec![Message::text(Role::User, "hello")],
        1,
        false,
    );
    let mut items = Vec::new();
    let (outcome, attempts) =
        provider.stream_with_stats(&req, &mut |item| items.push(item), &CancelToken::new());
    let _ = shutdown_tx.send(());
    server_thread.join().unwrap();

    assert_eq!(
        attempts, 1,
        "must never replay inside provider after partial output emitted"
    );
    assert_eq!(req_count.load(Ordering::SeqCst), 1);
    assert_eq!(items, vec![StreamItem::Text("partial ".into())]);
    assert!(
        matches!(
            outcome,
            ProviderOutcome::Dropped { ref partial_text, ref detail }
                if partial_text == "partial "
                    && !is_delivery_unknown_detail(detail)
                    && detail.contains("h2 body read failed")
        ),
        "expected non-delivery-unknown Dropped preserving partial text, got {outcome:?}"
    );
}

#[test]
fn https_h2_trailing_reset_after_sse_done_and_502_body_reset_and_refused_stream_recover_cleanly() {
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use tofu_core_rs::engine::ports::ProviderRequest;
    use tofu_core_rs::engine::provider_wire::{
        ResilientStreamingProvider, RetryBackoffConfig, WireEndpointTarget,
    };

    // 1. Trailing H2 reset AFTER `data: [DONE]` completes cleanly on attempt 1 without discarding output.
    let (addr1, roots1, req_count1, tx1, th1) =
        spawn_h2_post_head_scenario_server(H2PostHeadScenario::ResetTrailingAfterDone200);
    let p1 = ResilientStreamingProvider {
        routes: HashMap::from([(
            "h2-done".to_owned(),
            vec![WireEndpointTarget {
                wire_model_id: "h2-done".into(),
                base_url: format!("https://localhost:{}/v1", addr1.port()),
                api_key: "sk-test".into(),
                protocol: Protocol::OpenAi,
                max_tokens: 64,
                ..WireEndpointTarget::default()
            }],
        )]),
        transport: HttpStreamingTransport::with_root_certificates(roots1).unwrap(),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: String::new(),
        working_dir: String::new(),
        trace_id: "h2-trailing-done".into(),
        sleep_fn: Some(Arc::new(|_, _| true)),
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let req1 = ProviderRequest::new(
        "h2-done".into(),
        vec![Message::text(Role::User, "hi")],
        1,
        false,
    );
    let (out1, att1) = p1.stream_with_stats(&req1, &mut |_| {}, &CancelToken::new());
    let _ = tx1.send(());
    th1.join().unwrap();
    assert_eq!(att1, 1);
    assert_eq!(req_count1.load(Ordering::SeqCst), 1);
    assert!(
        matches!(out1, ProviderOutcome::Completed { ref text, .. } if text == "complete-before-reset"),
        "expected Completed after [DONE] despite trailing reset, got {out1:?}"
    );

    // 2. Non-200 HTTP 502 error body reset classifies as retryable HTTP 502 (not delivery_unknown).
    let (addr2, roots2, req_count2, tx2, th2) =
        spawn_h2_post_head_scenario_server(H2PostHeadScenario::ResetBodyAfter502);
    let p2 = ResilientStreamingProvider {
        routes: HashMap::from([(
            "h2-502".to_owned(),
            vec![WireEndpointTarget {
                wire_model_id: "h2-502".into(),
                base_url: format!("https://localhost:{}/v1", addr2.port()),
                api_key: "sk-test".into(),
                protocol: Protocol::OpenAi,
                max_tokens: 64,
                ..WireEndpointTarget::default()
            }],
        )]),
        transport: HttpStreamingTransport::with_root_certificates(roots2).unwrap(),
        retry: RetryBackoffConfig::default(),
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: String::new(),
        working_dir: String::new(),
        trace_id: "h2-502-reset".into(),
        sleep_fn: Some(Arc::new(|_, _| true)),
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    };
    let req2 = ProviderRequest::new(
        "h2-502".into(),
        vec![Message::text(Role::User, "hi")],
        1,
        false,
    );
    let (out2, att2) = p2.stream_with_stats(&req2, &mut |_| {}, &CancelToken::new());
    let _ = tx2.send(());
    th2.join().unwrap();
    assert_eq!(att2, 2);
    assert_eq!(req_count2.load(Ordering::SeqCst), 2);
    assert!(
        matches!(out2, ProviderOutcome::Completed { ref text, .. } if text == "recovered-over-h2"),
        "expected HTTP 502 body reset to retry and recover, got {out2:?}"
    );

    // 3. RFC 9113 §8.1.4 REFUSED_STREAM & §6.8 GOAWAY pre-head are provably unprocessed -> NotDelivered retry.
    for (label, scenario) in [
        ("refused_stream", H2PostHeadScenario::RefusedStreamPreHead),
        ("goaway", H2PostHeadScenario::GoAwayPreHead),
    ] {
        let (addr3, roots3, req_count3, tx3, th3) = spawn_h2_post_head_scenario_server(scenario);
        let p3 = ResilientStreamingProvider {
            routes: HashMap::from([(
                "h2-refused".to_owned(),
                vec![WireEndpointTarget {
                    wire_model_id: "h2-refused".into(),
                    base_url: format!("https://localhost:{}/v1", addr3.port()),
                    api_key: "sk-test".into(),
                    protocol: Protocol::OpenAi,
                    max_tokens: 64,
                    ..WireEndpointTarget::default()
                }],
            )]),
            transport: HttpStreamingTransport::with_root_certificates(roots3).unwrap(),
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: format!("h2-{label}"),
            sleep_fn: Some(Arc::new(|_, _| true)),
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let req3 = ProviderRequest::new(
            "h2-refused".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let (out3, att3) = p3.stream_with_stats(&req3, &mut |_| {}, &CancelToken::new());
        let _ = tx3.send(());
        th3.join().unwrap();
        assert_eq!(att3, 2, "{label} should retry cleanly on attempt 2");
        assert_eq!(req_count3.load(Ordering::SeqCst), 2, "{label}");
        assert!(
            matches!(out3, ProviderOutcome::Completed { ref text, .. } if text == "recovered-over-h2"),
            "{label} expected recovered Completed outcome, got {out3:?}"
        );
    }
}
