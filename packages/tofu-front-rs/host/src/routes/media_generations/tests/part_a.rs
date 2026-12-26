use super::*;

#[tokio::test]
async fn unified_capabilities_and_sync_image_asset_with_owner_isolation() {
    let png_bytes: Vec<u8> = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x08, 0x02, 0x00, 0x00, 0x00,
    ];
    let b64 = STANDARD.encode(&png_bytes);
    let mock_url = spawn_mock_http_server(move |_method, _path| {
        let body = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        {"text": "Rendered editorial illustration"},
                        {"inlineData": {"mimeType": "image/png", "data": b64}}
                    ]
                }
            }]
        });
        (200, "application/json", serde_json::to_vec(&body).unwrap())
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeRoutingStore {
        doc: sample_v2_doc(&mock_url, None),
    });
    let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
    let owner1 = owner_ctx(1);
    let owner2 = owner_ctx(2);

    // 1. Capabilities unlock all 4 modalities from one Google Gemini subscription.
    let cap_resp = handle(
        &routes,
        &Method::GET,
        "/api/v4/media/capabilities",
        None,
        &HeaderMap::new(),
        &[],
        Some(&owner1),
        "req-cap",
    )
    .await
    .unwrap();
    assert_eq!(cap_resp.status(), StatusCode::OK);
    let cap_json = read_body_json(cap_resp).await;
    let mods = cap_json["data"]["modalities"].as_array().unwrap();
    assert_eq!(mods.len(), 4);
    assert!(mods.iter().all(|m| m["unlocked"] == true));

    // 2. Sync image generation persists job + asset + spend ledger.
    let create_body = serde_json::to_vec(&json!({
        "modality": "image",
        "prompt": "A calm editorial studio desk in warm daylight",
        "model_id": "gemini-3.1-flash-image-preview",
        "wait": true
    }))
    .unwrap();
    let mut hdrs = HeaderMap::new();
    hdrs.insert("content-type", HeaderValue::from_static("application/json"));
    let create_resp = handle(
        &routes,
        &Method::POST,
        "/api/v4/media/generations",
        None,
        &hdrs,
        &create_body,
        Some(&owner1),
        "req-img",
    )
    .await
    .unwrap();
    assert_eq!(create_resp.status(), StatusCode::OK);
    let created = read_body_json(create_resp).await;
    let job = &created["data"];
    assert_eq!(job["status"], "ready");
    let asset_id = job["assets"][0]["asset_id"].as_str().unwrap().to_owned();
    let gen_id = job["generation_id"].as_str().unwrap().to_owned();
    assert_eq!(job["assets"][0]["width"], 16);
    assert_eq!(job["assets"][0]["height"], 16);

    // 3. Asset playback serves bytes with Accept-Ranges + nosniff to owner 1.
    let asset_resp = handle(
        &routes,
        &Method::GET,
        &format!("/api/v4/media/assets/{asset_id}"),
        None,
        &HeaderMap::new(),
        &[],
        Some(&owner1),
        "req-asset-1",
    )
    .await
    .unwrap();
    assert_eq!(asset_resp.status(), StatusCode::OK);
    assert_eq!(
        asset_resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert_eq!(asset_resp.headers().get("accept-ranges").unwrap(), "bytes");
    let served_bytes = asset_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(served_bytes.as_ref(), png_bytes.as_slice());

    // 4. Cross-owner isolation: owner 2 gets 404 for both job and asset.
    let cross_job = handle(
        &routes,
        &Method::GET,
        &format!("/api/v4/media/generations/{gen_id}"),
        None,
        &HeaderMap::new(),
        &[],
        Some(&owner2),
        "req-cross-job",
    )
    .await
    .unwrap();
    assert_eq!(cross_job.status(), StatusCode::NOT_FOUND);
    let cross_asset = handle(
        &routes,
        &Method::GET,
        &format!("/api/v4/media/assets/{asset_id}"),
        None,
        &HeaderMap::new(),
        &[],
        Some(&owner2),
        "req-cross-asset",
    )
    .await
    .unwrap();
    assert_eq!(cross_asset.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn async_video_polls_pushes_events_and_overflows_on_402() {
    let mp4_bytes = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom".to_vec();
    let primary_url = spawn_mock_http_server(|_m, _p| {
        (
            402,
            "application/json",
            br#"{"error":{"message":"insufficient credits"}}"#.to_vec(),
        )
    })
    .await;

    let poll_hits = Arc::new(AtomicUsize::new(0));
    let poll_hits_clone = Arc::clone(&poll_hits);
    let mp4_clone = mp4_bytes.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ov_addr = listener.local_addr().unwrap();
    let ov_url = format!("http://{ov_addr}");
    let ov_url_for_resp = ov_url.clone();
    crate::spawn_task(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let hits = Arc::clone(&poll_hits_clone);
            let mp4 = mp4_clone.clone();
            let base = ov_url_for_resp.clone();
            crate::spawn_task(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]);
                let first_line = raw.lines().next().unwrap_or("GET / HTTP/1.1");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let (status, ct, body) = if path.contains(":predictLongRunning") {
                    (
                        200,
                        "application/json",
                        serde_json::to_vec(&json!({"name": "operations/veo-op-1"})).unwrap(),
                    )
                } else if path.contains("operations/veo-op-1") {
                    let c = hits.fetch_add(1, Ordering::SeqCst);
                    if c == 0 {
                        (
                            200,
                            "application/json",
                            serde_json::to_vec(
                                &json!({"done": false, "metadata": {"progressPercent": 45}}),
                            )
                            .unwrap(),
                        )
                    } else {
                        (
                            200,
                            "application/json",
                            serde_json::to_vec(&json!({
                                "done": true,
                                "response": {
                                    "generateVideoResponse": {
                                        "generatedSamples": [{
                                            "video": {"uri": format!("{base}/files/out.mp4")}
                                        }]
                                    }
                                }
                            }))
                            .unwrap(),
                        )
                    }
                } else {
                    (200, "video/mp4", mp4)
                };
                let head = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let hub = Arc::new(PushHub::new());
    let client = Arc::new(PushClient::new("1".to_owned(), "req-ws".to_owned(), 64));
    let sock_id = hub.register(Arc::clone(&client), hub.generation()).unwrap();
    hub.subscribe(sock_id, "media_generation", "*");

    let store = Arc::new(FakeRoutingStore {
        doc: sample_v2_doc(&primary_url, Some(&ov_url)),
    });
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(tmp.path())
        .with_push_hub(Arc::clone(&hub));
    let owner1 = owner_ctx(1);

    let create_body = serde_json::to_vec(&json!({
        "modality": "video",
        "prompt": "Slow dolly shot over misty mountains",
        "model_id": "veo-3.1-generate-preview",
        "wait": false
    }))
    .unwrap();
    let mut hdrs = HeaderMap::new();
    hdrs.insert("content-type", HeaderValue::from_static("application/json"));
    let create_resp = handle(
        &routes,
        &Method::POST,
        "/api/v4/media/generations",
        None,
        &hdrs,
        &create_body,
        Some(&owner1),
        "req-vid",
    )
    .await
    .unwrap();
    assert_eq!(create_resp.status(), StatusCode::ACCEPTED);
    let created = read_body_json(create_resp).await;
    let gen_id = created["data"]["generation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Wait until settled via GET poll.
    let mut final_job = Value::Null;
    for _ in 0..400 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let get_resp = handle(
            &routes,
            &Method::GET,
            &format!("/api/v4/media/generations/{gen_id}"),
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner1),
            "req-poll",
        )
        .await
        .unwrap();
        let v = read_body_json(get_resp).await;
        final_job = v["data"].clone();
        if v["data"]["status"] == "ready" || v["data"]["status"] == "failed" {
            break;
        }
    }
    assert_eq!(final_job["status"], "ready", "final_job={final_job}");
    assert_eq!(final_job["provider_id"], "sub_credit_google_gemini");
    assert_eq!(final_job["assets"][0]["mime_type"], "video/mp4");
    assert!(poll_hits.load(Ordering::SeqCst) >= 2);

    // Verify PushHub received settled event (await asynchronously because
    // `GET` may observe the renamed terminal file while `commit_job_async`
    // is still completing its post-rename directory `fsync`).
    let mut saw_settled = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_settled {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            break;
        };
        match tokio::time::timeout(remaining, client.next()).await {
            Ok(crate::push::client::Outgoing::Text(frame)) => {
                if frame.contains("\"media_generation.settled\"") {
                    saw_settled = true;
                }
            }
            _ => break,
        }
    }
    assert!(
        saw_settled,
        "PushHub should deliver media_generation.settled"
    );
}

#[tokio::test]
async fn cancel_endpoint_stops_inflight_generation() {
    let slow_url = spawn_mock_http_server(|_m, path| {
        if path.contains(":predictLongRunning") {
            (
                200,
                "application/json",
                serde_json::to_vec(&json!({"name": "operations/slow-op"})).unwrap(),
            )
        } else {
            (
                200,
                "application/json",
                serde_json::to_vec(&json!({"done": false, "metadata": {"progressPercent": 10}}))
                    .unwrap(),
            )
        }
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeRoutingStore {
        doc: sample_v2_doc(&slow_url, None),
    });
    let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
    let owner1 = owner_ctx(1);

    let create_body = serde_json::to_vec(&json!({
        "modality": "video",
        "prompt": "Endless ocean waves",
        "model_id": "veo-3.1-generate-preview",
        "wait": false
    }))
    .unwrap();
    let mut hdrs = HeaderMap::new();
    hdrs.insert("content-type", HeaderValue::from_static("application/json"));
    let create_resp = handle(
        &routes,
        &Method::POST,
        "/api/v4/media/generations",
        None,
        &hdrs,
        &create_body,
        Some(&owner1),
        "req-cancel-create",
    )
    .await
    .unwrap();
    let created = read_body_json(create_resp).await;
    let gen_id = created["data"]["generation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    tokio::time::sleep(Duration::from_millis(60)).await;
    let cancel_resp = handle(
        &routes,
        &Method::POST,
        &format!("/api/v4/media/generations/{gen_id}/cancel"),
        None,
        &HeaderMap::new(),
        &[],
        Some(&owner1),
        "req-cancel",
    )
    .await
    .unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::OK);
    let cancelled = read_body_json(cancel_resp).await;
    assert_eq!(cancelled["data"]["status"], "cancelled");
}

#[tokio::test]
async fn execute_tool_media_generation_routes_music_and_speech_through_unified_engine() {
    // Minimal valid 24kHz mono 16-bit PCM WAV (1200 samples = 50ms) so stitch_narration_segments succeeds without ffmpeg.
    let mut wav = Vec::new();
    let data_len: u32 = 2400;
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&24000u32.to_le_bytes());
    wav.extend_from_slice(&48000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.resize(44 + data_len as usize, 0u8);

    let wav_b64 = STANDARD.encode(&wav);
    // 50ms 440Hz audible sine wave (24kHz mono s16le) so audio QA passes without silence warning.
    let mut pcm_bytes = Vec::with_capacity(2400);
    for i in 0..1200usize {
        let t = i as f64 / 24_000.0;
        let sample = (0.35 * (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 32767.0) as i16;
        pcm_bytes.extend_from_slice(&sample.to_le_bytes());
    }
    let pcm_b64 = STANDARD.encode(&pcm_bytes);
    let mock_url = spawn_mock_http_server(move |_method, path| {
        if path.contains("tts") || path.contains("generateContent") {
            // Gemini TTS / Lyria generateContent response with inline audio
            let body = json!({
                "candidates": [{
                    "content": {
                        "parts": [{
                            "inlineData": {
                                "mimeType": "audio/L16;codec=pcm;rate=24000",
                                "data": pcm_b64
                            }
                        }]
                    }
                }]
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        } else {
            let body = json!({
                "predictions": [{
                    "bytesBase64Encoded": wav_b64,
                    "mimeType": "audio/wav"
                }]
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        }
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let push_hub = Arc::new(PushHub::new());
    let client = Arc::new(PushClient::new(
        "1".to_owned(),
        "test-client-tools".to_owned(),
        64,
    ));
    let sock_id = push_hub
        .register(Arc::clone(&client), push_hub.generation())
        .unwrap();
    push_hub.subscribe(sock_id, "media_generation", "*");

    let store = Arc::new(FakeRoutingStore {
        doc: sample_v2_doc(&mock_url, None),
    });
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(tmp.path())
        .with_push_hub(Arc::clone(&push_hub));

    // 1. generate_music
    let music_out = tmp.path().join("score.wav");
    let music_receipt = execute_tool_media_generation(
        &routes,
        1,
        "default",
        "generate_music",
        &json!({
            "prompt": "Warm acoustic guitar underscore",
            "output_path": music_out.to_string_lossy(),
            "conversation_id": "conv-tool-1"
        }),
    )
    .await
    .expect("generate_music should succeed through unified engine");
    assert_eq!(music_receipt["ok"], true);
    assert_eq!(music_receipt["modality"], "music");
    assert!(music_out.is_file());
    let music_gen_id = music_receipt["generation_id"].as_str().unwrap();
    assert!(music_gen_id.starts_with("mgen_"));
    assert!(music_receipt["asset_url"]
        .as_str()
        .unwrap()
        .starts_with("/api/v4/media/assets/masset_"));

    // 2. generate_speech (multi-segment narration for slides_to_video)
    let speech_out = tmp.path().join("narration.wav");
    let speech_receipt = execute_tool_media_generation(
        &routes,
        1,
        "default",
        "generate_speech",
        &json!({
            "segments": [
                { "id": "slide-1", "text": "Welcome to ToFu." },
                { "id": "slide-2", "text": "All four modalities share one engine." }
            ],
            "output_path": speech_out.to_string_lossy(),
            "conversation_id": "conv-tool-1"
        }),
    )
    .await
    .expect("generate_speech should succeed through unified engine");
    assert_eq!(speech_receipt["ok"], true);
    assert_eq!(speech_receipt["segment_count"], 2);
    assert!(speech_out.is_file());
    assert!(speech_out.with_extension("srt").is_file());
    assert!(speech_receipt["generation_id"]
        .as_str()
        .unwrap()
        .starts_with("mgen_"));

    // 3. Verify jobs persisted in GenerationStore (appear in Media Studio Gallery)
    let gen_store = GenerationStore::open(tmp.path());
    let (jobs, total) = gen_store
        .list_jobs(1, None, None, Some("conv-tool-1"), 20)
        .unwrap();
    assert!(
        total >= 3 && jobs.len() >= 3,
        "music + 2 speech segments should appear in GenerationStore gallery"
    );

    // 4. Verify PushHub frames include channel & taskId for frontend push.js routing
    let mut saw_routed_updated = false;
    let mut saw_routed_settled = false;
    while let Some(outgoing) = client.try_next() {
        if let crate::push::client::Outgoing::Text(frame) = outgoing {
            let parsed: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(parsed["channel"], "media_generation");
            assert_eq!(parsed["taskId"], parsed["generationId"]);
            if parsed["type"] == "media_generation.updated" {
                saw_routed_updated = true;
            } else if parsed["type"] == "media_generation.settled" {
                saw_routed_settled = true;
            }
        }
    }
    assert!(saw_routed_updated && saw_routed_settled);
}

#[tokio::test]
async fn followup_fetch_parses_minimax_video_file_retrieve() {
    let mp4_bytes: Vec<u8> = vec![
        0x00, 0x00, 0x00, 0x18, b'f', b't', b'y', b'p', b'm', b'p', b'4', b'2', 0x00, 0x00, 0x00,
        0x00,
    ];
    let mp4_clone = mp4_bytes.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mm_addr = listener.local_addr().unwrap();
    let minimax_url = format!("http://{mm_addr}");
    let mm_base_for_resp = minimax_url.clone();
    crate::spawn_task(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mp4 = mp4_clone.clone();
            let base = mm_base_for_resp.clone();
            crate::spawn_task(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]);
                let first_line = raw.lines().next().unwrap_or("GET / HTTP/1.1");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let (status, ct, body) = if path.contains("/v2/video_generation")
                    || path.contains("/v1/video_generation")
                {
                    (
                        200,
                        "application/json",
                        serde_json::to_vec(
                            &json!({"task_id": "mm-task-1", "base_resp": {"status_code": 0}}),
                        )
                        .unwrap(),
                    )
                } else if path.contains("/v2/query/video_generation")
                    || path.contains("/v1/query/video_generation")
                {
                    (
                        200,
                        "application/json",
                        serde_json::to_vec(&json!({
                            "status": "Success",
                            "file_id": "mm-file-42",
                            "base_resp": {"status_code": 0}
                        }))
                        .unwrap(),
                    )
                } else if path.contains("/v1/files/retrieve") {
                    (
                        200,
                        "application/json",
                        serde_json::to_vec(&json!({
                            "file": {"download_url": format!("{base}/clip.mp4")},
                            "base_resp": {"status_code": 0}
                        }))
                        .unwrap(),
                    )
                } else if path.contains("/clip.mp4") {
                    (200, "video/mp4", mp4)
                } else {
                    (404, "text/plain", b"not found".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });

    let doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "providers": [{
            "provider_id": "minimax",
            "display_name": "MiniMax",
            "protocol": "openai",
            "base_url": format!("{minimax_url}/v1")
        }],
        "provider_accesses": [{
            "provider_access_id": "acc_mm",
            "provider_id": "minimax",
            "enabled": true
        }],
        "connections": [{
            "connection_id": "conn_mm",
            "provider_access_id": "acc_mm",
            "provider_id": "minimax",
            "base_url": format!("{minimax_url}/v1"),
            "protocol": "openai",
            "enabled": true
        }],
        "credentials": [{
            "credential_id": "cred_mm",
            "provider_access_id": "acc_mm",
            "provider_id": "minimax",
            "kind": "api_key",
            "enabled": true
        }],
        "offerings": [{
            "offering_id": "off_hailuo_23",
            "provider_access_id": "acc_mm",
            "connection_id": "conn_mm",
            "credential_id": "cred_mm",
            "model": {
                "creator_id": "minimax",
                "model_id": "MiniMax-Hailuo-2.3"
            },
            "wire_model_id": "MiniMax-Hailuo-2.3",
            "capabilities": ["video_gen"],
            "enabled": true,
            "priority": 1
        }],
        "deployments": [{
            "deployment_id": "dep_hailuo_23",
            "offering_id": "off_hailuo_23",
            "connection_id": "conn_mm",
            "credential_id": "cred_mm",
            "wire_model_id": "MiniMax-Hailuo-2.3",
            "enabled": true,
            "priority": 1
        }]
    });

    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeRoutingStore { doc });
    let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
    let receipt = execute_tool_media_generation(
        &routes,
        1,
        "default",
        "generate_video",
        &json!({
            "prompt": "Sunlit bamboo forest breeze",
            "model_id": "MiniMax-Hailuo-2.3"
        }),
    )
    .await
    .expect("MiniMax video with FollowUpFetch should settle cleanly");
    assert_eq!(receipt["ok"], true);
    assert_eq!(receipt["mime"], "video/mp4");
    assert_eq!(receipt["bytes"], mp4_bytes.len());
}

fn count_settled_frames(client: &PushClient, generation_id: &str) -> usize {
    let mut count = 0;
    while let Some(outgoing) = client.try_next() {
        if let crate::push::client::Outgoing::Text(frame) = outgoing {
            if let Ok(parsed) = serde_json::from_str::<Value>(&frame) {
                if parsed["type"] == "media_generation.settled"
                    && parsed["generationId"] == generation_id
                {
                    count += 1;
                }
            }
        }
    }
    count
}

fn make_persisted_job(
    generation_id: &str,
    owner_user_id: i64,
    modality: MediaModality,
    status: MediaGenerationStatus,
    model_id: &str,
    provider_id: &str,
    credential_id: Option<&str>,
    adapter: tofu_contracts::generated_media_generation::MediaProviderAdapter,
    provider_task_id: Option<&str>,
) -> MediaGenerationJob {
    use tofu_contracts::generated_media_generation::{
        MediaQuotaStatus, SubscriptionSource, SubscriptionSourceKind,
    };
    let now_ms = now_millis();
    MediaGenerationJob {
        generation_id: generation_id.to_owned(),
        owner_user_id,
        tenant_id: String::new(),
        conversation_id: None,
        modality,
        status,
        progress_percent: Some(25),
        stage_message: Some("Rendering".to_owned()),
        prompt: "Recovered prompt".to_owned(),
        model_id: model_id.to_owned(),
        creator_id: "google".to_owned(),
        wire_model_id: model_id.to_owned(),
        provider_id: provider_id.to_owned(),
        provider_name: "Provider".to_owned(),
        provider_adapter: adapter,
        execution_protocol: MediaExecutionProtocol::AsyncPoll,
        subscription_source: SubscriptionSource {
            source_kind: SubscriptionSourceKind::Oauth,
            provider_id: provider_id.to_owned(),
            provider_name: "Provider".to_owned(),
            subscription_id: None,
            credential_id: credential_id.map(str::to_owned),
            account_id: None,
            account_alias: None,
            channel_tier: 0,
            quota_status: MediaQuotaStatus::Ok,
            quota_remaining_percent: None,
            overflow_available: false,
            unlocked_modalities: vec![modality],
        },
        params: Map::new(),
        input_refs: Vec::new(),
        provider_task_id: provider_task_id.map(str::to_owned),
        assets: Vec::new(),
        revised_prompt: None,
        response_text: None,
        pricing_estimate: None,
        actual_cost_usd: None,
        currency: Some("USD".to_owned()),
        error: None,
        error_code: None,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
        started_at_ms: Some(now_ms),
        finished_at_ms: None,
    }
}

#[tokio::test]
async fn ensure_recovered_resumes_rendering_job_and_fails_unsupported_poll() {
    use tofu_contracts::generated_media_generation::MediaProviderAdapter;

    let mp4_bytes = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom".to_vec();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let base_for_srv = base_url.clone();
    let mp4_for_srv = mp4_bytes.clone();
    let poll_hits = Arc::new(AtomicUsize::new(0));
    let poll_hits_srv = Arc::clone(&poll_hits);
    crate::spawn_task(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let base = base_for_srv.clone();
            let mp4 = mp4_for_srv.clone();
            let hits = Arc::clone(&poll_hits_srv);
            crate::spawn_task(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]);
                let path = raw
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, ct, body) = if path.contains("operations/veo-rec-1") {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        "application/json",
                        serde_json::to_vec(&json!({
                            "done": true,
                            "response": {
                                "generateVideoResponse": {
                                    "generatedSamples": [{
                                        "video": {"uri": format!("{base}/files/rec.mp4")}
                                    }]
                                }
                            }
                        }))
                        .unwrap(),
                    )
                } else if path.contains("operations/veo-rec-cancel") {
                    (200, "application/json", br#"{"done":false}"#.to_vec())
                } else if path.contains("/files/rec.mp4") {
                    (200, "video/mp4", mp4)
                } else {
                    (404, "text/plain", b"missing".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let gen_store = GenerationStore::open(tmp.path());
    let resumable_job = make_persisted_job(
        "mgen_rec_ok",
        1,
        MediaModality::Video,
        MediaGenerationStatus::Rendering,
        "veo-3.1-generate-preview",
        "oauth_google_gemini",
        Some("cred_gemini"),
        MediaProviderAdapter::GoogleGemini,
        Some("operations/veo-rec-1"),
    );
    gen_store.save_job(&resumable_job).unwrap();

    let cancellable_job = make_persisted_job(
        "mgen_rec_cancel",
        1,
        MediaModality::Video,
        MediaGenerationStatus::Rendering,
        "veo-3.1-generate-preview",
        "oauth_google_gemini",
        Some("cred_gemini"),
        MediaProviderAdapter::GoogleGemini,
        Some("operations/veo-rec-cancel"),
    );
    gen_store.save_job(&cancellable_job).unwrap();

    // Sync-only modality (image on GoogleGemini) has no prepare_poll target -> recovery_unavailable.
    let unsupported_job = make_persisted_job(
        "mgen_rec_unsup",
        1,
        MediaModality::Image,
        MediaGenerationStatus::Rendering,
        "gemini-3.1-flash-image-preview",
        "oauth_google_gemini",
        Some("cred_gemini"),
        MediaProviderAdapter::GoogleGemini,
        Some("resp-sync-1"),
    );
    gen_store.save_job(&unsupported_job).unwrap();

    // Fresh NativeRoutes simulates process restart with empty in-memory runtime.
    let hub = Arc::new(PushHub::new());
    let client = Arc::new(PushClient::new("1".to_owned(), "req-rec".to_owned(), 64));
    let sock_id = hub.register(Arc::clone(&client), hub.generation()).unwrap();
    hub.subscribe(sock_id, "media_generation", "*");
    let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
        doc: sample_v2_doc(&base_url, None),
    }))
    .with_data_dir(tmp.path())
    .with_push_hub(Arc::clone(&hub));

    routes
        .media_generation_runtime()
        .ensure_recovered(&routes, &gen_store)
        .await;

    // Unsupported job settles immediately to Failed(recovery_unavailable).
    let unsup = gen_store.get_job(1, "mgen_rec_unsup").unwrap().unwrap();
    assert_eq!(unsup.status, MediaGenerationStatus::Failed);
    assert_eq!(unsup.error_code.as_deref(), Some("recovery_unavailable"));

    // Resumed job is registered in active cancellation map and can be cancelled.
    let owner1 = owner_ctx(1);
    let cancel_resp = handle(
        &routes,
        &Method::POST,
        "/api/v4/media/generations/mgen_rec_cancel/cancel",
        None,
        &HeaderMap::new(),
        &[],
        Some(&owner1),
        "req-rec-cancel",
    )
    .await
    .unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::OK);
    assert_eq!(
        gen_store
            .get_job(1, "mgen_rec_cancel")
            .unwrap()
            .unwrap()
            .status,
        MediaGenerationStatus::Cancelled
    );

    // Resumable job finishes polling and transitions to Ready.
    let mut recovered_status = MediaGenerationStatus::Rendering;
    for _ in 0..400 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let current = gen_store.get_job(1, "mgen_rec_ok").unwrap().unwrap();
        recovered_status = current.status;
        if recovered_status.is_terminal() {
            assert_eq!(current.assets.len(), 1);
            assert_eq!(current.assets[0].mime_type, "video/mp4");
            break;
        }
    }
    assert_eq!(recovered_status, MediaGenerationStatus::Ready);
    assert_eq!(poll_hits.load(Ordering::SeqCst), 1);

    // Wait for all three terminal settled frames (awaiting asynchronously so
    // post-rename directory `fsync` in `commit_job_async` finishes before
    // checking), then briefly drain to ensure no duplicate settled frames fire.
    let mut counts: HashMap<String, usize> = HashMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while counts.len() < 3 {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            break;
        };
        match tokio::time::timeout(remaining, client.next()).await {
            Ok(crate::push::client::Outgoing::Text(frame)) => {
                let parsed: Value = serde_json::from_str(&frame).unwrap();
                if parsed["type"] == "media_generation.settled" {
                    if let Some(id) = parsed["generationId"].as_str() {
                        *counts.entry(id.to_owned()).or_insert(0) += 1;
                    }
                }
            }
            _ => break,
        }
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    while let Some(outgoing) = client.try_next() {
        if let crate::push::client::Outgoing::Text(frame) = outgoing {
            let parsed: Value = serde_json::from_str(&frame).unwrap();
            if parsed["type"] == "media_generation.settled" {
                if let Some(id) = parsed["generationId"].as_str() {
                    *counts.entry(id.to_owned()).or_insert(0) += 1;
                }
            }
        }
    }
    assert_eq!(counts.get("mgen_rec_ok").copied(), Some(1));
    assert_eq!(counts.get("mgen_rec_cancel").copied(), Some(1));
    assert_eq!(counts.get("mgen_rec_unsup").copied(), Some(1));
}

#[tokio::test]
async fn poll_retries_transient_503_and_429_retry_after_and_fails_fast_on_404() {
    use tofu_contracts::generated_media_generation::MediaProviderAdapter;

    let mp4_bytes = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom".to_vec();
    let transient_hits = Arc::new(AtomicUsize::new(0));
    let permanent_hits = Arc::new(AtomicUsize::new(0));
    let retry_timestamps = Arc::new(Mutex::new(Vec::<std::time::Instant>::new()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let base_srv = base_url.clone();
    let t_hits_srv = Arc::clone(&transient_hits);
    let p_hits_srv = Arc::clone(&permanent_hits);
    let ts_srv = Arc::clone(&retry_timestamps);
    let mp4_srv = mp4_bytes.clone();
    crate::spawn_task(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let base = base_srv.clone();
            let t_hits = Arc::clone(&t_hits_srv);
            let p_hits = Arc::clone(&p_hits_srv);
            let ts = Arc::clone(&ts_srv);
            let mp4 = mp4_srv.clone();
            crate::spawn_task(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]);
                let path = raw
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let reply = if path.contains("operations/flaky") {
                    let attempt = t_hits.fetch_add(1, Ordering::SeqCst);
                    ts.lock().unwrap().push(std::time::Instant::now());
                    match attempt {
                        0 => "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy".as_bytes().to_vec(),
                        1 => "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow".as_bytes().to_vec(),
                        _ => {
                            let body = serde_json::to_vec(&json!({
                                "done": true,
                                "response": {
                                    "generateVideoResponse": {
                                        "generatedSamples": [{
                                            "video": {"uri": format!("{base}/ok.mp4")}
                                        }]
                                    }
                                }
                            })).unwrap();
                            let mut out = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
                            out.extend_from_slice(&body);
                            out
                        }
                    }
                } else if path.contains("operations/gone") {
                    p_hits.fetch_add(1, Ordering::SeqCst);
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\ngone"
                        .to_vec()
                } else {
                    let mut out = format!("HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", mp4.len()).into_bytes();
                    out.extend_from_slice(&mp4);
                    out
                };
                let _ = socket.write_all(&reply).await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let store = GenerationStore::open(tmp.path());
    let adapter = adapter_for(MediaProviderAdapter::GoogleGemini);
    let ctx = AdapterContext {
        base_url: base_url.clone(),
        wire_model_id: "veo-3.1-generate-preview".to_owned(),
        provider_id: "oauth_google_gemini".to_owned(),
        api_key: String::new(),
        use_oauth_bearer: false,
        extra_headers: Vec::new(),
    };

    let mut flaky_job = make_persisted_job(
        "mgen_flaky",
        1,
        MediaModality::Video,
        MediaGenerationStatus::Rendering,
        "veo-3.1-generate-preview",
        "oauth_google_gemini",
        None,
        MediaProviderAdapter::GoogleGemini,
        Some("operations/flaky"),
    );
    store.save_job(&flaky_job).unwrap();
    let poll_req = adapter
        .prepare_poll(&ctx, MediaModality::Video, "operations/flaky")
        .unwrap();
    let (_tx, mut cancel_rx) = watch::channel(false);
    let outcome = poll_async_generation(
        None,
        &store,
        adapter.as_ref(),
        &mut flaky_job,
        &ctx,
        "operations/flaky",
        poll_req,
        Duration::from_secs(10),
        &mut cancel_rx,
    )
    .await;
    match outcome {
        PollLoopOutcome::Ready { assets, .. } => assert_eq!(assets[0].bytes, mp4_bytes),
        other => panic!("expected Ready after transient 503/429 retries, got {other:?}"),
    }
    assert_eq!(transient_hits.load(Ordering::SeqCst), 3);
    let times = retry_timestamps.lock().unwrap().clone();
    assert_eq!(times.len(), 3);
    assert!(
        times[2].duration_since(times[1]) >= Duration::from_millis(850),
        "expected Retry-After: 1 delay between attempt 2 and 3, got {:?}",
        times[2].duration_since(times[1])
    );

    let mut gone_job = make_persisted_job(
        "mgen_gone",
        1,
        MediaModality::Video,
        MediaGenerationStatus::Rendering,
        "veo-3.1-generate-preview",
        "oauth_google_gemini",
        None,
        MediaProviderAdapter::GoogleGemini,
        Some("operations/gone"),
    );
    store.save_job(&gone_job).unwrap();
    let gone_req = adapter
        .prepare_poll(&ctx, MediaModality::Video, "operations/gone")
        .unwrap();
    let gone_outcome = poll_async_generation(
        None,
        &store,
        adapter.as_ref(),
        &mut gone_job,
        &ctx,
        "operations/gone",
        gone_req,
        Duration::from_secs(10),
        &mut cancel_rx,
    )
    .await;
    assert!(matches!(gone_outcome, PollLoopOutcome::Failed { .. }));
    assert_eq!(
        permanent_hits.load(Ordering::SeqCst),
        1,
        "permanent 404 must fail immediately without retrying"
    );
}

#[tokio::test]
async fn empty_api_key_on_non_loopback_last_candidate_fails_without_http() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(FakeRoutingStore {
        doc: sample_v2_doc("http://198.51.100.1:9", None),
    });
    let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
    let owner1 = owner_ctx(1);
    let create_body = serde_json::to_vec(&json!({
        "modality": "image",
        "prompt": "Should fail before sending HTTP",
        "model_id": "gemini-3.1-flash-image-preview",
        "wait": true
    }))
    .unwrap();
    let mut hdrs = HeaderMap::new();
    hdrs.insert("content-type", HeaderValue::from_static("application/json"));
    let started = std::time::Instant::now();
    let resp = handle(
        &routes,
        &Method::POST,
        "/api/v4/media/generations",
        None,
        &hdrs,
        &create_body,
        Some(&owner1),
        "req-no-cred",
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let body = read_body_json(resp).await;
    assert_eq!(body["data"]["status"], "failed");
    assert_eq!(body["data"]["error_code"], "missing_provider_credentials");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "must fail immediately without attempting outbound connect to 198.51.100.1"
    );
}

#[tokio::test]
async fn cancel_invokes_upstream_prepare_cancel_and_publishes_settled_once() {
    let cancel_hits = Arc::new(AtomicUsize::new(0));
    let cancel_hits_srv = Arc::clone(&cancel_hits);
    let saw_runway_version = Arc::new(Mutex::new(false));
    let saw_ver_srv = Arc::clone(&saw_runway_version);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/v1");
    crate::spawn_task(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let hits = Arc::clone(&cancel_hits_srv);
            let saw_ver = Arc::clone(&saw_ver_srv);
            crate::spawn_task(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]);
                let first = raw.lines().next().unwrap_or("GET / HTTP/1.1");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let (status, ct, body) = if method == "POST" && path.contains("/text_to_video") {
                    (200, "application/json", br#"{"id":"rw-task-99"}"#.to_vec())
                } else if method == "DELETE" && path == "/v1/tasks/rw-task-99" {
                    if raw
                        .to_ascii_lowercase()
                        .contains("x-runway-version: 2024-11-06")
                    {
                        *saw_ver.lock().unwrap() = true;
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    (204, "application/json", Vec::new())
                } else if method == "GET" && path == "/v1/tasks/rw-task-99" {
                    (
                        200,
                        "application/json",
                        br#"{"id":"rw-task-99","status":"RUNNING","progress":0.3}"#.to_vec(),
                    )
                } else {
                    (404, "text/plain", b"not found".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });

    let doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "providers": [{
            "provider_id": "runway",
            "display_name": "Runway",
            "protocol": "openai",
            "base_url": base_url
        }],
        "provider_accesses": [{
            "provider_access_id": "acc_rw",
            "provider_id": "runway",
            "enabled": true
        }],
        "connections": [{
            "connection_id": "conn_rw",
            "provider_access_id": "acc_rw",
            "provider_id": "runway",
            "base_url": base_url,
            "protocol": "openai",
            "enabled": true
        }],
        "credentials": [{
            "credential_id": "cred_rw",
            "provider_access_id": "acc_rw",
            "provider_id": "runway",
            "kind": "api_key",
            "enabled": true
        }],
        "offerings": [{
            "offering_id": "off_gen4",
            "provider_access_id": "acc_rw",
            "connection_id": "conn_rw",
            "credential_id": "cred_rw",
            "model": {
                "creator_id": "runway",
                "model_id": "gen4_turbo"
            },
            "wire_model_id": "gen4_turbo",
            "capabilities": ["video_gen"],
            "enabled": true,
            "priority": 1
        }],
        "deployments": [{
            "deployment_id": "dep_gen4",
            "offering_id": "off_gen4",
            "connection_id": "conn_rw",
            "credential_id": "cred_rw",
            "wire_model_id": "gen4_turbo",
            "enabled": true,
            "priority": 1
        }]
    });

    let tmp = tempfile::tempdir().unwrap();
    let hub = Arc::new(PushHub::new());
    let client = Arc::new(PushClient::new(
        "1".to_owned(),
        "req-ws-cancel".to_owned(),
        64,
    ));
    let sock_id = hub.register(Arc::clone(&client), hub.generation()).unwrap();
    hub.subscribe(sock_id, "media_generation", "*");
    let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore { doc }))
        .with_data_dir(tmp.path())
        .with_push_hub(Arc::clone(&hub));
    let owner1 = owner_ctx(1);

    let create_body = serde_json::to_vec(&json!({
        "modality": "video",
        "prompt": "Slow pan across alpine lake",
        "model_id": "gen4_turbo",
        "wait": false
    }))
    .unwrap();
    let mut hdrs = HeaderMap::new();
    hdrs.insert("content-type", HeaderValue::from_static("application/json"));
    let create_resp = handle(
        &routes,
        &Method::POST,
        "/api/v4/media/generations",
        None,
        &hdrs,
        &create_body,
        Some(&owner1),
        "req-rw-create",
    )
    .await
    .unwrap();
    let gen_id = read_body_json(create_resp).await["data"]["generation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Wait until provider_task_id is persisted (Rendering).
    let gen_store = GenerationStore::open(tmp.path());
    for _ in 0..80 {
        if let Some(j) = gen_store.get_job(1, &gen_id).unwrap() {
            if j.provider_task_id.as_deref() == Some("rw-task-99") {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Cancel twice; only 1 upstream DELETE and 1 media_generation.settled must fire.
    for req_id in ["req-rw-cancel-1", "req-rw-cancel-2"] {
        let resp = handle(
            &routes,
            &Method::POST,
            &format!("/api/v4/media/generations/{gen_id}/cancel"),
            None,
            &HeaderMap::new(),
            &[],
            Some(&owner1),
            req_id,
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(read_body_json(resp).await["data"]["status"], "cancelled");
    }

    for _ in 0..80 {
        if cancel_hits.load(Ordering::SeqCst) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(cancel_hits.load(Ordering::SeqCst), 1);
    assert!(*saw_runway_version.lock().unwrap());
    assert_eq!(count_settled_frames(&client, &gen_id), 1);
}
