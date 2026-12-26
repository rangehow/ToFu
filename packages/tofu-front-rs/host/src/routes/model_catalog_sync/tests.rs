use super::*;
use crate::routes::{ApiStoragePort, RouteStorageError};
use http_body_util::BodyExt;
use std::sync::Mutex;
use tofu_core_utils::catalog_bundle::{sign_bundle_value, MODEL_CATALOG_BUNDLE_SCHEMA};
use tofu_core_utils::pricing::{clear_pricing_overlay, pricing_for_model_owned};
use tofu_core_utils::self_update::ReleaseSigningKeypair;
use tofu_model_routing::catalog_overlay::clear_catalog_overlay;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct InMemoryRoutingStore {
    revision: Mutex<i64>,
    document: Mutex<Value>,
}

impl InMemoryRoutingStore {
    fn new(doc: Value) -> Self {
        Self {
            revision: Mutex::new(1),
            document: Mutex::new(doc),
        }
    }
}

impl ApiStoragePort for InMemoryRoutingStore {
    fn query(
        &self,
        operation: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "model_routing.get" {
            let rev = *self.revision.lock().unwrap();
            let doc = self.document.lock().unwrap().clone();
            return Ok(json!({"revision": rev, "document": doc}));
        }
        Ok(Value::Null)
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "model_routing.commit" {
            let expected = payload
                .get("expected_revision")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let mut rev = self.revision.lock().unwrap();
            if *rev != expected {
                return Err(RouteStorageError {
                    code: "model_routing_revision_conflict".into(),
                    message: "revision mismatch".into(),
                    retryable: false,
                    retry_after_ms: None,
                    operation_id: None,
                });
            }
            *rev += 1;
            let mut doc = payload
                .get("document")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(obj) = doc.as_object_mut() {
                obj.insert("revision".into(), json!(*rev));
            }
            *self.document.lock().unwrap() = doc.clone();
            return Ok(json!({"revision": *rev, "document": doc}));
        }
        Ok(json!({}))
    }
}

async fn read_body_json(resp: Response<BoxBody>) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn spawn_redirect_http_server(
    locations: Vec<String>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        for location in locations {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.flush().await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}/model-catalog-bundle.json"), handle)
}

#[tokio::test]
async fn signed_cloud_sync_hot_reloads_reconciles_supports_304_rejects_tamper_and_persists_restart()
{
    let _guard = CATALOG_TEST_LOCK.lock().await;
    clear_catalog_overlay();
    clear_pricing_overlay();

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(data_dir.join("config")).unwrap();

    let keypair = ReleaseSigningKeypair::generate().unwrap();
    let pub_file = tmp.path().join("catalog_pub.json");
    keypair.save_public_file(&pub_file).unwrap();
    std::env::set_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS", pub_file.to_str().unwrap());

    let mut bundle = json!({
        "contract_version": MODEL_CATALOG_BUNDLE_SCHEMA,
        "catalog_version": "2026.12.15.99",
        "published_at": "2026-12-15T12:00:00Z",
        "min_schema_version": 1,
        "creators": [{"creator_id": "openai", "name": "OpenAI"}],
        "models": [{
            "creator_id": "openai",
            "model_id": "gpt-6.4-nova",
            "display_name": "GPT-6.4 Nova",
            "capabilities": ["text", "vision", "thinking"],
            "context_window": 1_050_000,
            "max_output_tokens": 128_000,
            "quality_rank": 96.0,
            "lifecycle": "stable",
            "release_date": "2026-12-15",
            "list_pricing": {
                "input": 9.0,
                "output": 45.0,
                "cache_read": 0.45,
                "currency": "USD",
                "unit": "per_million_tokens"
            },
            "inference_profile": {
                "reasoning": {
                    "support": "supported",
                    "wire_format": "reasoning_effort",
                    "can_disable": false,
                    "default_effort": "medium",
                    "supported_efforts": ["low", "medium", "high", "max"]
                }
            }
        }],
        "pricing_tables": {
            "model_pricing": {
                "gpt-6.4-nova": {
                    "name": "GPT-6.4 Nova",
                    "input": 9.0,
                    "output": 45.0,
                    "cacheReadMul": 0.05
                }
            }
        },
        "wire_mappings": {
            "openrouter/openai/gpt-6.4-nova": {
                "creator_id": "openai",
                "model_id": "gpt-6.4-nova"
            }
        }
    });
    sign_bundle_value(&mut bundle, &keypair).unwrap();
    let signed_bytes = serde_json::to_vec(&bundle).unwrap();

    let initial_doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id": "openai", "name": "OpenAI"}],
        "models": [],
        "providers": [{
            "provider_id": "openrouter",
            "name": "OpenRouter",
            "brand": "openrouter",
            "scope": "owner"
        }],
        "provider_accesses": [{
            "provider_access_id": "pa_or",
            "provider_id": "openrouter",
            "enabled": true,
            "quota_policy": {}
        }],
        "connections": [{
            "connection_id": "conn_or",
            "provider_access_id": "pa_or",
            "base_url": "https://openrouter.ai/api/v1",
            "protocol": "openai",
            "enabled": true,
            "priority": 7,
            "extra_headers": {}
        }],
        "credentials": [{
            "credential_id": "cred_or",
            "provider_access_id": "pa_or",
            "kind": "api_key",
            "key_hint": "sk-...me",
            "enabled": true,
            "secret_reference": "sec_keep_me",
            "quota_policy": {},
            "authorization": {
                "connection_ids": ["conn_or"],
                "models": []
            }
        }],
        "offerings": [{
            "offering_id": "off_nova",
            "provider_access_id": "pa_or",
            "identity_state": "pending_identity",
            "pending_model_id": "openrouter/openai/gpt-6.4-nova",
            "capabilities": ["text"],
            "context_window": 32_768,
            "priority": 100,
            "enabled": false
        }],
        "deployments": [{
            "deployment_id": "dep_nova",
            "offering_id": "off_nova",
            "connection_id": "conn_or",
            "wire_model_id": "openrouter/openai/gpt-6.4-nova",
            "identity_confidence": "low",
            "probe_status": "unprobed",
            "priority": 100
        }]
    });
    let store = Arc::new(InMemoryRoutingStore::new(initial_doc));
    let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
    let auth = crate::auth::local_admin_context();

    // 1. Live signed catalog sync via server-env `TOFU_MODEL_CATALOG_URL=file://...`.
    let signed_path = tmp.path().join("model-catalog-bundle.json");
    std::fs::write(&signed_path, &signed_bytes).unwrap();
    std::env::set_var(
        "TOFU_MODEL_CATALOG_URL",
        format!("file://{}", signed_path.display()),
    );
    let sync_body = b"{}";
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    let resp = handle_post_catalog_sync(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        &headers,
        sync_body,
        "req-1",
        1,
        "",
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let payload = read_body_json(resp).await;
    assert_eq!(
        payload["data"]["sync_outcome"], "updated",
        "unexpected sync payload: {payload}"
    );
    assert_eq!(payload["data"]["changed"], true);
    assert_eq!(payload["data"]["confirmed_offerings"], 1);
    assert_eq!(payload["data"]["revision"], 2);
    assert_eq!(payload["data"]["status"]["source"], "cloud_overlay");
    assert_eq!(
        payload["data"]["status"]["catalog_version"],
        "2026.12.15.99"
    );
    assert_eq!(payload["data"]["status"]["signature_verified"], true);

    // Zero-restart pricing & routing activation verified immediately.
    let live_price = pricing_for_model_owned("gpt-6.4-nova").expect("hot-loaded pricing");
    assert_eq!(live_price["input"], json!(9.0));

    // Owner's stored document upgraded pending_identity -> confirmed while keeping enabled=false, priority=7, secret_reference!
    let stored_doc = store.document.lock().unwrap().clone();
    assert_eq!(stored_doc["offerings"][0]["identity_state"], "confirmed");
    assert_eq!(
        stored_doc["offerings"][0]["model"],
        json!({"creator_id": "openai", "model_id": "gpt-6.4-nova"})
    );
    assert_eq!(stored_doc["offerings"][0]["context_window"], 1_050_000);
    assert_eq!(stored_doc["offerings"][0]["enabled"], false);
    assert_eq!(stored_doc["connections"][0]["priority"], 7);
    assert_eq!(
        stored_doc["credentials"][0]["secret_reference"],
        "sec_keep_me"
    );

    // 2. Second sync with same ETag returns not_modified (zero reload).
    let resp_304 = handle_post_catalog_sync(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        &headers,
        sync_body,
        "req-2",
        1,
        "",
    )
    .await;
    assert_eq!(resp_304.status(), StatusCode::OK);
    let payload_304 = read_body_json(resp_304).await;
    assert_eq!(payload_304["data"]["sync_outcome"], "not_modified");
    assert_eq!(payload_304["data"]["changed"], false);

    // 3. Tampered bundle rejected fail-closed (HTTP 400) without touching active overlay.
    let mut tampered = bundle.clone();
    tampered["pricing_tables"]["model_pricing"]["gpt-6.4-nova"]["input"] = json!(0.01);
    let tampered_path = tmp.path().join("tampered.json");
    std::fs::write(&tampered_path, serde_json::to_vec(&tampered).unwrap()).unwrap();
    std::env::set_var(
        "TOFU_MODEL_CATALOG_URL",
        format!("file://{}", tampered_path.display()),
    );
    let tamper_body = serde_json::to_vec(&json!({ "force": true })).unwrap();
    let resp_tamper = handle_post_catalog_sync(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        &headers,
        &tamper_body,
        "req-3",
        1,
        "",
    )
    .await;
    assert_eq!(resp_tamper.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        pricing_for_model_owned("gpt-6.4-nova").unwrap()["input"],
        json!(9.0)
    );

    // 4. Offline unreachable feed gracefully falls back while retaining verified overlay.
    std::env::set_var(
        "TOFU_MODEL_CATALOG_URL",
        "file:///nonexistent-tofu-catalog-bundle-does-not-exist.json",
    );
    let offline_body = serde_json::to_vec(&json!({ "force": true })).unwrap();
    let resp_offline = handle_post_catalog_sync(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        &headers,
        &offline_body,
        "req-4",
        1,
        "",
    )
    .await;
    assert_eq!(resp_offline.status(), StatusCode::OK);
    let payload_offline = read_body_json(resp_offline).await;
    assert_eq!(payload_offline["data"]["sync_outcome"], "offline_fallback");
    assert_eq!(payload_offline["data"]["status"]["source"], "cloud_overlay");
    assert_eq!(
        payload_offline["data"]["status"]["catalog_version"],
        "2026.12.15.99"
    );

    // 5. Simulate process restart: clear in-memory caches, bootstrap from config_dir, verify restored!
    clear_catalog_overlay();
    clear_pricing_overlay();
    assert!(pricing_for_model_owned("gpt-6.4-nova").is_none());
    assert!(bootstrap_persisted_catalog_overlay(
        &data_dir.join("config")
    ));
    assert_eq!(
        pricing_for_model_owned("gpt-6.4-nova").unwrap()["input"],
        json!(9.0)
    );

    // GET /status reflects restored cloud overlay.
    let status_resp = handle_get_catalog_status(
        &routes,
        &Method::GET,
        "/api/v4/model-routing/catalog/status",
        &headers,
        Some(&auth),
        "req-5",
    )
    .await;
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json = read_body_json(status_resp).await;
    assert_eq!(status_json["data"]["source"], "cloud_overlay");
    assert_eq!(status_json["data"]["catalog_version"], "2026.12.15.99");

    std::env::remove_var("TOFU_MODEL_CATALOG_URL");
    std::env::remove_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS");
    clear_catalog_overlay();
    clear_pricing_overlay();
}

#[tokio::test]
async fn redirect_hop_to_private_ip_or_non_https_is_blocked_fail_closed() {
    let targets = vec![
        "http://169.254.169.254/latest/meta-data/".to_owned(),
        "https://169.254.169.254/latest/meta-data/".to_owned(),
        "https://127.0.0.1:15000/api/health".to_owned(),
        "https://10.0.0.1/internal".to_owned(),
        "file:///etc/passwd".to_owned(),
        "http://github.com/downgrade.json".to_owned(),
    ];
    let (url, handle) = spawn_redirect_http_server(targets.clone()).await;
    for target in &targets {
        let err = crate::routes::http_client::request_bytes_validated_redirects_after_initial(
            "GET",
            &url,
            &[],
            None,
            5,
            MAX_CATALOG_BUNDLE_BYTES,
            true,
            None,
        )
        .await
        .expect_err(&format!("redirect to {target} must be blocked"));
        assert!(
            err.detail.contains("Blocked redirect target"),
            "expected Blocked redirect target error for {target}, got: {}",
            err.detail
        );
    }
    handle.abort();
}

#[tokio::test]
async fn http_body_rejects_file_oracle_http_and_ssrf_without_poisoning_persisted_feed_url() {
    let _guard = CATALOG_TEST_LOCK.lock().await;
    clear_catalog_overlay();
    clear_pricing_overlay();
    std::env::remove_var("TOFU_MODEL_CATALOG_URL");
    std::env::remove_var("TOFU_RELEASES_BASE");

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = data_dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();

    let original_feed =
        "https://github.com/rangehow/ToFu/releases/latest/download/model-catalog-bundle.json";
    let initial_meta = CatalogOverlayMeta {
        feed_url: Some(original_feed.to_owned()),
        ..Default::default()
    };
    persist_overlay_meta_atomic(&config_dir, &initial_meta).unwrap();

    let probe_file = tmp.path().join("secret.txt");
    std::fs::write(&probe_file, b"secret-content").unwrap();

    let store = Arc::new(InMemoryRoutingStore::new(json!({})));
    let routes = NativeRoutes::with_store(store).with_data_dir(&data_dir);
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );

    let evil_urls = [
        format!("file://{}", probe_file.display()),
        "file:///nonexistent-tofu-oracle-probe.json".to_owned(),
        "http://127.0.0.1:15000/api/health".to_owned(),
        "http://169.254.169.254/latest/meta-data/".to_owned(),
        "https://169.254.169.254/latest/meta-data/".to_owned(),
        "https://127.0.0.1/catalog.json".to_owned(),
        "https://10.0.0.1/catalog.json".to_owned(),
        "https://172.16.0.1/catalog.json".to_owned(),
        "https://192.168.1.1/catalog.json".to_owned(),
        "https://[::1]/catalog.json".to_owned(),
        "https://localhost/catalog.json".to_owned(),
        "https://localhost./catalog.json".to_owned(),
        "https://user:pass@github.com/catalog.json".to_owned(),
        "http://github.com/rangehow/ToFu/releases/latest/download/model-catalog-bundle.json"
            .to_owned(),
    ];

    for evil in &evil_urls {
        let body = serde_json::to_vec(&json!({ "feed_url": evil, "force": true })).unwrap();
        let resp = handle_post_catalog_sync(
            &routes,
            &Method::POST,
            "/api/v4/model-routing/catalog/sync",
            &headers,
            &body,
            "req-evil",
            1,
            "",
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 rejecting unsafe HTTP body feed_url={evil}, got {}",
            resp.status()
        );
        let meta_after = load_overlay_meta(&config_dir);
        assert_eq!(
            meta_after.feed_url.as_deref(),
            Some(original_feed),
            "rejected feed_url={evil} must never poison persisted feed_url"
        );
    }

    // Offline failure via server env `TOFU_MODEL_CATALOG_URL=file://...` must also
    // preserve the persisted cloud `feed_url` rather than overwriting it.
    std::env::set_var(
        "TOFU_MODEL_CATALOG_URL",
        "file:///nonexistent-tofu-env-fallback.json",
    );
    let resp_offline = handle_post_catalog_sync(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        &headers,
        b"{}",
        "req-env-offline",
        1,
        "",
    )
    .await;
    std::env::remove_var("TOFU_MODEL_CATALOG_URL");
    assert_eq!(resp_offline.status(), StatusCode::OK);
    let payload = read_body_json(resp_offline).await;
    assert_eq!(payload["data"]["sync_outcome"], "offline_fallback");
    let meta_after_offline = load_overlay_meta(&config_dir);
    assert_eq!(
        meta_after_offline.feed_url.as_deref(),
        Some(original_feed),
        "failed sync must never overwrite persisted feed_url"
    );
}

#[tokio::test]
async fn startup_builtin_reconciliation_upgrades_opencode_pending_and_surfaces_astra_and_ds1214() {
    let _guard = CATALOG_TEST_LOCK.lock().await;
    clear_catalog_overlay();
    clear_pricing_overlay();

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(data_dir.join("config")).unwrap();

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let initial_doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [],
        "models": [],
        "providers": [
            {"provider_id": "opencode_go", "name": "OpenCode Go", "brand": "opencode", "scope": "owner"},
            {"provider_id": "oauth_codex", "name": "Codex", "brand": "openai", "scope": "owner"},
            {"provider_id": "deepseek", "name": "DeepSeek", "brand": "deepseek", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_oc", "provider_id": "opencode_go", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa_codex", "provider_id": "oauth_codex", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa_ds", "provider_id": "deepseek", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_oc", "provider_access_id": "pa_oc", "base_url": "https://opencode.ai/inference/go/openai/v1", "protocol": "openai", "enabled": true, "priority": 10, "extra_headers": {}},
            {"connection_id": "c_codex", "provider_access_id": "pa_codex", "base_url": "https://chatgpt.com/backend-api/codex", "protocol": "openai_responses", "enabled": true, "priority": 10, "extra_headers": {}},
            {"connection_id": "c_ds", "provider_access_id": "pa_ds", "base_url": "https://api.deepseek.com", "protocol": "openai", "enabled": true, "priority": 10, "extra_headers": {}}
        ],
        "credentials": [
            {"credential_id": "k_oc", "provider_access_id": "pa_oc", "kind": "api_key", "secret_reference": "mrs_oc", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_oc"], "models": []}},
            {"credential_id": "k_codex", "provider_access_id": "pa_codex", "kind": "oauth", "secret_reference": "mrs_codex", "key_hint": "oauth", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_codex"], "models": []}},
            {"credential_id": "k_ds", "provider_access_id": "pa_ds", "kind": "api_key", "secret_reference": "mrs_ds", "key_hint": "sk-...", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_ds"], "models": []}}
        ],
        "offerings": [
            {"offering_id": "o_hy4", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "hy4-flash", "enabled": false, "priority": 77, "capabilities": ["text"], "context_window": 32768},
            {"offering_id": "o_step5", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "step-5", "enabled": false, "priority": 88, "capabilities": ["text"], "context_window": 32768},
            {"offering_id": "o_mm4", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "minimax-m4", "enabled": false, "priority": 55, "capabilities": ["text"], "context_window": 32768},
            {"offering_id": "o_glm54", "provider_access_id": "pa_oc", "identity_state": "pending_identity", "pending_model_id": "glm-5.4", "enabled": true, "priority": 44, "capabilities": ["text"], "context_window": 32768}
        ],
        "deployments": [
            {"deployment_id": "d_hy4", "offering_id": "o_hy4", "connection_id": "c_oc", "wire_model_id": "hy4-flash", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
            {"deployment_id": "d_step5", "offering_id": "o_step5", "connection_id": "c_oc", "wire_model_id": "step-5", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
            {"deployment_id": "d_mm4", "offering_id": "o_mm4", "connection_id": "c_oc", "wire_model_id": "minimax-m4", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0},
            {"deployment_id": "d_glm54", "offering_id": "o_glm54", "connection_id": "c_oc", "wire_model_id": "glm-5.4", "identity_confidence": "pending", "probe_status": "unprobed", "priority": 0}
        ]
    });

    let oauth_dir = data_dir.join("config").join("oauth");
    std::fs::create_dir_all(&oauth_dir).unwrap();
    std::fs::write(
        oauth_dir.join("codex_models_cache.json"),
        serde_json::to_vec(&json!({
            "models": [
                {"slug": "gpt-6.3-astra", "display_name": "GPT-6.3 Astra", "supported_in_api": true, "visibility": "list", "priority": 1},
                {"slug": "gpt-6-luna", "display_name": "GPT-6 Luna", "supported_in_api": true, "visibility": "list", "priority": 2}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let store = Arc::new(InMemoryRoutingStore::new(initial_doc));
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_project_root(&repo_root);

    ensure_owner_builtin_catalog_reconciled(&routes, 1, "").await;
    assert_eq!(*store.revision.lock().unwrap(), 2);

    let doc = store.document.lock().unwrap().clone();
    // Verify all 4 pending_identity offerings upgraded while preserving owner `enabled: false` and priorities.
    for (oid, expected_model, expected_enabled, expected_prio) in [
        ("o_hy4", "hy4-flash", false, 77),
        ("o_step5", "step-5", false, 88),
        ("o_mm4", "MiniMax-M4", false, 55),
        ("o_glm54", "glm-5.4", true, 44),
    ] {
        let off = doc["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["offering_id"] == oid)
            .unwrap_or_else(|| panic!("missing {oid}"));
        assert_eq!(off["identity_state"], json!("confirmed"), "{oid}");
        assert_eq!(off["model"]["model_id"], json!(expected_model), "{oid}");
        assert_eq!(off["enabled"], json!(expected_enabled), "{oid}");
        assert_eq!(off["priority"], json!(expected_prio), "{oid}");
    }

    // Live Codex cache lists `gpt-6.3-astra` and `gpt-6-luna`, so both
    // surface on `oauth_codex` alongside `deepseek-v4.1-flash-1214`.
    assert!(doc["offerings"].as_array().unwrap().iter().any(|o| {
        o["provider_access_id"] == "pa_codex"
            && o["model"]["creator_id"] == "openai"
            && o["model"]["model_id"] == "gpt-6.3-astra"
            && o["enabled"] == true
    }));
    assert!(doc["offerings"].as_array().unwrap().iter().any(|o| {
        o["provider_access_id"] == "pa_codex"
            && o["model"]["creator_id"] == "openai"
            && o["model"]["model_id"] == "gpt-6-luna"
            && o["enabled"] == true
    }));
    assert!(doc["offerings"].as_array().unwrap().iter().any(|o| {
        o["provider_access_id"] == "pa_ds"
            && o["model"]["creator_id"] == "deepseek"
            && o["model"]["model_id"] == "deepseek-v4.1-flash-1214"
            && o["enabled"] == true
    }));
    assert!(doc["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["creator_id"] == "openai" && m["model_id"] == "gpt-6-luna"));
    for (cid, mid) in [
        ("openai", "gpt-6.3-astra"),
        ("deepseek", "deepseek-v4.1-flash-1214"),
    ] {
        let m = doc["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["creator_id"] == cid && m["model_id"] == mid)
            .unwrap_or_else(|| panic!("{cid}/{mid} missing"));
        assert_eq!(m["registration_state"], json!("ready"), "{cid}/{mid}: {m}");
    }

    // Second call is an O(1) idempotent no-op (revision stays 2).
    ensure_owner_builtin_catalog_reconciled(&routes, 1, "").await;
    assert_eq!(*store.revision.lock().unwrap(), 2);
}

#[tokio::test]
async fn one_click_discover_providers_enriches_unseen_future_model_and_toggles_auto_discovery() {
    let _guard = CATALOG_TEST_LOCK.lock().await;
    clear_catalog_overlay();
    clear_pricing_overlay();

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(data_dir.join("config")).unwrap();
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");

    // Local mock OpenAI-compatible `/v1/models` endpoint returning bare IDs
    // including an unseen future model and non-chat endpoints.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mock_body = serde_json::to_string(&json!({
        "object": "list",
        "data": [
            {"id": "gpt-6.9-future"},
            {"id": "tts-1-hd"},
            {"id": "text-embedding-3-large"},
            {"id": "omni-moderation-latest"},
            {"id": "whisper-1"},
            {"id": "gpt-4o-realtime-preview"}
        ]
    }))
    .unwrap();
    let server_handle = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                mock_body.len(),
                mock_body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.flush().await;
            let _ = sock.shutdown().await;
        }
    });

    // Local `file://` public models.dev registry with real specs for `gpt-6.9-future`.
    let reg_path = tmp.path().join("models_dev.json");
    std::fs::write(
        &reg_path,
        serde_json::to_vec(&json!({
            "openai": {
                "id": "openai",
                "models": {
                    "gpt-6.9-future": {
                        "id": "gpt-6.9-future",
                        "name": "GPT-6.9 Future",
                        "reasoning": true,
                        "modalities": { "input": ["text", "image"], "output": ["text"] },
                        "cost": { "input": 10.0, "output": 50.0, "cache_read": 0.5 },
                        "limit": { "context": 2_000_000, "output": 256_000 }
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    std::env::set_var(
        "TOFU_PUBLIC_MODEL_METADATA_URLS",
        format!("file://{}", reg_path.display()),
    );
    std::env::set_var(
        "TOFU_MODEL_CATALOG_URL",
        "file:///nonexistent-tofu-catalog-for-discovery-test.json",
    );

    let initial_doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id": "openai", "name": "OpenAI"}],
        "models": [],
        "providers": [
            {"provider_id": "custom_relay", "name": "Local Relay", "brand": "openai", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_relay", "provider_id": "custom_relay", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "c_relay", "provider_access_id": "pa_relay", "base_url": format!("http://{addr}/v1"), "protocol": "openai", "enabled": true, "priority": 0, "extra_headers": {}}
        ],
        "credentials": [
            {"credential_id": "k_relay", "provider_access_id": "pa_relay", "kind": "local_identity", "secret_reference": "mrs_local", "key_hint": "local", "enabled": true, "quota_policy": {}, "authorization": {"connection_ids": ["c_relay"], "models": []}}
        ],
        "offerings": [],
        "deployments": []
    });

    let store = Arc::new(InMemoryRoutingStore::new(initial_doc));
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_project_root(&repo_root);
    let auth = crate::auth::local_admin_context();
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );

    let body = serde_json::to_vec(&json!({ "discover_providers": true, "force": true })).unwrap();
    let resp = handle_post_catalog_sync(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        &headers,
        &body,
        "req-disc-1",
        1,
        "",
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let payload = read_body_json(resp).await;
    assert_eq!(payload["data"]["sync_outcome"], json!("discovered"));
    assert_eq!(payload["data"]["changed"], json!(true));
    assert!(payload["data"]["discovered_models"].as_u64().unwrap() >= 1);
    assert_eq!(payload["data"]["providers_scanned"], json!(1));
    assert_eq!(
        payload["data"]["status"]["auto_discovery_enabled"],
        json!(true)
    );

    let stored_doc = store.document.lock().unwrap().clone();
    let future_model = stored_doc["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["creator_id"] == "openai" && m["model_id"] == "gpt-6.9-future")
        .expect("gpt-6.9-future discovered");
    assert_eq!(
        future_model["registration_state"],
        json!("pending_metadata")
    );
    assert_eq!(
        future_model["metadata_provenance"],
        json!("upstream_reported")
    );
    assert_eq!(future_model["context_window"], json!(2_000_000));
    assert_eq!(future_model["max_output_tokens"], json!(256_000));

    let future_off = stored_doc["offerings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["model"]["model_id"] == "gpt-6.9-future")
        .expect("gpt-6.9-future offering admitted");
    assert_eq!(future_off["enabled"], json!(true));
    assert_eq!(
        future_off["metadata_provenance"],
        json!("upstream_reported")
    );
    assert_eq!(future_off["actual_pricing"]["input"], json!(10.0));
    assert_eq!(future_off["actual_pricing"]["output"], json!(50.0));

    // Verify non-chat endpoints are never chat-picker eligible.
    for off in stored_doc["offerings"].as_array().unwrap() {
        let mid = off["model"]["model_id"].as_str().unwrap_or("");
        if matches!(
            mid,
            "tts-1-hd"
                | "text-embedding-3-large"
                | "omni-moderation-latest"
                | "whisper-1"
                | "gpt-4o-realtime-preview"
        ) {
            assert!(
                !tofu_model_routing::auto_discovery::is_chat_picker_eligible_offering(off, None),
                "non-chat {mid} leaked into chat picker"
            );
        }
    }

    // Toggle `auto_discovery_enabled = false` and verify persistence via GET /status.
    let toggle_body = serde_json::to_vec(&json!({
        "auto_discovery_enabled": false,
        "settings_only": true
    }))
    .unwrap();
    let toggle_resp = handle_post_catalog_sync(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        &headers,
        &toggle_body,
        "req-disc-2",
        1,
        "",
    )
    .await;
    assert_eq!(toggle_resp.status(), StatusCode::OK);
    let toggle_json = read_body_json(toggle_resp).await;
    assert_eq!(
        toggle_json["data"]["sync_outcome"],
        json!("settings_updated")
    );
    assert_eq!(
        toggle_json["data"]["status"]["auto_discovery_enabled"],
        json!(false)
    );

    let status_resp = handle_get_catalog_status(
        &routes,
        &Method::GET,
        "/api/v4/model-routing/catalog/status",
        &headers,
        Some(&auth),
        "req-disc-3",
    )
    .await;
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json = read_body_json(status_resp).await;
    assert_eq!(status_json["data"]["auto_discovery_enabled"], json!(false));

    server_handle.abort();
    std::env::remove_var("TOFU_PUBLIC_MODEL_METADATA_URLS");
    std::env::remove_var("TOFU_MODEL_CATALOG_URL");
}

#[tokio::test]
async fn unconfigured_default_feed_404_falls_back_cleanly_while_explicit_custom_404_reports_error()
{
    let _guard = CATALOG_TEST_LOCK.lock().await;
    clear_catalog_overlay();
    clear_pricing_overlay();
    std::env::remove_var("TOFU_MODEL_CATALOG_URL");
    std::env::remove_var("TOFU_RELEASES_BASE");

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = data_dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");

    // Seed a legacy stale `last_error = "catalog feed returned HTTP 404"` from
    // an unconfigured default feed (both with default feed_url and with None).
    persist_overlay_meta_atomic(
        &config_dir,
        &CatalogOverlayMeta {
            feed_url: Some(DEFAULT_CATALOG_FEED_URL.to_owned()),
            last_error: Some("catalog feed returned HTTP 404".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();

    let store = Arc::new(InMemoryRoutingStore::new(json!({})));
    let routes = NativeRoutes::with_store(store.clone())
        .with_data_dir(&data_dir)
        .with_project_root(&repo_root);
    let auth = crate::auth::local_admin_context();
    let headers = HeaderMap::new();

    // 1. GET /status immediately suppresses stale unconfigured default 404!
    let status_resp = handle_get_catalog_status(
        &routes,
        &Method::GET,
        "/api/v4/model-routing/catalog/status",
        &headers,
        Some(&auth),
        "req-404-status-1",
    )
    .await;
    assert_eq!(status_resp.status(), StatusCode::OK);
    let status_json = read_body_json(status_resp).await;
    assert_eq!(status_json["data"]["source"], json!("builtin"));
    assert_eq!(
        status_json["data"]["feed_status"],
        json!("builtin_with_live_registries")
    );
    assert_eq!(status_json["data"]["feed_configured"], json!(false));
    assert!(
        status_json["data"]["last_error"].is_null(),
        "stale unconfigured default 404 must never surface as last_error: {status_json}"
    );

    // 2. Syncing with unconfigured default feed returning HTTP 404 clears disk last_error
    //    and returns clean `builtin_with_live_registries` outcome (never an error).
    let existing_meta = load_overlay_meta(&config_dir);
    let resp_default_404 = finish_catalog_sync_with_fetch(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        "req-404-sync-1",
        1,
        "",
        false,
        false,
        existing_meta,
        DEFAULT_CATALOG_FEED_URL.to_owned(),
        true,
        FeedUrlOrigin::UnconfiguredDefault,
        Err(FetchError::HttpStatus(404)),
    )
    .await;
    assert_eq!(resp_default_404.status(), StatusCode::OK);
    let default_payload = read_body_json(resp_default_404).await;
    assert_eq!(
        default_payload["data"]["sync_outcome"],
        json!("builtin_with_live_registries")
    );
    assert_eq!(
        default_payload["data"]["status"]["feed_status"],
        json!("builtin_with_live_registries")
    );
    assert!(default_payload["data"]["status"]["last_error"].is_null());
    assert_eq!(load_overlay_meta(&config_dir).last_error, None);

    // 3. Explicitly configured custom request `feed_url` returning HTTP 404 STILL reports
    //    the real 404 error clearly both in sync response and subsequent GET /status.
    let existing_meta = load_overlay_meta(&config_dir);
    let resp_custom_404 = finish_catalog_sync_with_fetch(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        "req-404-sync-2",
        1,
        "",
        true,
        false,
        existing_meta,
        "https://catalog.example.com/missing-bundle.json".to_owned(),
        true,
        FeedUrlOrigin::ExplicitRequest,
        Err(FetchError::HttpStatus(404)),
    )
    .await;
    assert_eq!(resp_custom_404.status(), StatusCode::OK);
    let custom_payload = read_body_json(resp_custom_404).await;
    assert_eq!(
        custom_payload["data"]["sync_outcome"],
        json!("offline_fallback")
    );
    assert_eq!(
        custom_payload["data"]["status"]["feed_status"],
        json!("custom_feed_error")
    );
    let custom_err = custom_payload["data"]["status"]["last_error"]
        .as_str()
        .expect("explicit custom feed 404 must populate last_error");
    assert!(
        custom_err.contains("404") && custom_err.contains("catalog.example.com"),
        "unexpected custom 404 error: {custom_err}"
    );

    let status_after_custom = handle_get_catalog_status(
        &routes,
        &Method::GET,
        "/api/v4/model-routing/catalog/status",
        &headers,
        Some(&auth),
        "req-404-status-2",
    )
    .await;
    let status_after_custom_json = read_body_json(status_after_custom).await;
    assert_eq!(
        status_after_custom_json["data"]["last_error"].as_str(),
        Some(custom_err)
    );
    assert_eq!(
        status_after_custom_json["data"]["feed_status"],
        json!("custom_feed_error")
    );

    // 4. Explicit server env `TOFU_MODEL_CATALOG_URL` returning HTTP 404 also surfaces error.
    std::env::set_var(
        "TOFU_MODEL_CATALOG_URL",
        "https://mirror.example.org/catalog.json",
    );
    let existing_meta = load_overlay_meta(&config_dir);
    let resp_env_404 = finish_catalog_sync_with_fetch(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        "req-404-sync-3",
        1,
        "",
        true,
        false,
        existing_meta,
        "https://mirror.example.org/catalog.json".to_owned(),
        true,
        FeedUrlOrigin::ExplicitEnv,
        Err(FetchError::HttpStatus(404)),
    )
    .await;
    let env_payload = read_body_json(resp_env_404).await;
    assert_eq!(
        env_payload["data"]["sync_outcome"],
        json!("offline_fallback")
    );
    assert_eq!(
        env_payload["data"]["status"]["feed_configured"],
        json!(true)
    );
    assert_eq!(
        env_payload["data"]["status"]["feed_status"],
        json!("custom_feed_error")
    );
    assert_eq!(
        env_payload["data"]["status"]["last_error"],
        json!("catalog feed returned HTTP 404")
    );
    std::env::remove_var("TOFU_MODEL_CATALOG_URL");
}

struct EnvVarGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvVarGuard {
    fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var(key).ok();
        std::env::set_var(key, val);
        Self { key, prev }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        if let Some(prev) = &self.prev {
            std::env::set_var(self.key, prev);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

fn padded_json(prefix: &str, suffix: &str, total_len: usize) -> String {
    let pad = "a".repeat(total_len - prefix.len() - suffix.len());
    format!("{prefix}{pad}{suffix}")
}

#[cfg(unix)]
fn make_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo failed");
}

#[cfg(unix)]
fn unblock_fifo_reader(fifo: &Path) {
    let _ = rustix::fs::open(
        fifo,
        rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    );
}

#[cfg(unix)]
fn run_sync_without_blocking<T: Send + 'static>(
    fifo: &Path,
    label: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(2)) {
        Ok(val) => {
            let _ = handle.join();
            val
        }
        Err(_) => {
            unblock_fifo_reader(fifo);
            let _ = handle.join();
            panic!("{label} blocked on FIFO");
        }
    }
}

#[cfg(unix)]
async fn run_async_without_blocking<T, F>(fifo: &Path, label: &str, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    match tokio::time::timeout(std::time::Duration::from_secs(2), fut).await {
        Ok(val) => val,
        Err(_) => {
            unblock_fifo_reader(fifo);
            panic!("{label} blocked on FIFO");
        }
    }
}

#[test]
fn bounded_nofollow_auto_discovery_and_codex_cache_reads() {
    let tmp = tempfile::tempdir().unwrap();

    // Missing files preserve defaults.
    let empty = tmp.path().join("empty");
    assert_eq!(
        load_auto_discovery_state(&empty, 1, "").last_reconciled_digest,
        None
    );
    let created = update_auto_discovery_state(&empty, 1, "tenant-a", |st| {
        st.last_reconciled_digest = Some("d-a1".to_owned());
    });
    assert_eq!(created.last_reconciled_digest.as_deref(), Some("d-a1"));
    assert_eq!(
        load_auto_discovery_state(&empty, 1, "tenant-a")
            .last_reconciled_digest
            .as_deref(),
        Some("d-a1")
    );
    assert_eq!(
        load_auto_discovery_state(&empty, 1, "").last_reconciled_digest,
        None
    );
    assert_eq!(
        load_auto_discovery_state(&empty, 2, "tenant-a").last_reconciled_digest,
        None
    );
    assert!(!load_codex_curated_specs(&empty, "plus", false)
        .iter()
        .any(|s| s.model_id == "gpt-9.9-codex-test"));

    // Normal regular files load cleanly with owner/tenant scoping.
    let ok_cfg = tmp.path().join("ok");
    std::fs::create_dir_all(ok_cfg.join("oauth")).unwrap();
    let state_ok = ok_cfg.join(AUTO_DISCOVERY_STATE_FILE);
    let state_payload = r#"{"owners":{"tenant-a:7":{"last_reconciled_digest":"digest-7"}}}"#;
    std::fs::write(&state_ok, state_payload).unwrap();
    assert_eq!(
        load_auto_discovery_state(&ok_cfg, 7, "tenant-a")
            .last_reconciled_digest
            .as_deref(),
        Some("digest-7")
    );
    assert_eq!(
        load_auto_discovery_state(&ok_cfg, 7, "tenant-b").last_reconciled_digest,
        None
    );
    let codex_ok = ok_cfg.join("oauth").join("codex_models_cache.json");
    std::fs::write(&codex_ok, r#"{"models":["gpt-9.9-codex-test"]}"#).unwrap();
    assert!(load_codex_curated_specs(&ok_cfg, "plus", false)
        .iter()
        .any(|s| s.model_id == "gpt-9.9-codex-test"));

    // Oversized auto-discovery state (> MAX_NATIVE_JSON_BODY_BYTES) and codex cache (> 8 MiB).
    let big_cfg = tmp.path().join("big");
    std::fs::create_dir_all(big_cfg.join("oauth")).unwrap();
    let big_state = big_cfg.join(AUTO_DISCOVERY_STATE_FILE);
    std::fs::write(
        &big_state,
        padded_json(
            r#"{"owners":{"tenant-a:7":{"last_reconciled_digest":"digest-7"}},"pad":""#,
            r#""}"#,
            crate::MAX_NATIVE_JSON_BODY_BYTES + 1,
        ),
    )
    .unwrap();
    assert_eq!(
        load_auto_discovery_state(&big_cfg, 7, "tenant-a").last_reconciled_digest,
        None
    );
    let upd_big = update_auto_discovery_state(&big_cfg, 7, "tenant-a", |st| {
        st.auto_discovery_enabled = false;
    });
    assert_eq!(upd_big.last_reconciled_digest, None);
    assert!(
        std::fs::metadata(&big_state).unwrap().len() as usize > crate::MAX_NATIVE_JSON_BODY_BYTES,
        "oversized auto-discovery state must not be clobbered"
    );

    let big_codex = big_cfg.join("oauth").join("codex_models_cache.json");
    std::fs::write(
        &big_codex,
        padded_json(
            r#"{"models":["gpt-9.9-codex-test"],"pad":""#,
            r#""}"#,
            MAX_CATALOG_BUNDLE_BYTES + 1,
        ),
    )
    .unwrap();
    assert!(!load_codex_curated_specs(&big_cfg, "plus", false)
        .iter()
        .any(|s| s.model_id == "gpt-9.9-codex-test"));

    #[cfg(unix)]
    {
        let link_cfg = tmp.path().join("link");
        std::fs::create_dir_all(link_cfg.join("oauth")).unwrap();
        let state_link = link_cfg.join(AUTO_DISCOVERY_STATE_FILE);
        let codex_link = link_cfg.join("oauth").join("codex_models_cache.json");
        std::os::unix::fs::symlink(&state_ok, &state_link).unwrap();
        std::os::unix::fs::symlink(&codex_ok, &codex_link).unwrap();
        assert_eq!(
            load_auto_discovery_state(&link_cfg, 7, "tenant-a").last_reconciled_digest,
            None
        );
        let upd_link = update_auto_discovery_state(&link_cfg, 7, "tenant-a", |st| {
            st.auto_discovery_enabled = false;
        });
        assert_eq!(upd_link.last_reconciled_digest, None);
        assert!(std::fs::symlink_metadata(&state_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&state_ok).unwrap(), state_payload);
        assert!(!load_codex_curated_specs(&link_cfg, "plus", false)
            .iter()
            .any(|s| s.model_id == "gpt-9.9-codex-test"));

        let fifo_cfg = tmp.path().join("fifo");
        std::fs::create_dir_all(fifo_cfg.join("oauth")).unwrap();
        let state_fifo = fifo_cfg.join(AUTO_DISCOVERY_STATE_FILE);
        let codex_fifo = fifo_cfg.join("oauth").join("codex_models_cache.json");
        make_fifo(&state_fifo);
        make_fifo(&codex_fifo);

        let c1 = fifo_cfg.clone();
        assert_eq!(
            run_sync_without_blocking(&state_fifo, "load_auto_discovery_state", move || {
                load_auto_discovery_state(&c1, 7, "tenant-a").last_reconciled_digest
            }),
            None
        );
        let c2 = fifo_cfg.clone();
        assert_eq!(
            run_sync_without_blocking(&state_fifo, "update_auto_discovery_state", move || {
                update_auto_discovery_state(&c2, 7, "tenant-a", |st| {
                    st.auto_discovery_enabled = false;
                })
                .last_reconciled_digest
            }),
            None
        );
        let c3 = fifo_cfg.clone();
        assert!(
            !run_sync_without_blocking(&codex_fifo, "load_codex_curated_specs", move || {
                load_codex_curated_specs(&c3, "plus", false)
            })
            .iter()
            .any(|s| s.model_id == "gpt-9.9-codex-test")
        );
    }
}

#[tokio::test]
async fn bounded_nofollow_public_registry_fetch_and_cache_reads() {
    let _guard = CATALOG_TEST_LOCK.lock().await;
    let source_url = "file:///nonexistent-tofu-public-registry-w31-test.json";
    let _env = EnvVarGuard::set("TOFU_PUBLIC_MODEL_METADATA_URLS", source_url);
    let tmp = tempfile::tempdir().unwrap();
    let now = now_seconds() as i64;

    // 1. fetch_public_registry_source (file://): valid, missing, oversize, symlink, FIFO.
    let reg_ok = tmp.path().join("reg-ok.json");
    std::fs::write(&reg_ok, br#"{"openai":{"id":"openai","models":{}}}"#).unwrap();
    let ok_url = format!("file://{}", reg_ok.display());
    assert!(matches!(
        fetch_public_registry_source(&ok_url, true, None).await,
        Ok(FetchOutcome::Updated { .. })
    ));
    assert!(fetch_public_registry_source(source_url, true, None)
        .await
        .is_err());

    let reg_big = tmp.path().join("reg-big.json");
    std::fs::write(
        &reg_big,
        padded_json(r#"{"pad":""#, r#""}"#, MAX_PUBLIC_REGISTRY_BYTES + 1),
    )
    .unwrap();
    let Err(big_err) =
        fetch_public_registry_source(&format!("file://{}", reg_big.display()), true, None).await
    else {
        panic!("expected oversize public registry error");
    };
    assert!(
        big_err.contains("exceeds public registry byte limit"),
        "unexpected error: {big_err}"
    );

    // 2. load_or_refresh_public_metadata_index: missing, valid, oversize, symlink, FIFO.
    let cache_empty = tmp.path().join("cache-empty");
    assert!(load_or_refresh_public_metadata_index(&cache_empty, false)
        .await
        .is_empty());

    let cache_ok_dir = tmp.path().join("cache-ok");
    std::fs::create_dir_all(&cache_ok_dir).unwrap();
    let cache_ok = cache_ok_dir.join(PUBLIC_METADATA_CACHE_FILE);
    let model_val = json!({
        "id": "gpt-9.9-pub-test",
        "name": "GPT-9.9 Pub",
        "reasoning": true,
        "modalities": { "input": ["text"], "output": ["text"] },
        "cost": { "input": 1.0, "output": 2.0 },
        "limit": { "context": 128_000, "output": 16_384 }
    });
    let cache_val = json!({
        "sources": {
            source_url: {
                "etag": "\"e1\"",
                "fetched_at": now,
                "payload": {
                    "openai": {
                        "id": "openai",
                        "models": { "gpt-9.9-pub-test": model_val }
                    }
                }
            }
        }
    });
    let cache_json = serde_json::to_string(&cache_val).unwrap();
    std::fs::write(&cache_ok, &cache_json).unwrap();
    assert!(!load_or_refresh_public_metadata_index(&cache_ok_dir, false)
        .await
        .is_empty());

    let cache_big_dir = tmp.path().join("cache-big");
    std::fs::create_dir_all(&cache_big_dir).unwrap();
    let big_prefix = format!(r#"{},"pad":""#, &cache_json[..cache_json.len() - 1]);
    std::fs::write(
        cache_big_dir.join(PUBLIC_METADATA_CACHE_FILE),
        padded_json(&big_prefix, r#""}"#, MAX_PUBLIC_REGISTRY_BYTES + 1),
    )
    .unwrap();
    assert!(load_or_refresh_public_metadata_index(&cache_big_dir, false)
        .await
        .is_empty());

    #[cfg(unix)]
    {
        let reg_link = tmp.path().join("reg-link.json");
        std::os::unix::fs::symlink(&reg_ok, &reg_link).unwrap();
        assert!(fetch_public_registry_source(
            &format!("file://{}", reg_link.display()),
            true,
            None,
        )
        .await
        .is_err());

        let reg_fifo = tmp.path().join("reg-fifo.json");
        make_fifo(&reg_fifo);
        let reg_fifo_url = format!("file://{}", reg_fifo.display());
        assert!(run_async_without_blocking(
            &reg_fifo,
            "fetch_public_registry_source",
            fetch_public_registry_source(&reg_fifo_url, true, None),
        )
        .await
        .is_err());

        let cache_link_dir = tmp.path().join("cache-link");
        std::fs::create_dir_all(&cache_link_dir).unwrap();
        std::os::unix::fs::symlink(&cache_ok, cache_link_dir.join(PUBLIC_METADATA_CACHE_FILE))
            .unwrap();
        assert!(
            load_or_refresh_public_metadata_index(&cache_link_dir, false)
                .await
                .is_empty()
        );

        let cache_fifo_dir = tmp.path().join("cache-fifo");
        std::fs::create_dir_all(&cache_fifo_dir).unwrap();
        let cache_fifo = cache_fifo_dir.join(PUBLIC_METADATA_CACHE_FILE);
        make_fifo(&cache_fifo);
        assert!(run_async_without_blocking(
            &cache_fifo,
            "load_or_refresh_public_metadata_index",
            load_or_refresh_public_metadata_index(&cache_fifo_dir, false),
        )
        .await
        .is_empty());
    }
}

#[tokio::test]
async fn file_url_catalog_bundle_and_signature_reads_are_bounded_and_nofollow() {
    let _guard = CATALOG_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let bundle_path = tmp.path().join("bundle.json");
    let bundle_bytes = br#"{"ok":true}"#;
    std::fs::write(&bundle_path, bundle_bytes).unwrap();
    let bundle_url = format!("file://{}", bundle_path.display());
    let FetchOutcome::Updated { body, .. } =
        fetch_bundle_with_etag(&bundle_url, None).await.unwrap()
    else {
        panic!("expected updated bundle from file URL");
    };
    assert_eq!(body, bundle_bytes);

    let big_bundle = tmp.path().join("big-bundle.json");
    std::fs::write(
        &big_bundle,
        padded_json(r#"{"pad":""#, r#""}"#, MAX_CATALOG_BUNDLE_BYTES + 1),
    )
    .unwrap();
    assert!(matches!(
        fetch_bundle_with_etag(&format!("file://{}", big_bundle.display()), None).await,
        Err(FetchError::Transport(_))
    ));

    let sig_path = tmp.path().join("bundle.json.sig");
    std::fs::write(&sig_path, b"sig").unwrap();
    assert_eq!(
        fetch_optional_detached_sig(&bundle_url).await,
        Some(b"sig".to_vec())
    );
    let big_sig = tmp.path().join("big.sig");
    std::fs::write(&big_sig, vec![b's'; DETACHED_SIG_MAX_BYTES + 1]).unwrap();
    let big_sig_url = format!("file://{}", tmp.path().join("big").display());
    assert_eq!(fetch_optional_detached_sig(&big_sig_url).await, None);

    #[cfg(unix)]
    {
        let link_bundle = tmp.path().join("link-bundle.json");
        std::os::unix::fs::symlink(&bundle_path, &link_bundle).unwrap();
        assert!(
            fetch_bundle_with_etag(&format!("file://{}", link_bundle.display()), None)
                .await
                .is_err()
        );

        let fifo_bundle = tmp.path().join("fifo-bundle.json");
        make_fifo(&fifo_bundle);
        let fifo_url = format!("file://{}", fifo_bundle.display());
        let res = run_async_without_blocking(
            &fifo_bundle,
            "fetch_bundle_with_etag FIFO",
            fetch_bundle_with_etag(&fifo_url, None),
        )
        .await;
        assert!(res.is_err());

        let link_sig = tmp.path().join("link.sig");
        std::os::unix::fs::symlink(&sig_path, &link_sig).unwrap();
        let link_sig_url = format!("file://{}", tmp.path().join("link").display());
        assert_eq!(fetch_optional_detached_sig(&link_sig_url).await, None);

        let fifo_sig = tmp.path().join("fifo.sig");
        make_fifo(&fifo_sig);
        let fifo_sig_url = format!("file://{}", tmp.path().join("fifo").display());
        let sig_res = run_async_without_blocking(
            &fifo_sig,
            "fetch_optional_detached_sig FIFO",
            fetch_optional_detached_sig(&fifo_sig_url),
        )
        .await;
        assert_eq!(sig_res, None);
    }
}

#[test]
fn codex_curated_specs_surface_live_cache_models_including_astra() {
    let tmp = tempfile::tempdir().unwrap();
    let oauth_dir = tmp.path().join("oauth");
    std::fs::create_dir_all(&oauth_dir).unwrap();
    std::fs::write(
        oauth_dir.join("codex_models_cache.json"),
        serde_json::to_vec(&json!({
            "models": [
                {"slug": "gpt-6.3-astra", "display_name": "GPT-6.3 Astra", "supported_in_api": true, "visibility": "list", "priority": 1},
                {"slug": "gpt-6-luna", "display_name": "GPT-6 Luna", "supported_in_api": true, "visibility": "list", "priority": 2},
                {"slug": "gpt-5.6-terra", "display_name": "GPT-5.6 Terra", "supported_in_api": true, "visibility": "list", "priority": 3},
                {"slug": "gpt-reserve", "display_name": "GPT Reserve", "supported_in_api": true, "visibility": "hide", "priority": 4},
                {"slug": "gpt-6.3-astra", "display_name": "dup", "supported_in_api": true, "visibility": "list", "priority": 5}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let specs = load_codex_curated_specs(tmp.path(), "pro", false);
    let ids: Vec<&str> = specs.iter().map(|s| s.model_id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["gpt-6.3-astra", "gpt-6-luna", "gpt-5.6-terra"],
        "{ids:?}"
    );

    // With no cache at all, the offline tier bootstrap also excludes it on
    // both team (the default) and the default plan.
    let empty = tempfile::tempdir().unwrap();
    for plan in ["team", "pro", "free"] {
        let tier_ids: Vec<String> = load_codex_curated_specs(empty.path(), plan, false)
            .into_iter()
            .map(|s| s.model_id)
            .collect();
        assert!(
            !tier_ids.iter().any(|m| m == "gpt-6.3-astra"),
            "plan={plan}: {tier_ids:?}"
        );
        if plan == "free" {
            assert!(
                tier_ids.iter().any(|m| m == "gpt-5.6-terra"),
                "plan={plan}: {tier_ids:?}"
            );
        } else {
            assert!(
                tier_ids.iter().any(|m| m == "gpt-6-luna"),
                "plan={plan}: {tier_ids:?}"
            );
        }
    }
}

#[tokio::test]
async fn hot_data_sync_updates_provider_templates_mcp_skills_supports_offline_import_mirror_failover_and_anti_rollback(
) {
    let _guard = CATALOG_TEST_LOCK.lock().await;
    clear_catalog_overlay();
    clear_pricing_overlay();

    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = data_dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();

    let keypair = ReleaseSigningKeypair::generate().unwrap();
    let pub_file = tmp.path().join("hot_pub.json");
    keypair.save_public_file(&pub_file).unwrap();
    let _pub_guard = EnvVarGuard::set("TOFU_MODEL_CATALOG_PUBLIC_KEYS", pub_file.to_str().unwrap());

    let build_signed = |ver: &str, tpl_key: &str, tpl_name: &str, mcp_id: &str, skill_id: &str| {
        let mut bundle = json!({
            "contract_version": MODEL_CATALOG_BUNDLE_SCHEMA,
            "catalog_version": ver,
            "published_at": "2026-12-24T01:00:00Z",
            "min_schema_version": 1,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [{
                "creator_id": "openai",
                "model_id": "gpt-hot-v2",
                "display_name": "GPT Hot V2",
                "capabilities": ["text", "thinking"],
                "context_window": 1_000_000,
                "quality_rank": 92.0
            }],
            "provider_templates": [{
                "key": tpl_key,
                "name": tpl_name,
                "brand": "generic",
                "category": "official",
                "base_url": "https://api.hotvendor.example/v1",
                "protocol": "openai",
                "catalog_mode": "curated",
                "offering_recipes": [{"model_id": "gpt-hot-v2", "capabilities": ["text", "thinking"]}]
            }],
            "mcp_catalog": [{
                "id": mcp_id,
                "name": "Hot Synced MCP",
                "description": "Added via hot-data bundle"
            }],
            "skills_catalog": [{
                "id": skill_id,
                "name": "Hot Synced Skill"
            }]
        });
        sign_bundle_value(&mut bundle, &keypair).unwrap();
        bundle
    };

    let store = Arc::new(InMemoryRoutingStore::new(json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [{"creator_id": "openai", "name": "OpenAI"}],
        "models": [],
        "providers": [],
        "provider_accesses": [],
        "connections": [],
        "credentials": [],
        "offerings": [],
        "deployments": []
    })));
    let routes = NativeRoutes::with_store(store).with_data_dir(&data_dir);
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );

    // 1. Multi-mirror failover: primary missing `file://` mirror fails over to secondary working mirror.
    let missing_mirror = tmp.path().join("missing-primary.json");
    let good_mirror = tmp.path().join("secondary-v2.json");
    let v2_bundle = build_signed(
        "2026.12.24.2",
        "hot_vendor_v2",
        "Hot Vendor V2",
        "hot-mcp-v2",
        "hot-skill-v2",
    );
    std::fs::write(&good_mirror, serde_json::to_vec(&v2_bundle).unwrap()).unwrap();
    let _url_guard = EnvVarGuard::set(
        "TOFU_MODEL_CATALOG_URL",
        &format!(
            "file://{},file://{}",
            missing_mirror.display(),
            good_mirror.display()
        ),
    );

    let resp = handle_post_catalog_sync(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        &headers,
        b"{}",
        "req-hot-mirror",
        1,
        "",
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let payload = read_body_json(resp).await;
    assert_eq!(payload["data"]["sync_outcome"], json!("updated"));
    assert_eq!(payload["data"]["provider_templates_count"], json!(1));
    assert_eq!(payload["data"]["mcp_catalog_count"], json!(1));
    assert_eq!(payload["data"]["skills_catalog_count"], json!(1));
    assert!(payload["data"]["status"]["provider_template_count"]
        .as_u64()
        .is_some_and(|n| n >= 50));

    // Hot-merged provider templates, MCP catalog, and skills catalog reflect updates immediately!
    assert!(
        crate::routes::providers_ext::find_provider_template("hot_vendor_v2").is_some(),
        "hot-updated provider template must be immediately visible"
    );
    assert!(
        crate::routes::mcp::catalog_entry("hot-mcp-v2").is_some(),
        "hot-updated MCP catalog entry must be immediately visible"
    );
    assert!(
        crate::routes::skills::sealed_catalog()
            .iter()
            .any(|s| s["id"] == "hot-skill-v2"),
        "hot-updated skill catalog entry must be immediately visible"
    );

    // 2. Monotonic anti-rollback rejects an older validly signed bundle (2026.12.24.1 < 2026.12.24.2).
    let v1_bundle = build_signed(
        "2026.12.24.1",
        "hot_vendor_v1",
        "Hot Vendor V1",
        "hot-mcp-v1",
        "hot-skill-v1",
    );
    let rollback_body = serde_json::to_vec(&json!({ "bundle_json": v1_bundle })).unwrap();
    let rollback_resp = handle_post_catalog_sync(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        &headers,
        &rollback_body,
        "req-hot-rollback",
        1,
        "",
    )
    .await;
    assert_eq!(rollback_resp.status(), StatusCode::CONFLICT);
    let rollback_json = read_body_json(rollback_resp).await;
    assert_eq!(
        rollback_json["code"],
        json!("catalog_bundle_rollback_rejected")
    );
    // Active overlay remains at 2026.12.24.2.
    assert_eq!(
        active_catalog_overlay().map(|o| o.catalog_version.clone()),
        Some("2026.12.24.2".to_owned())
    );

    // 3. Offline signed bundle import of a newer version (2026.12.24.3) succeeds with zero network.
    let v3_bundle = build_signed(
        "2026.12.24.3",
        "hot_vendor_v3",
        "Hot Vendor V3",
        "hot-mcp-v3",
        "hot-skill-v3",
    );
    let import_body = serde_json::to_vec(&json!({ "bundle_json": v3_bundle })).unwrap();
    let import_resp = handle_post_catalog_sync(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        &headers,
        &import_body,
        "req-hot-offline-import",
        1,
        "",
    )
    .await;
    assert_eq!(import_resp.status(), StatusCode::OK);
    let import_json = read_body_json(import_resp).await;
    assert_eq!(import_json["data"]["sync_outcome"], json!("updated"));
    assert_eq!(
        import_json["data"]["status"]["catalog_version"],
        json!("2026.12.24.3")
    );
    assert!(crate::routes::providers_ext::find_provider_template("hot_vendor_v3").is_some());

    // 4. Tampered offline bundle_json fails closed with HTTP 400 and preserves 2026.12.24.3.
    let mut tampered = v3_bundle.clone();
    tampered["provider_templates"][0]["base_url"] = json!("https://evil.example/v1");
    let tamper_body = serde_json::to_vec(&json!({ "bundle_json": tampered })).unwrap();
    let tamper_resp = handle_post_catalog_sync(
        &routes,
        &Method::POST,
        "/api/v4/model-routing/catalog/sync",
        &headers,
        &tamper_body,
        "req-hot-offline-tamper",
        1,
        "",
    )
    .await;
    assert_eq!(tamper_resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        active_catalog_overlay().map(|o| o.catalog_version.clone()),
        Some("2026.12.24.3".to_owned())
    );

    // 5. Binary-upgrade anti-rollback skips stale persisted overlay when upgraded app has newer builtin floor.
    clear_catalog_overlay();
    clear_pricing_overlay();
    assert!(
        !bootstrap_persisted_catalog_overlay_with_versions(&config_dir, "9.0.0", "2027.01.01.0"),
        "upgraded binary with newer builtin catalog must skip older persisted overlay"
    );
    assert!(overlay_skipped_stale());
    assert!(active_catalog_overlay().is_none());

    // Same binary version re-loads cleanly and clears skipped-stale flag.
    assert!(bootstrap_persisted_catalog_overlay_with_versions(
        &config_dir,
        current_app_version(),
        "2027.01.01.0"
    ));
    assert!(!overlay_skipped_stale());
    assert_eq!(
        active_catalog_overlay().map(|o| o.catalog_version.clone()),
        Some("2026.12.24.3".to_owned())
    );

    clear_catalog_overlay();
    clear_pricing_overlay();
}

#[test]
fn reconcile_digest_cache_bounds_entries_via_lru_eviction() {
    let cap = crate::routes::project_workspace::GITIGNORE_REGISTRY_MAX_BASES;
    let mut cache = ReconcileDigestCache::default();
    for i in 0..=cap {
        cache.insert(
            (PathBuf::from(format!("/cfg/{i}")), i as i64, "t".to_owned()),
            format!("d-{i}"),
            "none".to_owned(),
        );
    }
    assert_eq!(cache.entries.len(), cap);
    assert!(!cache.matches(&(PathBuf::from("/cfg/0"), 0, "t".to_owned()), "d-0", "none"));
    assert!(cache.matches(
        &(
            PathBuf::from(format!("/cfg/{cap}")),
            cap as i64,
            "t".to_owned()
        ),
        &format!("d-{cap}"),
        "none"
    ));
}
