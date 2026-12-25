//! Unit tests for `provider_wire` (extracted from `provider_wire.rs`
//! to keep production HTTP/SSE transport code bounded and readable).

#[cfg(test)]
mod context_overflow_classification_tests {
    use super::super::*;
    use crate::stream::{Raised, StreamOutcome};
    use tofu_model_routing::rate_limit::utc_components_to_ms;

    #[test]
    fn model_network_pool_is_scoped_to_owner_and_configuration() {
        let networks = ProviderNetworks::default();
        let dir = std::env::temp_dir();
        let pool = |owner, dir| networks.get(owner, dir).unwrap().transport;
        let first = pool(1, dir.clone());
        assert!(Arc::ptr_eq(&first, &pool(1, dir.clone())));
        assert!(!Arc::ptr_eq(&first, &pool(2, dir.clone())));
        assert!(!Arc::ptr_eq(&first, &pool(1, dir.join("other"))));
        assert!(networks.get(0, dir).is_err());
    }

    #[test]
    fn standalone_proxy_is_applied_per_destination_and_invalid_settings_fail_closed() {
        let environment = ProxyEnvironment::from_lookup(|name| {
            (name == "http_proxy").then(|| "invalid://proxy".to_owned())
        });
        let transport = HttpStreamingTransport::with_environment(environment).unwrap();
        let attempt = |url: &str| {
            let request = SealedRequest {
                url: url.to_owned(),
                headers: vec![],
                payload: vec![],
                tool_names: vec![],
            };
            transport.open_stream(&request, "standalone", &CancelToken::new())
        };
        assert!(
            matches!(attempt("http://upstream.invalid/v1"), Err(TransportFailure::Internal(msg)) if msg.contains("InvalidProxy"))
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = String::new();
            BufReader::new(&stream).read_line(&mut head).unwrap();
            assert!(head.starts_with("POST /v1 "));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        assert_eq!(attempt(&url).unwrap().status, 200);
        server.join().unwrap();
    }

    #[test]
    fn owner_model_transport_declares_subscription_scope_before_probing() {
        let network = OwnerProviderNetwork::new(1, std::env::temp_dir()).unwrap();
        let binding = network.transport.route_service.as_ref().unwrap();
        assert!(Arc::ptr_eq(&binding.service, &network.routes));
        assert_eq!(binding.scope, Some("subscription"));
    }

    #[test]
    fn pooled_connections_do_not_cross_proxy_authentication_or_protocol_changes() {
        let key = |url| ParsedProxy::parse(url).unwrap().pool_identity;
        let original = key("http://alice:secret@proxy.test:8888");
        assert_eq!(original, key("http://alice:secret@proxy.test:8888"));
        assert_ne!(original, key("http://alice:other@proxy.test:8888"));
        assert_ne!(original, key("socks5h://alice:secret@proxy.test:8888"));
        assert!(!format!("{original:?}").contains("secret"));
    }

    #[test]
    fn classifies_413_400_context_length_and_prompt_too_long_as_context_overflow() {
        assert!(matches!(
            classify_http_error_outcome(413, "Payload Too Large".into()),
            ProviderOutcome::ContextOverflow { .. }
        ));
        assert!(matches!(
            classify_http_error_outcome(
                400,
                r#"{"error":{"code":"context_length_exceeded","message":"This model's maximum context length is 128000 tokens"}}"#.into()
            ),
            ProviderOutcome::ContextOverflow { .. }
        ));
        assert!(matches!(
            classify_http_error_outcome(400, r#"{"error":{"message":"invalid json"}}"#.into()),
            ProviderOutcome::HttpError { status: 400, .. }
        ));
        let raised = Ok(StreamOutcome::Raised(Raised::plain(
            "PromptTooLongError",
            "prompt is too long: 210000 tokens > 200000 maximum".into(),
        )));
        assert!(matches!(
            map_parsed_outcome(
                &raised,
                String::new(),
                true,
                Protocol::OpenAi,
                &HashMap::new(),
                None
            ),
            ProviderOutcome::ContextOverflow { .. }
        ));
    }

    #[test]
    fn default_gateway_profiles_matches_route_schema_for_gateways_and_excludes_direct_anthropic() {
        let gateway_url = "https://aigc.sankuai.com/v1";
        let profiles =
            default_gateway_profiles(gateway_url, Protocol::Anthropic, "claude-sonnet-4-5");
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0]["hosts"], json!(["aigc.sankuai.com"]));
        assert_eq!(
            profiles[0]["traits"]["anthropic_claude_tool_name_budget_bytes"],
            json!(448)
        );
        let route = RouteSpec {
            base_url: gateway_url,
            api_key: "sk-test",
            gateway_profiles: &profiles,
            inference_profile: None,
            extended_cache_ttl: false,
            lineage: "",
            working_dir: "",
        };
        assert_eq!(
            crate::route::tool_name_budget_bytes(&route, "anthropic", "claude-sonnet-4-5"),
            448
        );

        // Build >448 bytes of tool names including discovery gateway pair and verify sealing caps <= 448.
        let mut tools = vec![
            json!({"type":"function","function":{"name":"search_tools","description":"search","parameters":{"type":"object","properties":{}}}}),
            json!({"type":"function","function":{"name":"execute","description":"exec","parameters":{"type":"object","properties":{}}}}),
        ];
        for i in 0..25 {
            tools.push(json!({
                "type": "function",
                "function": {
                    "name": format!("custom_deliverable_tool_name_{i:02}"),
                    "description": "d",
                    "parameters": {"type": "object", "properties": {}}
                }
            }));
        }
        let req = ProviderRequest::new(
            "claude-sonnet-4-5".into(),
            vec![Message::text(super::super::super::types::Role::User, "hi")],
            1,
            true,
        );
        let options = RequestOptions {
            protocol: Protocol::Anthropic,
            route,
            max_tokens: 1024,
            temperature: None,
            tools: Some(&tools),
            reasoning: None,
        };
        let prepared = prepare(&req, &options).expect("sealed gateway request");
        let name_bytes: usize = prepared.sealed.tool_names.iter().map(|n| n.len() + 1).sum();
        assert!(
            name_bytes <= 448,
            "gateway tool_names bytes ({name_bytes}) must fit 448-byte budget"
        );
        assert!(prepared
            .sealed
            .tool_names
            .iter()
            .any(|n| n == "search_tools"));
        assert!(prepared.sealed.tool_names.iter().any(|n| n == "execute"));

        // Direct api.anthropic.com MUST return 0 budget.
        let direct_profiles = default_gateway_profiles(
            "https://api.anthropic.com/v1",
            Protocol::Anthropic,
            "claude-sonnet-4-5",
        );
        assert!(direct_profiles.is_empty());
        let direct_route = RouteSpec {
            base_url: "https://api.anthropic.com/v1",
            api_key: "sk-test",
            gateway_profiles: &direct_profiles,
            inference_profile: None,
            extended_cache_ttl: false,
            lineage: "",
            working_dir: "",
        };
        assert_eq!(
            crate::route::tool_name_budget_bytes(&direct_route, "anthropic", "claude-sonnet-4-5"),
            0
        );
        // Non-Anthropic and loopback also return empty.
        assert!(
            default_gateway_profiles(gateway_url, Protocol::OpenAi, "claude-sonnet-4-5").is_empty()
        );
        assert!(default_gateway_profiles(
            "http://127.0.0.1:8080/v1",
            Protocol::Anthropic,
            "claude-sonnet-4-5"
        )
        .is_empty());
    }

    #[test]
    fn http_streaming_transport_reuses_keep_alive_connection_through_http_proxy() {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let server = std::thread::spawn(move || {
            let (stream, _) = proxy_listener.accept().unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            for idx in 1..=2 {
                let mut req_line = String::new();
                assert!(reader.read_line(&mut req_line).unwrap() > 0);
                assert!(
                    req_line
                        .starts_with("POST http://upstream.example/v1/chat/completions HTTP/1.1"),
                    "unexpected proxy request line: {req_line}"
                );
                let mut content_len = 0usize;
                let mut saw_keep_alive = false;
                loop {
                    let mut hdr = String::new();
                    reader.read_line(&mut hdr).unwrap();
                    if hdr == "\r\n" || hdr == "\n" || hdr.is_empty() {
                        break;
                    }
                    let lower = hdr.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        content_len = v.trim().parse().unwrap();
                    }
                    if lower.starts_with("connection:") && lower.contains("keep-alive") {
                        saw_keep_alive = true;
                    }
                }
                assert!(
                    saw_keep_alive,
                    "proxied request #{idx} must request keep-alive"
                );
                let mut req_body = vec![0u8; content_len];
                reader.read_exact(&mut req_body).unwrap();
                let resp_body = format!("chunk-{idx}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                writer.write_all(resp.as_bytes()).unwrap();
                writer.flush().unwrap();
            }
        });

        let transport = HttpStreamingTransport::new()
            .unwrap()
            .with_http_proxy(&format!("http://{proxy_addr}"))
            .unwrap();
        let req = SealedRequest {
            url: "http://upstream.example/v1/chat/completions".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            payload: br#"{"ok":true}"#.to_vec(),
            tool_names: Vec::new(),
        };
        let cancel = CancelToken::new();
        for idx in 1..=2 {
            let mut body = transport
                .open_stream(&req, &format!("trace-{idx}"), &cancel)
                .unwrap();
            assert_eq!(body.status, 200);
            let mut text = String::new();
            body.reader.read_to_string(&mut text).unwrap();
            assert_eq!(text, format!("chunk-{idx}"));
            drop(body);
        }
        server.join().unwrap();
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "proxied HTTP/1.1 requests must reuse the pooled proxy socket"
        );
    }

    #[test]
    fn openai_streaming_always_emits_stream_options_unless_declared_unsupported() {
        let make_provider = |profile: Option<Value>| {
            let target = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://api.openai.com/v1".into(),
                api_key: "sk-test".into(),
                wire_model_id: "gpt-5.4".into(),
                max_tokens: 1024,
                inference_profile: profile,
                ..WireEndpointTarget::default()
            };
            let mut routes = HashMap::new();
            routes.insert("gpt-5.4".into(), vec![target]);
            ResilientStreamingProvider {
                transport: Arc::new(HttpStreamingTransport::new().unwrap()),
                routes,
                temperature: None,
                tools: None,
                reasoning: None,
                lineage: "conv-1".into(),
                working_dir: String::new(),
                trace_id: "test-stream-options".into(),
                sleep_fn: None,
                circuit_breaker: None,
                wire_extras: None,
                oauth_manager: None,
                owner_user_id: 0,
                lazy_fallback_routes: None,
                retry: RetryBackoffConfig::default(),
            }
        };
        let req = ProviderRequest::new(
            "gpt-5.4".into(),
            vec![Message::text(
                super::super::super::types::Role::User,
                "hello",
            )],
            1,
            false,
        );
        let p_default = make_provider(None);
        let target_default = &p_default.routes["gpt-5.4"][0];
        let prep = p_default
            .prepare_for_target(
                &req,
                target_default,
                None,
                None,
                true,
                false,
                false,
                false,
                false,
                false,
            )
            .unwrap();
        let body: Value = serde_json::from_slice(&prep.sealed.payload).unwrap();
        assert_eq!(body["stream_options"]["include_usage"], json!(true));

        let p_unsup = make_provider(Some(json!({
            "features": {"stream_include_usage": "unsupported"}
        })));
        let target_unsup = &p_unsup.routes["gpt-5.4"][0];
        let prep_unsup = p_unsup
            .prepare_for_target(
                &req,
                target_unsup,
                None,
                None,
                true,
                false,
                false,
                false,
                false,
                false,
            )
            .unwrap();
        let body_unsup: Value = serde_json::from_slice(&prep_unsup.sealed.payload).unwrap();
        assert!(body_unsup.get("stream_options").is_none());
    }

    #[test]
    fn prepare_for_target_adapts_turn_reasoning_across_failover_and_undocumented_models() {
        let make_provider =
            |model: &str, protocol: Protocol, profile: Option<Value>, reasoning: Option<Value>| {
                let target = WireEndpointTarget {
                    protocol,
                    base_url: "https://api.example.com/v1".into(),
                    api_key: "sk-test".into(),
                    wire_model_id: model.into(),
                    max_tokens: 1024,
                    inference_profile: profile,
                    ..WireEndpointTarget::default()
                };
                let mut routes = HashMap::new();
                routes.insert(model.to_owned(), vec![target]);
                ResilientStreamingProvider {
                    transport: Arc::new(HttpStreamingTransport::new().unwrap()),
                    routes,
                    temperature: Some(1.0),
                    tools: None,
                    reasoning,
                    lineage: "conv-failover-reasoning".into(),
                    working_dir: String::new(),
                    trace_id: "test-reasoning-adapt".into(),
                    sleep_fn: None,
                    circuit_breaker: None,
                    wire_extras: None,
                    oauth_manager: None,
                    owner_user_id: 1,
                    lazy_fallback_routes: None,
                    retry: RetryBackoffConfig::default(),
                }
            };
        let req = |m: &str| {
            ProviderRequest::new(
                m.into(),
                vec![Message::text(
                    super::super::super::types::Role::User,
                    "hello",
                )],
                1,
                false,
            )
        };

        // Exact turn `mxxth1ow102our` reasoning config failing over to qwen2.5-7b-instruct
        // (both officially declared `support: unsupported` and unprofiled local vLLM `None`).
        let xhigh_reasoning = Some(json!({
            "thinking_depth": "xhigh",
            "thinking_enabled": true
        }));
        let qwen_unsupported = json!({
            "source": "official",
            "reasoning": {"support": "unsupported", "wire_format": "none"}
        });
        for profile in [Some(qwen_unsupported), None] {
            let p = make_provider(
                "qwen2.5-7b-instruct",
                Protocol::OpenAi,
                profile,
                xhigh_reasoning.clone(),
            );
            let target = &p.routes["qwen2.5-7b-instruct"][0];
            let prep = p
                .prepare_for_target(
                    &req("qwen2.5-7b-instruct"),
                    target,
                    None,
                    None,
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                )
                .expect("non-reasoning/unprofiled failover target must not raise ReasoningContractError");
            let body: Value = serde_json::from_slice(&prep.sealed.payload).unwrap();
            assert!(body.get("reasoning_effort").is_none());
            assert!(body.get("thinking").is_none());
            assert!(body.get("enable_thinking").is_none());
        }

        // Exact `effort: "low"` against an undocumented effort ladder (`gpt-6.2-sol`)
        // must degrade to default omission instead of `unsupported_effort`.
        let undoc_profile = json!({
            "reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": false,
                "effort_knowledge": "undocumented"
            }
        });
        let p_undoc = make_provider(
            "gpt-6.2-sol",
            Protocol::Responses,
            Some(undoc_profile),
            Some(json!({"effort": "low"})),
        );
        let target_undoc = &p_undoc.routes["gpt-6.2-sol"][0];
        let prep_undoc = p_undoc
            .prepare_for_target(
                &req("gpt-6.2-sol"),
                target_undoc,
                None,
                None,
                true,
                false,
                false,
                false,
                false,
                false,
            )
            .expect("undocumented effort ladder must not raise ReasoningContractError");
        let body_undoc: Value = serde_json::from_slice(&prep_undoc.sealed.payload).unwrap();
        assert!(body_undoc.get("reasoning").is_none());

        // Supported reasoning target still emits exact requested depth.
        let neon_profile = json!({
            "reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": false,
                "supported_efforts": ["low", "medium", "high", "xhigh"],
                "default_effort": "high"
            }
        });
        let p_neon = make_provider(
            "gemini-4-neon",
            Protocol::OpenAi,
            Some(neon_profile),
            xhigh_reasoning,
        );
        let target_neon = &p_neon.routes["gemini-4-neon"][0];
        let prep_neon = p_neon
            .prepare_for_target(
                &req("gemini-4-neon"),
                target_neon,
                None,
                None,
                true,
                false,
                false,
                false,
                false,
                false,
            )
            .expect("supported reasoning target should compile cleanly");
        let body_neon: Value = serde_json::from_slice(&prep_neon.sealed.payload).unwrap();
        assert_eq!(body_neon["reasoning_effort"], json!("xhigh"));
    }

    #[test]
    fn parses_bailian_yearless_utc_quota_reset_and_classifies_quota_exhaustion() {
        let now_ms = utc_components_to_ms(2026, 12, 15, 6, 40, 0, 0).unwrap();
        let expected_reset = utc_components_to_ms(2026, 12, 24, 16, 0, 0, 0).unwrap();
        let bailian = r#"{"error":{"message":"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-24 16:00:00 UTC.","id":"28cd1b96-2fc6-9f10-95ce-d71343b54fd0","type":"insufficient_quota","code":"insufficient_quota"}}"#;
        assert!(is_quota_exhausted_http_error(429, bailian));
        assert!(!is_quota_exhausted_http_error(
            429,
            r#"{"error":{"message":"Rate limit reached: too many requests per minute","type":"rate_limit_error"}}"#
        ));
        assert_eq!(
            parse_rate_limit_reset_from_body(bailian, now_ms),
            Some(expected_reset)
        );
        // Year rollover: if today is Dec 25, 2026, "12-24 16:00:00 UTC" resolves to 2027-12-24.
        let after_dec24 = utc_components_to_ms(2026, 12, 25, 0, 0, 0, 0).unwrap();
        let expected_next_year = utc_components_to_ms(2027, 12, 24, 16, 0, 0, 0).unwrap();
        assert_eq!(
            parse_rate_limit_reset_from_body(bailian, after_dec24),
            Some(expected_next_year)
        );
        // Full ISO-8601 inside prose message.
        let iso_msg =
            r#"{"error":{"message":"Monthly quota exhausted, resets at 2026-12-31 23:59:59 UTC"}}"#;
        assert_eq!(
            parse_rate_limit_reset_from_body(iso_msg, now_ms),
            utc_components_to_ms(2026, 12, 31, 23, 59, 59, 0)
        );
    }

    #[test]
    fn quota_exhaustion_trips_shared_credential_across_models_and_never_probes_before_reset() {
        let now_ms = utc_components_to_ms(2026, 12, 15, 6, 40, 0, 0).unwrap();
        let reset_ms = utc_components_to_ms(2026, 12, 24, 16, 0, 0, 0).unwrap();
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(now_ms));
        let clock_read = Arc::clone(&clock);
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || clock_read.load(Ordering::SeqCst)),
        );
        let model_a = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1".into(),
            wire_model_id: "deepseek-v4.1-flash-1017".into(),
            provider_id: "bailian_token_plan".into(),
            credential_id: "byo-credential-1".into(),
            account_id: "bailian_token_plan:byo-credential-1".into(),
            ..WireEndpointTarget::default()
        };
        let model_b_same_cred = WireEndpointTarget {
            wire_model_id: "qwen4-max".into(),
            ..model_a.clone()
        };
        let healthy_sibling = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://opencode.ai/inference/go/openai/v1".into(),
            wire_model_id: "deepseek-v4.1-flash".into(),
            provider_id: "opencode_go".into(),
            credential_id: "cred-opencode-1".into(),
            account_id: String::new(),
            ..WireEndpointTarget::default()
        };

        let observed = Arc::new(Mutex::new(Vec::<(u64, String, u64)>::new()));
        let obs_clone = Arc::clone(&observed);
        cb.set_quota_observer(Some(Arc::new(move |owner, t, until, _| {
            obs_clone
                .lock()
                .unwrap()
                .push((owner, t.credential_scope_key(), until));
        })));

        cb.record_quota_exhausted(11, &model_a, Some(reset_ms), "insufficient_quota", None);
        assert_eq!(observed.lock().unwrap().len(), 1);
        assert_eq!(observed.lock().unwrap()[0].0, 11);
        assert_eq!(observed.lock().unwrap()[0].2, reset_ms);

        // Model A and Model B sharing the exhausted credential are both immediately Open for owner 11,
        // while distinct owners (0 and 22) remain unaffected.
        assert_eq!(
            cb.state_for_target_for_owner(11, &model_a),
            CircuitState::Open
        );
        assert_eq!(
            cb.state_for_target_for_owner(11, &model_b_same_cred),
            CircuitState::Open
        );
        assert_eq!(
            cb.state_for_target_for_owner(11, &healthy_sibling),
            CircuitState::Closed
        );
        assert_eq!(cb.state_for_target(&model_a), CircuitState::Closed);
        assert_eq!(
            cb.state_for_target_for_owner(22, &model_a),
            CircuitState::Closed
        );

        // When only exhausted endpoints exist, select_available_for_owner returns EMPTY (never hammers dead account).
        assert!(cb
            .select_available_for_owner(11, std::slice::from_ref(&model_a))
            .is_empty());
        assert!(cb
            .select_available_for_owner(11, std::slice::from_ref(&model_b_same_cred))
            .is_empty());

        // When a healthy sibling exists, select_available_for_owner selects ONLY the healthy sibling.
        let pair = [model_a.clone(), healthy_sibling.clone()];
        let picked = cb.select_available_for_owner(11, &pair);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].provider_id, "opencode_go");

        // 8 days later: still closed off; at exact reset time: recovers to HalfOpen.
        clock.store(reset_ms - 1, Ordering::SeqCst);
        assert!(cb
            .select_available_for_owner(11, std::slice::from_ref(&model_a))
            .is_empty());
        clock.store(reset_ms, Ordering::SeqCst);
        assert_eq!(cb.select_available_for_owner(11, &[model_a]).len(), 1);
    }

    #[test]
    fn resilient_provider_switches_same_turn_on_quota_exhausted_and_zero_retries_when_all_exhausted(
    ) {
        use std::sync::atomic::AtomicUsize;

        struct ScriptedTransport {
            calls: Arc<Mutex<Vec<String>>>,
            bailian_hits: Arc<AtomicUsize>,
            succeed_on_sibling: bool,
        }
        impl StreamingTransportPort for ScriptedTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                self.calls.lock().unwrap().push(request.url.clone());
                if request.url.contains("aliyuncs.com") {
                    self.bailian_hits.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"error":{"message":"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-24 16:00:00 UTC.","type":"insufficient_quota","code":"insufficient_quota"}}"#;
                    return Ok(StreamingHttpBody {
                        status: 429,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(body.as_bytes().to_vec())),
                    });
                }
                if self.succeed_on_sibling {
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok-from-sibling\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    return Ok(StreamingHttpBody {
                        status: 200,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                    });
                }
                let body = r#"{"error":{"message":"quota_exhausted","code":"insufficient_quota"}}"#;
                Ok(StreamingHttpBody {
                    status: 429,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(body.as_bytes().to_vec())),
                })
            }
        }

        let now_ms = utc_components_to_ms(2026, 12, 15, 6, 40, 0, 0).unwrap();
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        let bailian = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1".into(),
            api_key: "sk-bailian".into(),
            wire_model_id: "deepseek-v4.1-flash-1017".into(),
            provider_id: "bailian_token_plan".into(),
            credential_id: "cred-bailian".into(),
            account_id: "bailian_token_plan:cred-bailian".into(),
            max_tokens: 256,
            ..WireEndpointTarget::default()
        };
        let sibling = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://opencode.ai/inference/go/openai/v1".into(),
            api_key: "sk-opencode".into(),
            wire_model_id: "deepseek-v4.1-flash".into(),
            provider_id: "opencode_go".into(),
            credential_id: "cred-opencode".into(),
            account_id: String::new(),
            max_tokens: 256,
            ..WireEndpointTarget::default()
        };

        // Case 1: healthy sibling succeeds in SAME turn with 1 Bailian hit + 1 sibling hit.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let bailian_hits = Arc::new(AtomicUsize::new(0));
        let mut routes = HashMap::new();
        routes.insert(
            "deepseek-v4.1-flash-1017".into(),
            vec![bailian.clone(), sibling],
        );
        let provider = ResilientStreamingProvider {
            routes,
            transport: ScriptedTransport {
                calls: Arc::clone(&calls),
                bailian_hits: Arc::clone(&bailian_hits),
                succeed_on_sibling: true,
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "watchdog-1".into(),
            working_dir: String::new(),
            trace_id: "t1".into(),
            sleep_fn: Some(Arc::new(|_, _| true)),
            circuit_breaker: Some(Arc::clone(&cb)),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest::new(
            "deepseek-v4.1-flash-1017".into(),
            vec![Message::text(
                super::super::super::types::Role::User,
                "ping",
            )],
            1,
            false,
        );
        let cancel = CancelToken::new();
        let gemini_cache = GeminiExplicitCacheRegistry::for_test();
        let (out1, attempts1) = provider.stream_with_policy(
            &req,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &gemini_cache,
        );
        assert!(
            matches!(out1, ProviderOutcome::Completed { ref text, .. } if text == "ok-from-sibling")
        );
        assert_eq!(attempts1, 2);
        assert_eq!(bailian_hits.load(Ordering::SeqCst), 1);

        // Next turn skips Bailian in 0ms (still only 1 total Bailian hit!).
        let (out2, attempts2) = provider.stream_with_policy(
            &req,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &gemini_cache,
        );
        assert!(matches!(out2, ProviderOutcome::Completed { .. }));
        assert_eq!(attempts2, 1);
        assert_eq!(bailian_hits.load(Ordering::SeqCst), 1);

        // Case 2: model with ONLY the exhausted Bailian target fails fast with 0 wire calls!
        let calls2 = Arc::new(Mutex::new(Vec::new()));
        let bailian_hits2 = Arc::new(AtomicUsize::new(0));
        let mut routes2 = HashMap::new();
        routes2.insert(
            "qwen4-max".into(),
            vec![WireEndpointTarget {
                wire_model_id: "qwen4-max".into(),
                ..bailian
            }],
        );
        let provider2 = ResilientStreamingProvider {
            routes: routes2,
            transport: ScriptedTransport {
                calls: Arc::clone(&calls2),
                bailian_hits: Arc::clone(&bailian_hits2),
                succeed_on_sibling: false,
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "watchdog-2".into(),
            working_dir: String::new(),
            trace_id: "t2".into(),
            sleep_fn: Some(Arc::new(|_, _| true)),
            circuit_breaker: Some(Arc::clone(&cb)),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let req2 = ProviderRequest::new(
            "qwen4-max".into(),
            vec![Message::text(
                super::super::super::types::Role::User,
                "ping",
            )],
            1,
            false,
        );
        let (out3, attempts3) = provider2.stream_with_policy(
            &req2,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &gemini_cache,
        );
        assert!(
            matches!(out3, ProviderOutcome::HttpError { status: 429, ref detail, .. } if is_quota_exhausted_http_error(429, detail))
        );
        assert_eq!(
            attempts3, 0,
            "must short-circuit in 0ms without touching the dead account"
        );
        assert_eq!(bailian_hits2.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn gemini_explicit_cache_memoizes_creation_failure_across_rounds() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CacheCountingTransport {
            cache_create_hits: Arc<AtomicUsize>,
            generate_hits: Arc<AtomicUsize>,
        }

        impl StreamingTransportPort for CacheCountingTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                if request.url.contains("cachedContents") {
                    self.cache_create_hits.fetch_add(1, Ordering::SeqCst);
                    return Ok(StreamingHttpBody {
                        status: 400,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(
                            br#"{"error":{"code":400,"message":"cache unsupported"}}"#.to_vec(),
                        )),
                    });
                }
                self.generate_hits.fetch_add(1, Ordering::SeqCst);
                let sse = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                })
            }
        }

        let cache_hits = Arc::new(AtomicUsize::new(0));
        let gen_hits = Arc::new(AtomicUsize::new(0));
        let mut routes = HashMap::new();
        routes.insert(
            "gemini-2.5-pro".into(),
            vec![WireEndpointTarget {
                provider_id: "google".into(),
                protocol: Protocol::Gemini,
                base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
                api_key: "test-key".into(),
                wire_model_id: "gemini-2.5-pro".into(),
                credential_id: "default".into(),
                ..WireEndpointTarget::default()
            }],
        );
        let provider = ResilientStreamingProvider {
            routes,
            transport: CacheCountingTransport {
                cache_create_hits: Arc::clone(&cache_hits),
                generate_hits: Arc::clone(&gen_hits),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "gcache-test".into(),
            working_dir: String::new(),
            trace_id: "gc-1".into(),
            sleep_fn: Some(Arc::new(|_, _| true)),
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };

        // Prefix > 4096 estimated tokens (20 KB) so Gemini explicit cache triggers.
        let large_sys = "You are a coding assistant.\n".repeat(800);
        let mut sys_msg = Message::text(super::super::super::types::Role::System, large_sys);
        sys_msg.cache_breakpoint = true;
        let req1 = ProviderRequest::new(
            "gemini-2.5-pro".into(),
            vec![
                sys_msg.clone(),
                Message::text(super::super::super::types::Role::User, "round 1"),
            ],
            1,
            false,
        );
        let req2 = ProviderRequest::new(
            "gemini-2.5-pro".into(),
            vec![
                sys_msg,
                Message::text(super::super::super::types::Role::User, "round 2"),
            ],
            2,
            false,
        );
        let registry = GeminiExplicitCacheRegistry::for_test();
        let cancel = CancelToken::new();

        let (out1, _) = provider.stream_with_policy(
            &req1,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &registry,
        );
        assert!(
            matches!(out1, ProviderOutcome::Completed { .. }),
            "{out1:?}"
        );
        assert_eq!(cache_hits.load(Ordering::SeqCst), 1);

        // Round 2 with the exact same (endpoint, model, prefix_key) must NOT retry
        // the failed `cachedContents` POST.
        let (out2, _) = provider.stream_with_policy(
            &req2,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &registry,
        );
        assert!(
            matches!(out2, ProviderOutcome::Completed { .. }),
            "{out2:?}"
        );
        assert_eq!(
            cache_hits.load(Ordering::SeqCst),
            1,
            "failed Gemini cachedContents POST must be memoized across rounds"
        );
        assert_eq!(gen_hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn suffix_repetition_detector_catches_verbatim_loops_and_ignores_normal_code_and_tables() {
        // 1. Short phrase loop split across misaligned 7-byte streaming chunks.
        let mut det = StreamingSuffixRepetitionDetector::new();
        let loop_phrase = "Wait, let me check. ";
        let repeated = loop_phrase.repeat(120);
        let mut hit = None;
        for chunk in repeated.as_bytes().chunks(7) {
            if let Some(found) = det.feed(chunk) {
                hit = Some(found);
                break;
            }
        }
        let hit = hit.expect("must catch verbatim short-phrase repetition loop");
        assert_eq!(hit.period_bytes, loop_phrase.len());
        assert!(hit.repetitions >= 8);
        assert!(hit.span_bytes >= 1024);

        // 2. CJK reasoning repetition loop.
        let mut det_cjk = StreamingSuffixRepetitionDetector::new();
        let cjk_phrase = "让我再仔细检查一下这个边界条件。";
        let hit_cjk = det_cjk
            .feed(cjk_phrase.repeat(40).as_bytes())
            .expect("must catch CJK verbatim repetition loop");
        assert_eq!(hit_cjk.period_bytes, cjk_phrase.len());

        // 3. Longer multi-sentence paragraph loop (300B x 5).
        let mut det_para = StreamingSuffixRepetitionDetector::new();
        let para = "Wait, let me reconsider the memory layout of the ring buffer header. \
            If the write index wraps past capacity, we need to ensure the consumer pointer \
            does not advance past the uncommitted tail before the memory fence settles. \
            Let me double-check the exact arithmetic in step three.\n";
        assert!(para.len() > 250);
        let mut para_hit = None;
        for _ in 0..6 {
            if let Some(found) = det_para.feed(para.as_bytes()) {
                para_hit = Some(found);
                break;
            }
        }
        let para_hit = para_hit.expect("must catch long paragraph 4x+ repetition");
        assert_eq!(para_hit.period_bytes, para.len());
        assert!(para_hit.repetitions >= 4);

        // 4. Non-trigger on normal code with numbered cases/assertions, Markdown tables,
        //    dividers, ASCII borders, whitespace, zero arrays, and base64 zero padding.
        let normal_code: String = (0..120)
            .map(|i| format!("    assert_eq!(compute_value({i}), expected[{i}]);\n"))
            .collect();
        let normal_table: String =
            std::iter::once("| Id | Metric | Status |\n|---|---|---|\n".to_owned())
                .chain((0..120).map(|i| format!("| row-{i:03} | {}.{} | pass |\n", i * 3, i % 10)))
                .collect();
        let markdown_divider = "|---".repeat(600);
        let ascii_border = "=".repeat(3000);
        let whitespace_run = "    \n".repeat(600);
        let zero_array = "0, ".repeat(600);
        let base64_zeros = "AAAA".repeat(600);
        let short_repeat_fixture = "    assert_eq!(status, 200);\n".repeat(12); // ~348 B < 1024 B

        for (label, sample) in [
            ("normal_code", normal_code.as_str()),
            ("normal_table", normal_table.as_str()),
            ("markdown_divider", markdown_divider.as_str()),
            ("ascii_border", ascii_border.as_str()),
            ("whitespace_run", whitespace_run.as_str()),
            ("zero_array", zero_array.as_str()),
            ("base64_zeros", base64_zeros.as_str()),
            ("short_repeat_fixture", short_repeat_fixture.as_str()),
        ] {
            let mut d = StreamingSuffixRepetitionDetector::new();
            for chunk in sample.as_bytes().chunks(128) {
                assert_eq!(
                    d.feed(chunk),
                    None,
                    "detector must NOT false-trigger on {label}"
                );
            }
        }
    }

    #[test]
    fn stream_decode_aborts_degenerate_thinking_loop_mid_stream_before_eof() {
        struct EndlessLoopSseReader {
            chunks_served: Arc<AtomicU64>,
            buf: Vec<u8>,
            pos: usize,
        }
        impl Read for EndlessLoopSseReader {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.pos >= self.buf.len() {
                    let idx = self.chunks_served.fetch_add(1, Ordering::SeqCst);
                    let delta_chunk = json!({
                        "id": "chatcmpl-loop",
                        "object": "chat.completion.chunk",
                        "created": 1,
                        "model": "deepseek-v4.1-flash",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "reasoning_content": if idx == 0 {
                                    "Starting analysis of the build error.\n"
                                } else {
                                    "Wait, let me double-check the offset. "
                                }
                            },
                            "finish_reason": null
                        }]
                    });
                    self.buf = format!("data: {delta_chunk}\n\n").into_bytes();
                    self.pos = 0;
                }
                let avail = &self.buf[self.pos..];
                let n = avail.len().min(out.len());
                out[..n].copy_from_slice(&avail[..n]);
                self.pos += n;
                Ok(n)
            }
        }

        let chunks_served = Arc::new(AtomicU64::new(0));
        let reader = EndlessLoopSseReader {
            chunks_served: Arc::clone(&chunks_served),
            buf: Vec::new(),
            pos: 0,
        };
        let req = ProviderRequest::new(
            "deepseek-v4.1-flash".into(),
            vec![Message::text(super::super::super::types::Role::User, "hi")],
            1,
            false,
        );
        let prepared = prepare(
            &req,
            &RequestOptions {
                protocol: Protocol::OpenAi,
                route: RouteSpec::plain("http://127.0.0.1:1/v1", "sk-test"),
                max_tokens: 16384,
                temperature: None,
                tools: None,
                reasoning: None,
            },
        )
        .unwrap();
        let body = StreamingHttpBody {
            status: 200,
            reader: Box::new(reader),
            retry_after_secs: None,
            response_meta: UpstreamResponseMeta::default(),
        };
        let cancel = CancelToken::new();
        let report = stream_decode(&prepared, body, "trace-loop", &mut |_| {}, &cancel);
        match report.outcome {
            ProviderOutcome::Dropped { detail, .. } => {
                assert!(
                    detail.starts_with(DEGENERATE_REPETITION_PREFIX),
                    "expected degenerate repetition prefix, got: {detail}"
                );
                assert!(detail.contains("channel=thinking"), "{detail}");
                assert!(detail.contains("period_bytes=38"), "{detail}");
            }
            other => panic!("expected ProviderOutcome::Dropped abort, got {other:?}"),
        }
        let served = chunks_served.load(Ordering::SeqCst);
        assert!(
            served < 80,
            "stream_decode must abort early on endless repetition instead of reading endlessly (served {served} chunks)"
        );
    }

    #[test]
    fn model_supports_vision_respects_profile_and_known_text_only_families() {
        assert!(!model_supports_vision("deepseek-v4.1-flash", None));
        assert!(!model_supports_vision("deepseek-v4.1-flash-1017", None));
        assert!(!model_supports_vision("deepseek-r1", None));
        assert!(!model_supports_vision("qwen2.5-coder-32b", None));
        assert!(!model_supports_vision("qwen2.5-7b-instruct", None));
        assert!(!model_supports_vision("qwen2-5-7b-instruct", None));
        assert!(!model_supports_vision("kimi-k2.7-code", None));
        assert!(!model_supports_vision("foo-code-instruct", None));
        assert!(model_supports_vision("qwen2.5-vl-7b-instruct", None));
        assert!(model_supports_vision("qwen2.5-omni-7b", None));
        assert!(model_supports_vision("deepseek-vl2", None));
        assert!(model_supports_vision("muse-ember-1.1", None));
        assert!(model_supports_vision("gemini-3.5-flash", None));
        assert!(model_supports_vision("claude-sonnet-4", None));
        assert!(model_supports_vision("gpt-5.4", None));
        assert!(model_supports_vision("gemini-2.5-pro", None));
        assert!(model_supports_vision("fixture-model", None));

        // Explicit inference profile overrides family defaults in both directions.
        let no_vis = json!({"vision": false});
        let yes_vis = json!({"vision": true});
        let with_caps = json!({"capabilities": ["text", "vision"]});
        let text_only_mods = json!({"input_modalities": ["text"]});
        assert!(!model_supports_vision("gpt-5.4", Some(&no_vis)));
        assert!(model_supports_vision("kimi-k2.7-code", Some(&yes_vis)));
        assert!(model_supports_vision(
            "deepseek-v4.1-flash",
            Some(&with_caps)
        ));
        assert!(!model_supports_vision(
            "claude-sonnet-4",
            Some(&text_only_mods)
        ));
    }

    #[test]
    fn same_model_two_source_429_switches_with_zero_sleep_and_skips_cooled_source() {
        use std::sync::atomic::AtomicUsize;

        struct TwoSourceTransport {
            a_hits: Arc<AtomicUsize>,
            b_hits: Arc<AtomicUsize>,
            a_retry_after: Option<u64>,
        }
        impl StreamingTransportPort for TwoSourceTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                if request.url.contains("source-a.example") {
                    self.a_hits.fetch_add(1, Ordering::SeqCst);
                    return Ok(StreamingHttpBody {
                        status: 429,
                        retry_after_secs: self.a_retry_after,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(
                            br#"{"error":{"code":"rate_limit_exceeded","message":"Too Many Requests"}}"#
                                .to_vec(),
                        )),
                    });
                }
                self.b_hits.fetch_add(1, Ordering::SeqCst);
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"from-b\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                })
            }
        }

        for retry_after in [Some(30), None] {
            let now_ms = 1_800_000_000_000u64;
            let clock = Arc::new(AtomicU64::new(now_ms));
            let clock_r = Arc::clone(&clock);
            let cb = ProviderCircuitBreaker::with_clock(
                3,
                Duration::from_secs(30),
                Arc::new(move || clock_r.load(Ordering::SeqCst)),
            );
            let target_a = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://source-a.example/v1".into(),
                api_key: "sk-a".into(),
                wire_model_id: "deepseek-v4.1-flash".into(),
                provider_id: "free_pool_a".into(),
                credential_id: "cred-a".into(),
                ..WireEndpointTarget::default()
            };
            let target_b = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://source-b.example/v1".into(),
                api_key: "sk-b".into(),
                wire_model_id: "deepseek-v4.1-flash".into(),
                provider_id: "opencode_go".into(),
                credential_id: "cred-b".into(),
                ..WireEndpointTarget::default()
            };
            let a_hits = Arc::new(AtomicUsize::new(0));
            let b_hits = Arc::new(AtomicUsize::new(0));
            let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
            let sleeps_r = Arc::clone(&sleeps);
            let mut routes = HashMap::new();
            routes.insert(
                "deepseek-v4.1-flash".into(),
                vec![target_a.clone(), target_b],
            );
            let provider = ResilientStreamingProvider {
                routes,
                transport: TwoSourceTransport {
                    a_hits: Arc::clone(&a_hits),
                    b_hits: Arc::clone(&b_hits),
                    a_retry_after: retry_after,
                },
                retry: RetryBackoffConfig::default(),
                temperature: None,
                tools: None,
                reasoning: None,
                lineage: String::new(),
                working_dir: String::new(),
                trace_id: "t-2src".into(),
                sleep_fn: Some(Arc::new(move |d, _| {
                    sleeps_r.lock().unwrap().push(d);
                    true
                })),
                circuit_breaker: Some(Arc::clone(&cb)),
                wire_extras: None,
                oauth_manager: None,
                owner_user_id: 0,
                lazy_fallback_routes: None,
            };
            let req = ProviderRequest::new(
                "deepseek-v4.1-flash".into(),
                vec![Message::text(super::super::super::types::Role::User, "hi")],
                1,
                false,
            );
            let cancel = CancelToken::new();
            let cache = GeminiExplicitCacheRegistry::for_test();
            let (out1, attempts1) = provider.stream_with_policy(
                &req,
                &mut |_| {},
                &cancel,
                None,
                None,
                None,
                None,
                false,
                &cache,
            );
            assert_eq!(attempts1, 2, "retry_after={retry_after:?}");
            assert!(
                sleeps.lock().unwrap().is_empty(),
                "must fail over with 0ms sleep, got {:?} (retry_after={retry_after:?})",
                *sleeps.lock().unwrap()
            );
            match out1 {
                ProviderOutcome::Completed { text, usage, .. } => {
                    assert_eq!(text, "from-b");
                    assert_eq!(
                        usage["_dispatch"]["provider_failover"],
                        json!({
                            "from_provider": "free_pool_a",
                            "to_provider": "opencode_go",
                            "reason": "ratelimit",
                        })
                    );
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            assert_eq!(cb.state_for_target(&target_a), CircuitState::Open);

            // Subsequent request while A is still cooling down skips A immediately (0 hits to A).
            clock.store(now_ms + 10_000, Ordering::SeqCst);
            let (out2, attempts2) = provider.stream_with_policy(
                &req,
                &mut |_| {},
                &cancel,
                None,
                None,
                None,
                None,
                false,
                &cache,
            );
            assert!(matches!(out2, ProviderOutcome::Completed { .. }));
            assert_eq!(attempts2, 1);
            assert_eq!(a_hits.load(Ordering::SeqCst), 1);
            assert_eq!(b_hits.load(Ordering::SeqCst), 2);
            assert!(sleeps.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn transient_429_returns_with_zero_sleep_when_healthy_alternate_model_exists_and_short_circuits_next_call(
    ) {
        use std::sync::atomic::AtomicUsize;

        struct Always429Transport {
            hits: Arc<AtomicUsize>,
            retry_after: Option<u64>,
        }
        impl StreamingTransportPort for Always429Transport {
            fn open_stream(
                &self,
                _request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                self.hits.fetch_add(1, Ordering::SeqCst);
                Ok(StreamingHttpBody {
                    status: 429,
                    retry_after_secs: self.retry_after,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(b"Too Many Requests".to_vec())),
                })
            }
        }

        let now_ms = 1_800_000_000_000u64;
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        let target_a = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://token-plan.example/v1".into(),
            api_key: "sk-a".into(),
            wire_model_id: "model-a".into(),
            provider_id: "bailian_token_plan".into(),
            credential_id: "cred-a".into(),
            ..WireEndpointTarget::default()
        };
        let target_b = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://opencode.example/v1".into(),
            api_key: "sk-b".into(),
            wire_model_id: "model-b".into(),
            provider_id: "opencode_go".into(),
            credential_id: "cred-b".into(),
            ..WireEndpointTarget::default()
        };
        let hits = Arc::new(AtomicUsize::new(0));
        let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let sleeps_r = Arc::clone(&sleeps);
        let mut routes = HashMap::new();
        routes.insert("model-a".into(), vec![target_a]);
        routes.insert("model-b".into(), vec![target_b]);
        let provider = ResilientStreamingProvider {
            routes,
            transport: Always429Transport {
                hits: Arc::clone(&hits),
                retry_after: Some(30),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-alt".into(),
            sleep_fn: Some(Arc::new(move |d, _| {
                sleeps_r.lock().unwrap().push(d);
                true
            })),
            circuit_breaker: Some(cb),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest::new(
            "model-a".into(),
            vec![Message::text(super::super::super::types::Role::User, "hi")],
            1,
            false,
        );
        let cancel = CancelToken::new();
        let cache = GeminiExplicitCacheRegistry::for_test();
        let (out1, attempts1) = provider.stream_with_policy(
            &req,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert_eq!(attempts1, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(sleeps.lock().unwrap().is_empty());
        let ProviderOutcome::HttpError {
            status: 429,
            detail,
            ..
        } = out1
        else {
            panic!("expected 429 HttpError");
        };
        assert!(!is_quota_exhausted_http_error(429, &detail));
        let parsed: Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(parsed["error"]["retry_after_seconds"], 30);
        assert_eq!(
            parsed["error"]["sources"][0]["provider_id"],
            "bailian_token_plan"
        );

        // Second call while model-a is Open and model-b is healthy: 0 wire calls, 0ms sleep.
        let (out2, attempts2) = provider.stream_with_policy(
            &req,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert_eq!(attempts2, 0);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(sleeps.lock().unwrap().is_empty());
        assert!(matches!(
            out2,
            ProviderOutcome::HttpError { status: 429, .. }
        ));
    }

    #[test]
    fn solo_model_fails_fast_without_sleep_when_retry_after_exceeds_max_backoff() {
        use std::sync::atomic::AtomicUsize;

        struct Long429Transport(Arc<AtomicUsize>);
        impl StreamingTransportPort for Long429Transport {
            fn open_stream(
                &self,
                _request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(StreamingHttpBody {
                    status: 429,
                    retry_after_secs: Some(60),
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(b"rate limit".to_vec())),
                })
            }
        }

        let hits = Arc::new(AtomicUsize::new(0));
        let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let sleeps_r = Arc::clone(&sleeps);
        let mut routes = HashMap::new();
        routes.insert(
            "solo".into(),
            vec![WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://solo.example/v1".into(),
                api_key: "sk-s".into(),
                wire_model_id: "solo".into(),
                provider_id: "solo_provider".into(),
                ..WireEndpointTarget::default()
            }],
        );
        let provider = ResilientStreamingProvider {
            routes,
            transport: Long429Transport(Arc::clone(&hits)),
            retry: RetryBackoffConfig::default(), // max_backoff = 8s < 60s
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-long".into(),
            sleep_fn: Some(Arc::new(move |d, _| {
                sleeps_r.lock().unwrap().push(d);
                true
            })),
            circuit_breaker: Some(ProviderCircuitBreaker::new(3, Duration::from_secs(30))),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest::new(
            "solo".into(),
            vec![Message::text(super::super::super::types::Role::User, "hi")],
            1,
            false,
        );
        let (out, attempts) = provider.stream_with_stats(&req, &mut |_| {}, &CancelToken::new());
        assert_eq!(attempts, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(sleeps.lock().unwrap().is_empty());
        assert!(matches!(
            out,
            ProviderOutcome::HttpError { status: 429, .. }
        ));
    }

    #[test]
    fn parse_rate_limit_reset_handles_gemini_array_and_text_fallback() {
        let now_ms = utc_components_to_ms(2026, 12, 17, 10, 0, 0, 0).unwrap();
        let gemini_arr = r#"[{"error":{"details":[{"retryDelay":"42s"}]}}]"#;
        assert_eq!(
            parse_rate_limit_reset_from_body(gemini_arr, now_ms),
            Some(now_ms + 42_000)
        );
        let double_encoded = r#"{"error":{"message":"{\"error\":{\"message\":\"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-24 16:00:00 UTC.\"}}"}}"#;
        assert_eq!(
            parse_rate_limit_reset_from_body(double_encoded, now_ms),
            utc_components_to_ms(2026, 12, 24, 16, 0, 0, 0)
        );
        // JSON envelope without a standard reset key still falls back to text scanning.
        let nonstandard_json = r#"[{"note":"quota will reset at 2026-12-20 00:00:00 UTC"}]"#;
        assert_eq!(
            parse_rate_limit_reset_from_body(nonstandard_json, now_ms),
            utc_components_to_ms(2026, 12, 20, 0, 0, 0, 0)
        );
    }

    #[test]
    fn all_open_and_enriched_error_details_never_double_encode_error_message() {
        let now_ms = 1_800_000_000_000u64;
        let reset_ms = now_ms + 3_600_000;
        let target = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://token-plan.example/v1".into(),
            wire_model_id: "qwen4-max".into(),
            provider_id: "bailian_token_plan".into(),
            credential_id: "cred-1".into(),
            account_id: "acct-1".into(),
            ..WireEndpointTarget::default()
        };
        let double_encoded = r#"{"error":{"message":"{\"error\":{\"message\":\"Your token-plan 1-month quota has been exhausted.\",\"id\":\"req-9\"}}"}}"#;
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        cb.record_quota_exhausted(0, &target, Some(reset_ms), double_encoded, None);
        let detail =
            build_all_open_error_detail("qwen4-max", std::slice::from_ref(&target), &cb, 0, now_ms)
                .expect("all-open detail");
        let parsed: Value = serde_json::from_str(&detail).unwrap();
        let msg = parsed["error"]["message"].as_str().unwrap();
        assert_eq!(msg, "Your token-plan 1-month quota has been exhausted.");
        assert!(!msg.contains("{\"error\""));

        // Hydrated Gemini array detail is also unwrapped to plain text.
        let cb_arr = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        cb_arr.hydrate_quota_exhausted(
            &target.credential_scope_key(),
            reset_ms,
            r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Gemini quota hit"}}]"#,
        );
        let detail_arr = build_all_open_error_detail(
            "qwen4-max",
            std::slice::from_ref(&target),
            &cb_arr,
            0,
            now_ms,
        )
        .expect("all-open arr detail");
        let parsed_arr: Value = serde_json::from_str(&detail_arr).unwrap();
        assert_eq!(parsed_arr["error"]["message"], "Gemini quota hit");

        // `enrich_rate_limit_error_detail` unwraps Gemini array & double-encoded JSON too.
        let failed = vec![build_failed_source_entry(
            &target,
            429,
            "quota",
            now_ms,
            Some(reset_ms),
        )];
        let enriched = enrich_rate_limit_error_detail(429, "qwen4-max", double_encoded, &failed);
        let enriched_val: Value = serde_json::from_str(&enriched).unwrap();
        assert_eq!(
            enriched_val["error"]["message"],
            "Your token-plan 1-month quota has been exhausted."
        );
    }

    #[test]
    fn resilient_provider_fails_over_to_sibling_on_404_model_not_found_and_unhealed_geo_block() {
        use std::sync::atomic::AtomicUsize;

        struct SiblingTransport {
            first_status: u16,
            first_body: String,
            second_status: u16,
            second_body: String,
            hits_first: Arc<AtomicUsize>,
            hits_second: Arc<AtomicUsize>,
        }

        impl StreamingTransportPort for SiblingTransport {
            fn heal_geo_blocked(&self, _url: &str) -> bool {
                false
            }

            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                if request.url.contains("primary.example") {
                    self.hits_first.fetch_add(1, Ordering::SeqCst);
                    return Ok(StreamingHttpBody {
                        status: self.first_status,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(self.first_body.as_bytes().to_vec())),
                    });
                }
                self.hits_second.fetch_add(1, Ordering::SeqCst);
                Ok(StreamingHttpBody {
                    status: self.second_status,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(self.second_body.as_bytes().to_vec())),
                })
            }
        }

        let ok_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"from-secondary\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let run_case =
            |first_status: u16, first_body: &str, second_status: u16, second_body: &str| {
                let hits_first = Arc::new(AtomicUsize::new(0));
                let hits_second = Arc::new(AtomicUsize::new(0));
                let t0 = WireEndpointTarget {
                    protocol: Protocol::OpenAi,
                    base_url: "https://primary.example/v1".into(),
                    api_key: "sk-0".into(),
                    wire_model_id: "gemini-3-flash".into(),
                    provider_id: "prov_primary".into(),
                    credential_id: "cred-0".into(),
                    max_tokens: 128,
                    ..WireEndpointTarget::default()
                };
                let t1 = WireEndpointTarget {
                    protocol: Protocol::OpenAi,
                    base_url: "https://secondary.example/v1".into(),
                    api_key: "sk-1".into(),
                    wire_model_id: "gemini-3-flash".into(),
                    provider_id: "prov_secondary".into(),
                    credential_id: "cred-1".into(),
                    max_tokens: 128,
                    ..WireEndpointTarget::default()
                };
                let mut routes = HashMap::new();
                routes.insert("gemini-3-flash".into(), vec![t0, t1]);
                let provider = ResilientStreamingProvider {
                    routes,
                    transport: SiblingTransport {
                        first_status,
                        first_body: first_body.to_owned(),
                        second_status,
                        second_body: second_body.to_owned(),
                        hits_first: Arc::clone(&hits_first),
                        hits_second: Arc::clone(&hits_second),
                    },
                    retry: RetryBackoffConfig::default(),
                    temperature: None,
                    tools: None,
                    reasoning: None,
                    lineage: String::new(),
                    working_dir: String::new(),
                    trace_id: "t-sib".into(),
                    sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
                    circuit_breaker: None,
                    wire_extras: None,
                    oauth_manager: None,
                    owner_user_id: 0,
                    lazy_fallback_routes: None,
                };
                let req = ProviderRequest::new(
                    "gemini-3-flash".into(),
                    vec![Message::text(super::super::super::types::Role::User, "hi")],
                    1,
                    false,
                );
                let (out, attempts) =
                    provider.stream_with_stats(&req, &mut |_| {}, &CancelToken::new());
                (
                    out,
                    attempts,
                    hits_first.load(Ordering::SeqCst),
                    hits_second.load(Ordering::SeqCst),
                )
            };

        // A provider's explicit model-availability decision is final. An
        // account change or a connection retry cannot repair this reply.
        let region =
            r#"{"type":"error","error":{"type":"RegionError","message":"model unavailable"}}"#;
        let (out, attempts, first, second) = run_case(403, region, 200, ok_sse);
        assert_eq!((attempts, first, second), (1, 1, 0));
        assert!(
            matches!(out, ProviderOutcome::HttpError {status:403,detail,..} if detail == region)
        );
        for (label, status, body) in [
            (
                "404 model_not_found",
                404,
                r#"{"error":{"code":"model_not_found","message":"missing"}}"#,
            ),
            (
                "Codex 400 model_not_found",
                400,
                r#"{"error":{"code":"model_not_found","message":"unsupported on this source"}}"#,
            ),
            (
                "unhealed 400 geo-block",
                400,
                r#"[{"error":{"code":400,"status":"FAILED_PRECONDITION","message":"User location is not supported for the API use."}}]"#,
            ),
            (
                "401 non-oauth",
                401,
                r#"{"error":{"message":"unauthorized"}}"#,
            ),
            ("403 forbidden", 403, r#"{"error":{"message":"forbidden"}}"#),
        ] {
            let (out, attempts, h0, h1) = run_case(status, body, 200, ok_sse);
            assert!(
                matches!(out, ProviderOutcome::Completed { ref text, .. } if text == "from-secondary"),
                "{label}: expected secondary success, got {out:?}"
            );
            assert_eq!((attempts, h0, h1), (2, 1, 1), "{label}");
        }

        // Plain 400 INVALID_ARGUMENT (not model_not_found / geo-block) stops on primary.
        let (out_bad, attempts_bad, h0_bad, h1_bad) = run_case(
            400,
            r#"[{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"bad payload"}}]"#,
            200,
            ok_sse,
        );
        assert!(matches!(
            out_bad,
            ProviderOutcome::HttpError { status: 400, .. }
        ));
        assert_eq!((attempts_bad, h0_bad, h1_bad), (1, 1, 0));

        // When both siblings fail, final error preserves both sources and never double-encodes.
        let (out_both, attempts_both, h0_both, h1_both) = run_case(
            400,
            r#"[{"error":{"code":400,"status":"FAILED_PRECONDITION","message":"User location is not supported for the API use."}}]"#,
            404,
            r#"[{"error":{"code":404,"status":"NOT_FOUND","message":"models/gemini-3-flash not found"}}]"#,
        );
        assert_eq!((attempts_both, h0_both, h1_both), (2, 1, 1));
        let ProviderOutcome::HttpError {
            status: 404,
            detail,
            ..
        } = out_both
        else {
            panic!("expected 404 HttpError, got {out_both:?}");
        };
        let parsed: Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(parsed["error"]["sources"].as_array().unwrap().len(), 2);
        let msg = parsed["error"]["message"].as_str().unwrap();
        assert!(msg.contains("prov_primary (400 geo_blocked)"), "{msg}");
        assert!(msg.contains("prov_secondary (404 not_found)"), "{msg}");
        assert!(!msg.contains("{\"error\""), "{msg}");
    }

    #[test]
    fn circuit_breaker_isolates_owners_for_failures_and_quota_exhaustion() {
        use std::io::Cursor;
        use std::sync::atomic::AtomicUsize;

        struct StatusTransport {
            status: u16,
            body: String,
            hits: Arc<AtomicUsize>,
        }
        impl StreamingTransportPort for StatusTransport {
            fn open_stream(
                &self,
                _request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                self.hits.fetch_add(1, Ordering::SeqCst);
                Ok(StreamingHttpBody {
                    status: self.status,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(Cursor::new(self.body.clone().into_bytes())),
                })
            }
        }

        let now_ms = 1_800_000_000_000u64;
        let reset_ms = now_ms + 3_600_000;
        let cb = ProviderCircuitBreaker::with_clock(
            1,
            Duration::from_secs(60),
            Arc::new(move || now_ms),
        );
        let model_a = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://provider.example/v1".into(),
            wire_model_id: "model-a".into(),
            provider_id: "shared_prov".into(),
            credential_id: "cred-1".into(),
            account_id: "acct-1".into(),
            ..WireEndpointTarget::default()
        };
        let model_b_same_cred = WireEndpointTarget {
            wire_model_id: "model-b".into(),
            ..model_a.clone()
        };
        let make_provider =
            |owner_user_id: u64, status: u16, body: &str, hits: Arc<AtomicUsize>| {
                ResilientStreamingProvider {
                    routes: HashMap::from([
                        ("model-a".to_owned(), vec![model_a.clone()]),
                        ("model-b".to_owned(), vec![model_b_same_cred.clone()]),
                    ]),
                    transport: StatusTransport {
                        status,
                        body: body.to_owned(),
                        hits,
                    },
                    retry: RetryBackoffConfig {
                        max_retries_per_endpoint: 0,
                        max_total_attempts: 1,
                        initial_backoff: Duration::from_millis(1),
                        max_backoff: Duration::from_millis(5),
                    },
                    temperature: None,
                    tools: None,
                    reasoning: None,
                    lineage: format!("lin-owner-{owner_user_id}"),
                    working_dir: String::new(),
                    trace_id: format!("trace-owner-{owner_user_id}"),
                    sleep_fn: Some(Arc::new(|_, _| true)),
                    circuit_breaker: Some(Arc::clone(&cb)),
                    wire_extras: None,
                    oauth_manager: None,
                    owner_user_id,
                    lazy_fallback_routes: None,
                }
            };
        let req_a = ProviderRequest::new(
            "model-a".into(),
            vec![Message::text(super::super::super::types::Role::User, "hi")],
            1,
            false,
        );
        let cancel = CancelToken::new();
        let cache = GeminiExplicitCacheRegistry::for_test();
        let ok_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

        // 1. Transient failure for owner 1 opens owner 1's endpoint without affecting owner 2.
        let hits_1_fail = Arc::new(AtomicUsize::new(0));
        let p1_fail = make_provider(
            1,
            503,
            r#"{"error":{"message":"down"}}"#,
            Arc::clone(&hits_1_fail),
        );
        let hits_2_ok = Arc::new(AtomicUsize::new(0));
        let p2_ok = make_provider(2, 200, ok_sse, Arc::clone(&hits_2_ok));
        let (out_1, _) = p1_fail.stream_with_policy(
            &req_a,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert!(matches!(
            out_1,
            ProviderOutcome::HttpError { status: 503, .. }
        ));
        assert!(p1_fail.healthy_providers_for_model("model-a").is_empty());
        assert_eq!(
            p2_ok.healthy_providers_for_model("model-a"),
            vec!["shared_prov"]
        );

        // 2. Owner 2 succeeding must not clear owner 1's open circuit.
        let (out_2, attempts_2) = p2_ok.stream_with_policy(
            &req_a,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert!(matches!(out_2, ProviderOutcome::Completed { .. }));
        assert_eq!(attempts_2, 1);
        assert!(p1_fail.healthy_providers_for_model("model-a").is_empty());

        // 3. Quota exhaustion for owner 1 blocks owner 1's shared-credential models
        //    with 0 wire calls, while owner 2 remains open/unaffected on both models.
        cb.record_quota_exhausted(1, &model_a, Some(reset_ms), "insufficient_quota", None);
        assert!(p1_fail.healthy_providers_for_model("model-a").is_empty());
        assert!(p1_fail.healthy_providers_for_model("model-b").is_empty());
        assert!(!p1_fail.has_healthy_alternate_model("other"));
        let hits_1_after = Arc::new(AtomicUsize::new(0));
        let p1_after = make_provider(1, 200, ok_sse, Arc::clone(&hits_1_after));
        let (out_1_blocked, attempts_1_blocked) = p1_after.stream_with_policy(
            &req_a,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert!(matches!(
            out_1_blocked,
            ProviderOutcome::HttpError { status: 429, .. }
        ));
        assert_eq!(attempts_1_blocked, 0);
        assert_eq!(hits_1_after.load(Ordering::SeqCst), 0);

        assert_eq!(
            p2_ok.healthy_providers_for_model("model-a"),
            vec!["shared_prov"]
        );
        assert_eq!(
            p2_ok.healthy_providers_for_model("model-b"),
            vec!["shared_prov"]
        );
        assert!(p2_ok.has_healthy_alternate_model("other"));
        let (out_2_after, attempts_2_after) = p2_ok.stream_with_policy(
            &req_a,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert!(matches!(out_2_after, ProviderOutcome::Completed { .. }));
        assert_eq!(attempts_2_after, 1);
        assert_eq!(hits_2_ok.load(Ordering::SeqCst), 2);
        assert!(p1_after.healthy_providers_for_model("model-a").is_empty());

        // 4. Direct `*_for_owner` API keeps state, cooldown lists, hydration, rate limits,
        //    and success clearing strictly partitioned by owner_user_id.
        let ep_key = model_a.endpoint_key();
        let cred_key = model_a.credential_scope_key();
        assert_eq!(cb.state_for_owner(1, &ep_key), CircuitState::Open);
        assert_eq!(cb.state_for_owner(2, &ep_key), CircuitState::Closed);
        assert_eq!(cb.state(&ep_key), CircuitState::Closed);
        assert!(cb
            .target_quota_exhausted_until_for_owner(1, &model_b_same_cred)
            .is_some());
        assert!(cb
            .target_quota_exhausted_until_for_owner(2, &model_b_same_cred)
            .is_none());
        assert_eq!(cb.active_credential_cooldowns_for_owner(1).len(), 1);
        assert!(cb.active_credential_cooldowns_for_owner(2).is_empty());
        assert!(cb.active_credential_cooldowns().is_empty());
        assert!(cb
            .select_available_for_owner(1, std::slice::from_ref(&model_a))
            .is_empty());
        assert_eq!(
            cb.select_available_for_owner(2, std::slice::from_ref(&model_a))
                .len(),
            1
        );

        cb.record_rate_limit_for_owner(3, &ep_key, Some(now_ms + 120_000), None);
        assert_eq!(cb.state_for_owner(3, &ep_key), CircuitState::Open);
        assert_eq!(cb.state_for_owner(2, &ep_key), CircuitState::Closed);
        cb.record_success_for_owner(2, &ep_key);
        assert_eq!(cb.state_for_owner(3, &ep_key), CircuitState::Open);

        cb.hydrate_quota_exhausted_for_owner(4, &cred_key, reset_ms, "hydrated for 4");
        assert_eq!(
            cb.state_for_target_for_owner(4, &model_b_same_cred),
            CircuitState::Open
        );
        assert_eq!(
            cb.state_for_target_for_owner(5, &model_b_same_cred),
            CircuitState::Closed
        );
        assert_eq!(
            cb.state_for_target(&model_b_same_cred),
            CircuitState::Closed
        );

        cb.record_success_for_target_for_owner(1, &model_a);
        assert_eq!(
            cb.state_for_target_for_owner(1, &model_a),
            CircuitState::Closed
        );
        assert_eq!(
            cb.state_for_target_for_owner(4, &model_b_same_cred),
            CircuitState::Open
        );
        assert_eq!(cb.state_for_owner(3, &ep_key), CircuitState::Open);
    }

    #[test]
    fn google_temporary_spend_cap_rate_limit_retries_and_never_poisons_credential_or_siblings() {
        use crate::engine::types::Role;
        use std::sync::atomic::AtomicUsize;

        let now_ms = 1_797_951_899_000u64; // 2026-12-22 23:04:59+08
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        let quota_hits = Arc::new(AtomicUsize::new(0));
        let quota_hits_obs = Arc::clone(&quota_hits);
        cb.set_quota_observer(Some(Arc::new(move |_, _, _, _| {
            quota_hits_obs.fetch_add(1, Ordering::SeqCst);
        })));

        let neon = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            api_key: "sk-test".into(),
            wire_model_id: "models/gemini-4-neon".into(),
            provider_id: "sub_credit_antigravity".into(),
            credential_id: "cred_95322c8b435cc8783eff664cd0ca5eef".into(),
            max_tokens: 256,
            ..WireEndpointTarget::default()
        };
        let sibling_helium = WireEndpointTarget {
            wire_model_id: "models/gemini-helium".into(),
            ..neon.clone()
        };

        struct TempSpendCapTransport {
            calls: Arc<AtomicUsize>,
        }
        impl StreamingTransportPort for TempSpendCapTransport {
            fn open_stream(
                &self,
                _request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    let body = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying."}}]"#;
                    return Ok(StreamingHttpBody {
                        status: 429,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(body.as_bytes().to_vec())),
                    });
                }
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"recovered-from-temp-spend-cap\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                })
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let sleeps_cb = Arc::clone(&sleeps);
        let mut routes = HashMap::new();
        routes.insert("gemini-4-neon".into(), vec![neon.clone()]);
        let provider = ResilientStreamingProvider {
            routes,
            transport: TempSpendCapTransport {
                calls: Arc::clone(&calls),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "mxxtr070bhr8bl".into(),
            working_dir: String::new(),
            trace_id: "t-temp-spend-cap".into(),
            sleep_fn: Some(Arc::new(move |d, _| {
                sleeps_cb.lock().unwrap().push(d);
                true
            })),
            circuit_breaker: Some(cb.clone()),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 1,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest {
            allow_tools: false,
            model: "gemini-4-neon".into(),
            messages: vec![Arc::new(Message::text(Role::User, "hi"))],
            round: 1,
        };
        let mut streamed = String::new();
        let outcome = provider.stream(
            &req,
            &mut |item| {
                if let StreamItem::Text(s) = item {
                    streamed.push_str(&s);
                }
            },
            &CancelToken::new(),
        );
        assert!(
            matches!(outcome, ProviderOutcome::Completed { .. }),
            "{outcome:?}"
        );
        assert_eq!(streamed, "recovered-from-temp-spend-cap");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!sleeps.lock().unwrap().is_empty());
        assert_eq!(
            quota_hits.load(Ordering::SeqCst),
            0,
            "temporary monthly-spending-cap throttle must never trip quota_observer"
        );
        assert!(
            cb.target_quota_exhausted_until_for_owner(1, &sibling_helium)
                .is_none(),
            "sibling model on shared credential must remain healthy"
        );
    }

    #[test]
    fn http_200_clears_exhausted_authority_and_invokes_recovery_observer_once() {
        let now_ms = 1_797_951_900_000u64;
        let reset_ms = now_ms + 32_000_000;
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        let recoveries = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
        let rec_obs = Arc::clone(&recoveries);
        cb.set_recovery_observer(Some(Arc::new(move |owner, target| {
            rec_obs
                .lock()
                .unwrap()
                .push((owner, target.credential_scope_key()));
        })));

        let target = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            api_key: "sk-test".into(),
            wire_model_id: "models/gemini-4-neon".into(),
            provider_id: "sub_credit_antigravity".into(),
            credential_id: "cred_95322c8b435cc8783eff664cd0ca5eef".into(),
            max_tokens: 256,
            ..WireEndpointTarget::default()
        };
        cb.record_quota_exhausted(1, &target, Some(reset_ms), "quota exceeded", None);
        assert_eq!(
            cb.state_for_target_for_owner(1, &target),
            CircuitState::Open
        );
        assert!(!cb
            .authority()
            .evaluate_route("", 1, &target.to_route_identity("", 0), 0, now_ms)
            .is_admissible());

        // Real HTTP 200 clears BOTH legacy endpoints AND SupplyHealthAuthority,
        // and notifies recovery_observer so durable SupplyHealthLedger clears too.
        let _ = cb.record_target_success_with_telemetry_for_owner(
            1,
            &target,
            "mxxth1ow102our",
            "mxxth1ow102our|gemini-4-neon",
            false,
            &UpstreamResponseMeta::default(),
        );
        assert_eq!(
            cb.state_for_target_for_owner(1, &target),
            CircuitState::Closed
        );
        assert!(cb
            .authority()
            .evaluate_route("", 1, &target.to_route_identity("", 0), 0, now_ms)
            .is_admissible());
        assert_eq!(
            *recoveries.lock().unwrap(),
            vec![(
                1,
                "cred:sub_credit_antigravity:cred_95322c8b435cc8783eff664cd0ca5eef:".to_owned()
            )]
        );

        // Subsequent normal healthy HTTP 200 must NOT emit redundant durable writes.
        let _ = cb.record_target_success_with_telemetry_for_owner(
            1,
            &target,
            "mxxth1ow102our",
            "mxxth1ow102our|gemini-4-neon",
            false,
            &UpstreamResponseMeta::default(),
        );
        assert_eq!(recoveries.lock().unwrap().len(), 1);
    }

    #[test]
    fn hydrate_quota_exhausted_skips_stale_misclassified_rate_limit_details() {
        let now_ms = 1_797_951_900_000u64;
        let reset_ms = now_ms + 32_000_000;
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        let target = WireEndpointTarget {
            provider_id: "sub_credit_antigravity".into(),
            credential_id: "cred_95322c8b435cc8783eff664cd0ca5eef".into(),
            wire_model_id: "models/gemini-4-neon".into(),
            ..WireEndpointTarget::default()
        };
        let cred_key = target.credential_scope_key();
        cb.hydrate_quota_exhausted_for_owner(
            1,
            &cred_key,
            reset_ms,
            "Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying.",
        );
        assert_eq!(
            cb.state_for_target_for_owner(1, &target),
            CircuitState::Closed
        );
        assert!(cb
            .authority()
            .evaluate_route("", 1, &target.to_route_identity("", 0), 0, now_ms)
            .is_admissible());

        // Real quota exhaustion still hydrates normally.
        cb.hydrate_quota_exhausted_for_owner(
            1,
            &cred_key,
            reset_ms,
            "credit_balance_exhausted: You have no credits remaining.",
        );
        assert_eq!(
            cb.state_for_target_for_owner(1, &target),
            CircuitState::Open
        );
    }

    #[test]
    fn empty_responses_account_hint_falls_back_to_responses() {
        let persistent_output = json!([
            {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "opaque"}
        ]);
        let done = stream::Finished {
            message: serde_json::Map::new(),
            provider_finish_reason: Some("stop".into()),
            saw_done: true,
            saw_finish_reason: true,
            malformed_frame_count: 0,
            state: "provider_finished",
            model_refusal: None,
            usage: serde_json::Map::new(),
            normalized: crate::stream::Normalized::default(),
            convention: "responses",
            split_input: (0, 0),
            responses_reasoning_items: Vec::new(),
            responses_persistent_output: Some(persistent_output.clone()),
        };
        let from_empty = reasoning_from_finished(&done, Protocol::Responses, Some(""));
        let from_none = reasoning_from_finished(&done, Protocol::Responses, None);
        assert_eq!(from_empty.len(), 1);
        assert_eq!(
            from_empty[0].provider_hint.as_deref(),
            Some("persistent-output:responses")
        );
        assert_eq!(from_empty[0].provider_hint, from_none[0].provider_hint);

        let mut done_reasoning = done;
        done_reasoning.responses_persistent_output = None;
        done_reasoning.responses_reasoning_items = persistent_output.as_array().unwrap().clone();
        let reasoning_blocks =
            reasoning_from_finished(&done_reasoning, Protocol::Responses, Some(""));
        assert_eq!(reasoning_blocks.len(), 1);
        assert_eq!(
            reasoning_blocks[0].provider_hint.as_deref(),
            Some("responses")
        );
    }

    #[test]
    fn target_is_loopback_matches_ipv4_mapped_loopback() {
        for loopback in [
            "localhost",
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "[::1]",
            "::ffff:127.0.0.1",
            "[::ffff:127.0.0.1]",
            "::ffff:127.0.0.2",
        ] {
            assert!(
                target_is_loopback(loopback),
                "expected loopback for {loopback}"
            );
        }
        assert_eq!(
            target_is_loopback("::ffff:127.0.0.1"),
            target_is_loopback("127.0.0.1")
        );
        for non_loopback in ["1.1.1.1", "10.0.0.1", "::ffff:1.1.1.1", "example.com"] {
            assert!(
                !target_is_loopback(non_loopback),
                "expected non-loopback for {non_loopback}"
            );
        }
    }
}

#[cfg(test)]
mod connect_tcp_tests {
    use super::super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    #[test]
    fn connect_tcp_and_proxy_tunnel_returns_cancelled_before_dialing() {
        let transport = HttpStreamingTransport::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);
        let target = ParsedHttpUrl::parse(&format!("http://{closed_addr}/v1/chat")).unwrap();
        let cancel = CancelToken::new();
        cancel.cancel("planned_restart");
        let res = transport.connect_tcp_and_proxy_tunnel(&target, None, &cancel);
        assert!(
            matches!(res, Err(DialFailure::Cancelled)),
            "pre-cancelled connect must return DialFailure::Cancelled without dialing"
        );
    }

    #[test]
    fn connect_tcp_and_proxy_tunnel_honors_mid_dial_cancel_and_timeout() {
        // 1. Mid-dial cancel returns promptly even when DNS/SYN blocks.
        {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let cancel = CancelToken::new();
            let cancel_trigger = cancel.clone();
            let canceller = std::thread::spawn(move || {
                entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                std::thread::sleep(Duration::from_millis(25));
                let _ = cancel_trigger.cancel("planned_restart");
            });
            let started = Instant::now();
            let res = connect_tcp_with_cancel_using(
                "blocked.invalid",
                443,
                Duration::from_secs(5),
                &cancel,
                move |_, _, _, _| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    let _ = done_tx.send(());
                    Err(io::Error::new(io::ErrorKind::TimedOut, "late"))
                },
            );
            let elapsed = started.elapsed();
            canceller.join().unwrap();
            let _ = release_tx.send(());
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(res, Err(DialFailure::Cancelled)));
            assert!(
                elapsed < Duration::from_secs(1),
                "mid-dial cancel stalled for {elapsed:?}"
            );
        }

        // 2. Short caller timeout bounds a stalled dial without cancel.
        {
            let (release_tx, release_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let cancel = CancelToken::new();
            let timeout = Duration::from_millis(60);
            let started = Instant::now();
            let res = connect_tcp_with_cancel_using(
                "blocked.invalid",
                443,
                timeout,
                &cancel,
                move |_, _, _, _| {
                    let _ = release_rx.recv();
                    let _ = done_tx.send(());
                    Err(io::Error::other("late"))
                },
            );
            let elapsed = started.elapsed();
            let _ = release_tx.send(());
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(
                matches!(
                    res,
                    Err(DialFailure::Network(TransportFailure::NotDelivered(ref msg)))
                        if msg.contains("timed out")
                ),
                "expected timed out DialFailure::Network"
            );
            assert!(
                elapsed >= Duration::from_millis(40) && elapsed < Duration::from_secs(1),
                "timeout elapsed {elapsed:?} outside expected range"
            );
        }

        // 3. Zero timeout fails immediately without invoking the dialer.
        {
            let invoked = Arc::new(AtomicBool::new(false));
            let invoked_bg = Arc::clone(&invoked);
            let res = connect_tcp_with_cancel_using(
                "blocked.invalid",
                443,
                Duration::ZERO,
                &CancelToken::new(),
                move |_, _, _, _| {
                    invoked_bg.store(true, Ordering::SeqCst);
                    Err(io::Error::new(io::ErrorKind::TimedOut, "unexpected"))
                },
            );
            assert!(matches!(res, Err(DialFailure::Network(_))));
            assert!(!invoked.load(Ordering::SeqCst));
        }

        // 4. Silent loopback HTTP CONNECT proxy honors both short timeout and cancel.
        {
            let transport = HttpStreamingTransport::new().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let proxy_addr = listener.local_addr().unwrap();
            let (stop_tx, stop_rx) = mpsc::channel();
            let server = std::thread::spawn(move || {
                let mut held = Vec::new();
                for _ in 0..2 {
                    if let Ok((sock, _)) = listener.accept() {
                        held.push(sock);
                    }
                }
                let _ = stop_rx.recv_timeout(Duration::from_secs(5));
                drop(held);
            });
            let target = ParsedHttpUrl::parse("https://example.invalid/v1/chat").unwrap();
            let proxy = ParsedProxy::parse_http(&format!("http://{proxy_addr}")).unwrap();

            let started = Instant::now();
            let timed = transport.connect_tcp_and_proxy_tunnel_with_timeout(
                &target,
                Some(&proxy),
                Duration::from_millis(80),
                &CancelToken::new(),
            );
            assert!(matches!(timed, Err(DialFailure::Network(_))));
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "silent proxy timeout stalled for {:?}",
                started.elapsed()
            );

            let cancel = CancelToken::new();
            let cancel_trigger = cancel.clone();
            let canceller = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(25));
                let _ = cancel_trigger.cancel("planned_restart");
            });
            let cancel_started = Instant::now();
            let cancelled = transport.connect_tcp_and_proxy_tunnel_with_timeout(
                &target,
                Some(&proxy),
                Duration::from_secs(5),
                &cancel,
            );
            canceller.join().unwrap();
            assert!(matches!(cancelled, Err(DialFailure::Cancelled)));
            assert!(
                cancel_started.elapsed() < Duration::from_secs(1),
                "silent proxy cancel stalled for {:?}",
                cancel_started.elapsed()
            );
            let _ = stop_tx.send(());
            server.join().unwrap();
        }

        // 5. Healthy loopback TCP connect succeeds and leaves streaming timeouts unset.
        {
            let transport = HttpStreamingTransport::new().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let target = ParsedHttpUrl::parse(&format!("http://{addr}/v1/chat")).unwrap();
            let Ok((stream, _guard)) =
                transport.connect_tcp_and_proxy_tunnel(&target, None, &CancelToken::new())
            else {
                panic!("expected loopback connect to succeed");
            };
            assert_eq!(stream.read_timeout().unwrap(), None);
            assert_eq!(stream.write_timeout().unwrap(), None);
        }
    }
}

#[cfg(test)]
mod http1_bounded_framing_tests {
    use super::super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct InfiniteRepeatingReader {
        prefix: Vec<u8>,
        prefix_pos: usize,
        pattern: Vec<u8>,
        pattern_pos: usize,
        bytes_read: Arc<AtomicUsize>,
    }

    impl InfiniteRepeatingReader {
        fn new(prefix: &[u8], pattern: &[u8], bytes_read: Arc<AtomicUsize>) -> Self {
            Self {
                prefix: prefix.to_vec(),
                prefix_pos: 0,
                pattern: pattern.to_vec(),
                pattern_pos: 0,
                bytes_read,
            }
        }
    }

    impl Read for InfiniteRepeatingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.prefix_pos < self.prefix.len() {
                let n = buf.len().min(self.prefix.len() - self.prefix_pos);
                buf[..n].copy_from_slice(&self.prefix[self.prefix_pos..self.prefix_pos + n]);
                self.prefix_pos += n;
                self.bytes_read.fetch_add(n, Ordering::Relaxed);
                return Ok(n);
            }
            for slot in buf.iter_mut() {
                *slot = self.pattern[self.pattern_pos];
                self.pattern_pos = (self.pattern_pos + 1) % self.pattern.len();
            }
            self.bytes_read.fetch_add(buf.len(), Ordering::Relaxed);
            Ok(buf.len())
        }
    }

    fn chunked_head() -> Http1ResponseHead {
        Http1ResponseHead {
            status: 200,
            chunked: true,
            content_length: None,
            retry_after_secs: None,
            response_meta: UpstreamResponseMeta::default(),
        }
    }

    #[test]
    fn provider_wire_rejects_unbounded_http1_framing() {
        for (prefix, pattern) in [
            (&b""[..], &b"a"[..]),
            (&b"HTTP/1.1 200 OK\r\nX-Big: "[..], &b"a"[..]),
            (&b""[..], &b"HTTP/1.1 100 Continue\r\n\r\n"[..]),
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let mut reader = BufReader::new(InfiniteRepeatingReader::new(
                prefix,
                pattern,
                Arc::clone(&count),
            ));
            let err = read_http1_head(&mut reader).expect_err("unbounded head must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(
                count.load(Ordering::Relaxed) <= MAX_HEADER_BYTES + 8192,
                "read too many bytes: {}",
                count.load(Ordering::Relaxed)
            );
        }

        // Oversized chunk-size line, infinite trailers, oversized trailer, and blank line.
        let mut sink = [0u8; 16];
        for (prefix, pattern) in [
            (&b"5;"[..], &b"a"[..]),
            (&b"0\r\n"[..], &b"X-Trailer: a\r\n"[..]),
            (&b"0\r\nX-Big: "[..], &b"a"[..]),
            (&b""[..], &b"\r\n"[..]),
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let mut reader = Http1BodyReader::new(
                BufReader::new(InfiniteRepeatingReader::new(
                    prefix,
                    pattern,
                    Arc::clone(&count),
                )),
                &chunked_head(),
            );
            let err = reader
                .read(&mut sink)
                .expect_err("unbounded chunked framing must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(
                count.load(Ordering::Relaxed) <= prefix.len() + MAX_HEADER_BYTES + 8192,
                "read too many bytes: {}",
                count.load(Ordering::Relaxed)
            );
        }

        // Unbounded garbage after chunk payload fails in consume_crlf_into without reading far.
        let post_chunk_count = Arc::new(AtomicUsize::new(0));
        let mut post_chunk = Http1BodyReader::new(
            BufReader::with_capacity(
                16,
                InfiniteRepeatingReader::new(b"5\r\nhello", b"a", Arc::clone(&post_chunk_count)),
            ),
            &chunked_head(),
        );
        let mut payload = [0u8; 5];
        post_chunk
            .read_exact(&mut payload)
            .expect("first chunk payload");
        assert_eq!(&payload, b"hello");
        let err = post_chunk
            .read(&mut sink)
            .expect_err("oversized post-chunk crlf must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(post_chunk_count.load(Ordering::Relaxed) <= 32);

        // consume_crlf_into rejects >2 bytes and invalid endings without reading unboundedly.
        let mut line_buf = String::new();
        for bad in [&b"   \r\n"[..], &b"\rX"[..], &b"\r"[..], &b"\r\r\n"[..]] {
            let res =
                tofu_bytes_util::http1::consume_crlf_into(&mut io::Cursor::new(bad), &mut line_buf);
            assert!(
                res.as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::InvalidData),
                "expected InvalidData for {bad:?}, got {res:?}"
            );
        }
        assert_eq!(
            tofu_bytes_util::http1::consume_crlf_into(
                &mut io::Cursor::new(&b""[..]),
                &mut line_buf
            )
            .expect_err("empty crlf")
            .kind(),
            io::ErrorKind::UnexpectedEof
        );
        for good in [&b"\r\nnext"[..], &b"\nnext"[..]] {
            let mut c = io::Cursor::new(good);
            tofu_bytes_util::http1::consume_crlf_into(&mut c, &mut line_buf)
                .expect("valid terminator");
            assert_eq!(&good[c.position() as usize..], b"next");
        }
        let crlf_count = Arc::new(AtomicUsize::new(0));
        let mut crlf_reader = BufReader::with_capacity(
            1,
            InfiniteRepeatingReader::new(b"", b"a", Arc::clone(&crlf_count)),
        );
        let err = tofu_bytes_util::http1::consume_crlf_into(&mut crlf_reader, &mut line_buf)
            .expect_err("infinite crlf must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            crlf_count.load(Ordering::Relaxed) <= 3,
            "crlf read too many bytes: {}",
            crlf_count.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn provider_wire_content_length_and_legitimate_framing() {
        for raw in [
            "HTTP/1.1 200 OK\r\nContent-Length: 10, 20\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: \r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Length: 20\r\n\r\n",
        ] {
            let res = read_http1_head(&mut io::Cursor::new(raw.as_bytes()));
            assert!(
                res.as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::InvalidData),
                "expected InvalidData for {raw:?}, got {res:?}"
            );
        }

        let head = read_http1_head(&mut io::Cursor::new(
            &b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\nContent-Length: 5\r\n\r\n"[..],
        ))
        .expect("100 Continue + identical Content-Length succeeds");
        assert_eq!(head.status, 200);
        assert_eq!(head.content_length, Some(5));

        // Transfer-Encoding: chunked takes precedence over valid Content-Length.
        let te_head = read_http1_head(&mut io::Cursor::new(
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n"[..],
        ))
        .expect("chunked + valid Content-Length");
        assert!(te_head.chunked);
        assert_eq!(te_head.content_length, None);

        // Exact MAX_HEADER_BYTES succeeds; MAX_HEADER_BYTES + 1 fails.
        let head_prefix = b"HTTP/1.1 200 OK\r\nX-Pad: ";
        let head_suffix = b"\r\n\r\n";
        let mut exact = Vec::with_capacity(MAX_HEADER_BYTES + 1);
        exact.extend_from_slice(head_prefix);
        exact.resize(MAX_HEADER_BYTES - head_suffix.len(), b'x');
        exact.extend_from_slice(head_suffix);
        assert_eq!(
            read_http1_head(&mut io::Cursor::new(&exact))
                .expect("exact head")
                .status,
            200
        );
        exact.insert(head_prefix.len(), b'x');
        assert_eq!(
            read_http1_head(&mut io::Cursor::new(&exact))
                .expect_err("head + 1")
                .kind(),
            io::ErrorKind::InvalidData
        );

        let mut chunked = Http1BodyReader::new(
            io::Cursor::new(&b"5\r\nhello\r\n0\r\nX-Trailer: ok\r\n\r\n"[..]),
            &chunked_head(),
        );
        let mut body = String::new();
        chunked.read_to_string(&mut body).expect("chunked body");
        assert_eq!(body, "hello");
    }
}

#[cfg(test)]
mod bounded_body_tests {
    use super::super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct CountingReader {
        data: Vec<u8>,
        pos: usize,
        max_chunk: usize,
        bytes_read: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
        cancel_after: Option<(usize, CancelToken)>,
    }

    impl CountingReader {
        fn new(
            data: Vec<u8>,
            max_chunk: usize,
            bytes_read: Arc<AtomicUsize>,
            dropped: Arc<AtomicBool>,
        ) -> Self {
            Self {
                data,
                pos: 0,
                max_chunk,
                bytes_read,
                dropped,
                cancel_after: None,
            }
        }

        fn with_cancel_after(mut self, after: usize, cancel: CancelToken) -> Self {
            self.cancel_after = Some((after, cancel));
            self
        }
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let remaining = self.data.len().saturating_sub(self.pos);
            if remaining == 0 {
                return Ok(0);
            }
            let n = remaining.min(buf.len()).min(self.max_chunk);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            let total = self.bytes_read.fetch_add(n, Ordering::SeqCst) + n;
            if let Some((after, cancel)) = &self.cancel_after {
                if total >= *after {
                    cancel.cancel("test-cancel");
                }
            }
            Ok(n)
        }
    }

    impl Drop for CountingReader {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    fn openai_prepared_request() -> PreparedRequest {
        let req = ProviderRequest::new(
            "gpt-5".into(),
            vec![Message::text(super::super::super::types::Role::User, "hi")],
            1,
            false,
        );
        prepare(
            &req,
            &RequestOptions {
                protocol: Protocol::OpenAi,
                route: RouteSpec::plain("http://127.0.0.1:1/v1", "sk-test"),
                max_tokens: 1024,
                temperature: None,
                tools: None,
                reasoning: None,
            },
        )
        .expect("prepare openai request")
    }

    #[test]
    fn stream_decode_non_200_caps_error_body_and_honors_cancel() {
        let prepared = openai_prepared_request();

        // Huge error stream stops at MAX_ERROR_BODY_BYTES for both aligned and misaligned reads.
        for (status, max_chunk) in [(500u16, 4096usize), (502, 1000)] {
            let mut payload = vec![b'e'; MAX_ERROR_BODY_BYTES * 10];
            // Place a 3-byte UTF-8 sequence ('中') straddling the cap boundary.
            payload[MAX_ERROR_BODY_BYTES - 1..MAX_ERROR_BODY_BYTES + 2]
                .copy_from_slice("中".as_bytes());
            let expected = payload[..MAX_ERROR_BODY_BYTES].to_vec();
            let bytes_read = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicBool::new(false));
            let body = StreamingHttpBody {
                status,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(CountingReader::new(
                    payload,
                    max_chunk,
                    Arc::clone(&bytes_read),
                    Arc::clone(&dropped),
                )),
            };
            let report = stream_decode(
                &prepared,
                body,
                "trace-err-cap",
                &mut |_| {},
                &CancelToken::new(),
            );
            assert!(
                dropped.load(Ordering::SeqCst),
                "reader must be dropped on cap (status={status}, max_chunk={max_chunk})"
            );
            assert!(
                bytes_read.load(Ordering::SeqCst) <= MAX_ERROR_BODY_BYTES,
                "consumed {} > {MAX_ERROR_BODY_BYTES} (max_chunk={max_chunk})",
                bytes_read.load(Ordering::SeqCst)
            );
            assert_eq!(bytes_read.load(Ordering::SeqCst), MAX_ERROR_BODY_BYTES);
            assert_eq!(report.response.status, Some(status));
            assert!(report.response.failure.is_none());
            assert_eq!(report.response.body, expected);
            assert!(
                !matches!(
                    report.outcome,
                    ProviderOutcome::Cancelled { .. } | ProviderOutcome::Completed { .. }
                ),
                "unexpected outcome: {:?}",
                report.outcome
            );
        }

        // Short error body is read completely.
        let short = b"upstream overloaded".to_vec();
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let report = stream_decode(
            &prepared,
            StreamingHttpBody {
                status: 503,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(CountingReader::new(
                    short.clone(),
                    4096,
                    Arc::clone(&bytes_read),
                    Arc::clone(&dropped),
                )),
            },
            "trace-err-short",
            &mut |_| {},
            &CancelToken::new(),
        );
        assert_eq!(bytes_read.load(Ordering::SeqCst), short.len());
        assert_eq!(report.response.body, short);

        // Pre-cancelled token performs zero reads.
        let pre_cancel = CancelToken::new();
        pre_cancel.cancel("pre");
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let report = stream_decode(
            &prepared,
            StreamingHttpBody {
                status: 500,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(CountingReader::new(
                    vec![b'x'; MAX_ERROR_BODY_BYTES * 2],
                    4096,
                    Arc::clone(&bytes_read),
                    Arc::clone(&dropped),
                )),
            },
            "trace-err-precancel",
            &mut |_| {},
            &pre_cancel,
        );
        assert!(matches!(report.outcome, ProviderOutcome::Cancelled { .. }));
        assert_eq!(bytes_read.load(Ordering::SeqCst), 0);

        // Cancellation mid-stream stops before reaching MAX_ERROR_BODY_BYTES.
        let mid_cancel = CancelToken::new();
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let report = stream_decode(
            &prepared,
            StreamingHttpBody {
                status: 500,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(
                    CountingReader::new(
                        vec![b'x'; MAX_ERROR_BODY_BYTES * 2],
                        1024,
                        Arc::clone(&bytes_read),
                        Arc::clone(&dropped),
                    )
                    .with_cancel_after(1024, mid_cancel.clone()),
                ),
            },
            "trace-err-midcancel",
            &mut |_| {},
            &mid_cancel,
        );
        assert!(matches!(report.outcome, ProviderOutcome::Cancelled { .. }));
        assert_eq!(bytes_read.load(Ordering::SeqCst), 1024);

        // Cancellation fired during the final read filling MAX_ERROR_BODY_BYTES is still honored.
        let end_cancel = CancelToken::new();
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let report = stream_decode(
            &prepared,
            StreamingHttpBody {
                status: 500,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(
                    CountingReader::new(
                        vec![b'x'; MAX_ERROR_BODY_BYTES * 2],
                        4096,
                        Arc::clone(&bytes_read),
                        Arc::clone(&dropped),
                    )
                    .with_cancel_after(MAX_ERROR_BODY_BYTES, end_cancel.clone()),
                ),
            },
            "trace-err-endcancel",
            &mut |_| {},
            &end_cancel,
        );
        assert!(matches!(report.outcome, ProviderOutcome::Cancelled { .. }));
        assert_eq!(bytes_read.load(Ordering::SeqCst), MAX_ERROR_BODY_BYTES);
    }

    #[test]
    fn gemini_cached_contents_create_bounds_response_body() {
        struct FixedCacheBodyTransport {
            payload: Vec<u8>,
            bytes_read: Arc<AtomicUsize>,
            dropped: Arc<AtomicBool>,
        }

        impl StreamingTransportPort for FixedCacheBodyTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                assert!(request.url.contains("cachedContents"), "{}", request.url);
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(CountingReader::new(
                        self.payload.clone(),
                        8192,
                        Arc::clone(&self.bytes_read),
                        Arc::clone(&self.dropped),
                    )),
                })
            }
        }

        let padded_cache_json = |name: &str, total_len: usize| -> Vec<u8> {
            let prefix =
                format!(r#"{{"name":"{name}","expireTime":"2099-01-01T00:00:00Z","pad":""#);
            let suffix = r#""}"#;
            let mut out = Vec::with_capacity(total_len);
            out.extend_from_slice(prefix.as_bytes());
            out.resize(total_len - suffix.len(), b'p');
            out.extend_from_slice(suffix.as_bytes());
            assert_eq!(out.len(), total_len);
            out
        };

        let run_case = |payload: Vec<u8>| -> (Option<String>, usize, bool, String) {
            let bytes_read = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicBool::new(false));
            let target = WireEndpointTarget {
                provider_id: "google".into(),
                protocol: Protocol::Gemini,
                base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
                api_key: "test-key".into(),
                wire_model_id: "gemini-2.5-pro".into(),
                credential_id: "default".into(),
                ..WireEndpointTarget::default()
            };
            let mut routes = HashMap::new();
            routes.insert("gemini-2.5-pro".into(), vec![target.clone()]);
            let provider = ResilientStreamingProvider {
                routes,
                transport: FixedCacheBodyTransport {
                    payload,
                    bytes_read: Arc::clone(&bytes_read),
                    dropped: Arc::clone(&dropped),
                },
                retry: RetryBackoffConfig::default(),
                temperature: None,
                tools: None,
                reasoning: None,
                lineage: "gcache-bound-test".into(),
                working_dir: String::new(),
                trace_id: "gc-bound".into(),
                sleep_fn: Some(Arc::new(|_, _| true)),
                circuit_breaker: None,
                wire_extras: None,
                oauth_manager: None,
                owner_user_id: 0,
                lazy_fallback_routes: None,
            };
            let large_sys = "You are a coding assistant.\n".repeat(800);
            let mut sys_msg = Message::text(super::super::super::types::Role::System, large_sys);
            sys_msg.cache_breakpoint = true;
            let req = ProviderRequest::new(
                "gemini-2.5-pro".into(),
                vec![
                    sys_msg,
                    Message::text(super::super::super::types::Role::User, "hello"),
                ],
                1,
                false,
            );
            let mut prepared = provider
                .prepare_for_target(
                    &req, &target, None, None, false, false, false, false, false, false,
                )
                .expect("prepare gemini request");
            let registry = GeminiExplicitCacheRegistry::for_test();
            let result = provider.maybe_apply_gemini_explicit_cache(
                &req,
                &target,
                &mut prepared,
                "gc-bound",
                &CancelToken::new(),
                &registry,
            );
            (
                result,
                bytes_read.load(Ordering::SeqCst),
                dropped.load(Ordering::SeqCst),
                String::from_utf8_lossy(&prepared.sealed.payload).into_owned(),
            )
        };

        // Oversized response (4x MAX_HEADER_BYTES and MAX_HEADER_BYTES + 1) stops at MAX_HEADER_BYTES + 1 and returns None.
        for total in [MAX_HEADER_BYTES * 4, MAX_HEADER_BYTES + 1] {
            let (res, read, dropped, _) = run_case(padded_cache_json("cachedContents/big", total));
            assert!(res.is_none(), "total={total} must be rejected");
            assert_eq!(read, MAX_HEADER_BYTES + 1, "total={total} consumed {read}");
            assert!(dropped, "total={total} reader must be dropped");
        }

        // Exact MAX_HEADER_BYTES valid JSON parses and rewrites payload.
        let (res, read, dropped, rewritten) = run_case(padded_cache_json(
            "cachedContents/exact-cap",
            MAX_HEADER_BYTES,
        ));
        assert!(res.is_some(), "exact MAX_HEADER_BYTES must succeed");
        assert_eq!(read, MAX_HEADER_BYTES);
        assert!(dropped);
        assert!(
            rewritten.contains("cachedContents/exact-cap"),
            "{rewritten}"
        );

        // Normal small JSON response succeeds.
        let small =
            br#"{"name":"cachedContents/small","expireTime":"2099-01-01T00:00:00Z"}"#.to_vec();
        let small_len = small.len();
        let (res, read, dropped, rewritten) = run_case(small);
        assert!(res.is_some(), "small valid response must succeed");
        assert_eq!(read, small_len);
        assert!(dropped);
        assert!(rewritten.contains("cachedContents/small"), "{rewritten}");
    }

    #[cfg(unix)]
    #[test]
    fn h2_closed_before_body_complete_falls_back_to_http1_and_succeeds() {
        use std::io::Read as _;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // Generate an ephemeral CA + end-entity TLS cert for 127.0.0.1 via `openssl`
        // (`rustls-webpki` requires CA:FALSE on the leaf cert).
        let dir = tempfile::tempdir().unwrap();
        let ca_key = dir.path().join("ca.key");
        let ca_pem = dir.path().join("ca.pem");
        let ca_der_path = dir.path().join("ca.der");
        let leaf_key = dir.path().join("leaf.key");
        let leaf_csr = dir.path().join("leaf.csr");
        let leaf_pem = dir.path().join("leaf.pem");
        let leaf_ext = dir.path().join("leaf.ext");
        let cert_der_path = dir.path().join("cert.der");
        let key_der_path = dir.path().join("key.der");
        std::fs::write(
            &leaf_ext,
            "basicConstraints=critical,CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=IP:127.0.0.1\n",
        )
        .unwrap();
        let gen_ok = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-subj",
                "/CN=TofuTestCA",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-days",
                "1",
                "-keyout",
                ca_key.to_str().unwrap(),
                "-out",
                ca_pem.to_str().unwrap(),
            ])
            .output();
        let Ok(out) = gen_ok else {
            return;
        };
        if !out.status.success() {
            return;
        }
        assert!(std::process::Command::new("openssl")
            .args([
                "req",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-subj",
                "/CN=127.0.0.1",
                "-keyout",
                leaf_key.to_str().unwrap(),
                "-out",
                leaf_csr.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("openssl")
            .args([
                "x509",
                "-req",
                "-in",
                leaf_csr.to_str().unwrap(),
                "-CA",
                ca_pem.to_str().unwrap(),
                "-CAkey",
                ca_key.to_str().unwrap(),
                "-CAcreateserial",
                "-days",
                "1",
                "-extfile",
                leaf_ext.to_str().unwrap(),
                "-out",
                leaf_pem.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("openssl")
            .args([
                "x509",
                "-in",
                ca_pem.to_str().unwrap(),
                "-outform",
                "DER",
                "-out",
                ca_der_path.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("openssl")
            .args([
                "x509",
                "-in",
                leaf_pem.to_str().unwrap(),
                "-outform",
                "DER",
                "-out",
                cert_der_path.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("openssl")
            .args([
                "pkcs8",
                "-topk8",
                "-nocrypt",
                "-in",
                leaf_key.to_str().unwrap(),
                "-outform",
                "DER",
                "-out",
                key_der_path.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());

        let ca_der = rustls::pki_types::CertificateDer::from(std::fs::read(&ca_der_path).unwrap());
        let cert_der =
            rustls::pki_types::CertificateDer::from(std::fs::read(&cert_der_path).unwrap());
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(std::fs::read(&key_der_path).unwrap()),
        );

        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca_der).unwrap();
        let transport = HttpStreamingTransport::with_root_certificates(roots).unwrap();

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut srv_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap();
        srv_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(srv_cfg));

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = std_listener.local_addr().unwrap();
        std_listener.set_nonblocking(true).unwrap();

        let negotiated_protos = Arc::new(Mutex::new(Vec::<String>::new()));
        let protos_w = Arc::clone(&negotiated_protos);

        let server_task = h2_io_handle().spawn(async move {
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            // Connections 1 & 2: both H2 attempts negotiate H2 and reset the stream
            // before the request body completes (`ClosedBeforeBodyComplete`).
            for _ in 0..2 {
                if let Ok((tcp, _)) = listener.accept().await {
                    if let Ok(tls) = acceptor.accept(tcp).await {
                        let proto = tls
                            .get_ref()
                            .1
                            .alpn_protocol()
                            .map(|p| String::from_utf8_lossy(p).into_owned())
                            .unwrap_or_default();
                        protos_w.lock().unwrap().push(proto);
                        if let Ok(mut conn) = h2::server::handshake(tls).await {
                            if let Some(Ok((_req, mut respond))) = conn.accept().await {
                                respond.send_reset(h2::Reason::INTERNAL_ERROR);
                                conn.graceful_shutdown();
                                // Drive connection briefly so RST_STREAM flushes before drop.
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(100),
                                    conn.accept(),
                                )
                                .await;
                            }
                        }
                    }
                }
            }
            // Connection 3: fallback MUST negotiate `http/1.1` (never `h2`) and succeed.
            if let Ok((tcp, _)) = listener.accept().await {
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    let proto = tls
                        .get_ref()
                        .1
                        .alpn_protocol()
                        .map(|p| String::from_utf8_lossy(p).into_owned())
                        .unwrap_or_default();
                    protos_w.lock().unwrap().push(proto);
                    // Drain the full HTTP/1.1 request headers + Content-Length body
                    // before replying so the client's write_all never hits EPIPE.
                    let mut req_buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let mut header_end: Option<usize> = None;
                    let mut content_len: usize = 0;
                    while let Ok(n) = tls.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                let end = pos + 4;
                                header_end = Some(end);
                                let hdrs = String::from_utf8_lossy(&req_buf[..end]);
                                for line in hdrs.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if req_buf.len() >= end + content_len {
                                break;
                            }
                        }
                    }
                    let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"ok\":\"http1!\"}";
                    let _ = tls.write_all(resp).await;
                    let _ = tls.shutdown().await;
                }
            }
        });

        // Large payload (> 64 KiB initial H2 flow-control window) ensures H2 body
        // streaming observes `RST_STREAM` before body completion (`ClosedBeforeBodyComplete`).
        let payload = vec![b'a'; 128 * 1024];
        let sealed = SealedRequest {
            url: format!("https://127.0.0.1:{}/v1/chat/completions", addr.port()),
            headers: vec![("content-type".into(), "application/json".into())],
            payload,
            tool_names: Vec::new(),
        };
        let mut body = transport
            .open_stream(&sealed, "trace-h2-http1-fallback", &CancelToken::new())
            .expect("H2 ClosedBeforeBodyComplete must automatically fall back to HTTP/1.1");
        assert_eq!(body.status, 200);
        let mut text = String::new();
        body.reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, r#"{"ok":"http1!"}"#);
        let _ = h2_io_handle().block_on(server_task);
        let protos = negotiated_protos.lock().unwrap().clone();
        assert_eq!(
            protos,
            vec!["h2".to_owned(), "h2".to_owned(), "http/1.1".to_owned()],
            "expected two H2 attempts then HTTP/1.1 fallback, got {protos:?}"
        );
    }

    #[test]
    fn codex_chatgpt_account_model_boundary_skips_sibling_accounts_and_falls_to_api_key() {
        use std::sync::atomic::AtomicUsize;

        struct CodexBoundaryTransport {
            hits: Arc<Vec<AtomicUsize>>,
        }

        impl StreamingTransportPort for CodexBoundaryTransport {
            fn heal_geo_blocked(&self, _url: &str) -> bool {
                false
            }

            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                let body = if request.url.contains("chatgpt.com/backend-api/codex") {
                    self.hits[0].fetch_add(1, Ordering::SeqCst);
                    r#"{"error":{"code":"model_not_found","type":"invalid_request_error","message":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account."}}"#.to_owned()
                } else if request.url.contains("secondary.example") {
                    self.hits[1].fetch_add(1, Ordering::SeqCst);
                    r#"{"error":{"code":"model_not_found","type":"invalid_request_error","message":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account."}}"#.to_owned()
                } else {
                    self.hits[2].fetch_add(1, Ordering::SeqCst);
                    "data: {\"choices\":[{\"delta\":{\"content\":\"from-api-key\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_owned()
                };
                let status = if request.url.contains("chatgpt.com/backend-api/codex")
                    || request.url.contains("secondary.example")
                {
                    400
                } else {
                    200
                };
                Ok(StreamingHttpBody {
                    status,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(body.into_bytes())),
                })
            }
        }

        let run_case = |with_api_key: bool| {
            let hits = Arc::new(vec![
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
            ]);
            let t0 = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                api_key: "oauth-1".into(),
                wire_model_id: "gpt-6.3-astra".into(),
                provider_id: "oauth_codex".into(),
                credential_id: "cred_2faac".into(),
                account_id: "account_1".into(),
                max_tokens: 128,
                ..WireEndpointTarget::default()
            };
            let t1 = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                api_key: "oauth-2".into(),
                wire_model_id: "gpt-6.3-astra".into(),
                provider_id: "oauth_codex".into(),
                credential_id: "cred_2faac".into(),
                account_id: "account_2".into(),
                max_tokens: 128,
                ..WireEndpointTarget::default()
            };
            let t2 = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://api.openai.com/v1".into(),
                api_key: "sk-credit".into(),
                wire_model_id: "gpt-6.3-astra".into(),
                provider_id: "sub_credit_codex".into(),
                credential_id: "cred_credit".into(),
                max_tokens: 128,
                ..WireEndpointTarget::default()
            };
            let mut routes = HashMap::new();
            routes.insert(
                "gpt-6.3-astra".into(),
                if with_api_key {
                    vec![t0.clone(), t1.clone(), t2]
                } else {
                    // A distinct base_url gives the second account its own
                    // sealed entry while still being a Codex ChatGPT endpoint
                    // (the skip rule matches both base_url and provider_id).
                    let mut t1b = t1.clone();
                    t1b.base_url = "https://secondary.example/backend-api/codex".into();
                    t1b.provider_id = "oauth_codex".into();
                    vec![t0, t1b]
                },
            );
            let provider = ResilientStreamingProvider {
                routes,
                transport: CodexBoundaryTransport {
                    hits: Arc::clone(&hits),
                },
                retry: RetryBackoffConfig::default(),
                temperature: None,
                tools: None,
                reasoning: None,
                lineage: String::new(),
                working_dir: String::new(),
                trace_id: "t-codex-boundary".into(),
                sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
                circuit_breaker: None,
                wire_extras: None,
                oauth_manager: None,
                owner_user_id: 0,
                lazy_fallback_routes: None,
            };
            let req = ProviderRequest::new(
                "gpt-6.3-astra".into(),
                vec![Message::text(super::super::super::types::Role::User, "hi")],
                1,
                false,
            );
            let (out, attempts) =
                provider.stream_with_stats(&req, &mut |_| {}, &CancelToken::new());
            let observed: Vec<usize> = hits.iter().map(|h| h.load(Ordering::SeqCst)).collect();
            (out, attempts, observed)
        };

        // With API-key route: first oauth account fails fast 400 model_not_found,
        // second oauth account is skipped, API-key route completes. No retry.
        let (out, attempts, observed) = run_case(true);
        assert!(
            matches!(out, ProviderOutcome::Completed { ref text, .. } if text == "from-api-key"),
            "expected API-key completion, got {out:?}"
        );
        assert_eq!((attempts, observed.as_slice()), (2, [1, 0, 1].as_slice()));

        // Only oauth_codex accounts: first reports the permanent capability
        // boundary, second sibling account is skipped (no second 400 probe), and
        // the final error classifies as not_found/model_not_found.
        let (out, attempts, observed) = run_case(false);
        assert_eq!((attempts, observed.as_slice()), (1, [1, 0, 0].as_slice()));
        let ProviderOutcome::HttpError { status, detail, .. } = out else {
            panic!("expected HttpError, got {out:?}");
        };
        assert_eq!(status, 400);
        let parsed: Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(parsed["error"]["code"], "model_not_found");
        let msg = parsed["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("not supported when using Codex"), "{msg}");
        assert!(
            msg.contains("failed sources") || parsed["error"]["sources"].is_array(),
            "{detail}"
        );
    }
}

#[cfg(test)]
mod delivery_safety_tests {
    use super::super::*;
    use std::io::Read;
    use std::net::TcpListener;

    #[test]
    fn transport_failure_delivery_safety_classification_is_explicit() {
        let not_delivered = TransportFailure::not_delivered(
            "h2 send stream closed before request body completed".into(),
        );
        assert!(not_delivered.safe_to_replay_without_delivery());
        assert!(not_delivered
            .detail()
            .contains("before request body completed"));

        let connect_timeout = TransportFailure::not_delivered("connect failed: timed out".into());
        assert!(connect_timeout.safe_to_replay_without_delivery());

        let unknown =
            TransportFailure::response_head_lost("response head failed: unexpected EOF".into());
        assert!(!unknown.safe_to_replay_without_delivery());

        let tls_close_notify =
            TransportFailure::response_head_lost("response head failed: tls close_notify".into());
        assert!(!tls_close_notify.safe_to_replay_without_delivery());

        let route = TransportFailure::RouteUnavailable(RouteAvailabilityFailure::AllUnhealthy);
        assert!(!route.safe_to_replay_without_delivery());
    }

    #[test]
    fn delivery_unknown_outcome_detail_is_structured_idempotent_and_distinct_from_not_delivered() {
        let detail = delivery_unknown_outcome_detail("response head failed: unexpected EOF");
        assert!(is_delivery_unknown_detail(&detail), "{detail}");
        assert!(
            detail.contains("Provider request delivery is unknown. Automatic replay stopped."),
            "{detail}"
        );
        assert_eq!(delivery_unknown_outcome_detail(&detail), detail);
        assert!(!is_delivery_unknown_detail(
            "connect failed: connection refused"
        ));
        assert!(!is_delivery_unknown_detail("premature_close"));
        assert!(!is_delivery_unknown_detail(DEGENERATE_REPETITION_PREFIX));
    }

    #[test]
    fn h2_body_not_completed_maps_to_safe_replay_but_response_head_lost_does_not() {
        let body_not_completed = H2SendError::ClosedBeforeBodyComplete(
            "h2 send stream closed before request body completed".into(),
        );
        let mapped = match body_not_completed {
            H2SendError::ClosedBeforeBodyComplete(detail) => {
                TransportFailure::not_delivered(detail)
            }
            H2SendError::Dropped(detail) => TransportFailure::response_head_lost(detail),
            H2SendError::StaleBeforeSend(detail) => TransportFailure::not_delivered(detail),
            H2SendError::Cancelled => TransportFailure::Cancelled,
            H2SendError::Internal(detail) => TransportFailure::Internal(detail),
        };
        assert!(mapped.safe_to_replay_without_delivery());

        let head_lost = H2SendError::Dropped("h2 response head failed: stream closed".into());
        let mapped = match head_lost {
            H2SendError::ClosedBeforeBodyComplete(detail) => {
                TransportFailure::not_delivered(detail)
            }
            H2SendError::Dropped(detail) => TransportFailure::response_head_lost(detail),
            H2SendError::StaleBeforeSend(detail) => TransportFailure::not_delivered(detail),
            H2SendError::Cancelled => TransportFailure::Cancelled,
            H2SendError::Internal(detail) => TransportFailure::Internal(detail),
        };
        assert!(!mapped.safe_to_replay_without_delivery());
    }

    #[test]
    fn http1_response_head_failure_after_body_sent_is_delivery_unknown() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let mut received = Vec::new();
            loop {
                match sock.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        received.extend_from_slice(&buf[..n]);
                        if received.windows(4).any(|w| w == b"\r\n\r\n") {
                            let _ =
                                sock.set_read_timeout(Some(std::time::Duration::from_millis(100)));
                            let mut body_buf = [0u8; 4096];
                            let _ = sock.read(&mut body_buf);
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let req = SealedRequest {
            url: format!("http://127.0.0.1:{}/v1/chat/completions", addr.port()),
            payload: b"{\"model\":\"m\",\"messages\":[]}".to_vec(),
            headers: vec![("content-type".into(), "application/json".into())],
            tool_names: Vec::new(),
        };
        let transport = Http1LoopbackTransport::new(addr).unwrap();
        let cancel = CancelToken::new();
        let err = match transport.open_stream(&req, "trace-close-notify", &cancel) {
            Ok(_) => panic!("expected delivery-unknown transport failure"),
            Err(err) => err,
        };
        match &err {
            TransportFailure::DeliveryUnknown(detail) => {
                assert!(detail.contains("response head failed"), "{detail}");
                assert!(!err.safe_to_replay_without_delivery());
            }
            other => panic!("expected DeliveryUnknown (no blind replay), got {other:?}"),
        }
        let _ = server.join();
    }

    #[test]
    fn build_llm_audit_record_captures_routing_usage_and_http_error_fields() {
        let target = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://opencode.ai/inference/go/openai/v1".into(),
            api_key: "secret-should-never-appear".into(),
            wire_model_id: "glm-5.3-fast".into(),
            max_tokens: 8192,
            provider_id: "opencode_go".into(),
            credential_id: "cred_982fff".into(),
            account_id: "oa_b778f1".into(),
            subscription_provider: "opencode_go".into(),
            ..WireEndpointTarget::default()
        };
        let provider = ResilientStreamingProvider {
            routes: HashMap::new(),
            transport: Arc::new(HttpStreamingTransport::new().unwrap()),
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "paper-panel:glm-5.3-fast".into(),
            working_dir: String::new(),
            trace_id: "paper-panel-1".into(),
            sleep_fn: None,
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 7,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest::new("glm-5.3-fast".into(), vec![], 2, false);

        let ok_outcome = ProviderOutcome::Completed {
            text: "{}".into(),
            tool_calls: Vec::new(),
            finish_reason: "stop".into(),
            reasoning_blocks: Vec::new(),
            usage: json!({"prompt_tokens": 5000, "completion_tokens": 300, "total_tokens": 5300}),
        };
        let ok_rec = provider.build_llm_audit_record(
            &req,
            &target,
            "paper-panel-1-a1",
            1,
            &ok_outcome,
            Some(950),
            Some(210),
        );
        assert_eq!(ok_rec.owner_user_id, 7);
        assert_eq!(ok_rec.provider_id, "opencode_go");
        assert_eq!(ok_rec.wire_model, "glm-5.3-fast");
        assert_eq!(ok_rec.logical_model, "glm-5.3-fast");
        assert_eq!(ok_rec.endpoint_host, "opencode.ai");
        assert_eq!(ok_rec.status, "ok");
        assert_eq!(ok_rec.http_status, Some(200));
        assert_eq!(ok_rec.input_tokens, 5000);
        assert_eq!(ok_rec.output_tokens, 300);
        assert_eq!(ok_rec.total_tokens, 5300);
        assert_eq!(ok_rec.elapsed_ms, Some(950));
        assert_eq!(ok_rec.first_token_ms, Some(210));
        let serialized = serde_json::to_string(&ok_rec).unwrap();
        assert!(!serialized.contains("secret-should-never-appear"));

        let err_outcome = ProviderOutcome::HttpError {
            status: 429,
            partial_text: String::new(),
            detail: "OpenCode Go usage limit reached (insufficient_quota)".into(),
        };
        let err_rec = provider.build_llm_audit_record(
            &req,
            &target,
            "paper-panel-1-a2",
            2,
            &err_outcome,
            Some(120),
            None,
        );
        assert_eq!(err_rec.status, "http_error");
        assert_eq!(err_rec.http_status, Some(429));
        assert_eq!(err_rec.error_kind, "quota");
    }

    #[test]
    fn http1_head_handles_multibyte_header_names_and_interim_1xx_responses() {
        let raw = concat!(
            "HTTP/1.1 103 Early Hints\r\n",
            "Link: </style.css>; rel=preload\r\n",
            "\r\n",
            "HTTP/1.1 200 OK\r\n",
            "X-中文-头: safe\r\n",
            "Content-Length: 2\r\n",
            "\r\n",
            "ok"
        );
        let mut reader = BufReader::new(raw.as_bytes());
        let head = read_http1_head(&mut reader).expect("must not panic on UTF-8 header or 103");
        assert_eq!(head.status, 200);
        assert_eq!(head.content_length, Some(2));
    }

    #[test]
    fn socks5_rejects_unoffered_auth_and_invalid_auth_subnegotiation_version() {
        // 1. Server demands method 0x02 when client offered only 0x00 (no auth).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 3];
            let _ = sock.read_exact(&mut buf);
            let _ = sock.write_all(&[0x05, 0x02]);
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let err = establish_socks5_tunnel(
            &mut client,
            "example.com",
            443,
            None,
            None,
            &CancelToken::new(),
        )
        .unwrap_err();
        assert!(
            matches!(err, DialFailure::ProxyAuth(_)),
            "expected DialFailure::ProxyAuth when proxy demands unoffered auth"
        );
        let _ = server.join();

        // 2. Server returns bad RFC 1929 auth version (0x02 != 0x01) with status 0x00.
        let listener2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let server2 = std::thread::spawn(move || {
            let (mut sock, _) = listener2.accept().unwrap();
            let mut g = [0u8; 4];
            let _ = sock.read_exact(&mut g);
            let _ = sock.write_all(&[0x05, 0x02]);
            let mut auth = [0u8; 64];
            let _ = sock.read(&mut auth);
            let _ = sock.write_all(&[0x02, 0x00]);
        });
        let mut client2 = TcpStream::connect(addr2).unwrap();
        let err2 = establish_socks5_tunnel(
            &mut client2,
            "example.com",
            443,
            Some("user"),
            Some("pass"),
            &CancelToken::new(),
        )
        .unwrap_err();
        assert!(
            matches!(err2, DialFailure::ProxyAuth(_)),
            "expected DialFailure::ProxyAuth on invalid RFC 1929 auth version"
        );
        let _ = server2.join();
    }

    #[test]
    fn openai_billing_observer_caps_line_buffer_and_supports_cr_crlf_lf_framing() {
        // Standalone `\r` and split `\r`+`\n` framing capture usage cleanly.
        let mut obs = OpenAiBillingStreamObserver::default();
        obs.feed_bytes(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\r",
        );
        obs.feed_bytes(
            b"\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\rdata: [DONE]\r",
        );
        let verified = obs.finish("stop");
        assert!(
            verified.is_some(),
            "expected verified usage over CR/CRLF framing"
        );

        // Oversized line beyond MAX_SSE_EVENT_BYTES invalidates billing and clears buffer.
        let mut over = OpenAiBillingStreamObserver::default();
        let chunk = vec![b'a'; 64 * 1024];
        let mut total = 0usize;
        while total <= crate::stream::MAX_SSE_EVENT_BYTES + chunk.len() {
            over.feed_bytes(&chunk);
            total += chunk.len();
        }
        assert!(over.invalidated);
        assert!(over.line_buf.is_empty());
        assert!(over.finish("stop").is_none());
    }

    #[test]
    fn h2_keepalive_sends_ping_for_responsive_peer_and_evicts_stalled_peer() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            // 1. Responsive H2 server: responds to PING frames so the connection
            //    stays healthy across multiple keepalive intervals.
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let server_task = tokio::spawn(async move {
                let mut srv = h2::server::handshake(server_io).await.unwrap();
                let mut ping_pong = srv.ping_pong().unwrap();
                // Drive server connection so automatic PONGs are sent while open.
                let _ = tokio::time::timeout(Duration::from_millis(180), async {
                    let _ = srv.accept().await;
                    let _ = ping_pong.ping(h2::Ping::opaque()).await;
                })
                .await;
            });
            let (send_req, h2_conn) = h2::client::Builder::new()
                .handshake::<_, Bytes>(client_io)
                .await
                .unwrap();
            let conn_driver = tokio::spawn(drive_h2_connection_with_keepalive(
                h2_conn,
                Duration::from_millis(25),
                Duration::from_millis(120),
            ));
            tokio::time::sleep(Duration::from_millis(90)).await;
            assert!(
                !conn_driver.is_finished(),
                "responsive H2 peer must remain alive across multiple PING/PONG intervals"
            );
            drop(send_req);
            server_task.abort();
            let _ = tokio::time::timeout(Duration::from_millis(250), conn_driver).await;

            // 2. Stalled/half-open peer (stops reading/writing after H2 handshake):
            //    driver MUST terminate once pong_timeout expires so H2Pool evicts it.
            let (client_io2, server_io2) = tokio::io::duplex(64 * 1024);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
            let hung_server = tokio::spawn(async move {
                let srv = h2::server::handshake(server_io2).await.unwrap();
                let _ = ready_tx.send(());
                // Hold `srv` without polling it so client PING frames never get PONG.
                let _hold = srv;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            let (_send_req2, h2_conn2) = h2::client::Builder::new()
                .handshake::<_, Bytes>(client_io2)
                .await
                .unwrap();
            let _ = ready_rx.await;
            let started = Instant::now();
            drive_h2_connection_with_keepalive(
                h2_conn2,
                Duration::from_millis(20),
                Duration::from_millis(40),
            )
            .await;
            let elapsed = started.elapsed();
            assert!(
                elapsed >= Duration::from_millis(50) && elapsed < Duration::from_secs(2),
                "stalled H2 peer must terminate promptly after ping_interval + pong_timeout, took {elapsed:?}"
            );
            hung_server.abort();
        });
    }

    #[test]
    fn h2_pool_deduplicates_drop_reports_for_multiplexed_streams_on_same_conn() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        let pool = Arc::new(H2Pool::default());
        let key = KeepAliveKey {
            scheme: HttpScheme::Https,
            host: "chatgpt.com".into(),
            port: 443,
            proxy: None,
        };
        let cancel = CancelToken::new();
        let H2Acquire::ClaimedDial(dial_guard) = pool.acquire_or_claim_dial(&key, &cancel).unwrap()
        else {
            panic!("expected ClaimedDial");
        };
        let (send, _server_io) = rt.block_on(async {
            let (c, s) = tokio::io::duplex(4096);
            let _srv = tokio::spawn(async move { h2::server::handshake(s).await });
            let (send, _conn) = h2::client::Builder::new()
                .handshake::<_, Bytes>(c)
                .await
                .unwrap();
            (send, _srv)
        });
        let (_conn_id, first_flag) = dial_guard.finish_h2(send);
        let mut flags = vec![first_flag];
        for _ in 0..4 {
            match pool.acquire_or_claim_dial(&key, &cancel).unwrap() {
                H2Acquire::Ready { drop_reported, .. } => flags.push(drop_reported),
                _ => panic!("expected Ready pooled slot"),
            }
        }
        // All 5 multiplexed streams failing simultaneously on the same H2 conn
        // must emit at most ONE route-health report.
        let reported_count = flags
            .iter()
            .filter(|flag| !flag.swap(true, Ordering::AcqRel))
            .count();
        assert_eq!(reported_count, 1);
    }

    #[test]
    fn circuit_breaker_blocks_403_permission_and_dead_loopback_without_force_probing() {
        let now = Arc::new(AtomicU64::new(1_798_156_800_000));
        let now_clk = Arc::clone(&now);
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_clk.load(Ordering::Relaxed)),
        );
        let observed = Arc::new(Mutex::new(Vec::<(u64, String, String)>::new()));
        let obs_clone = Arc::clone(&observed);
        cb.set_failure_observer(Some(Arc::new(move |owner, target, verdict| {
            obs_clone.lock().unwrap().push((
                owner,
                target.provider_id.clone(),
                format!("{:?}", verdict.class),
            ));
        })));

        // 1. Sole endpoint returning HTTP 403 (`bailian_token_plan`):
        //    recorded immediately into `SupplyHealthAuthority` even with no
        //    siblings, and `select_available_for_owner` returns EMPTY (never
        //    force-dispatches another 403).
        let bailian = WireEndpointTarget {
            wire_model_id: "deepseek-v4.1-flash-1214".into(),
            base_url: "https://token-plan.cn-beijing.maas.aliyuncs.com/v1".into(),
            api_key: "sk-bailian".into(),
            protocol: Protocol::OpenAi,
            provider_id: "bailian_token_plan".into(),
            credential_id: "cred-bailian".into(),
            ..WireEndpointTarget::default()
        };
        let verdict = cb.record_supply_failure_for_owner(
            1,
            &bailian,
            "deepseek-v4.1-flash-1214",
            Some(403),
            Some("permission"),
            r#"{"error":{"code":"AccessDenied","message":"Model not permitted"}}"#,
            false,
        );
        assert_eq!(
            verdict.class,
            tofu_model_routing::resilience::FailureClass::PermissionOrRegion
        );
        assert_eq!(
            cb.state_for_target_for_owner(1, &bailian),
            CircuitState::Open
        );
        assert!(
            cb.select_available_for_owner(1, std::slice::from_ref(&bailian))
                .is_empty(),
            "403 PermissionOrRegion endpoint must NOT be force-probed when sole candidate"
        );
        assert!(cb.all_targets_hard_blocked_for_owner(1, std::slice::from_ref(&bailian)));
        let synth = build_all_unavailable_outcome(
            "deepseek-v4.1-flash-1214",
            std::slice::from_ref(&bailian),
            &cb,
            1,
            now.load(Ordering::Relaxed),
        )
        .expect("synthetic 403 outcome");
        assert!(
            matches!(synth, ProviderOutcome::HttpError { status: 403, .. }),
            "expected synthetic 403, got {synth:?}"
        );

        // 2. Dead loopback endpoint (`auto_vllm_8000`, keyless `http://127.0.0.1:8000/v1`):
        //    tripping TransportOrUpstream cools it down along the backoff ladder,
        //    notifies `failure_observer`, and hard-blocks force-dispatch while cooling.
        let vllm = WireEndpointTarget {
            wire_model_id: "qwen2.5-7b-instruct".into(),
            base_url: "http://127.0.0.1:8000/v1".into(),
            protocol: Protocol::OpenAi,
            provider_id: "auto_vllm_8000".into(),
            ..WireEndpointTarget::default()
        };
        assert!(is_loopback_base_url(&vllm.base_url));
        assert!(!is_loopback_base_url(&bailian.base_url));
        let vllm_verdict = cb.record_supply_failure_for_owner(
            1,
            &vllm,
            "qwen2.5-7b-instruct",
            None,
            Some("endpoint_unreachable"),
            "connection refused (os error 111)",
            false,
        );
        assert_eq!(
            vllm_verdict.class,
            tofu_model_routing::resilience::FailureClass::TransportOrUpstream
        );
        assert!(
            cb.select_available_for_owner(1, std::slice::from_ref(&vllm))
                .is_empty(),
            "dead loopback endpoint must NOT be force-probed while cooling down"
        );
        assert!(
            observed.lock().unwrap().iter().any(|(o, pid, cls)| *o == 1
                && pid == "auto_vllm_8000"
                && cls == "TransportOrUpstream"),
            "failure_observer must be notified for dead loopback auto_vllm_8000: {:?}",
            observed.lock().unwrap()
        );
        let synth_vllm = build_all_unavailable_outcome(
            "qwen2.5-7b-instruct",
            std::slice::from_ref(&vllm),
            &cb,
            1,
            now.load(Ordering::Relaxed),
        )
        .expect("synthetic 503 outcome for dead loopback");
        assert!(
            matches!(synth_vllm, ProviderOutcome::HttpError { status: 503, .. }),
            "expected synthetic 503, got {synth_vllm:?}"
        );

        // Once the backoff ladder expires, `state_for_target_for_owner` transitions
        // to `HalfOpen` so a restarted local vLLM recovers automatically.
        now.fetch_add(60_000, Ordering::Relaxed);
        assert_eq!(
            cb.state_for_target_for_owner(1, &vllm),
            CircuitState::HalfOpen
        );
        assert_eq!(
            cb.select_available_for_owner(1, std::slice::from_ref(&vllm))
                .len(),
            1
        );
    }
}
