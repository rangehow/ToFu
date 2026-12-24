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
