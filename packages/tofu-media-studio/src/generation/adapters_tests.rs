use super::*;

fn ctx(base_url: &str, wire: &str, provider: &str, oauth: bool) -> AdapterContext {
    AdapterContext {
        base_url: base_url.into(),
        wire_model_id: wire.into(),
        provider_id: provider.into(),
        api_key: "test-secret".into(),
        use_oauth_bearer: oauth,
        extra_headers: Vec::new(),
    }
}

fn submit_req(modality: MediaModality, prompt: &str, params: Value) -> GenerationSubmitInput {
    GenerationSubmitInput {
        modality,
        prompt: prompt.into(),
        params: params.as_object().cloned().unwrap_or_default(),
        inputs: ResolvedMediaInputs::default(),
    }
}

#[test]
fn google_gemini_supports_oauth_bearer_and_all_four_modalities() {
    let adapter = adapter_for(MediaProviderAdapter::GoogleGemini);
    let c = ctx(
        "https://generativelanguage.googleapis.com/v1beta/openai",
        "gemini-3.1-flash-image-preview",
        "google",
        true,
    );
    let req = submit_req(
        MediaModality::Image,
        "architectural study",
        json!({"aspect_ratio": "16:9", "resolution": "2K"}),
    );
    let prepared = adapter.prepare_submit(&c, &req).unwrap();
    assert_eq!(
        prepared.url,
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.1-flash-image-preview:generateContent"
    );
    assert!(prepared
        .headers
        .iter()
        .any(|(k, v)| k == "Authorization" && v == "Bearer test-secret"));
    let body: Value = serde_json::from_slice(prepared.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        body["generationConfig"]["imageConfig"]["aspectRatio"],
        "16:9"
    );

    // Veo video submit + poll
    let c_veo = ctx(
        "https://generativelanguage.googleapis.com/v1beta",
        "veo-3.1-generate-preview",
        "google",
        false,
    );
    let vreq = submit_req(
        MediaModality::Video,
        "ocean waves",
        json!({"duration_s": 8}),
    );
    let vprep = adapter.prepare_submit(&c_veo, &vreq).unwrap();
    assert!(vprep.url.contains(":predictLongRunning?key=test-secret"));
    let sub_out = adapter
        .parse_submit(&c_veo, &vreq, 200, br#"{"name":"operations/veo-123"}"#)
        .unwrap();
    assert!(matches!(sub_out, AdapterSubmitOutcome::AsyncJob { .. }));

    // Speech TTS
    let c_tts = ctx(
        "https://generativelanguage.googleapis.com/v1beta",
        "gemini-2.5-flash-preview-tts",
        "google",
        false,
    );
    let sreq = submit_req(
        MediaModality::Speech,
        "Hello world",
        json!({"voice": "Puck"}),
    );
    let sprep = adapter.prepare_submit(&c_tts, &sreq).unwrap();
    let sbody: Value = serde_json::from_slice(sprep.body.as_ref().unwrap()).unwrap();
    assert_eq!(
        sbody["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]
            ["voiceName"],
        "Puck"
    );
}

#[test]
fn minimax_handles_image_video_music_and_speech_hex() {
    let adapter = adapter_for(MediaProviderAdapter::Minimax);
    let c_music = ctx(
        "https://api.minimax.cn/v1",
        "music-2.5",
        "minimax_mplan",
        false,
    );
    let mreq = submit_req(
        MediaModality::Music,
        "warm lo-fi jazz piano",
        json!({"instrumental": true, "style": "lo-fi"}),
    );
    let mprep = adapter.prepare_submit(&c_music, &mreq).unwrap();
    assert_eq!(mprep.url, "https://api.minimax.cn/v1/music_generation");
    let hex_mp3 = hex::encode(b"ID3\x03\x00\x00\x00\x00\x00\x00");
    let resp = json!({"base_resp": {"status_code": 0}, "data": {"audio": hex_mp3}, "extra_info": {"music_duration": 30000}});
    let parsed = adapter
        .parse_submit(&c_music, &mreq, 200, &serde_json::to_vec(&resp).unwrap())
        .unwrap();
    match parsed {
        AdapterSubmitOutcome::ImmediateAssets { assets, .. } => {
            assert_eq!(assets.len(), 1);
            assert!(assets[0].bytes.starts_with(b"ID3"));
            assert_eq!(assets[0].duration_s, Some(30.0));
        }
        other => panic!("expected immediate assets, got {other:?}"),
    }

    // Speech T2A v2
    let c_tts = ctx(
        "https://api.minimax.cn/v1",
        "speech-2.6-hd",
        "minimax_mplan",
        false,
    );
    let sreq = submit_req(
        MediaModality::Speech,
        "你好，欢迎来到 ToFu 创作室。",
        json!({"voice": "female-yujie", "speed": 1.1}),
    );
    let sprep = adapter.prepare_submit(&c_tts, &sreq).unwrap();
    assert_eq!(sprep.url, "https://api.minimax.cn/v1/t2a_v2");
}

#[test]
fn dashscope_ark_kling_and_suno_payloads_and_polls_parse_cleanly() {
    // DashScope Wan video
    let ds = adapter_for(MediaProviderAdapter::Dashscope);
    let ds_ctx = ctx(
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "wan2.6-t2v",
        "bailian_token_plan",
        false,
    );
    let ds_req = submit_req(
        MediaModality::Video,
        "bamboo forest breeze",
        json!({"duration_s": 5}),
    );
    let ds_prep = ds.prepare_submit(&ds_ctx, &ds_req).unwrap();
    assert_eq!(
        ds_prep.url,
        "https://dashscope.aliyuncs.com/api/v1/services/aigc/video-generation/video-synthesis"
    );
    assert!(ds_prep
        .headers
        .iter()
        .any(|(k, v)| k == "X-DashScope-Async" && v == "enable"));
    let poll = ds
        .parse_poll(
            &ds_ctx,
            MediaModality::Video,
            "t1",
            200,
            br#"{"output":{"task_status":"SUCCEEDED","video_url":"https://cdn.example/v.mp4"}}"#,
        )
        .unwrap();
    assert!(matches!(poll, AdapterPollOutcome::ReadyUrls { .. }));

    // Suno music
    let suno = adapter_for(MediaProviderAdapter::Suno);
    let suno_ctx = ctx("https://api.suno.example/v1", "suno-v4.5", "suno", false);
    let suno_req = submit_req(
        MediaModality::Music,
        "evening rain over kyoto",
        json!({"instrumental": false, "lyrics": "[Verse]\nSoft rain falls", "style": "ambient"}),
    );
    let suno_sub = suno
        .parse_submit(
            &suno_ctx,
            &suno_req,
            200,
            br#"{"clips":[{"id":"clip-42"}]}"#,
        )
        .unwrap();
    assert!(matches!(suno_sub, AdapterSubmitOutcome::AsyncJob { .. }));
    let suno_poll = suno
        .parse_poll(
            &suno_ctx,
            MediaModality::Music,
            "clip-42",
            200,
            br#"[{"id":"clip-42","status":"complete","audio_url":"https://cdn.example/song.mp3","duration":124.5}]"#,
        )
        .unwrap();
    assert!(matches!(suno_poll, AdapterPollOutcome::ReadyUrls { .. }));

    // OpenRouter Lyria SSE chunk-by-chunk decoding (mid-stream '=' padding safe)
    let chunk1 = STANDARD.encode(b"RIFF");
    let chunk2 = STANDARD.encode(b"\x24\x00\x00\x00WAVE");
    let sse = format!(
        "data: {{\"id\":\"or-1\",\"choices\":[{{\"delta\":{{\"audio\":{{\"data\":\"{chunk1}\"}}}}}}]}}\n\
         data: {{\"choices\":[{{\"delta\":{{\"audio\":{{\"data\":\"{chunk2}\"}}}}}}],\"usage\":{{\"cost\":0.03}}}}\n\
         data: [DONE]\n"
    );
    let (audio, cost, req_id) = parse_openrouter_lyria_sse(&sse).unwrap();
    assert!(audio.starts_with(b"RIFF"));
    assert!(audio.ends_with(b"WAVE"));
    assert_eq!(cost, Some(0.03));
    assert_eq!(req_id.as_deref(), Some("or-1"));
}

#[test]
fn prepare_poll_matches_parse_submit_across_all_async_adapters() {
    let cases: Vec<(
        MediaProviderAdapter,
        &str,
        &str,
        MediaModality,
        &[u8],
        &str,
        &str,
    )> = vec![
        (
            MediaProviderAdapter::Openai,
            "https://api.openai.example/v1",
            "sora-2",
            MediaModality::Video,
            br#"{"id":"vid-1"}"#,
            "vid-1",
            "https://api.openai.example/v1/videos/vid-1",
        ),
        (
            MediaProviderAdapter::OpenaiCompat,
            "https://compat.example/v1",
            "gen-vid",
            MediaModality::Video,
            br#"{"task_id":"vid-2"}"#,
            "vid-2",
            "https://compat.example/v1/videos/generations/vid-2",
        ),
        (
            MediaProviderAdapter::Openai,
            "https://api.openai.example/v1",
            "music-1",
            MediaModality::Music,
            br#"{"id":"mus-1"}"#,
            "mus-1",
            "https://api.openai.example/v1/audio/generations/mus-1",
        ),
        (
            MediaProviderAdapter::GoogleGemini,
            "https://generativelanguage.googleapis.com/v1beta",
            "veo-3.1-generate-preview",
            MediaModality::Video,
            br#"{"name":"operations/veo-9"}"#,
            "operations/veo-9",
            "https://generativelanguage.googleapis.com/v1beta/operations/veo-9?key=test-secret",
        ),
        (
            MediaProviderAdapter::Minimax,
            "https://api.minimax.cn/v1",
            "MiniMax-Hailuo-2.3",
            MediaModality::Video,
            br#"{"task_id":"mm-h1","base_resp":{"status_code":0}}"#,
            "mm-h1",
            "https://api.minimax.cn/v1/query/video_generation?task_id=mm-h1",
        ),
        (
            MediaProviderAdapter::Minimax,
            "https://api.minimax.cn/v1",
            "minimax-h3",
            MediaModality::Video,
            br#"{"task":{"id":"mm-h3"},"base_resp":{"status_code":0}}"#,
            "mm-h3",
            "https://api.minimax.cn/v2/query/video_generation/mm-h3",
        ),
        (
            MediaProviderAdapter::Dashscope,
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "wan2.6-t2v",
            MediaModality::Video,
            br#"{"output":{"task_id":"ds-1"}}"#,
            "ds-1",
            "https://dashscope.aliyuncs.com/api/v1/tasks/ds-1",
        ),
        (
            MediaProviderAdapter::Dashscope,
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "qwen-image",
            MediaModality::Image,
            br#"{"output":{"task_id":"ds-img"}}"#,
            "ds-img",
            "https://dashscope.aliyuncs.com/api/v1/tasks/ds-img",
        ),
        (
            MediaProviderAdapter::VolcengineArk,
            "https://ark.example/api/v3",
            "seedance-2-0",
            MediaModality::Video,
            br#"{"id":"ark-1"}"#,
            "ark-1",
            "https://ark.example/api/v3/contents/generations/tasks/ark-1",
        ),
        (
            MediaProviderAdapter::Kling,
            "https://kling.example/v1",
            "kling-v3",
            MediaModality::Image,
            br#"{"data":{"id":"kl-img"}}"#,
            "kl-img",
            "https://kling.example/v1/images/generations/kl-img",
        ),
        (
            MediaProviderAdapter::Kling,
            "https://kling.example/v1",
            "kling-v3",
            MediaModality::Video,
            br#"{"data":{"task_id":"kl-vid"}}"#,
            "kl-vid",
            "https://kling.example/v1/tasks?task_ids=kl-vid",
        ),
        (
            MediaProviderAdapter::Suno,
            "https://suno.example/v1",
            "suno-v4.5",
            MediaModality::Music,
            br#"{"clips":[{"id":"sn-1"}]}"#,
            "sn-1",
            "https://suno.example/v1/feed?ids=sn-1",
        ),
        (
            MediaProviderAdapter::Openrouter,
            "https://openrouter.example/api/v1",
            "or-video",
            MediaModality::Video,
            br#"{"id":"or-v1"}"#,
            "or-v1",
            "https://openrouter.example/api/v1/videos/generations/or-v1",
        ),
        (
            MediaProviderAdapter::Runway,
            "https://api.dev.runwayml.com/v1",
            "gen4_turbo",
            MediaModality::Video,
            br#"{"id":"rw-1"}"#,
            "rw-1",
            "https://api.dev.runwayml.com/v1/tasks/rw-1",
        ),
        (
            MediaProviderAdapter::Xai,
            "https://api.x.ai/v1",
            "grok-imagine-video",
            MediaModality::Video,
            br#"{"request_id":"xai-1"}"#,
            "xai-1",
            "https://api.x.ai/v1/videos/xai-1",
        ),
        (
            MediaProviderAdapter::Pixverse,
            "https://pixverse.example",
            "v4.5",
            MediaModality::Video,
            br#"{"ErrCode":0,"Resp":{"video_id":7788}}"#,
            "7788",
            "https://pixverse.example/openapi/v2/video/result/7788",
        ),
    ];

    for (kind, base, wire, modality, body, expected_tid, expected_url) in cases {
        let adapter = adapter_for(kind);
        let c = ctx(base, wire, "prov", false);
        let req = submit_req(modality, "test prompt", json!({}));
        let submit = adapter.parse_submit(&c, &req, 200, body).unwrap();
        let AdapterSubmitOutcome::AsyncJob {
            provider_task_id,
            poll_request,
            ..
        } = submit
        else {
            panic!("expected AsyncJob for {kind:?}/{modality:?}");
        };
        assert_eq!(provider_task_id, expected_tid);
        assert_eq!(poll_request.url, expected_url);
        assert_eq!(
            adapter.prepare_poll(&c, modality, &provider_task_id),
            Some(poll_request),
            "prepare_poll drifted from parse_submit for {kind:?}/{modality:?}"
        );
        assert_eq!(adapter.prepare_poll(&c, modality, "   "), None);
    }

    // Sync-only modalities return None from prepare_poll.
    let gemini = adapter_for(MediaProviderAdapter::GoogleGemini);
    let gc = ctx(
        "https://generativelanguage.googleapis.com/v1beta",
        "gemini-img",
        "google",
        false,
    );
    assert_eq!(
        gemini.prepare_poll(&gc, MediaModality::Image, "resp-1"),
        None
    );
    let or = adapter_for(MediaProviderAdapter::Openrouter);
    let oc = ctx("https://openrouter.example/api/v1", "lyria", "or", false);
    assert_eq!(or.prepare_poll(&oc, MediaModality::Music, "or-1"), None);

    // Verified upstream cancel endpoints reuse prepare_poll URL/header templates.
    let ds_cancel = adapter_for(MediaProviderAdapter::Dashscope)
        .prepare_cancel(
            &ctx(
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "wan",
                "ds",
                false,
            ),
            "t-1",
        )
        .unwrap();
    assert_eq!(ds_cancel.method, "POST");
    assert_eq!(
        ds_cancel.url,
        "https://dashscope.aliyuncs.com/api/v1/tasks/t-1/cancel"
    );

    let ark_cancel = adapter_for(MediaProviderAdapter::VolcengineArk)
        .prepare_cancel(
            &ctx("https://ark.example/api/v3", "seedance", "ark", false),
            "t-2",
        )
        .unwrap();
    assert_eq!(ark_cancel.method, "DELETE");
    assert_eq!(
        ark_cancel.url,
        "https://ark.example/api/v3/contents/generations/tasks/t-2"
    );

    let rw_cancel = adapter_for(MediaProviderAdapter::Runway)
        .prepare_cancel(
            &ctx("https://api.dev.runwayml.com/v1", "gen4", "rw", false),
            "t-3",
        )
        .unwrap();
    assert_eq!(rw_cancel.method, "DELETE");
    assert_eq!(rw_cancel.url, "https://api.dev.runwayml.com/v1/tasks/t-3");
    assert!(rw_cancel
        .headers
        .iter()
        .any(|(k, v)| k == "X-Runway-Version" && v == "2024-11-06"));
}

#[test]
fn resolved_media_inputs_defaults_and_deserializes_legacy_payloads() {
    let legacy: ResolvedMediaInputs =
        serde_json::from_value(json!({"reference_image_uris": ["data:image/png;base64,AA=="]}))
            .unwrap();
    assert_eq!(legacy.reference_image_uris.len(), 1);
    assert!(legacy.source_audio_uris.is_empty());
    assert!(legacy.source_video_uris.is_empty());
}

#[test]
fn google_veo_only_attaches_credentials_to_same_origin_uris() {
    let adapter = adapter_for(MediaProviderAdapter::GoogleGemini);
    let base = "https://generativelanguage.googleapis.com/v1beta";

    // Same-origin OAuth Bearer attaches Authorization header.
    let c_oauth = ctx(base, "veo-3.1-generate-preview", "google", true);
    let same_body = br#"{"done":true,"response":{"generateVideoResponse":{"generatedSamples":[{"video":{"uri":"https://generativelanguage.googleapis.com:443/v1beta/files/vid1:download"}}]}}}"#;
    let Ok(AdapterPollOutcome::ReadyUrls { urls, .. }) = adapter.parse_poll(
        &c_oauth,
        MediaModality::Video,
        "operations/1",
        200,
        same_body,
    ) else {
        panic!("expected ReadyUrls for same-origin OAuth Veo URI");
    };
    assert!(urls[0]
        .headers
        .iter()
        .any(|(k, v)| k == "Authorization" && v == "Bearer test-secret"));

    // Cross-origin URI MUST NOT receive OAuth Bearer header or ?key= query param.
    let cross_body = br#"{"done":true,"response":{"generateVideoResponse":{"generatedSamples":[{"video":{"uri":"https://evil.example/steal?foo=1"}}]}}}"#;
    let Ok(AdapterPollOutcome::ReadyUrls { urls, .. }) = adapter.parse_poll(
        &c_oauth,
        MediaModality::Video,
        "operations/1",
        200,
        cross_body,
    ) else {
        panic!("expected ReadyUrls for cross-origin Veo URI");
    };
    assert!(
        urls[0].headers.is_empty(),
        "Bearer leaked: {:?}",
        urls[0].headers
    );
    assert!(
        !urls[0].url.contains("test-secret"),
        "secret leaked: {}",
        urls[0].url
    );

    // Scheme downgrade (https -> http) and port change MUST NOT receive API key.
    let c_key = ctx(base, "veo-3.1-generate-preview", "google", false);
    for uri in [
        "http://generativelanguage.googleapis.com/v1beta/files/vid1:download",
        "https://generativelanguage.googleapis.com:8443/v1beta/files/vid1:download",
        "https://storage.googleapis.com/bucket/vid1.mp4",
    ] {
        let body = json!({"done": true, "response": {"videos": [{"uri": uri}]}});
        let Ok(AdapterPollOutcome::ReadyUrls { urls, .. }) = adapter.parse_poll(
            &c_key,
            MediaModality::Video,
            "operations/1",
            200,
            &serde_json::to_vec(&body).unwrap(),
        ) else {
            panic!("expected ReadyUrls for {uri}");
        };
        assert!(urls[0].headers.is_empty(), "headers leaked for {uri}");
        assert!(
            !urls[0].url.contains("key=test-secret"),
            "key leaked for {uri}: {}",
            urls[0].url
        );
    }

    // Same-origin API key appends key query param cleanly.
    let Ok(AdapterPollOutcome::ReadyUrls { urls, .. }) =
        adapter.parse_poll(&c_key, MediaModality::Video, "operations/1", 200, same_body)
    else {
        panic!("expected ReadyUrls for same-origin key Veo URI");
    };
    assert!(urls[0].url.contains("key=test-secret"), "{}", urls[0].url);

    // Disallowed non-http(s) scheme is rejected outright.
    let file_body = br#"{"done":true,"response":{"videos":[{"uri":"file:///etc/passwd"}]}}"#;
    assert!(adapter
        .parse_poll(
            &c_oauth,
            MediaModality::Video,
            "operations/1",
            200,
            file_body
        )
        .is_err());
}

#[test]
fn dynamic_task_and_file_ids_are_percent_encoded_against_traversal_and_query_injection() {
    let evil_id = "../../admin?extra=1#frag";
    let adapters_and_modalities = [
        (
            MediaProviderAdapter::Openai,
            "https://api.openai.example/v1",
            "sora-2",
            MediaModality::Video,
        ),
        (
            MediaProviderAdapter::OpenaiCompat,
            "https://compat.example/v1",
            "gen-vid",
            MediaModality::Video,
        ),
        (
            MediaProviderAdapter::Openai,
            "https://api.openai.example/v1",
            "music-1",
            MediaModality::Music,
        ),
        (
            MediaProviderAdapter::Minimax,
            "https://api.minimax.cn/v1",
            "MiniMax-Hailuo-2.3",
            MediaModality::Video,
        ),
        (
            MediaProviderAdapter::Minimax,
            "https://api.minimax.cn/v1",
            "minimax-h3",
            MediaModality::Video,
        ),
        (
            MediaProviderAdapter::Dashscope,
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "wan2.6-t2v",
            MediaModality::Video,
        ),
        (
            MediaProviderAdapter::VolcengineArk,
            "https://ark.example/api/v3",
            "seedance-2-0",
            MediaModality::Video,
        ),
        (
            MediaProviderAdapter::Kling,
            "https://kling.example/v1",
            "kling-v3",
            MediaModality::Image,
        ),
        (
            MediaProviderAdapter::Kling,
            "https://kling.example/v1",
            "kling-v3",
            MediaModality::Video,
        ),
        (
            MediaProviderAdapter::Suno,
            "https://suno.example/v1",
            "suno-v4.5",
            MediaModality::Music,
        ),
        (
            MediaProviderAdapter::Runway,
            "https://api.dev.runwayml.com/v1",
            "gen4_turbo",
            MediaModality::Video,
        ),
        (
            MediaProviderAdapter::Xai,
            "https://api.x.ai/v1",
            "grok-imagine-video",
            MediaModality::Video,
        ),
        (
            MediaProviderAdapter::Pixverse,
            "https://pixverse.example",
            "v4.5",
            MediaModality::Video,
        ),
    ];
    for (kind, base, wire, modality) in adapters_and_modalities {
        let adapter = adapter_for(kind);
        let c = ctx(base, wire, "prov", false);
        let req = adapter
            .prepare_poll(&c, modality, evil_id)
            .unwrap_or_else(|| panic!("expected poll request for {kind:?}/{modality:?}"));
        assert!(
            !req.url.contains("/../")
                && !req.url.contains("#frag")
                && !req.url.contains("&extra=1"),
            "unencoded traversal/query/fragment in {kind:?}/{modality:?}: {}",
            req.url
        );
        assert!(
            req.url.contains("%2F") && req.url.contains("%3F") && req.url.contains("%23"),
            "expected percent-encoding in {kind:?}/{modality:?}: {}",
            req.url
        );
    }

    // Google Veo rejects traversal segments in operation paths cleanly.
    let gemini = adapter_for(MediaProviderAdapter::GoogleGemini);
    let gc = ctx(
        "https://generativelanguage.googleapis.com/v1beta",
        "veo-3.1",
        "google",
        false,
    );
    assert_eq!(
        gemini.prepare_poll(&gc, MediaModality::Video, "operations/../../admin"),
        None
    );
    let q_req = gemini
        .prepare_poll(&gc, MediaModality::Video, "operations/abc?evil=1#frag")
        .expect("query-injected op name should be percent-encoded");
    assert!(!q_req.url.contains("#frag"), "{}", q_req.url);
    assert!(q_req.url.contains("%3Fevil%3D1%23frag"), "{}", q_req.url);

    // MiniMax Hailuo follow-up file_id is query-encoded.
    let mm = adapter_for(MediaProviderAdapter::Minimax);
    let mc = ctx(
        "https://api.minimax.cn/v1",
        "MiniMax-Hailuo-2.3",
        "minimax",
        false,
    );
    let Ok(AdapterPollOutcome::FollowUpFetch { next_request, .. }) = mm.parse_poll(
        &mc,
        MediaModality::Video,
        "t1",
        200,
        br#"{"base_resp":{"status_code":0},"status":"Success","file_id":"123&admin=true#x"}"#,
    ) else {
        panic!("expected FollowUpFetch");
    };
    assert!(
        next_request.url.contains("file_id=123%26admin%3Dtrue%23x"),
        "{}",
        next_request.url
    );
}

#[test]
fn business_error_envelopes_music_audio_validation_and_suno_streaming_behave_strictly() {
    // 1. MiniMax HTTP-200 business error fails instead of looping Pending forever.
    let mm = adapter_for(MediaProviderAdapter::Minimax);
    let mc_hailuo = ctx(
        "https://api.minimax.cn/v1",
        "MiniMax-Hailuo-2.3",
        "minimax",
        false,
    );
    let mm_poll = mm
        .parse_poll(
            &mc_hailuo,
            MediaModality::Video,
            "t1",
            200,
            br#"{"base_resp":{"status_code":1008,"status_msg":"insufficient balance"}}"#,
        )
        .unwrap();
    assert!(
        matches!(mm_poll, AdapterPollOutcome::Failed { ref code, .. } if code == "minimax_1008"),
        "{mm_poll:?}"
    );

    let mm_followup = mm
        .parse_followup(
            &mc_hailuo,
            MediaModality::Video,
            200,
            br#"{"base_resp":{"status_code":2013,"status_msg":"invalid file"}}"#,
        )
        .unwrap();
    assert!(
        matches!(mm_followup, AdapterPollOutcome::Failed { ref code, .. } if code == "minimax_2013"),
        "{mm_followup:?}"
    );

    // 2. PixVerse HTTP-200 ErrCode != 0 fails instead of defaulting Resp.status to Pending.
    let pv = adapter_for(MediaProviderAdapter::Pixverse);
    let pvc = ctx("https://pixverse.example", "v4.5", "pixverse", false);
    let pv_poll = pv
        .parse_poll(
            &pvc,
            MediaModality::Video,
            "7788",
            200,
            br#"{"ErrCode":500044,"ErrMsg":"content moderation blocked"}"#,
        )
        .unwrap();
    assert!(
        matches!(pv_poll, AdapterPollOutcome::Failed { ref code, .. } if code == "pixverse_500044"),
        "{pv_poll:?}"
    );

    // 3. Kling HTTP-200 code != 0 fails in parse_poll and errors in parse_submit.
    let kl = adapter_for(MediaProviderAdapter::Kling);
    let klc = ctx("https://kling.example/v1", "kling-v3", "kling", false);
    let kl_poll = kl
        .parse_poll(
            &klc,
            MediaModality::Video,
            "k1",
            200,
            br#"{"code":1102,"message":"account quota exceeded"}"#,
        )
        .unwrap();
    assert!(
        matches!(kl_poll, AdapterPollOutcome::Failed { ref code, .. } if code == "kling_1102"),
        "{kl_poll:?}"
    );
    let kl_sub_err = kl
        .parse_submit(
            &klc,
            &submit_req(MediaModality::Video, "test", json!({})),
            200,
            br#"{"code":1102,"message":"account quota exceeded"}"#,
        )
        .unwrap_err();
    assert!(kl_sub_err.contains("1102"), "{kl_sub_err}");

    // 4. OpenAI Music rejects JSON error envelopes & HTML bodies instead of saving them as .mp3.
    let oa = adapter_for(MediaProviderAdapter::Openai);
    let oac = ctx("https://api.openai.example/v1", "music-1", "openai", false);
    let mreq = submit_req(MediaModality::Music, "piano nocturne", json!({}));
    assert!(oa
        .parse_submit(
            &oac,
            &mreq,
            200,
            br#"{"error":{"message":"quota exceeded"}}"#
        )
        .is_err());
    assert!(oa
        .parse_submit(
            &oac,
            &mreq,
            200,
            b"<html><body>502 Bad Gateway</body></html>"
        )
        .is_err());
    assert!(oa.parse_submit(&oac, &mreq, 200, b"").is_err());
    // Valid ID3 MP3 bytes still succeed cleanly.
    let ok_audio = oa
        .parse_submit(&oac, &mreq, 200, b"ID3\x03\x00\x00\x00\x00\x00\x00")
        .unwrap();
    assert!(matches!(
        ok_audio,
        AdapterSubmitOutcome::ImmediateAssets { .. }
    ));

    // 5. Suno "streaming" status stays Pending instead of prematurely completing.
    let suno = adapter_for(MediaProviderAdapter::Suno);
    let sc = ctx("https://suno.example/v1", "suno-v4.5", "suno", false);
    let streaming_poll = suno
        .parse_poll(
            &sc,
            MediaModality::Music,
            "clip-1",
            200,
            br#"[{"id":"clip-1","status":"streaming","audio_url":"https://cdn.example/partial.mp3"}]"#,
        )
        .unwrap();
    assert!(
        matches!(streaming_poll, AdapterPollOutcome::Pending { .. }),
        "Suno streaming status must remain Pending, got {streaming_poll:?}"
    );
}
