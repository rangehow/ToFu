use super::*;

#[tokio::test]
async fn resolve_input_refs_roundtrips_api_images_rejects_traversal_and_routes_av_slots() {
    let tmp = tempfile::tempdir().unwrap();
    let uploads = tmp.path().join("uploads");
    let images_dir = uploads.join("images");
    std::fs::create_dir_all(&images_dir).unwrap();
    let png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x01];
    std::fs::write(images_dir.join("gen_42.png"), &png).unwrap();
    std::fs::write(uploads.join("secret.txt"), b"top-secret").unwrap();

    let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore { doc: json!({}) }))
        .with_data_dir(tmp.path().join("data"))
        .with_uploads_dir(&uploads);
    let store = GenerationStore::open(&routes.data_dir());

    let ok_ref = MediaInputRef {
        role: MediaInputRole::ReferenceImage,
        asset_id: None,
        url: Some("/api/images/gen_42.png?v=1".to_owned()),
        data_uri: None,
        mime_type: None,
        name: None,
    };
    let uri = resolve_single_input_ref(&routes, &store, 1, &ok_ref)
        .await
        .unwrap();
    assert_eq!(
        uri,
        format!("data:image/png;base64,{}", STANDARD.encode(&png))
    );

    for bad in [
        "/api/images/../secret.txt",
        "/api/images/%2e%2e%2fsecret.txt",
        "/api/images/%2e%2e%5csecret.txt",
        "/api/images/sub/gen_42.png",
        "/api/images/.",
        "/api/images/..",
    ] {
        let bad_ref = MediaInputRef {
            role: MediaInputRole::ReferenceImage,
            asset_id: None,
            url: Some(bad.to_owned()),
            data_uri: None,
            mime_type: None,
            name: None,
        };
        assert!(
            resolve_single_input_ref(&routes, &store, 1, &bad_ref)
                .await
                .is_err(),
            "traversal ref {bad} must be rejected"
        );
    }

    let refs = vec![
        MediaInputRef {
            role: MediaInputRole::ReferenceImage,
            asset_id: None,
            url: None,
            data_uri: Some("data:image/png;base64,AA==".to_owned()),
            mime_type: None,
            name: None,
        },
        MediaInputRef {
            role: MediaInputRole::SourceAudio,
            asset_id: None,
            url: None,
            data_uri: Some("data:audio/mpeg;base64,BB==".to_owned()),
            mime_type: None,
            name: None,
        },
        MediaInputRef {
            role: MediaInputRole::SourceVideo,
            asset_id: None,
            url: None,
            data_uri: Some("data:video/mp4;base64,CC==".to_owned()),
            mime_type: None,
            name: None,
        },
    ];
    let resolved = resolve_media_inputs(&routes, &store, 1, &refs)
        .await
        .unwrap();
    assert_eq!(
        resolved.reference_image_uris,
        vec!["data:image/png;base64,AA=="]
    );
    assert_eq!(
        resolved.source_audio_uris,
        vec!["data:audio/mpeg;base64,BB=="]
    );
    assert_eq!(
        resolved.source_video_uris,
        vec!["data:video/mp4;base64,CC=="]
    );
}

#[tokio::test]
async fn download_remote_assets_blocks_redirect_to_loopback() {
    let secret_hits = Arc::new(AtomicUsize::new(0));
    let secret_hits_srv = Arc::clone(&secret_hits);
    let secret_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let secret_addr = secret_listener.local_addr().unwrap();
    crate::spawn_task(async move {
        while let Ok((mut socket, _)) = secret_listener.accept().await {
            secret_hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
                )
                .await;
        }
    });

    let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect_addr = redirect_listener.local_addr().unwrap();
    crate::spawn_task(async move {
        let (mut socket, _) = redirect_listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let _ = socket.read(&mut buf).await;
        let reply = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{secret_addr}/internal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = socket.write_all(reply.as_bytes()).await;
    });

    let provider_base = format!("http://{redirect_addr}");
    let (_tx, mut cancel_rx) = watch::channel(false);
    let err = download_remote_assets(
        &[RemoteAssetRef {
            url: format!("{provider_base}/asset.png"),
            headers: vec![("Authorization".to_owned(), "Bearer secret".to_owned())],
            mime_hint: Some("image/png".to_owned()),
            duration_s: None,
            revised_prompt: None,
        }],
        &provider_base,
        &mut cancel_rx,
    )
    .await
    .expect_err("302 redirect to 127.0.0.1 must be blocked");
    assert!(
        err.contains("Blocked redirect target"),
        "unexpected redirect error: {err}"
    );
    assert_eq!(secret_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn resolve_route_adapter_context_resolves_oauth_bearers_without_principal() {
    use crate::routes::fernet::seal_bound_secret;
    use tofu_contracts::generated_media_generation::{
        MediaModelCapability, MediaProviderAdapter, MediaQuotaStatus, PricingEstimate,
        SubscriptionSource, SubscriptionSourceKind,
    };

    struct SecretStore {
        secrets: Mutex<HashMap<(i64, String, String), String>>,
    }
    impl ApiStoragePort for SecretStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "model_routing.secret.get" {
                let key = (
                    payload["owner_user_id"].as_i64().unwrap_or(0),
                    payload["tenant_id"].as_str().unwrap_or("").to_owned(),
                    payload["secret_reference"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                );
                if let Some(ct) = self.secrets.lock().unwrap().get(&key).cloned() {
                    return Ok(json!({"ciphertext": ct}));
                }
            }
            Ok(Value::Null)
        }
        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(SecretStore {
        secrets: Mutex::new(HashMap::new()),
    });
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(tmp.path());
    std::fs::create_dir_all(routes.config_dir()).unwrap();
    let future_exp = now_seconds() + 3600.0;
    for (reference, payload) in [
        (
            "oauth_token:codex",
            json!({
                "credential_source": "tofu",
                "access_token": "codex-tool-bearer",
                "account_id": "acct-tool-1",
                "expire": future_exp,
            }),
        ),
        (
            "oauth_token:claude",
            json!({
                "credential_source": "tofu",
                "access_token": "claude-tool-bearer",
                "expire": future_exp,
            }),
        ),
    ] {
        let ct = seal_bound_secret(
            &routes.config_dir(),
            &payload.to_string(),
            crate::routes::providers::MODEL_ROUTING_SECRET_PURPOSE,
            9,
            reference,
        )
        .unwrap();
        store
            .secrets
            .lock()
            .unwrap()
            .insert((9, "tenant-x".to_owned(), reference.to_owned()), ct);
    }

    let make_route = |sub_id: &str| CompiledMediaRoute {
        capability: MediaModelCapability {
            creator_id: sub_id.to_owned(),
            model_id: "m1".to_owned(),
            wire_model_id: "m1".to_owned(),
            display_name: "M1".to_owned(),
            provider_id: format!("oauth_{sub_id}"),
            provider_name: sub_id.to_owned(),
            offering_id: "off-1".to_owned(),
            deployment_id: "dep-1".to_owned(),
            modality: MediaModality::Image,
            capability: "image_gen".to_owned(),
            input_modalities: Vec::new(),
            output_modalities: Vec::new(),
            execution_protocol: MediaExecutionProtocol::Sync,
            provider_adapter: MediaProviderAdapter::Openai,
            supports_edit: false,
            supports_first_last_frame: false,
            supports_lyrics: false,
            supports_instrumental: false,
            supports_native_audio: false,
            parameters: Vec::new(),
            media_profile: None,
            media_pricing: None,
            subscription_source: SubscriptionSource {
                source_kind: SubscriptionSourceKind::Oauth,
                provider_id: format!("oauth_{sub_id}"),
                provider_name: sub_id.to_owned(),
                subscription_id: Some(sub_id.to_owned()),
                credential_id: None,
                account_id: None,
                account_alias: None,
                channel_tier: 0,
                quota_status: MediaQuotaStatus::Ok,
                quota_remaining_percent: None,
                overflow_available: false,
                unlocked_modalities: vec![MediaModality::Image],
            },
            pricing_estimate: PricingEstimate {
                currency: "USD".to_owned(),
                unit: "per_image".to_owned(),
                unit_price: None,
                estimated_cost: None,
                tier: None,
                estimated: false,
                pricing_known: false,
                included_in_subscription: true,
            },
            priority: 1,
        },
        base_url: "https://api.example.invalid/v1".to_owned(),
        protocol: "openai".to_owned(),
        connection_id: "c1".to_owned(),
        provider_access_id: "a1".to_owned(),
        credential_id: "cr1".to_owned(),
        credential_kind: "oauth".to_owned(),
        secret_reference: String::new(),
        account_secret_reference: None,
        account_id: None,
        extra_headers: Vec::new(),
    };

    let empty_doc = Map::new();
    let codex_ctx = resolve_route_adapter_context(
        &routes,
        9,
        "tenant-x",
        None,
        &empty_doc,
        &make_route("codex"),
    )
    .await;
    assert_eq!(codex_ctx.api_key, "codex-tool-bearer");
    assert!(codex_ctx
        .extra_headers
        .iter()
        .any(|(k, v)| k == "chatgpt-account-id" && v == "acct-tool-1"));

    let claude_ctx = resolve_route_adapter_context(
        &routes,
        9,
        "tenant-x",
        None,
        &empty_doc,
        &make_route("claude"),
    )
    .await;
    assert_eq!(claude_ctx.api_key, "claude-tool-bearer");
}

#[tokio::test]
async fn media_generations_isolates_owner_tenant_cooldowns_and_hydrates_supply_ledger() {
    use tofu_contracts::generated_media_generation::MediaQuotaStatus;
    use tofu_model_routing::health::HealthTarget;
    use tofu_resource_fabric::supply::{SupplyHealthLedger, SUPPLY_HEALTH_NAMESPACE};

    struct LedgerRoutingStore {
        doc: Value,
        records: Mutex<HashMap<(String, String), Value>>,
    }

    impl ApiStoragePort for LedgerRoutingStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "model_routing.get" => Ok(json!({ "document": self.doc })),
                "record.get" => {
                    let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                    let key = payload["key"].as_str().unwrap_or("").to_owned();
                    if let Some(val) = self.records.lock().unwrap().get(&(ns.clone(), key.clone()))
                    {
                        return Ok(
                            json!({ "namespace": ns, "key": key, "value": val, "version": 1 }),
                        );
                    }
                    Ok(Value::Null)
                }
                _ => Ok(json!({})),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    let png_bytes: Vec<u8> = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x08, 0x02, 0x00, 0x00, 0x00,
    ];
    let b64 = STANDARD.encode(&png_bytes);
    let ok_body = serde_json::to_vec(&json!({
        "candidates": [{
            "content": {
                "parts": [{ "inlineData": { "mimeType": "image/png", "data": b64 } }]
            }
        }]
    }))
    .unwrap();

    let primary_hits = Arc::new(AtomicUsize::new(0));
    let ph = Arc::clone(&primary_hits);
    let primary_ok = ok_body.clone();
    let primary_url = spawn_mock_http_server(move |_m, _p| {
        let n = ph.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            (
                402,
                "application/json",
                br#"{"error":{"message":"insufficient credits"}}"#.to_vec(),
            )
        } else {
            (200, "application/json", primary_ok.clone())
        }
    })
    .await;
    let ov_hits = Arc::new(AtomicUsize::new(0));
    let oh = Arc::clone(&ov_hits);
    let ov_url = spawn_mock_http_server(move |_m, _p| {
        oh.fetch_add(1, Ordering::SeqCst);
        (200, "application/json", ok_body.clone())
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(LedgerRoutingStore {
        doc: sample_v2_doc(&ov_url, Some(&primary_url)),
        records: Mutex::new(HashMap::new()),
    });
    let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_data_dir(tmp.path());

    let mut owner1_t1 = owner_ctx(1);
    owner1_t1.tenant_id = Some("t1".to_owned());
    let create_body = serde_json::to_vec(&json!({
        "modality": "image",
        "prompt": "Warm sunlight over cedar table",
        "model_id": "gemini-3.1-flash-image-preview",
        "wait": true
    }))
    .unwrap();
    let mut hdrs = HeaderMap::new();
    hdrs.insert("content-type", HeaderValue::from_static("application/json"));

    // Owner 1 in tenant t1 hits 402 payment_required on primary and overflows to companion credit.
    let resp = handle(
        &routes,
        &Method::POST,
        "/api/v4/media/generations",
        None,
        &hdrs,
        &create_body,
        Some(&owner1_t1),
        "req-media-iso-1",
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let created = read_body_json(resp).await;
    assert_eq!(created["data"]["status"], "ready");
    assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
    assert_eq!(ov_hits.load(Ordering::SeqCst), 1);

    let primary_status = |compiled: &[CompiledMediaRoute]| {
        compiled
            .iter()
            .find(|r| {
                r.capability.model_id == "gemini-3.1-flash-image-preview"
                    && r.capability.provider_id == "sub_credit_google_gemini"
            })
            .expect("primary route present")
            .capability
            .subscription_source
            .quota_status
    };

    let (_, c_1_t1, _) = compile_owner_capabilities(&routes, 1, "t1").await.unwrap();
    let (_, c_2_t1, _) = compile_owner_capabilities(&routes, 2, "t1").await.unwrap();
    let (_, c_1_t2, _) = compile_owner_capabilities(&routes, 1, "t2").await.unwrap();
    assert_eq!(primary_status(&c_1_t1), MediaQuotaStatus::Cooldown);
    assert_eq!(
        primary_status(&c_2_t1),
        MediaQuotaStatus::Ok,
        "owner 1 cooldown must not leak to owner 2"
    );
    assert_eq!(
        primary_status(&c_1_t2),
        MediaQuotaStatus::Ok,
        "tenant t1 cooldown must not leak to tenant t2"
    );
    let target = HealthTarget::new("credential", "cred_gemini_credit", "");
    let now_s = now_seconds();
    {
        let shared = routes.route_health.lock().unwrap();
        assert!(shared.target_unavailable_for_owner("t1", 1, &target, now_s));
        assert!(!shared.target_unavailable_for_owner("t1", 2, &target, now_s));
        assert!(!shared.target_unavailable_for_owner("t2", 1, &target, now_s));
    }

    // Success on owner 2 in tenant t1 clears owner 2's cooldown without touching owner 1.
    routes.record_route_failure("t1", 2, target.clone(), "subscription_account", None, now_s);
    assert_eq!(
        primary_status(
            &compile_owner_capabilities(&routes, 2, "t1")
                .await
                .unwrap()
                .1
        ),
        MediaQuotaStatus::Cooldown
    );
    let primary_route = c_2_t1
        .iter()
        .find(|r| {
            r.capability.model_id == "gemini-3.1-flash-image-preview"
                && r.capability.provider_id == "sub_credit_google_gemini"
        })
        .unwrap();
    record_media_route_success(&routes.route_health, "t1", 2, primary_route);
    assert_eq!(
        primary_status(
            &compile_owner_capabilities(&routes, 2, "t1")
                .await
                .unwrap()
                .1
        ),
        MediaQuotaStatus::Ok
    );
    assert_eq!(
        primary_status(
            &compile_owner_capabilities(&routes, 1, "t1")
                .await
                .unwrap()
                .1
        ),
        MediaQuotaStatus::Cooldown
    );

    // Durable SupplyHealthLedger exhaustion is hydrated on a fresh NativeRoutes for owner 3 only.
    let now_ms = now_millis();
    let mut ledger = SupplyHealthLedger::default();
    ledger.record_quota_exhausted_until(
        SupplyHealthLedger::credential_supply_id(
            "sub_credit_google_gemini",
            "cred_gemini_credit",
            "",
        ),
        "quota exhausted",
        Some(now_ms + 3 * 86_400_000),
        now_ms,
    );
    store.records.lock().unwrap().insert(
        (
            SUPPLY_HEALTH_NAMESPACE.to_owned(),
            SupplyHealthLedger::storage_key(3),
        ),
        serde_json::to_value(&ledger).unwrap(),
    );
    let fresh_routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
        .with_data_dir(tmp.path());
    let (_, c_3_t1, _) = compile_owner_capabilities(&fresh_routes, 3, "t1")
        .await
        .unwrap();
    let (_, c_4_t1, _) = compile_owner_capabilities(&fresh_routes, 4, "t1")
        .await
        .unwrap();
    assert_eq!(
        primary_status(&c_3_t1),
        MediaQuotaStatus::Cooldown,
        "fresh NativeRoutes must hydrate exhausted SupplyHealthLedger entry for owner 3"
    );
    assert_eq!(primary_status(&c_4_t1), MediaQuotaStatus::Ok);

    // Selecting a generation for owner 3 routes directly to companion credit without hitting primary.
    let mut owner3_t1 = owner_ctx(3);
    owner3_t1.tenant_id = Some("t1".to_owned());
    let before_primary = primary_hits.load(Ordering::SeqCst);
    let resp3 = handle(
        &fresh_routes,
        &Method::POST,
        "/api/v4/media/generations",
        None,
        &hdrs,
        &create_body,
        Some(&owner3_t1),
        "req-media-ledger-3",
    )
    .await
    .unwrap();
    assert_eq!(resp3.status(), StatusCode::OK);
    let created3 = read_body_json(resp3).await;
    assert_eq!(created3["data"]["status"], "ready");
    assert_eq!(
        primary_hits.load(Ordering::SeqCst),
        before_primary,
        "exhausted primary in SupplyHealthLedger must not be attempted before healthy overflow"
    );
}

#[test]
fn local_image_file_to_data_uri_rejects_symlink_directory_and_oversized_file() {
    let tmp = tempfile::tempdir().unwrap();
    let regular = tmp.path().join("ok.png");
    std::fs::write(&regular, b"\x89PNG\r\n\x1a\n12345678").unwrap();
    let dir = tmp.path().join("dir");
    std::fs::create_dir(&dir).unwrap();

    assert!(local_image_file_to_data_uri(&regular)
        .unwrap()
        .starts_with("data:"));
    let dir_err = local_image_file_to_data_uri(&dir).expect_err("directory must be rejected");
    assert!(
        dir_err.contains("regular file"),
        "unexpected directory error: {dir_err}"
    );

    #[cfg(unix)]
    {
        let link = tmp.path().join("link.png");
        std::os::unix::fs::symlink(&regular, &link).unwrap();
        let err = local_image_file_to_data_uri(&link).expect_err("symlink must be rejected");
        assert!(err.contains("symlink"), "unexpected symlink error: {err}");
    }

    let err = local_image_file_to_data_uri_with_limit(&regular, 8)
        .expect_err("oversized file must be rejected");
    assert!(err.contains("exceeds"), "unexpected size error: {err}");

    let sparse = tmp.path().join("sparse.png");
    let sparse_file = std::fs::File::create(&sparse).unwrap();
    sparse_file
        .set_len((MAX_MEDIA_ASSET_BYTES + 1) as u64)
        .unwrap();
    drop(sparse_file);
    let sparse_err = local_image_file_to_data_uri(&sparse)
        .expect_err("file above MAX_MEDIA_ASSET_BYTES must be rejected");
    assert!(
        sparse_err.contains("exceeds"),
        "unexpected sparse error: {sparse_err}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn tool_media_fs_helpers_reject_symlink_ancestors_and_destinations() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target_file = outside.path().join("secret.bin");
    std::fs::write(&target_file, b"keep-me").unwrap();

    let nested = tmp.path().join("a").join("b").join("out.bin");
    write_file_no_symlinks(&nested, b"first").unwrap();
    assert_eq!(std::fs::read(&nested).unwrap(), b"first");
    write_file_no_symlinks(&nested, b"second").unwrap();
    assert_eq!(std::fs::read(&nested).unwrap(), b"second");

    let file_link = tmp.path().join("link.bin");
    std::os::unix::fs::symlink(&target_file, &file_link).unwrap();
    let err = write_file_no_symlinks(&file_link, b"overwrite").unwrap_err();
    assert!(err.contains("symlink"), "unexpected error: {err}");
    assert_eq!(std::fs::read(&target_file).unwrap(), b"keep-me");

    let dangling_target = outside.path().join("created.bin");
    let dangling_link = tmp.path().join("dangling.bin");
    std::os::unix::fs::symlink(&dangling_target, &dangling_link).unwrap();
    let err = write_file_no_symlinks(&dangling_link, b"nope").unwrap_err();
    assert!(err.contains("symlink"), "unexpected error: {err}");
    assert!(!dangling_target.exists());

    let dir_link = tmp.path().join("dir_link");
    std::os::unix::fs::symlink(outside.path(), &dir_link).unwrap();
    let via_dir_link = dir_link.join("sub").join("out.bin");
    let err = write_file_no_symlinks(&via_dir_link, b"nope").unwrap_err();
    assert!(err.contains("symlink"), "unexpected error: {err}");
    assert!(!outside.path().join("sub").exists());

    let store = Arc::new(FakeRoutingStore { doc: json!({}) });
    let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
    let img_err = execute_tool_media_generation(
        &routes,
        1,
        "default",
        "generate_image",
        &json!({
            "prompt": "test",
            "output_path": file_link.to_string_lossy()
        }),
    )
    .await
    .unwrap_err();
    assert!(img_err.contains("symlink"), "unexpected error: {img_err}");

    let ref_err = execute_tool_media_generation(
        &routes,
        1,
        "default",
        "generate_image",
        &json!({
            "prompt": "test",
            "reference_images": [file_link.to_string_lossy()]
        }),
    )
    .await
    .unwrap_err();
    assert!(ref_err.contains("symlink"), "unexpected error: {ref_err}");

    let speech_err = execute_tool_media_generation(
        &routes,
        1,
        "default",
        "generate_speech",
        &json!({
            "text": "hello",
            "output_path": via_dir_link.to_string_lossy()
        }),
    )
    .await
    .unwrap_err();
    assert!(
        speech_err.contains("symlink"),
        "unexpected error: {speech_err}"
    );
}

#[test]
fn parse_retry_after_delay_matches_canonical_rate_limit_parser() {
    let mut hdrs = HashMap::new();
    assert_eq!(parse_retry_after_delay(&hdrs, 100), None);

    hdrs.insert("retry-after".to_owned(), "0".to_owned());
    assert_eq!(parse_retry_after_delay(&hdrs, 100), Some(Duration::ZERO));

    hdrs.insert("retry-after".to_owned(), "  12  ".to_owned());
    assert_eq!(
        parse_retry_after_delay(&hdrs, 100),
        Some(Duration::from_secs(12))
    );

    hdrs.insert("retry-after".to_owned(), "1.5".to_owned());
    assert_eq!(
        parse_retry_after_delay(&hdrs, 100),
        Some(Duration::from_millis(1_500))
    );

    hdrs.clear();
    hdrs.insert("Retry-After".to_owned(), " 2.25 ".to_owned());
    assert_eq!(
        parse_retry_after_delay(&hdrs, 100),
        Some(Duration::from_millis(2_250))
    );

    let base = crate::static_http::parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
    hdrs.clear();
    hdrs.insert(
        "retry-after".to_owned(),
        "Sun, 06 Nov 1994 08:49:47 GMT".to_owned(),
    );
    assert_eq!(
        parse_retry_after_delay(&hdrs, base),
        Some(Duration::from_secs(10))
    );
    hdrs.insert(
        "retry-after".to_owned(),
        "Sun, 06 Nov 1994 08:49:47 UTC".to_owned(),
    );
    assert_eq!(
        parse_retry_after_delay(&hdrs, base),
        Some(Duration::from_secs(10))
    );
    hdrs.insert(
        "retry-after".to_owned(),
        "Sun, 06 Nov 1994 08:49:27 GMT".to_owned(),
    );
    assert_eq!(parse_retry_after_delay(&hdrs, base), Some(Duration::ZERO));

    hdrs.insert("retry-after".to_owned(), u64::MAX.to_string());
    assert_eq!(
        parse_retry_after_delay(&hdrs, 100),
        Some(Duration::from_secs(u64::MAX))
    );
    hdrs.insert("retry-after".to_owned(), "7".to_owned());
    assert_eq!(
        parse_retry_after_delay(&hdrs, i64::MAX),
        Some(Duration::from_secs(7))
    );

    for invalid in ["", "   ", "-5", "NaN", "inf", "not-a-date"] {
        hdrs.insert("retry-after".to_owned(), invalid.to_owned());
        assert_eq!(
            parse_retry_after_delay(&hdrs, 100),
            None,
            "expected None for Retry-After={invalid:?}"
        );
    }
}

#[tokio::test]
async fn media_asset_and_legacy_image_reads_reject_symlinks_and_oversized_sparse_files() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let uploads = tmp.path().join("uploads");
    let images_dir = uploads.join("images");
    std::fs::create_dir_all(&images_dir).unwrap();
    let png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x01];
    let real_legacy = images_dir.join("real.png");
    std::fs::write(&real_legacy, &png).unwrap();
    let outside_png = outside.path().join("secret.png");
    std::fs::write(&outside_png, &png).unwrap();

    let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore { doc: json!({}) }))
        .with_data_dir(tmp.path().join("data"))
        .with_uploads_dir(&uploads);
    let store = GenerationStore::open(&routes.data_dir());
    let saved = store
        .save_asset(
            1,
            "gen_1",
            MediaModality::Image,
            &png,
            Some("image/png"),
            None,
            1000,
        )
        .unwrap();
    let (_, blob_path) = store.read_asset(1, &saved.asset_id).unwrap().unwrap();

    // 1. Legacy image symlink (even inside images_dir) and oversized sparse file rejected.
    #[cfg(unix)]
    {
        let internal_link = images_dir.join("link.png");
        std::os::unix::fs::symlink(&real_legacy, &internal_link).unwrap();
        let link_ref = MediaInputRef {
            role: MediaInputRole::ReferenceImage,
            asset_id: None,
            url: Some("/api/images/link.png".to_owned()),
            data_uri: None,
            mime_type: None,
            name: None,
        };
        let err = resolve_single_input_ref(&routes, &store, 1, &link_ref)
            .await
            .expect_err("legacy image symlink must be rejected");
        assert!(err.contains("symlink"), "unexpected legacy link err: {err}");
    }
    let sparse_legacy = images_dir.join("sparse.png");
    std::fs::File::create(&sparse_legacy)
        .unwrap()
        .set_len((MAX_MEDIA_ASSET_BYTES + 1) as u64)
        .unwrap();
    let sparse_ref = MediaInputRef {
        role: MediaInputRole::ReferenceImage,
        asset_id: None,
        url: Some("/uploads/images/sparse.png".to_owned()),
        data_uri: None,
        mime_type: None,
        name: None,
    };
    let err = resolve_single_input_ref(&routes, &store, 1, &sparse_ref)
        .await
        .expect_err("oversized sparse legacy image must be rejected");
    assert!(
        err.contains("exceeds"),
        "unexpected legacy sparse err: {err}"
    );

    // 2. Stored asset blob replaced with symlink is rejected on input resolution and AssetGet.
    let asset_ref = MediaInputRef {
        role: MediaInputRole::ReferenceImage,
        asset_id: Some(saved.asset_id.clone()),
        url: None,
        data_uri: None,
        mime_type: None,
        name: None,
    };
    #[cfg(unix)]
    {
        std::fs::remove_file(&blob_path).unwrap();
        std::os::unix::fs::symlink(&outside_png, &blob_path).unwrap();
        let err = resolve_single_input_ref(&routes, &store, 1, &asset_ref)
            .await
            .expect_err("symlinked asset blob must be rejected");
        assert!(err.contains("symlink"), "unexpected asset link err: {err}");

        let principal = crate::auth::local_admin_context();
        let resp = handle(
            &routes,
            &Method::GET,
            &format!("/api/v4/media/assets/{}", saved.asset_id),
            None,
            &HeaderMap::new(),
            &[],
            Some(&principal),
            "mg-asset-link",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // 3. Stored asset blob replaced with oversized sparse file is rejected.
    let _ = std::fs::remove_file(&blob_path);
    std::fs::File::create(&blob_path)
        .unwrap()
        .set_len((MAX_MEDIA_ASSET_BYTES + 1) as u64)
        .unwrap();
    let err = resolve_single_input_ref(&routes, &store, 1, &asset_ref)
        .await
        .expect_err("oversized sparse asset blob must be rejected");
    assert!(
        err.contains("exceeds"),
        "unexpected asset sparse err: {err}"
    );

    // 4. Persisted asset read helper (run_unified_generation_and_wait) enforces same bounds.
    let err = read_persisted_asset_bytes(&store, 1, &saved.asset_id)
        .expect_err("read_persisted_asset_bytes must reject oversized sparse blob");
    assert!(
        err.contains("exceeds"),
        "unexpected persisted sparse err: {err}"
    );
    #[cfg(unix)]
    {
        std::fs::remove_file(&blob_path).unwrap();
        std::os::unix::fs::symlink(&outside_png, &blob_path).unwrap();
        let err = read_persisted_asset_bytes(&store, 1, &saved.asset_id)
            .expect_err("read_persisted_asset_bytes must reject symlinked blob");
        assert!(
            err.contains("symlink"),
            "unexpected persisted link err: {err}"
        );
    }
    let _ = std::fs::remove_file(&blob_path);
    std::fs::write(&blob_path, &png).unwrap();
    assert_eq!(
        read_persisted_asset_bytes(&store, 1, &saved.asset_id).unwrap(),
        png
    );

    // 5. Tampered traversal filename (InvalidData) returns NOT_FOUND on AssetGet.
    let meta_path = blob_path.with_file_name(format!("{}.meta.json", saved.asset_id));
    let mut tampered = saved.clone();
    tampered.filename = "../secret.png".to_owned();
    std::fs::write(&meta_path, serde_json::to_vec(&tampered).unwrap()).unwrap();
    let principal = crate::auth::local_admin_context();
    let resp = handle(
        &routes,
        &Method::GET,
        &format!("/api/v4/media/assets/{}", saved.asset_id),
        None,
        &HeaderMap::new(),
        &[],
        Some(&principal),
        "mg-asset-traversal",
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[test]
fn is_loopback_base_handles_ipv4_mapped_ipv6_loopback() {
    assert!(is_loopback_base("http://127.0.0.1:8000/v1"));
    assert!(is_loopback_base("http://127.0.0.2:8000/v1"));
    assert!(is_loopback_base("http://[::1]:8000/v1"));
    assert!(is_loopback_base("http://[::ffff:127.0.0.1]:8000/v1"));
    assert!(!is_loopback_base("http://[::ffff:10.0.0.1]:8000/v1"));
    assert!(!is_loopback_base("https://api.example.com/v1"));
}

/// Loopback mock that consumes the complete POST request (headers + body),
/// counts the billable dispatch, then closes the connection without writing
/// a response (post-POST EOF).
async fn spawn_post_then_eof_mock_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    crate::spawn_task(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let hits_c = Arc::clone(&hits_srv);
            crate::spawn_task(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&raw[..pos]).to_ascii_lowercase();
                            content_len = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len() >= end + content_len {
                            break;
                        }
                    }
                }
                if let Some(end) = header_end {
                    if raw.len() >= end + content_len {
                        hits_c.fetch_add(1, Ordering::SeqCst);
                    }
                }
                drop(socket);
            });
        }
    });
    (format!("http://{addr}"), hits)
}

fn sample_png_b64() -> String {
    STANDARD.encode([
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x08, 0x02, 0x00, 0x00, 0x00,
    ])
}

#[tokio::test]
async fn host_http_429_fails_without_fallback_and_preserves_unknown_cost() {
    let primary_hits = Arc::new(AtomicUsize::new(0));
    let ph = Arc::clone(&primary_hits);
    let primary_url = spawn_mock_http_server(move |_m, _p| {
        ph.fetch_add(1, Ordering::SeqCst);
        (
            429,
            "application/json",
            br#"{"error":{"message":"rate limited"}}"#.to_vec(),
        )
    })
    .await;

    let fallback_hits = Arc::new(AtomicUsize::new(0));
    let fh = Arc::clone(&fallback_hits);
    let png_b64 = sample_png_b64();
    let fallback_url = spawn_mock_http_server(move |_m, _p| {
        fh.fetch_add(1, Ordering::SeqCst);
        let body = json!({
            "candidates": [{
                "content": {
                    "parts": [{ "inlineData": { "mimeType": "image/png", "data": png_b64 } }]
                }
            }],
            "cost_usd": 0.04
        });
        (200, "application/json", serde_json::to_vec(&body).unwrap())
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data_no_fallback_on_429");
    let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
        doc: sample_v2_doc(&fallback_url, Some(&primary_url)),
    }))
    .with_data_dir(&data_dir);
    let err = execute_tool_media_generation(
        &routes,
        1,
        "default",
        "generate_image",
        &json!({
            "prompt": "429 must fail without replaying a fallback candidate",
            "model_id": "gemini-3.1-flash-image-preview"
        }),
    )
    .await
    .expect_err("HTTP 429 must fail without sending the fallback candidate");
    assert_eq!(
        primary_hits.load(Ordering::SeqCst),
        1,
        "429 primary candidate must be dispatched exactly once"
    );
    assert_eq!(
        fallback_hits.load(Ordering::SeqCst),
        0,
        "single authorized request must NOT send a fallback candidate after 429"
    );
    assert!(
        err.starts_with("media_provider_not_delivered:"),
        "429 is a provably unbilled rejection: {err}"
    );
    assert!(
        !data_dir
            .join("media_generations/owner_1/ledger.jsonl")
            .exists(),
        "unknown cost failure must not write a spend ledger entry"
    );
    let jobs = GenerationStore::open(&data_dir)
        .list_jobs(1, None, None, None, 20)
        .unwrap()
        .0;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status.as_str(), "failed");
    assert_eq!(
        jobs[0].actual_cost_usd, None,
        "429 failure must keep actual cost unknown instead of fabricating an estimate"
    );
}

#[tokio::test]
async fn host_post_post_eof_fails_without_fallback_and_preserves_unknown_cost() {
    let (primary_url, primary_hits) = spawn_post_then_eof_mock_server().await;
    let fallback_hits = Arc::new(AtomicUsize::new(0));
    let fh = Arc::clone(&fallback_hits);
    let png_b64 = sample_png_b64();
    let fallback_url = spawn_mock_http_server(move |_m, _p| {
        fh.fetch_add(1, Ordering::SeqCst);
        let body = json!({
            "candidates": [{
                "content": {
                    "parts": [{ "inlineData": { "mimeType": "image/png", "data": png_b64 } }]
                }
            }],
            "cost_usd": 0.04
        });
        (200, "application/json", serde_json::to_vec(&body).unwrap())
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data_no_fallback_on_post_eof");
    let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
        doc: sample_v2_doc(&fallback_url, Some(&primary_url)),
    }))
    .with_data_dir(&data_dir);
    let err = execute_tool_media_generation(
        &routes,
        1,
        "default",
        "generate_image",
        &json!({
            "prompt": "post-POST EOF must not replay another candidate",
            "model_id": "gemini-3.1-flash-image-preview"
        }),
    )
    .await
    .expect_err("post-POST EOF must fail without sending the fallback candidate");
    assert_eq!(
        primary_hits.load(Ordering::SeqCst),
        1,
        "EOF primary candidate must receive the POST exactly once"
    );
    assert_eq!(
        fallback_hits.load(Ordering::SeqCst),
        0,
        "single authorized request must NOT send a fallback candidate after post-POST EOF"
    );
    assert!(
        err.starts_with("delivery_unknown:"),
        "post-POST EOF has unknown billing outcome: {err}"
    );
    assert!(
        !data_dir
            .join("media_generations/owner_1/ledger.jsonl")
            .exists(),
        "ambiguous failure must not write a spend ledger entry"
    );
    let jobs = GenerationStore::open(&data_dir)
        .list_jobs(1, None, None, None, 20)
        .unwrap()
        .0;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status.as_str(), "failed");
    assert_eq!(
        jobs[0].actual_cost_usd, None,
        "ambiguous post-POST EOF must preserve unknown cost, never fallback cost"
    );
}

#[tokio::test]
async fn blank_speech_segments_fail_full_precheck_before_any_provider_call() {
    let mut pcm_bytes = Vec::with_capacity(2400);
    for i in 0..1200usize {
        let t = i as f64 / 24_000.0;
        let sample = (0.35 * (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 32767.0) as i16;
        pcm_bytes.extend_from_slice(&sample.to_le_bytes());
    }
    let pcm_b64 = STANDARD.encode(&pcm_bytes);
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let base_url = spawn_mock_http_server(move |_m, _p| {
        hits_srv.fetch_add(1, Ordering::SeqCst);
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
    })
    .await;

    for (label, segments) in [
        (
            "blank_second",
            json!([
                { "id": "s1", "text": "Opening narration." },
                { "id": "s2", "text": "   \t  " }
            ]),
        ),
        (
            "blank_first",
            json!([
                { "id": "s1", "text": "\n  " },
                { "id": "s2", "text": "Second narration." }
            ]),
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join(format!("data_{label}"));
        let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
            doc: sample_v2_doc(&base_url, None),
        }))
        .with_data_dir(&data_dir);
        let speech_out = tmp
            .path()
            .join(format!("out_{label}"))
            .join("narration.wav");
        let err = execute_tool_media_generation(
            &routes,
            1,
            "default",
            "generate_speech",
            &json!({
                "segments": segments,
                "output_path": speech_out.to_string_lossy()
            }),
        )
        .await
        .expect_err("blank speech segment must fail before any provider send");
        assert!(
            err.starts_with("media_provider_not_delivered:"),
            "case {label}: blank segment is a pre-send rejection: {err}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "case {label}: blank segment precheck must send ZERO provider requests"
        );
        assert!(
            !speech_out.exists(),
            "case {label}: must not write output wav"
        );
        assert!(!speech_out.with_extension("srt").exists());
        assert!(!speech_out.with_extension("vtt").exists());
        assert!(
            !data_dir
                .join("media_generations/owner_1/ledger.jsonl")
                .exists(),
            "case {label}: blank precheck must not write ledger"
        );
        let jobs = GenerationStore::open(&data_dir)
            .list_jobs(1, None, None, None, 20)
            .unwrap()
            .0;
        assert!(
            jobs.is_empty(),
            "case {label}: blank segment precheck must not create a generation job"
        );
    }
}

#[tokio::test]
async fn host_pre_send_connect_failure_still_overflows_to_companion_candidate() {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed.local_addr().unwrap();
    drop(closed);
    let primary_url = format!("http://{closed_addr}");

    let fallback_hits = Arc::new(AtomicUsize::new(0));
    let fh = Arc::clone(&fallback_hits);
    let png_b64 = sample_png_b64();
    let fallback_url = spawn_mock_http_server(move |_m, _p| {
        fh.fetch_add(1, Ordering::SeqCst);
        let body = json!({
            "candidates": [{
                "content": {
                    "parts": [{ "inlineData": { "mimeType": "image/png", "data": png_b64 } }]
                }
            }],
            "cost_usd": 0.04
        });
        (200, "application/json", serde_json::to_vec(&body).unwrap())
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data_pre_send_overflow");
    let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
        doc: sample_v2_doc(&fallback_url, Some(&primary_url)),
    }))
    .with_data_dir(&data_dir);
    let receipt = execute_tool_media_generation(
        &routes,
        1,
        "default",
        "generate_image",
        &json!({
            "prompt": "pre-send connect failure may overflow",
            "model_id": "gemini-3.1-flash-image-preview"
        }),
    )
    .await
    .expect("provably pre-send connect failure must still overflow");
    assert_eq!(receipt["provider"], "oauth_google_gemini");
    assert_eq!(
        fallback_hits.load(Ordering::SeqCst),
        1,
        "pre-send connect failure must dispatch the companion candidate exactly once"
    );
    let jobs = GenerationStore::open(&data_dir)
        .list_jobs(1, None, None, None, 20)
        .unwrap()
        .0;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status.as_str(), "ready");
}

#[tokio::test]
async fn empty_or_missing_speech_input_fails_with_not_delivered_prefix_before_side_effects() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let base_url = spawn_mock_http_server(move |_m, _p| {
        hits_srv.fetch_add(1, Ordering::SeqCst);
        (200, "application/json", br#"{"candidates":[]}"#.to_vec())
    })
    .await;

    for (label, mut args) in [
        ("empty_segments", json!({ "segments": [] })),
        ("missing_input", json!({})),
        ("empty_text", json!({ "text": "" })),
        ("blank_text_only", json!({ "text": " \n\t " })),
        ("empty_prompt", json!({ "prompt": "" })),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join(format!("data_{label}"));
        let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
            doc: sample_v2_doc(&base_url, None),
        }))
        .with_data_dir(&data_dir);
        let speech_out = tmp
            .path()
            .join(format!("out_{label}"))
            .join("narration.wav");
        args["output_path"] = json!(speech_out.to_string_lossy());
        let err = execute_tool_media_generation(&routes, 1, "default", "generate_speech", &args)
            .await
            .expect_err("empty or missing speech input must fail before any provider send");
        assert!(
            err.starts_with("media_provider_not_delivered:"),
            "case {label}: speech input validation must use inner-error prefix: {err}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "case {label}: invalid speech input must send ZERO provider requests"
        );
        assert!(
            !speech_out.exists(),
            "case {label}: must not write output wav"
        );
        assert!(!speech_out.with_extension("srt").exists());
        assert!(!speech_out.with_extension("vtt").exists());
        assert!(
            !data_dir
                .join("media_generations/owner_1/ledger.jsonl")
                .exists(),
            "case {label}: invalid speech input must not write ledger"
        );
        let jobs = GenerationStore::open(&data_dir)
            .list_jobs(1, None, None, None, 20)
            .unwrap()
            .0;
        assert!(
            jobs.is_empty(),
            "case {label}: invalid speech input must not create a generation job"
        );
    }
}

#[test]
fn registered_media_cancel_guard_unregisters_entry_on_drop() {
    let runtime = MediaGenerationRuntime::default();
    {
        let (_rx, _guard) = runtime.register_cancel("gen_raii_drop");
        assert!(runtime.try_register_cancel("gen_raii_drop").is_none());
        assert!(runtime.trigger_cancel("gen_raii_drop"));
    }
    assert!(
        !runtime.trigger_cancel("gen_raii_drop"),
        "dropping RegisteredMediaCancel must remove generation from active_cancels"
    );
    assert!(runtime.try_register_cancel("gen_raii_drop").is_some());
}

#[tokio::test]
async fn start_media_generation_fails_fast_when_initial_commit_fails() {
    let tmp = tempfile::tempdir().unwrap();
    // Place a regular file at `media_generations` so GenerationStore::commit_job
    // cannot create the directory or persist the initial job record.
    std::fs::write(tmp.path().join("media_generations"), b"not-a-dir").unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_cb = Arc::clone(&hits);
    let base_url = spawn_mock_http_server(move |_method, _path| {
        hits_cb.fetch_add(1, Ordering::SeqCst);
        (
            200,
            "application/json",
            json!({"data": [{"b64_json": sample_png_b64()}]})
                .to_string()
                .into_bytes(),
        )
    })
    .await;
    let routes = NativeRoutes::with_store(Arc::new(FakeRoutingStore {
        doc: sample_v2_doc(&base_url, None),
    }))
    .with_data_dir(tmp.path().to_path_buf());
    let err = start_media_generation(
        &routes,
        1,
        "default",
        Some(&owner_ctx(1)),
        CreateMediaGenerationRequest {
            modality: MediaModality::Image,
            prompt: "a red lighthouse".to_owned(),
            model_id: None,
            provider_id: None,
            conversation_id: None,
            params: Map::new(),
            input_refs: Vec::new(),
            wait: Some(false),
        },
    )
    .await
    .expect_err("initial commit failure must reject before spawning paid work");
    assert_eq!(err.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(err.1, "storage_unavailable");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "failed initial commit must never call upstream provider"
    );
}
