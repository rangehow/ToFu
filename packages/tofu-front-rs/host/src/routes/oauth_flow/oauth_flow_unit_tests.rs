use super::*;

#[test]
fn refresh_failure_log_line_is_redacted_to_provider_and_error_class() {
    assert_eq!(
        refresh_failure_log_line("codex", "invalid_grant"),
        "[oauth] credential refresh failed provider=codex error_class=invalid_grant"
    );
    // A raw token or upstream body smuggled into the class field collapses to
    // its identifier characters and can never reach the log verbatim.
    let leaked = refresh_failure_log_line(
        "claude",
        "Bearer sk-ant-SECRET123 refused for refresh_token=rt-SECRET456",
    );
    assert_eq!(
        leaked,
        "[oauth] credential refresh failed provider=claude error_class=other"
    );
    assert_eq!(
        refresh_failure_log_line("codex", "   "),
        "[oauth] credential refresh failed provider=codex error_class=other"
    );
    assert_eq!(
        refresh_failure_log_line("codex", "http_400"),
        "[oauth] credential refresh failed provider=codex error_class=http_400"
    );
    assert_eq!(
        refresh_failure_log_line("colab", "sk-ant-SECRET123"),
        "[oauth] credential refresh failed provider=colab error_class=other"
    );
}

#[test]
fn derive_oauth_account_secret_ref_matches_routing_contract() {
    let aid = "oa_0123456789abcdef0123456789abcdef";
    let secret_ref = derive_oauth_account_secret_ref(None, aid);
    assert_eq!(secret_ref, "oauth_0123456789abcdef0123456789abcdef");
    assert!(is_valid_oauth_account_secret_ref(&secret_ref));

    let existing = json!({
        "secret_reference": "oauth_fedcba9876543210fedcba9876543210"
    });
    assert_eq!(
        derive_oauth_account_secret_ref(Some(&existing), aid),
        "oauth_fedcba9876543210fedcba9876543210"
    );
}

#[test]
fn load_codex_provision_models_reads_real_cache_context_and_efforts() {
    let tmp = std::env::temp_dir().join(format!(
        "tofu-codex-models-test-{}",
        random_hex(8).unwrap_or_else(|_| "1".into())
    ));
    let oauth_dir = tmp.join("oauth");
    std::fs::create_dir_all(&oauth_dir).unwrap();
    std::fs::write(
        oauth_dir.join("codex_models_cache.json"),
        serde_json::to_vec(&json!({
            "models": [
                {
                    "slug": "gpt-6-luna",
                    "display_name": "GPT-6-Luna",
                    "visibility": "list",
                    "priority": 1,
                    "supported_in_api": true,
                    "default_reasoning_level": "low",
                    "supported_reasoning_levels": [
                        {"effort": "low"},
                        {"effort": "medium"},
                        {"effort": "high"},
                        {"effort": "xhigh"},
                        {"effort": "max"},
                        {"effort": "ultra"}
                    ],
                    "input_modalities": ["text", "image"],
                    "context_window": 500000
                },
                {
                    "slug": "gpt-6.3-astra",
                    "display_name": "GPT-6.3-Astra",
                    "visibility": "list",
                    "priority": 2,
                    "supported_in_api": true,
                    "context_window": 1050000
                },
                {
                    "slug": "codex-auto-review",
                    "display_name": "codex-auto-review",
                    "visibility": "hide",
                    "priority": 99,
                    "supported_in_api": true,
                    "context_window": 272000
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let models = load_codex_provision_models(&tmp, "pro", false);
    let _ = std::fs::remove_dir_all(&tmp);
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].model_id, "gpt-6-luna");
    assert_eq!(models[1].model_id, "gpt-6.3-astra");
    assert_eq!(models[0].display_name, "GPT-6-Luna");
    assert_eq!(models[0].context_window, 500_000);
    assert_eq!(
        models[0].capabilities,
        vec![
            "text".to_owned(),
            "vision".to_owned(),
            "thinking".to_owned()
        ]
    );
    let prof = models[0].inference_profile.as_ref().unwrap();
    assert_eq!(prof["reasoning"]["default_effort"], "low");
    assert_eq!(
        prof["reasoning"]["supported_efforts"],
        json!(["low", "medium", "high", "xhigh", "max", "ultra"])
    );
    assert_eq!(prof["responses"]["feature_profile"], "codex");
}

#[test]
fn codex_provision_and_catalog_status_prefer_newest_cache_and_respect_host_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("config");
    let oauth_dir = cfg.join("oauth");
    let host_dir = tmp.path().join("codex-home");
    std::fs::create_dir_all(&oauth_dir).unwrap();
    std::fs::create_dir_all(&host_dir).unwrap();

    let app_cache = oauth_dir.join("codex_models_cache.json");
    let host_cache = host_dir.join("models_cache.json");
    let older = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let newer = UNIX_EPOCH + Duration::from_secs(1_800_000_000);

    let write_with_mtime = |path: &Path, doc: Value, mtime| {
        let file = std::fs::File::create(path).unwrap();
        serde_json::to_writer(&file, &doc).unwrap();
        file.set_modified(mtime).unwrap();
    };

    write_with_mtime(
        &app_cache,
        json!({
            "fetched_at": "2026-12-01T00:00:00Z",
            "etag": "\"app-v1\"",
            "models": [
                {"slug": "gpt-app-old", "visibility": "list", "supported_in_api": true},
                {"slug": "gpt-app-hidden", "visibility": "hide", "supported_in_api": true}
            ]
        }),
        older,
    );
    write_with_mtime(
        &host_cache,
        json!({
            "fetched_at": "2026-12-10T00:00:00Z",
            "etag": "\"host-v2\"",
            "models": [
                {"slug": "gpt-host-new-1", "visibility": "list", "supported_in_api": true},
                {"slug": "gpt-host-new-2", "visibility": "list", "supported_in_api": true},
                {"slug": "gpt-host-noapi", "visibility": "list", "supported_in_api": false}
            ]
        }),
        newer,
    );

    let with_host = codex_cache_candidates_with_host(&cfg, Some(host_cache.clone()));
    let status_host = read_codex_catalog_status_from_candidates(with_host.clone()).unwrap();
    assert_eq!(status_host.source, "local_cli_cache");
    assert_eq!(status_host.model_count, 3);
    assert_eq!(status_host.visible_model_count, 2);
    assert_eq!(status_host.updated_at, json!("2026-12-10T00:00:00Z"));
    assert_eq!(status_host.etag, json!("\"host-v2\""));
    let models_host = load_codex_provision_models_from_candidates(with_host, "pro");
    assert_eq!(models_host[0].model_id, "gpt-host-new-1");

    // Disabling host files keeps the app-owned cache even when older.
    let without_host = codex_cache_candidates_with_host(&cfg, None);
    let status_app = read_codex_catalog_status_from_candidates(without_host.clone()).unwrap();
    assert_eq!(status_app.source, "remote_cache");
    assert_eq!(status_app.model_count, 2);
    assert_eq!(status_app.visible_model_count, 1);
    assert_eq!(status_app.etag, json!("\"app-v1\""));
    let models_app = load_codex_provision_models_from_candidates(without_host, "pro");
    assert_eq!(models_app[0].model_id, "gpt-app-old");

    // When host cache is missing and app cache is only present on host, host supplies it.
    std::fs::remove_file(&app_cache).unwrap();
    let host_only = codex_cache_candidates_with_host(&cfg, Some(host_cache));
    assert_eq!(
        load_codex_provision_models_from_candidates(host_only, "pro")[0].model_id,
        "gpt-host-new-1"
    );
}

#[test]
fn bounded_nofollow_host_provider_and_codex_caches_reject_symlink_fifo_and_oversized() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = tmp.path().join("config");
    let oauth_dir = cfg.join("oauth");
    std::fs::create_dir_all(&oauth_dir).unwrap();

    // read_host_provider_map_sync (claude)
    let claude_path = oauth_dir.join("claude.json");
    assert!(read_host_provider_map_sync(&cfg, 1, "", "claude").is_none());
    let valid_tok = r#"{"access_token":"tok","owner_user_id":1}"#;
    std::fs::write(&claude_path, valid_tok).unwrap();
    assert!(read_host_provider_map_sync(&cfg, 1, "", "claude").is_some());
    assert!(read_host_provider_map_sync(&cfg, 2, "", "claude").is_none());

    let mut oversized_tok = valid_tok.as_bytes().to_vec();
    oversized_tok.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
    std::fs::write(&claude_path, &oversized_tok).unwrap();
    assert!(
        read_host_provider_map_sync(&cfg, 1, "", "claude").is_none(),
        "oversized claude.json must be rejected"
    );
    std::fs::remove_file(&claude_path).unwrap();

    // Codex catalog status and provision models caches
    let missing = tmp.path().join("missing-cache.json");
    assert!(
        read_codex_catalog_status_from_candidates(vec![(missing.clone(), "remote_cache")])
            .is_none()
    );
    let fallback_models =
        load_codex_provision_models_from_candidates(vec![(missing, "remote_cache")], "pro");

    let valid_cache = r#"{"fetched_at":"2026-12-17T00:00:00Z","models":[{"slug":"gpt-custom-sentinel","visibility":"list","supported_in_api":true}]}"#;
    let cache_path = tmp.path().join("valid-cache.json");
    std::fs::write(&cache_path, valid_cache).unwrap();
    assert!(
        read_codex_catalog_status_from_candidates(vec![(cache_path.clone(), "remote_cache")])
            .is_some()
    );
    let loaded = load_codex_provision_models_from_candidates(
        vec![(cache_path.clone(), "remote_cache")],
        "pro",
    );
    assert_eq!(loaded[0].model_id, "gpt-custom-sentinel");

    let oversized_cache = tmp.path().join("oversized-cache.json");
    let mut oversized_bytes = valid_cache.as_bytes().to_vec();
    oversized_bytes.resize(crate::MAX_NATIVE_JSON_BODY_BYTES + 1, b' ');
    std::fs::write(&oversized_cache, &oversized_bytes).unwrap();
    assert!(
        read_codex_catalog_status_from_candidates(vec![(oversized_cache.clone(), "remote_cache")])
            .is_none(),
        "oversized codex catalog cache must be rejected"
    );
    let over_models =
        load_codex_provision_models_from_candidates(vec![(oversized_cache, "remote_cache")], "pro");
    assert_ne!(
        over_models.first().map(|m| m.model_id.as_str()),
        Some("gpt-custom-sentinel"),
        "oversized codex provision cache must be rejected"
    );
    assert_eq!(over_models.len(), fallback_models.len());

    #[cfg(unix)]
    {
        use rustix::fs::{open, Mode, OFlags};

        let outside_tok = tmp.path().join("outside-claude.json");
        std::fs::write(&outside_tok, valid_tok).unwrap();
        std::os::unix::fs::symlink(&outside_tok, &claude_path).unwrap();
        assert!(
            read_host_provider_map_sync(&cfg, 1, "", "claude").is_none(),
            "symlink claude.json must be rejected"
        );
        std::fs::remove_file(&claude_path).unwrap();

        let status = std::process::Command::new("mkfifo")
            .arg(&claude_path)
            .status()
            .unwrap();
        assert!(status.success());
        let cfg_bg = cfg.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(read_host_provider_map_sync(&cfg_bg, 1, "", "claude").is_none());
        });
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(is_none) => assert!(is_none, "FIFO claude.json must be rejected"),
            Err(_) => {
                let _ = open(
                    &claude_path,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = rx.recv_timeout(Duration::from_secs(1));
                panic!("read_host_provider_map_sync blocked on FIFO");
            }
        }

        let link_cache = oauth_dir.join("codex_models_cache.json");
        std::os::unix::fs::symlink(&cache_path, &link_cache).unwrap();
        assert!(
            codex_cache_candidates_with_host(&cfg, None).is_empty(),
            "symlink codex cache must be skipped by candidate discovery"
        );
        assert!(
            read_codex_catalog_status_from_candidates(vec![(link_cache.clone(), "remote_cache")])
                .is_none(),
            "symlink codex cache must be rejected on catalog status read"
        );
        let link_models =
            load_codex_provision_models_from_candidates(vec![(link_cache, "remote_cache")], "pro");
        assert_ne!(
            link_models.first().map(|m| m.model_id.as_str()),
            Some("gpt-custom-sentinel"),
            "symlink codex cache must be rejected on provision read"
        );

        let fifo_cache = tmp.path().join("fifo-cache.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_cache)
            .status()
            .unwrap();
        assert!(status.success());
        let fifo_bg = fifo_cache.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let s =
                read_codex_catalog_status_from_candidates(vec![(fifo_bg.clone(), "remote_cache")])
                    .is_none();
            let m =
                load_codex_provision_models_from_candidates(vec![(fifo_bg, "remote_cache")], "pro")
                    .first()
                    .map(|x| x.model_id.clone());
            let _ = tx.send((s, m));
        });
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok((is_none, first_id)) => {
                assert!(is_none, "FIFO codex catalog cache must be rejected");
                assert_ne!(first_id.as_deref(), Some("gpt-custom-sentinel"));
            }
            Err(_) => {
                let _ = open(
                    &fifo_cache,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = rx.recv_timeout(Duration::from_secs(1));
                panic!("codex cache reader blocked on FIFO");
            }
        }
    }
}

#[test]
fn oauth_flows_prune_expired_entries_and_cancel_relays_on_insert_and_lookup() {
    let flows = OAuthFlows::default();
    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    let stale_created_at = now_seconds() - (CODEX_DEVICE_FLOW_TIMEOUT as f64) - 60.0;
    flows.insert(ActiveFlow {
        flow_id: "stale-flow".to_owned(),
        owner_user_id: 7,
        provider: "codex".to_owned(),
        state: "stale-state".to_owned(),
        code_verifier: "secret-pkce-verifier".to_owned(),
        redirect_uri: "http://127.0.0.1:1455/callback".to_owned(),
        callback_port: 1455,
        redirect_mode: "local".to_owned(),
        auth_url: "https://example.invalid/auth".to_owned(),
        exchange: json!({}),
        created_at: stale_created_at,
        status: "waiting_callback".to_owned(),
        error: None,
        account_id: None,
        reauth: false,
        relay_cancel: Some(cancel_tx),
    });

    // Lookup for another owner/id still triggers global expiry pruning.
    assert!(flows.get_flow_for_owner(99, "nonexistent").is_none());
    assert!(
        cancel_rx.try_recv().is_ok(),
        "expired flow relay cancel channel must fire on prune"
    );
    let store = flows.inner.lock().unwrap();
    assert!(store.by_id.is_empty());
    assert!(store.by_owner_provider.is_empty());
}
