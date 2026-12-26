//! Inline wire codec, multimodal, replay, and prompt-cache-key tests.

use super::*;

#[cfg(test)]
mod owned_image_wire_tests {
    use base64::engine::general_purpose::STANDARD;
    use tofu_contracts::image_attachments::ImageReference;

    use super::*;
    use crate::engine::types::{Message, MessageImage, Role};

    const PNG: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    fn image_request() -> ProviderRequest {
        let reference = ImageReference::from_projection(&json!({
            "kind":"image", "attachmentId":"owned-image",
            "imageDigest":"431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460",
        }))
        .unwrap();
        let mut message = Message::text(Role::User, "Look at this image");
        message.images.push(MessageImage::verified(
            reference,
            "image/png",
            STANDARD.decode(PNG).unwrap(),
        ));
        ProviderRequest::new("fixture-model".into(), vec![message], 1, true)
    }

    #[test]
    fn owned_image_wire_projects_the_verified_bytes_for_each_protocol() {
        let request = image_request();
        let uri = format!("data:image/png;base64,{PNG}");
        let expected = [
            (
                Protocol::OpenAi,
                "/messages/0/content",
                json!([
                    {"type":"text","text":"Look at this image"},
                    {"type":"image_url","image_url":{"url":uri}},
                ]),
            ),
            (
                Protocol::Anthropic,
                "/messages/0/content",
                json!([
                    {"type":"text","text":"Look at this image"},
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":PNG}},
                ]),
            ),
            (
                Protocol::Responses,
                "/input/0/content",
                json!([
                    {"type":"input_text","text":"Look at this image"},
                    {"type":"input_image","image_url":uri},
                ]),
            ),
            (
                Protocol::Gemini,
                "/contents/0/parts",
                json!([
                    {"text":"Look at this image"},
                    {"inlineData":{"mimeType":"image/png","data":PNG}},
                ]),
            ),
        ];
        for (protocol, pointer, expected) in expected {
            let options = RequestOptions {
                protocol,
                route: RouteSpec::plain("http://127.0.0.1:1/v1", "local-key"),
                max_tokens: 64,
                temperature: None,
                tools: None,
                reasoning: None,
            };
            let prepared = prepare(&request, &options)
                .unwrap_or_else(|error| panic!("{protocol:?}: {error:?}"));
            let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
            assert_eq!(payload.pointer(pointer), Some(&expected), "{protocol:?}");
        }
    }

    #[test]
    fn owned_image_wire_refuses_unresolved_and_raw_inputs() {
        let mut request = image_request();
        let image = &mut std::sync::Arc::make_mut(&mut request.messages[0]).images[0];
        *image = MessageImage::Reference(image.reference().clone());
        for (protocol, name) in [
            (Protocol::OpenAi, "openai"),
            (Protocol::Anthropic, "anthropic"),
            (Protocol::Responses, "responses"),
            (Protocol::Gemini, "gemini"),
        ] {
            let options = RequestOptions {
                protocol,
                route: RouteSpec::plain("http://127.0.0.1:1/v1", "local-key"),
                max_tokens: 64,
                temperature: None,
                tools: None,
                reasoning: None,
            };
            let Err(error) = prepare(&request, &options) else {
                panic!("{protocol:?} accepted an unresolved image");
            };
            assert!(
                error
                    .to_string()
                    .contains("not resolved under the current owner"),
                "{error}"
            );
            let raw = json!({
                "protocol": name, "model": "fixture-model",
                "messages": [{"role":"user","content":[
                    {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{PNG}")}}
                ]}],
                "base_url":"http://127.0.0.1:1/v1","api_key":"local-key",
            });
            let raw_err = wire::prepare_request_json(&raw).unwrap_err();
            assert!(
                raw_err.to_string().contains("image") || raw_err.to_string().contains("media"),
                "{protocol:?}: unexpected wire image refusal: {raw_err}"
            );
        }
    }
}

#[cfg(test)]
mod owned_video_wire_tests {
    use base64::engine::general_purpose::STANDARD;
    use tofu_contracts::video_attachments::VideoReference;

    use super::*;
    use crate::engine::types::{Message, MessageVideo, Role};

    #[test]
    fn owned_video_wire_sends_only_verified_bytes_and_checkpoints_only_the_reference() {
        let reference = VideoReference::from_projection(&json!({
            "kind":"video", "attachmentId":"owned-video",
            "videoDigest":"431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460",
        }))
        .unwrap();
        let video = b"\0\0\0\x18ftypisom";
        let mut message = Message::text(Role::User, "Describe this video");
        message.videos.push(MessageVideo::verified(
            reference.clone(),
            "video/mp4".into(),
            video.to_vec(),
        ));
        let archive = crate::engine::checkpoint::message_json(&message);
        assert_eq!(
            archive["_ownedVideoRefs"],
            json!([reference.checkpoint_entry()])
        );
        assert!(!archive.to_string().contains(&STANDARD.encode(video)));
        let restored =
            crate::engine::recovery::parse_checkpoint_messages(&json!([archive])).unwrap();
        assert_eq!(restored[0].videos, vec![MessageVideo::Reference(reference)]);

        let mut request = ProviderRequest::new("fixture-model".into(), vec![message], 1, true);
        let mut options = RequestOptions {
            protocol: Protocol::Gemini,
            route: RouteSpec::plain("http://127.0.0.1:1/v1", "local-key"),
            max_tokens: 64,
            temperature: None,
            tools: None,
            reasoning: None,
        };
        let prepared = prepare(&request, &options).unwrap();
        let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
        assert_eq!(
            payload["contents"][0]["parts"],
            json!([
                {"text":"Describe this video"},
                {"inlineData":{"mimeType":"video/mp4","data":STANDARD.encode(video)}},
            ])
        );
        options.protocol = Protocol::OpenAi;
        let wrong_proto_err = prepare(&request, &options)
            .err()
            .expect("non-Gemini protocol must refuse video attachment");
        assert!(
            wrong_proto_err.to_string().contains("video")
                || wrong_proto_err.to_string().contains("Gemini"),
            "unexpected non-Gemini video refusal: {wrong_proto_err}"
        );
        request.messages = restored.into_iter().map(std::sync::Arc::new).collect();
        options.protocol = Protocol::Gemini;
        let unresolved_err = prepare(&request, &options)
            .err()
            .expect("unresolved video reference must be refused");
        assert!(
            unresolved_err.to_string().contains("video")
                || unresolved_err.to_string().contains("resolved")
                || unresolved_err.to_string().contains("owner"),
            "unexpected unresolved video ref refusal: {unresolved_err}"
        );
    }
}

#[cfg(test)]
#[test]
fn persistent_replays_clock_deadline_and_encrypted_items_in_order_only_on_same_account() {
    use crate::engine::types::Role;
    let profile = json!({"features":{"responses_persistent_reasoning":"supported"},
        "reasoning":{"support":"supported","wire_format":"reasoning_effort","default_effort":"medium","supported_efforts":["medium","max"]}});
    let mut route = RouteSpec::plain("https://api.openai.com/v1", "fixture");
    route.inference_profile = Some(&profile);
    let config = json!({"thinkingDepth":"persistent","thinkingEnabled":true});
    let reasoning =
        crate::engine::tools::surface::resolve_reasoning_config(config.as_object().unwrap());
    let tools =
        [json!({"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}})];
    let mut options = RequestOptions {
        protocol: Protocol::Responses,
        route,
        max_tokens: 512,
        temperature: None,
        tools: Some(&tools),
        reasoning: reasoning.as_ref(),
    };
    let model = "gpt-6.3-astra";
    let mut messages = vec![Message::text(Role::User, "check")];
    let extras = json!({"_tofuResponsesAccountHint":"responses:one"});
    let first = prepare_with_extras(
        &ProviderRequest::new(model.into(), messages.clone(), 1, true),
        &options,
        extras.as_object(),
    )
    .unwrap();
    let call = json!({"id":"fc_1","type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"});
    let output = json!([
        {"type":"reasoning_deadline","deadline":"2026-12-08T14:00:00Z","reason":"activated"},
        {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"},
        {"type":"current_time_reminder","current_time":"2026-12-07T14:20:00Z"},
        {"type":"clock_call","call_id":"clock_1"}, {"type":"clock_call_output","call_id":"clock_1","output":"14:20"},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Checking"}],"phase":"commentary"},
        call
    ]);
    let events = [
        json!({"type":"response.output_item.added","output_index":6,"item":call}),
        json!({"type":"response.output_item.done","output_index":6,"item":call}),
        json!({"type":"response.completed","response":{"status":"completed","output":output}}),
    ];
    let body = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>()
        .into_bytes();
    let report = decode(
        &first,
        TransportResponse {
            status: Some(200),
            body,
            failure: None,
        },
        "trace",
    );
    let ProviderOutcome::Completed {
        text,
        tool_calls,
        reasoning_blocks,
        ..
    } = report.outcome
    else {
        panic!("{:?}", report.outcome)
    };
    assert_eq!(tool_calls.len(), 1);
    let mut assistant = Message::text(Role::Assistant, text);
    assistant.tool_calls = tool_calls;
    assistant.reasoning_blocks = reasoning_blocks;
    messages.push(assistant);
    messages.push(Message::tool_result("call_1", "result"));
    let second = ProviderRequest::new(model.into(), messages, 2, true);
    let next = prepare_with_extras(&second, &options, extras.as_object()).unwrap();
    let payload: Value = serde_json::from_slice(&next.sealed.payload).unwrap();
    assert_eq!(
        payload["reasoning"]["experimental"]["persistent"]["deadline"],
        "24h"
    );
    assert_eq!(payload["tools"][1], json!({"type":"clock"}));
    let input = payload["input"].as_array().unwrap();
    assert_eq!(&input[1..input.len() - 1], output.as_array().unwrap());
    assert_eq!(input.last().unwrap()["type"], "function_call_output");
    let foreign = json!({"_tofuResponsesAccountHint":"responses:two"});
    assert!(prepare_with_extras(&second, &options, foreign.as_object()).is_err());
    let fixed = json!({"thinking_depth":"max"});
    options.reasoning = Some(&fixed);
    let normal = prepare_with_extras(&second, &options, extras.as_object()).unwrap();
    assert!(!String::from_utf8(normal.sealed.payload)
        .unwrap()
        .contains("reasoning_deadline"));
}

#[cfg(test)]
mod prompt_cache_key_tests {
    use super::*;
    use crate::engine::types::{Message, Role};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn make_provider<T: StreamingTransportPort>(
        transport: T,
        base_url: &str,
        protocol: Protocol,
        lineage: &str,
        wire_model_id: &str,
        profile: Option<Value>,
    ) -> ResilientStreamingProvider<T> {
        let target = WireEndpointTarget {
            protocol,
            base_url: base_url.into(),
            api_key: "sk-test".into(),
            wire_model_id: wire_model_id.into(),
            max_tokens: 1024,
            inference_profile: profile,
            ..WireEndpointTarget::default()
        };
        let mut routes = HashMap::new();
        routes.insert(wire_model_id.into(), vec![target]);
        ResilientStreamingProvider {
            transport,
            routes,
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: lineage.into(),
            working_dir: String::new(),
            trace_id: "test-prompt-cache-key".into(),
            sleep_fn: None,
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
            retry: RetryBackoffConfig::default(),
        }
    }

    type HttpProvider = ResilientStreamingProvider<Arc<HttpStreamingTransport>>;

    fn make_http_provider(
        base_url: &str,
        protocol: Protocol,
        lineage: &str,
        wire_model_id: &str,
        profile: Option<Value>,
    ) -> HttpProvider {
        make_provider(
            Arc::new(HttpStreamingTransport::new().unwrap()),
            base_url,
            protocol,
            lineage,
            wire_model_id,
            profile,
        )
    }

    fn prepared_prompt_cache_key<T: StreamingTransportPort>(
        provider: &ResilientStreamingProvider<T>,
        wire_model_id: &str,
    ) -> Option<String> {
        let req = ProviderRequest::new(
            wire_model_id.into(),
            vec![Message::text(Role::User, "hello")],
            1,
            false,
        );
        let target = &provider.routes[wire_model_id][0];
        let prep = provider
            .prepare_for_target(
                &req, target, None, None, true, false, false, false, false, false,
            )
            .unwrap();
        let body: Value = serde_json::from_slice(&prep.sealed.payload).unwrap();
        body.get("prompt_cache_key")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    #[test]
    fn official_openai_endpoint_gets_prompt_cache_key_stably() {
        let p1 = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4",
            None,
        );
        let k1 = prepared_prompt_cache_key(&p1, "gpt-5.4").expect("official endpoint injects");
        assert!(k1.starts_with("tofu:"));
        let p2 = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4",
            None,
        );
        assert_eq!(k1, prepared_prompt_cache_key(&p2, "gpt-5.4").unwrap());

        let other_lineage = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-b",
            "gpt-5.4",
            None,
        );
        assert_ne!(
            k1,
            prepared_prompt_cache_key(&other_lineage, "gpt-5.4").unwrap()
        );

        let other_model = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4-mini",
            None,
        );
        assert_ne!(
            k1,
            prepared_prompt_cache_key(&other_model, "gpt-5.4-mini").unwrap()
        );

        let codex = make_http_provider(
            "https://chatgpt.com/backend-api/codex",
            Protocol::Responses,
            "conv-a",
            "gpt-5.4",
            None,
        );
        assert!(
            prepared_prompt_cache_key(&codex, "gpt-5.4").is_some(),
            "official Codex endpoint keeps default injection"
        );
        let responses = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::Responses,
            "conv-a",
            "gpt-5.4",
            None,
        );
        assert!(
            prepared_prompt_cache_key(&responses, "gpt-5.4").is_some(),
            "official Responses endpoint keeps default injection"
        );
    }

    #[test]
    fn official_host_suffix_accepts_subdomains_and_ignores_scheme() {
        for (base_url, protocol, model) in [
            ("http://api.openai.com/v1", Protocol::OpenAi, "gpt-5.4"),
            ("https://API.OPENAI.COM/v1", Protocol::OpenAi, "gpt-5.4"),
            ("https://billing.openai.com/v1", Protocol::OpenAi, "gpt-5.4"),
            (
                "https://sub.chatgpt.com/backend-api/codex",
                Protocol::Responses,
                "gpt-5.4",
            ),
        ] {
            let provider = make_http_provider(base_url, protocol, "conv-a", model, None);
            assert!(
                prepared_prompt_cache_key(&provider, model).is_some(),
                "{base_url} ({protocol:?}) matches the documented host-suffix check"
            );
        }
        for base_url in [
            "https://api.openai.com.evil.example/v1",
            "https://notopenai.com/v1",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "",
        ] {
            let provider =
                make_http_provider(base_url, Protocol::OpenAi, "conv-a", "gpt-5.4", None);
            assert_eq!(
                prepared_prompt_cache_key(&provider, "gpt-5.4"),
                None,
                "{base_url:?} is not an official OpenAI/Codex host suffix"
            );
        }
    }

    #[test]
    fn compat_endpoints_default_to_no_prompt_cache_key() {
        for (base_url, protocol) in [
            (
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                Protocol::OpenAi,
            ),
            ("https://api.deepseek.com/v1", Protocol::OpenAi),
            (
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                Protocol::Responses,
            ),
            ("https://api.nvidia.com/v1", Protocol::OpenAi),
        ] {
            let p = make_http_provider(base_url, protocol, "conv-a", "deepseek-v3", None);
            assert_eq!(
                prepared_prompt_cache_key(&p, "deepseek-v3"),
                None,
                "{base_url} ({protocol:?}) must not receive prompt_cache_key by default"
            );
        }
    }

    #[test]
    fn explicit_feature_declaration_controls_prompt_cache_key() {
        let supported = make_http_provider(
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Protocol::OpenAi,
            "conv-a",
            "deepseek-v3",
            Some(json!({"features": {"prompt_cache_key": "supported"}})),
        );
        let key = prepared_prompt_cache_key(&supported, "deepseek-v3")
            .expect("explicit supported declaration enables prompt_cache_key");
        assert!(key.starts_with("tofu:"));

        let unsupported = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4",
            Some(json!({"features": {"prompt_cache_key": "unsupported"}})),
        );
        assert_eq!(
            prepared_prompt_cache_key(&unsupported, "gpt-5.4"),
            None,
            "explicit unsupported opts out even on an official endpoint"
        );

        let unknown = make_http_provider(
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Protocol::OpenAi,
            "conv-a",
            "deepseek-v3",
            Some(json!({"features": {"prompt_cache_key": "unknown"}})),
        );
        assert_eq!(
            prepared_prompt_cache_key(&unknown, "deepseek-v3"),
            None,
            "unknown must not count as enabled"
        );

        let unknown_official = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4",
            Some(json!({"features": {"prompt_cache_key": "unknown"}})),
        );
        assert_eq!(
            prepared_prompt_cache_key(&unknown_official, "gpt-5.4"),
            None,
            "explicit unknown must not count as enabled even on an official endpoint"
        );

        let undeclared = make_http_provider(
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Protocol::OpenAi,
            "conv-a",
            "deepseek-v3",
            Some(json!({"features": {"stream_include_usage": "supported"}})),
        );
        assert_eq!(
            prepared_prompt_cache_key(&undeclared, "deepseek-v3"),
            None,
            "a profile without prompt_cache_key declaration must not inject on a compat endpoint"
        );
    }

    #[test]
    fn prompt_cache_key_400_self_heals_once_without_prompt_cache_key() {
        struct HealTransport {
            bodies: Arc<Mutex<Vec<Value>>>,
        }
        impl StreamingTransportPort for HealTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                let body: Value = serde_json::from_slice(&request.payload).unwrap();
                self.bodies.lock().unwrap().push(body.clone());
                if body.get("prompt_cache_key").is_some() {
                    let err = r#"{"error":{"message":"Unrecognized request argument supplied: prompt_cache_key","type":"invalid_request_error"}}"#;
                    return Ok(StreamingHttpBody {
                        status: 400,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(err.as_bytes().to_vec())),
                    });
                }
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                })
            }
        }

        let bodies = Arc::new(Mutex::new(Vec::new()));
        let provider = make_provider(
            HealTransport {
                bodies: Arc::clone(&bodies),
            },
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Protocol::OpenAi,
            "conv-a",
            "deepseek-v3",
            Some(json!({"features": {"prompt_cache_key": "supported"}})),
        );
        let req = ProviderRequest::new(
            "deepseek-v3".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let cancel = CancelToken::new();
        let gemini_cache = GeminiExplicitCacheRegistry::for_test();
        let (outcome, attempts) = provider.stream_with_policy(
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
            matches!(outcome, ProviderOutcome::Completed { ref text, .. } if text == "ok"),
            "unexpected outcome: {outcome:?}"
        );
        assert_eq!(attempts, 1, "self-heal stays within one provider attempt");
        let captured = bodies.lock().unwrap();
        assert_eq!(captured.len(), 2, "exactly one self-heal wire retry");
        assert!(
            captured[0].get("prompt_cache_key").is_some(),
            "first attempt must carry prompt_cache_key"
        );
        assert!(
            captured[1].get("prompt_cache_key").is_none(),
            "self-heal retry must omit prompt_cache_key"
        );
    }

    #[test]
    fn provider_templates_default_injection_matches_the_58_template_bundle() {
        let bundle: Value = serde_json::from_str(include_str!(
            "../../../../tofu-front-rs/host/src/routes/provider_templates_static.json"
        ))
        .unwrap();
        let items = bundle["items"].as_array().expect("items array");
        assert_eq!(
            items.len(),
            58,
            "source: packages/tofu-front-rs/host/src/routes/provider_templates_static.json"
        );
        let without_protocol = items
            .iter()
            .filter(|item| item.get("protocol").and_then(Value::as_str).is_none())
            .count();
        assert_eq!(without_protocol, 56, "56 templates omit explicit protocol");
        let explicit_protocols: Vec<&str> = items
            .iter()
            .filter_map(|item| item.get("protocol").and_then(Value::as_str))
            .collect();
        assert_eq!(explicit_protocols.len(), 2);
        assert!(explicit_protocols.contains(&"anthropic"));
        assert!(explicit_protocols.contains(&"responses"));

        let transport = Arc::new(HttpStreamingTransport::new().unwrap());
        let mut injected = Vec::new();
        let mut not_injected = 0usize;
        for item in items {
            let key = item["key"].as_str().unwrap();
            let base_url = item["base_url"].as_str().unwrap_or_default();
            let protocol = match item
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("openai")
            {
                "openai" => Protocol::OpenAi,
                "responses" => Protocol::Responses,
                "anthropic" => Protocol::Anthropic,
                other => panic!("unmapped template protocol {other} for {key}"),
            };
            let provider = make_provider(
                Arc::clone(&transport),
                base_url,
                protocol,
                "conv-a",
                "probe-model",
                None,
            );
            if prepared_prompt_cache_key(&provider, "probe-model").is_some() {
                injected.push(key.to_owned());
            } else {
                not_injected += 1;
            }
        }
        assert_eq!(
            injected,
            vec!["openai".to_owned()],
            "only the openai template targets an official host"
        );
        assert_eq!(not_injected, 57, "58 templates: 1 injects, 57 do not");
    }

    #[test]
    fn unrelated_400_does_not_retry_or_strip_prompt_cache_key() {
        struct Unrelated400Transport {
            bodies: Arc<Mutex<Vec<Value>>>,
        }
        impl StreamingTransportPort for Unrelated400Transport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                let body: Value = serde_json::from_slice(&request.payload).unwrap();
                self.bodies.lock().unwrap().push(body);
                let err =
                    r#"{"error":{"message":"Invalid model id","type":"invalid_request_error"}}"#;
                Ok(StreamingHttpBody {
                    status: 400,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(err.as_bytes().to_vec())),
                })
            }
        }

        let bodies = Arc::new(Mutex::new(Vec::new()));
        let provider = make_provider(
            Unrelated400Transport {
                bodies: Arc::clone(&bodies),
            },
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4",
            None,
        );
        let req = ProviderRequest::new(
            "gpt-5.4".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let cancel = CancelToken::new();
        let gemini_cache = GeminiExplicitCacheRegistry::for_test();
        let (outcome, attempts) = provider.stream_with_policy(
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
            matches!(outcome, ProviderOutcome::HttpError { status: 400, .. }),
            "unexpected outcome: {outcome:?}"
        );
        assert_eq!(attempts, 1);
        let captured = bodies.lock().unwrap();
        assert_eq!(
            captured.len(),
            1,
            "unrelated HTTP 400 must not trigger the prompt_cache_key self-heal"
        );
        assert!(
            captured[0].get("prompt_cache_key").is_some(),
            "unrelated 400 must not strip prompt_cache_key"
        );
    }
}

#[cfg(test)]
mod w2d_regressions {
    use super::*;
    use crate::engine::oauth::{
        OAuthHttpResponse, OAuthProviderKind, OAuthRefreshTransport, OAuthSecretStore,
        OAuthTokenManager,
    };
    use crate::engine::provider_routing::{
        open_secret, seal_secret, OAuthRouteContext, RouteResolveError, SecretKeySource,
    };
    use crate::engine::types::Role;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TEST_FERNET_KEY: &[u8] = b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    fn make_target(provider: &str, cred: &str, acct: &str, model: &str) -> WireEndpointTarget {
        WireEndpointTarget {
            wire_model_id: model.to_owned(),
            base_url: "https://api.example.test/v1".to_owned(),
            api_key: format!("sk-{cred}-{acct}"),
            protocol: Protocol::OpenAi,
            extra_headers: Vec::new(),
            inference_profile: None,
            max_tokens: 4096,
            provider_id: provider.to_owned(),
            subscription_provider: provider.to_owned(),
            credential_id: cred.to_owned(),
            key_tail: String::new(),
            account_id: acct.to_owned(),
            account_label: acct.to_owned(),
            oauth_context: None,
        }
    }

    #[test]
    fn circuit_breaker_authority_unification_reads_writes_and_strict_total_sort() {
        let now_ms = Arc::new(AtomicU64::new(1_000_000));
        let clock = Arc::clone(&now_ms);
        let cb = ProviderCircuitBreaker::with_clock(
            2,
            Duration::from_secs(30),
            Arc::new(move || clock.load(Ordering::SeqCst)),
        );
        let observed_quotas: Arc<Mutex<Vec<(u64, String, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let obs_clone = Arc::clone(&observed_quotas);
        cb.set_quota_observer(Some(Arc::new(move |owner, target, reset_ms, _detail| {
            obs_clone
                .lock()
                .unwrap()
                .push((owner, target.credential_scope_key(), reset_ms));
        })));

        // 1. Authority-only block is visible via target_open_until_for_owner & all-open fallback.
        let t_a = make_target("codex", "cred-a", "acct-a", "gpt-5.4");
        let t_b = make_target("codex", "cred-b", "acct-b", "gpt-5.4");
        let t_b_sib = make_target("codex", "cred-b", "acct-b", "gpt-5.4-mini");
        cb.authority().record_verdict(
            "",
            7,
            &tofu_model_routing::resilience::FailureVerdict {
                class: tofu_model_routing::resilience::FailureClass::RateLimitBurst,
                scope: t_a.to_route_identity("gpt-5.4", 0).deployment_scope(),
                horizon: tofu_model_routing::resilience::OutageHorizon::KnownResetAt {
                    reset_at_ms: 1_120_000,
                    is_quota_window: false,
                },
                persist_durable: false,
                upstream_code: Some("rate_limit_exceeded".into()),
                reset_at_ms: Some(1_120_000),
                quota_snapshot: None,
                detail: "burst".into(),
            },
            tofu_model_routing::resilience::ObservationSource::LiveHttp,
            1_000_000,
        );
        let open_a = cb
            .target_open_until_for_owner(7, &t_a)
            .expect("authority-only rate limit must surface in target_open_until_for_owner");
        assert_eq!(open_a.0, 1_120_000);

        // 2. record_target_rate_limit_for_owner propagates to deployment_scope in authority
        //    without poisoning sibling model on the same credential.
        cb.record_target_rate_limit_for_owner(
            7,
            &t_b,
            "gpt-5.4",
            Some(1_060_000),
            None,
            "429 burst",
        );
        assert_eq!(cb.state_for_target_for_owner(7, &t_b), CircuitState::Open);
        assert_eq!(
            cb.state_for_target_for_owner(7, &t_b_sib),
            CircuitState::Closed,
            "deployment-scoped 429 burst must not poison sibling models on same credential"
        );
        // All-open fallback picks earlier authority reset (t_b @ 1_060_000 < t_a @ 1_120_000).
        let targets = vec![t_a.clone(), t_b.clone()];
        let picked = cb.select_available_for_lineage_for_owner(7, &targets, "");
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].endpoint_key(), t_b.endpoint_key());

        // 3. Proactive 100% quota exhaustion propagates to cred_key + quota_observer + authority.
        let t_c = make_target("codex", "cred-c", "acct-c", "gpt-5.4");
        let t_c_sib = make_target("codex", "cred-c", "acct-c", "gpt-5.4-mini");
        let meta = UpstreamResponseMeta {
            retry_after_at_ms: None,
            quota: Some(UpstreamQuotaSnapshot {
                primary: Some(UpstreamQuotaWindow {
                    window_minutes: Some(300),
                    used_percent: 100.0,
                    reset_at_ms: Some(4_600_000),
                }),
                secondary: None,
                max_used_percent: Some(100.0),
                exhausted_reset_at_ms: Some(4_600_000),
                has_credits_override: false,
            }),
            codex_turn_state: None,
        };
        cb.record_target_success_with_telemetry_for_owner(7, &t_c, "lin", "lin|m", false, &meta);
        assert_eq!(
            cb.state_for_target_for_owner(7, &t_c_sib),
            CircuitState::Open,
            "100% subscription quota must propagate to credential_scope_key for sibling models"
        );
        assert!(
            observed_quotas
                .lock()
                .unwrap()
                .iter()
                .any(|(owner, scope, reset)| *owner == 7
                    && scope == &t_c.credential_scope_key()
                    && *reset == 4_600_000),
            "quota_observer must be notified on proactive 100% exhaustion"
        );

        // 4. record_target_transient_failure_for_owner propagates tripped Open to authority.
        let t_d = make_target("openai", "cred-d", "", "gpt-5.4");
        assert_eq!(
            cb.record_target_transient_failure_for_owner(
                7,
                &t_d,
                "gpt-5.4",
                Some(503),
                Some("upstream_transient"),
                "503 unavailable",
            ),
            CircuitState::Closed
        );
        assert_eq!(
            cb.record_target_transient_failure_for_owner(
                7,
                &t_d,
                "gpt-5.4",
                Some(503),
                Some("upstream_transient"),
                "503 unavailable",
            ),
            CircuitState::Open
        );
        assert!(cb.target_open_until_for_owner(7, &t_d).is_some());

        // 5. Strict total ordering sort comparator never panics on NaN / None / mixed values.
        let sort_targets: Vec<WireEndpointTarget> = (0..6)
            .map(|i| make_target("codex", &format!("sc-{i}"), &format!("sa-{i}"), "gpt-5.4"))
            .collect();
        let percents = [
            Some(90.0),
            None,
            Some(f64::NAN),
            Some(10.0),
            Some(f64::INFINITY),
            Some(50.0),
        ];
        for (t, pct) in sort_targets.iter().zip(percents) {
            let m = UpstreamResponseMeta {
                retry_after_at_ms: None,
                quota: pct.map(|p| UpstreamQuotaSnapshot {
                    max_used_percent: Some(p),
                    ..UpstreamQuotaSnapshot::default()
                }),
                codex_turn_state: None,
            };
            cb.record_target_success_with_telemetry_for_owner(9, t, "", "", false, &m);
        }
        let ordered = cb.select_available_for_lineage_for_owner(9, &sort_targets, "");
        assert_eq!(ordered.len(), 6);
        assert_eq!(ordered.last().unwrap().account_id, "sa-0");
    }

    #[test]
    fn resilient_provider_pass1_filters_skipped_before_select_and_oauth_failover() {
        // Part A: Target 0 returns 403 (skipped), Target 1 returns 429 on Pass 0 and 200 on Pass 1.
        // Filtering skipped_endpoint_keys BEFORE select_available ensures Pass 1 still retries Target 1.
        struct Pass1Transport {
            calls: Arc<Mutex<Vec<String>>>,
        }
        impl StreamingTransportPort for Pass1Transport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                let auth = request
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                let mut calls = self.calls.lock().unwrap();
                calls.push(auth.clone());
                let count_t1 = calls.iter().filter(|a| a.contains("sk-t1")).count();
                drop(calls);
                if auth.contains("sk-t0") {
                    return Ok(StreamingHttpBody {
                        status: 403,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(
                            br#"{"error":{"message":"forbidden"}}"#.to_vec(),
                        )),
                    });
                }
                if count_t1 == 1 {
                    return Ok(StreamingHttpBody {
                        status: 429,
                        retry_after_secs: Some(1),
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(
                            br#"{"error":{"message":"slow down"}}"#.to_vec(),
                        )),
                    });
                }
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                })
            }
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let t0 = make_target("p0", "t0", "", "gpt-5.4");
        let t1 = make_target("p1", "t1", "", "gpt-5.4");
        let mut routes = HashMap::new();
        routes.insert("gpt-5.4".to_owned(), vec![t0, t1]);
        let cb = ProviderCircuitBreaker::new(1, Duration::from_secs(60));
        let provider = ResilientStreamingProvider {
            routes,
            transport: Pass1Transport {
                calls: Arc::clone(&calls),
            },
            retry: RetryBackoffConfig {
                max_retries_per_endpoint: 1,
                max_total_attempts: 4,
                ..RetryBackoffConfig::default()
            },
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-pass1".into(),
            sleep_fn: Some(Arc::new(|_, _| true)),
            circuit_breaker: Some(cb),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 7,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest::new(
            "gpt-5.4".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let (outcome, _) = provider.stream_with_stats(&req, &mut |_| {}, &CancelToken::new());
        assert!(
            matches!(outcome, ProviderOutcome::Completed { ref text, .. } if text == "recovered"),
            "Pass 1 must retry open Target 1 after Target 0 was skipped: {outcome:?}"
        );
        let seen = calls.lock().unwrap();
        assert_eq!(seen.iter().filter(|a| a.contains("sk-t0")).count(), 1);
        assert_eq!(seen.iter().filter(|a| a.contains("sk-t1")).count(), 2);

        // Part B: OAuth refresh transient error (500) fails over to healthy sibling, and
        // CredentialRevoked adds endpoint to skipped_endpoint_keys (never retried on Pass 1).
        struct MemOAuthStore(Mutex<HashMap<String, String>>);
        impl OAuthSecretStore for MemOAuthStore {
            fn read_ciphertext(
                &self,
                _owner: u64,
                _tenant: &str,
                secret_ref: &str,
            ) -> Result<Option<String>, RouteResolveError> {
                Ok(self.0.lock().unwrap().get(secret_ref).cloned())
            }
            fn write_ciphertext(
                &self,
                _owner: u64,
                _tenant: &str,
                secret_ref: &str,
                ct: &str,
            ) -> Result<(), RouteResolveError> {
                self.0
                    .lock()
                    .unwrap()
                    .insert(secret_ref.to_owned(), ct.to_owned());
                Ok(())
            }
        }
        struct FailingRefreshTransport(u16, &'static str);
        impl OAuthRefreshTransport for FailingRefreshTransport {
            fn post_refresh(
                &self,
                _: &str,
                _: &str,
                _: &[u8],
                _: &[(String, String)],
            ) -> Result<OAuthHttpResponse, String> {
                Ok(OAuthHttpResponse {
                    status: self.0,
                    body: self.1.to_owned(),
                })
            }
        }
        struct OAuthFailoverTransport(Arc<Mutex<Vec<String>>>);
        impl StreamingTransportPort for OAuthFailoverTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                let auth = request
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                self.0.lock().unwrap().push(auth.clone());
                if auth.contains("tok-bad") {
                    return Ok(StreamingHttpBody {
                        status: 401,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(
                            br#"{"error":{"message":"unauthorized"}}"#.to_vec(),
                        )),
                    });
                }
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"sibling-ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                })
            }
        }

        for (refresh_status, refresh_body) in [
            (503u16, r#"{"error":"temporarily_unavailable"}"#),
            (401u16, r#"{"error":"invalid_grant"}"#),
        ] {
            let store = Arc::new(MemOAuthStore(Mutex::new(HashMap::new())));
            let ct = seal_secret(
                &json!({"provider":"codex","access_token":"tok-bad","refresh_token":"rt-1","expire":2_000_000_000.0}).to_string(),
                7,
                "sec-bad",
                TEST_FERNET_KEY,
                [1u8; 16],
                1_800_000_000,
            )
            .unwrap();
            store.0.lock().unwrap().insert("sec-bad".into(), ct);
            let mgr = OAuthTokenManager::with_clock(
                store,
                Arc::new(FailingRefreshTransport(refresh_status, refresh_body)),
                SecretKeySource::Explicit(TEST_FERNET_KEY.to_vec()),
                Arc::new(|| 1_800_000_000.0),
            );
            let mut ep_bad = make_target("oauth_codex", "c1", "a1", "gpt-5.4");
            ep_bad.api_key = "tok-bad".into();
            ep_bad.oauth_context = Some(OAuthRouteContext {
                owner_user_id: 7,
                tenant_id: String::new(),
                secret_reference: "sec-bad".into(),
                provider_kind: OAuthProviderKind::Codex,
            });
            let mut ep_good = make_target("oauth_codex", "c1", "a2", "gpt-5.4");
            ep_good.api_key = "tok-good".into();
            let mut r = HashMap::new();
            r.insert("gpt-5.4".to_owned(), vec![ep_bad, ep_good]);
            let seen = Arc::new(Mutex::new(Vec::new()));
            let p = ResilientStreamingProvider {
                routes: r,
                transport: OAuthFailoverTransport(Arc::clone(&seen)),
                retry: RetryBackoffConfig::default(),
                temperature: None,
                tools: None,
                reasoning: None,
                lineage: String::new(),
                working_dir: String::new(),
                trace_id: "t-oauth".into(),
                sleep_fn: Some(Arc::new(|_, _| true)),
                circuit_breaker: Some(ProviderCircuitBreaker::new(1, Duration::from_secs(60))),
                wire_extras: None,
                oauth_manager: Some(mgr),
                owner_user_id: 7,
                lazy_fallback_routes: None,
            };
            let (out, _) = p.stream_with_stats(&req, &mut |_| {}, &CancelToken::new());
            assert!(
                matches!(out, ProviderOutcome::Completed { ref text, .. } if text == "sibling-ok"),
                "refresh_status={refresh_status} must fail over to healthy sibling: {out:?}"
            );
        }
    }

    #[test]
    fn gemini_explicit_cache_partitioning_403_evict_and_deterministic_4xx_negative_cache() {
        let reg = GeminiExplicitCacheRegistry::for_test();
        let now = SystemTime::now();
        let mut t1 = make_target("google", "cred-1", "", "gemini-2.5-pro");
        t1.protocol = Protocol::Gemini;
        t1.base_url = "https://mock-gemini.local/v1beta".into();
        let mut t2 = t1.clone();
        t2.credential_id = "cred-2".into();
        let k_owner1_c1 = GeminiCachePartitionKey::for_target(1, &t1, "sha-abc".into());
        let k_owner2_c1 = GeminiCachePartitionKey::for_target(2, &t1, "sha-abc".into());
        let k_owner1_c2 = GeminiCachePartitionKey::for_target(1, &t2, "sha-abc".into());
        reg.insert_partitioned(
            k_owner1_c1.clone(),
            "cachedContents/owner1-c1".into(),
            now + Duration::from_secs(3600),
        );
        assert_eq!(
            reg.get_live_partitioned(&k_owner1_c1, now).as_deref(),
            Some("cachedContents/owner1-c1")
        );
        assert!(reg.get_live_partitioned(&k_owner2_c1, now).is_none());
        assert!(reg.get_live_partitioned(&k_owner1_c2, now).is_none());

        // Deterministic 4xx vs transient 429/503 classification + TTL expiry on failed_creates.
        assert!(is_deterministic_gemini_cache_rejection(400));
        assert!(is_deterministic_gemini_cache_rejection(403));
        assert!(is_deterministic_gemini_cache_rejection(404));
        assert!(!is_deterministic_gemini_cache_rejection(401));
        assert!(!is_deterministic_gemini_cache_rejection(429));
        assert!(!is_deterministic_gemini_cache_rejection(503));
        reg.record_create_failure_partitioned(k_owner1_c2.clone(), now);
        assert!(reg.is_create_failed_partitioned(&k_owner1_c2, now));
        assert!(!reg.is_create_failed_partitioned(
            &k_owner1_c2,
            now + GEMINI_CACHED_CONTENT_DEFAULT_TTL + Duration::from_secs(1)
        ));

        // End-to-end: transient 503 on cachedContents create does NOT poison negative cache;
        // subsequent create succeeds, then HTTP 403 on generateContent evicts and retries uncached.
        struct Gemini403Transport {
            create_calls: AtomicUsize,
            gen_calls: AtomicUsize,
            saw_cached_on_gen: Mutex<Vec<bool>>,
        }
        impl StreamingTransportPort for Gemini403Transport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                if request.url.contains("cachedContents") {
                    let n = self.create_calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        return Ok(StreamingHttpBody {
                            status: 503,
                            retry_after_secs: None,
                            response_meta: UpstreamResponseMeta::default(),
                            reader: Box::new(std::io::Cursor::new(b"{}".to_vec())),
                        });
                    }
                    let body = json!({
                        "name": "cachedContents/c-99",
                        "expireTime": "2099-01-01T00:00:00Z"
                    })
                    .to_string();
                    return Ok(StreamingHttpBody {
                        status: 200,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(body.into_bytes())),
                    });
                }
                let payload: Value = serde_json::from_slice(&request.payload).unwrap();
                let has_cache = payload.get("cachedContent").is_some();
                self.saw_cached_on_gen.lock().unwrap().push(has_cache);
                let g = self.gen_calls.fetch_add(1, Ordering::SeqCst);
                if g == 1 && has_cache {
                    return Ok(StreamingHttpBody {
                        status: 403,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(
                            br#"{"error":{"message":"permission denied on cachedContent"}}"#
                                .to_vec(),
                        )),
                    });
                }
                let sse = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":2}}\n\n";
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                })
            }
        }
        let mut routes = HashMap::new();
        routes.insert("gemini-2.5-pro".to_owned(), vec![t1]);
        let transport = Gemini403Transport {
            create_calls: AtomicUsize::new(0),
            gen_calls: AtomicUsize::new(0),
            saw_cached_on_gen: Mutex::new(Vec::new()),
        };
        let provider = ResilientStreamingProvider {
            routes,
            transport,
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-gcache".into(),
            sleep_fn: None,
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 7,
            lazy_fallback_routes: None,
        };
        let long_sys = "S".repeat(12_000);
        let req = ProviderRequest::new(
            "gemini-2.5-pro".into(),
            vec![
                Message::text(Role::System, long_sys),
                Message::text(Role::User, "hello"),
            ],
            1,
            false,
        );
        let cache_reg = GeminiExplicitCacheRegistry::for_test();
        // Call 1: create gets 503 (transient) -> proceeds uncached, MUST NOT poison failed_creates.
        let (out1, _) = provider.stream_with_gemini_cache_registry(
            &req,
            &mut |_| {},
            &CancelToken::new(),
            &cache_reg,
        );
        assert!(matches!(out1, ProviderOutcome::Completed { .. }));
        assert_eq!(cache_reg.failed_creates_len(), 0);
        // Call 2: create succeeds -> generateContent gets 403 -> evicts cache & retries uncached -> 200!
        let (out2, _) = provider.stream_with_gemini_cache_registry(
            &req,
            &mut |_| {},
            &CancelToken::new(),
            &cache_reg,
        );
        assert!(matches!(out2, ProviderOutcome::Completed { ref text, .. } if text == "ok"));
        assert_eq!(provider.transport.create_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            *provider.transport.saw_cached_on_gen.lock().unwrap(),
            vec![false, true, false]
        );
    }

    #[test]
    fn stream_decode_flushes_partial_usage_on_err_and_accepts_gemini_terminal_eof() {
        // 1. Stream read Err flushes partial usage to on_item before returning Dropped.
        struct ChunkThenErrReader {
            chunk: Option<Vec<u8>>,
        }
        impl std::io::Read for ChunkThenErrReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if let Some(data) = self.chunk.take() {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    return Ok(n);
                }
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "peer reset",
                ))
            }
        }
        let prep_anth = PreparedRequest {
            protocol: Protocol::Anthropic,
            model: "claude-sonnet-4".into(),
            max_tokens: 4096,
            claude_tool_name_map: HashMap::new(),
            responses_account_hint: None,
            sealed: SealedRequest {
                url: "https://api.anthropic.com/v1/messages".into(),
                headers: Vec::new(),
                payload: Vec::new(),
                tool_names: Vec::new(),
            },
        };
        let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":123,\"output_tokens\":4}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
        let mut saw_usage = None;
        let report = stream_decode(
            &prep_anth,
            StreamingHttpBody {
                status: 200,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(ChunkThenErrReader {
                    chunk: Some(sse.as_bytes().to_vec()),
                }),
            },
            "t-err-usage",
            &mut |item| {
                if let StreamItem::Usage(u) = item {
                    saw_usage = Some(u);
                }
            },
            &CancelToken::new(),
        );
        assert!(matches!(report.outcome, ProviderOutcome::Dropped { .. }));
        let flushed = saw_usage.expect("stream_decode must flush partial_usage() on read Err");
        assert_eq!(flushed["prompt_tokens"], json!(123));

        // 2. Gemini terminal finishReason + usageMetadata followed by trailing EOF completes cleanly.
        let prep_gem = PreparedRequest {
            protocol: Protocol::Gemini,
            model: "gemini-2.5-pro".into(),
            max_tokens: 4096,
            claude_tool_name_map: HashMap::new(),
            responses_account_hint: None,
            sealed: SealedRequest {
                url: "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent".into(),
                headers: Vec::new(),
                payload: Vec::new(),
                tool_names: Vec::new(),
            },
        };
        let gem_sse = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"done\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":5}}\n\n";
        let report_gem = stream_decode(
            &prep_gem,
            StreamingHttpBody {
                status: 200,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(ChunkThenErrReader {
                    chunk: Some(gem_sse.as_bytes().to_vec()),
                }),
            },
            "t-gem-eof",
            &mut |_| {},
            &CancelToken::new(),
        );
        assert!(
            matches!(report_gem.outcome, ProviderOutcome::Completed { ref text, .. } if text == "done"),
            "Gemini terminal finishReason+usageMetadata must complete on trailing EOF: {:?}",
            report_gem.outcome
        );
    }

    #[test]
    fn oauth_cancel_host_sync_and_missing_expires_in_guard() {
        #[derive(Default)]
        struct SimpleStore(Mutex<HashMap<String, String>>);
        impl OAuthSecretStore for SimpleStore {
            fn read_ciphertext(
                &self,
                _: u64,
                _: &str,
                secret_ref: &str,
            ) -> Result<Option<String>, RouteResolveError> {
                Ok(self.0.lock().unwrap().get(secret_ref).cloned())
            }
            fn write_ciphertext(
                &self,
                _: u64,
                _: &str,
                secret_ref: &str,
                ct: &str,
            ) -> Result<(), RouteResolveError> {
                self.0
                    .lock()
                    .unwrap()
                    .insert(secret_ref.to_owned(), ct.to_owned());
                Ok(())
            }
        }
        struct CountingRefresh {
            calls: AtomicUsize,
            body: String,
        }
        impl OAuthRefreshTransport for CountingRefresh {
            fn post_refresh(
                &self,
                _: &str,
                _: &str,
                _: &[u8],
                _: &[(String, String)],
            ) -> Result<OAuthHttpResponse, String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(OAuthHttpResponse {
                    status: 200,
                    body: self.body.clone(),
                })
            }
        }

        let now = 1_800_000_000.0;
        let store = Arc::new(SimpleStore::default());
        let seed_ct = seal_secret(
            &json!({"provider":"claude","access_token":"old-at","refresh_token":"rt-1","expire":now - 5.0}).to_string(),
            1,
            "sec-exp",
            TEST_FERNET_KEY,
            [2u8; 16],
            now as u64,
        )
        .unwrap();
        store.0.lock().unwrap().insert("sec-exp".into(), seed_ct);
        let transport = Arc::new(CountingRefresh {
            calls: AtomicUsize::new(0),
            body: r#"{"access_token":"new-at-no-exp","expires_in":0}"#.to_owned(),
        });
        let mgr = OAuthTokenManager::with_clock(
            Arc::clone(&store) as Arc<dyn OAuthSecretStore>,
            Arc::clone(&transport) as Arc<dyn OAuthRefreshTransport>,
            SecretKeySource::Explicit(TEST_FERNET_KEY.to_vec()),
            Arc::new(move || now),
        );
        // 1. Pre-cancelled token aborts before entering transport.
        let cancelled = CancelToken::new();
        cancelled.cancel("user_stop");
        assert!(mgr
            .resolve_access_token_with_cancel(
                1,
                "",
                "sec-exp",
                OAuthProviderKind::Claude,
                None,
                &cancelled
            )
            .is_err());
        assert_eq!(transport.calls.load(Ordering::SeqCst), 0);

        // 2. Refresh returning `expires_in: 0` clears stale expiry so a 2nd resolve does NOT loop!
        let r1 = mgr
            .resolve_access_token(1, "", "sec-exp", OAuthProviderKind::Claude, None)
            .expect("first refresh succeeds");
        assert_eq!(r1.access_token, "new-at-no-exp");
        assert_eq!(r1.expire_unix_secs, 0.0);
        let r2 = mgr
            .resolve_access_token(1, "", "sec-exp", OAuthProviderKind::Claude, None)
            .expect("second resolve reuses token without looping");
        assert_eq!(r2.access_token, "new-at-no-exp");
        assert_eq!(
            transport.calls.load(Ordering::SeqCst),
            1,
            "missing/zero expires_in must not cause infinite refresh loop"
        );

        // 3. Host-rotated service-owned token syncs back into durable storage.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("oauth")).unwrap();
        std::fs::write(dir.path().join(".secret_encryption.key"), TEST_FERNET_KEY).unwrap();
        std::fs::write(
            dir.path().join("oauth/claude.json"),
            json!({
                "provider": "claude",
                "access_token": "host-fresh-at",
                "refresh_token": "host-fresh-rt",
                "expire": now + 3600.0
            })
            .to_string(),
        )
        .unwrap();
        let sentinel_ct = seal_secret(
            &json!({"format":"tofu.credential-secret/v1","oauth":"claude"}).to_string(),
            1,
            "sec-host",
            TEST_FERNET_KEY,
            [3u8; 16],
            now as u64,
        )
        .unwrap();
        store
            .0
            .lock()
            .unwrap()
            .insert("sec-host".into(), sentinel_ct);
        let host_mgr = OAuthTokenManager::with_clock(
            Arc::clone(&store) as Arc<dyn OAuthSecretStore>,
            Arc::clone(&transport) as Arc<dyn OAuthRefreshTransport>,
            SecretKeySource::ConfigDir(dir.path().to_path_buf()),
            Arc::new(move || now),
        );
        let adopted = host_mgr
            .resolve_access_token(1, "", "sec-host", OAuthProviderKind::Claude, None)
            .expect("adopts host token");
        assert_eq!(adopted.access_token, "host-fresh-at");
        let persisted_ct = store.0.lock().unwrap().get("sec-host").cloned().unwrap();
        let persisted_pt = open_secret(&persisted_ct, 1, "sec-host", TEST_FERNET_KEY).unwrap();
        assert!(
            persisted_pt.contains("host-fresh-at"),
            "host-rotated token must sync back to durable storage: {persisted_pt}"
        );
    }

    #[test]
    fn h2_and_tls_dial_respect_connect_timeout_and_release_dialing_slot() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_done = Arc::new(AtomicUsize::new(0));
        let done_flag = Arc::clone(&server_done);
        let server = std::thread::spawn(move || {
            let mut held = Vec::new();
            let _ = listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(3);
            while done_flag.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
                if let Ok((sock, _)) = listener.accept() {
                    // Blackhole peer: accepts TCP but never speaks TLS!
                    held.push(sock);
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            drop(held);
        });

        let transport = HttpStreamingTransport::new()
            .unwrap()
            .with_connect_timeout(Duration::from_millis(150));
        let req = SealedRequest {
            url: format!("https://127.0.0.1:{}/v1/chat/completions", addr.port()),
            headers: Vec::new(),
            payload: b"{}".to_vec(),
            tool_names: Vec::new(),
        };
        let started = Instant::now();
        let res1 = transport.open_stream(&req, "t-blackhole-1", &CancelToken::new());
        let elapsed1 = started.elapsed();
        let err1 = res1
            .err()
            .expect("blackhole TLS dial must fail with NotDelivered timeout");
        assert!(
            matches!(err1, TransportFailure::NotDelivered(ref d) if d.contains("timed out")),
            "blackhole TLS dial must fail with NotDelivered timeout, got {err1:?}"
        );
        assert!(
            elapsed1 < Duration::from_secs(2),
            "blackhole TLS dial hung too long: {elapsed1:?}"
        );

        // Second caller on same KeepAliveKey must NOT deadlock on stuck H2Slot::Dialing.
        let started2 = Instant::now();
        let res2 = transport.open_stream(&req, "t-blackhole-2", &CancelToken::new());
        assert!(matches!(res2, Err(TransportFailure::NotDelivered(_))));
        assert!(started2.elapsed() < Duration::from_secs(2));

        server_done.store(1, Ordering::SeqCst);
        let _ = server.join();
    }

    #[test]
    fn from_resolved_for_compaction_enforces_cap_on_disableable_and_preserves_always_on_headroom() {
        use crate::engine::ledger_runtime::compaction_target_max_tokens;
        use serde_json::json;

        let make_route = |max_out: Option<u64>, profile: Option<Value>| {
            let mut route = crate::engine::provider_routing::test_resolved_media_route(
                "opencode_go",
                "https://opencode.ai/inference/go/openai/v1",
                "deepseek",
                "deepseek-v4.1-flash-1214",
                "deepseek-v4.1-flash",
            );
            route.max_output_tokens = max_out;
            route.inference_profile = profile;
            route
        };

        let ds_native = json!({
            "reasoning": {
                "support": "supported",
                "wire_format": "thinking_type",
                "can_disable": true,
                "supported_efforts": ["low", "high", "max"],
                "default_effort": "high"
            }
        });
        let disableable_route = make_route(Some(384_000), Some(ds_native));
        let disableable_cap = compaction_target_max_tokens(
            disableable_route.max_output_tokens,
            disableable_route.inference_profile.as_ref(),
        );
        let disableable_target =
            WireEndpointTarget::from_resolved_for_compaction(disableable_route, disableable_cap);
        assert_eq!(
            disableable_target.max_tokens, 2048,
            "from_resolved_for_compaction must enforce 2048 cap even when route.max_output_tokens is 384_000"
        );

        let ds_oc = json!({
            "reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": false,
                "supported_efforts": ["low", "high", "max"],
                "default_effort": "high"
            }
        });
        let always_on_route = make_route(Some(384_000), Some(ds_oc));
        let always_on_cap = compaction_target_max_tokens(
            always_on_route.max_output_tokens,
            always_on_route.inference_profile.as_ref(),
        );
        let always_on_target =
            WireEndpointTarget::from_resolved_for_compaction(always_on_route, always_on_cap);
        assert_eq!(
            always_on_target.max_tokens, 384_000,
            "always-on reasoning route must keep declared headroom so thinking+JSON never truncates"
        );
    }
}
