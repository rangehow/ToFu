use super::*;
use crate::routes::{ApiStoragePort, RouteStorageError};
use http::header::CONTENT_TYPE;
use http_body_util::BodyExt;

struct DummyStore {
    records: Mutex<BTreeMap<(String, String), Value>>,
    routing_doc: Mutex<Option<Value>>,
}

impl DummyStore {
    fn new() -> Self {
        Self {
            records: Mutex::new(BTreeMap::new()),
            routing_doc: Mutex::new(None),
        }
    }
}

impl ApiStoragePort for DummyStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let guard = self.records.lock().unwrap();
        match operation {
            "record.get" => {
                let ns = payload["namespace"].as_str().unwrap_or_default().to_owned();
                let key = payload["key"].as_str().unwrap_or_default().to_owned();
                Ok(guard
                    .get(&(ns, key))
                    .map(|v| json!({ "value": v, "version": 1 }))
                    .unwrap_or(Value::Null))
            }
            "model_routing.get" => Ok(self
                .routing_doc
                .lock()
                .unwrap()
                .as_ref()
                .map(|doc| json!({ "document": doc, "revision": 1 }))
                .unwrap_or(Value::Null)),
            _ => Ok(Value::Null),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        let mut guard = self.records.lock().unwrap();
        match operation {
            "record.put" => {
                let ns = payload["namespace"].as_str().unwrap_or_default().to_owned();
                let key = payload["key"].as_str().unwrap_or_default().to_owned();
                guard.insert((ns, key), payload["value"].clone());
                Ok(json!({ "ok": true, "version": 1 }))
            }
            "record.delete" => {
                let ns = payload["namespace"].as_str().unwrap_or_default().to_owned();
                let key = payload["key"].as_str().unwrap_or_default().to_owned();
                guard.remove(&(ns, key));
                Ok(json!({ "ok": true }))
            }
            _ => Ok(json!({ "ok": true })),
        }
    }
}

fn test_principal(owner: i64, tenant: &str, scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: format!("test-key-{owner}"),
        name: "test".to_owned(),
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner),
        account_user_id: owner.to_string(),
        tenant_id: Some(tenant.to_owned()),
    }
}

#[test]
fn md5_matches_rfc1321_test_vectors() {
    let vectors: &[(&[u8], &str)] = &[
        (b"", "d41d8cd98f00b204e9800998ecf8427e"),
        (b"a", "0cc175b9c0f1b6a831c399e269772661"),
        (b"abc", "900150983cd24fb0d6963f7d28e17f72"),
        (b"message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
        (
            b"abcdefghijklmnopqrstuvwxyz",
            "c3fcd3d76192e4007dfb496cca67e13b",
        ),
        (
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
            "d174ab98d277d9f5a5611c2c9f419d9f",
        ),
        (
            b"12345678901234567890123456789012345678901234567890123456789012345678901234567890",
            "57edf4a22be3c955ac49da2e2107b67a",
        ),
    ];
    for (input, expected) in vectors {
        assert_eq!(md5_hex(input), *expected);
    }
    // Verify NiuTrans v2 sorted-key signing determinism.
    let sig = niutrans_v2_sign(
        "app123",
        "secret456",
        "en",
        "zh",
        "Hello 世界",
        "1700000000",
    );
    let expected = md5_hex(
        "apikey=secret456&appId=app123&from=en&srcText=Hello 世界&timestamp=1700000000&to=zh"
            .as_bytes(),
    );
    assert_eq!(sig, expected);
    assert_eq!(sig.len(), 32);
}

#[test]
fn notranslate_placeholder_roundtrip_handles_chinese_and_passthrough() {
    let src = "Please translate this: <notranslate>保留这段中文测试</notranslate> and <nt>API_KEY_42</nt> plus <NoTranslate>混合UTF-8文本</NoTranslate>.";
    let (masked, segments, has_translatable) = extract_notranslate_segments(src);
    assert!(has_translatable);
    assert_eq!(segments.len(), 3);
    assert_eq!(segments[0], "保留这段中文测试");
    assert_eq!(segments[1], "API_KEY_42");
    assert_eq!(segments[2], "混合UTF-8文本");
    assert!(masked.contains("__TOFU_NT_0__"));
    assert!(masked.contains("__TOFU_NT_1__"));
    assert!(masked.contains("__TOFU_NT_2__"));
    assert!(!masked.contains("保留这段中文测试"));

    // Simulated translation with mixed-case placeholder normalization.
    let simulated = "请翻译这个：__TOFU_NT_0__ 和 __tofu_nt_1__ 以及 __TOFU_NT_2__。";
    let restored = restore_notranslate_segments(simulated, &segments);
    assert_eq!(
        restored,
        "请翻译这个：保留这段中文测试 和 API_KEY_42 以及 混合UTF-8文本。"
    );

    // Passthrough when nothing outside <notranslate>/<nt> remains.
    let only_nt = "  <notranslate>无需翻译的中文</notranslate>\n<nt>12345</nt>  ";
    let (m2, segs2, has_t2) = extract_notranslate_segments(only_nt);
    assert!(!has_t2);
    assert_eq!(
        restore_notranslate_segments(&m2, &segs2),
        "  无需翻译的中文\n12345  "
    );

    // Multibyte Chinese paragraph chunking is lossless.
    let long_zh = "第一段中文内容\n\n第二段中文内容\n\n第三段很长的中文内容测试切分";
    let chunks = chunk_text_for_translation(long_zh, 8);
    assert!(chunks.len() >= 3);
    let mut rebuilt = String::new();
    for (chunk, sep) in chunks {
        rebuilt.push_str(sep);
        rebuilt.push_str(&chunk);
    }
    assert_eq!(rebuilt, long_zh);
}

struct ScriptedTranslatePort {
    calls: Mutex<Vec<String>>,
    reject_provider: Option<String>,
    ordinary_bad_request: bool,
}

impl ScriptedTranslatePort {
    fn new(reject_provider: Option<&str>, ordinary_bad_request: bool) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            reject_provider: reject_provider.map(str::to_owned),
            ordinary_bad_request,
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl crate::routes::execution::TaskExecutionPort for ScriptedTranslatePort {
    fn start_task(
        &self,
        _owner_user_id: i64,
        _body: &Value,
    ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
        Ok(Value::Null)
    }

    fn abort_task(
        &self,
        _owner_user_id: i64,
        _task_id: &str,
    ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
        Ok(Value::Null)
    }

    fn execute_headless_text(
        &self,
        _owner_user_id: i64,
        request: HeadlessTextRequest,
    ) -> crate::routes::execution::HeadlessTextFuture<'_> {
        let provider_id = request.target.provider_id.clone();
        self.calls.lock().unwrap().push(provider_id.clone());
        let reject = self.reject_provider.as_deref() == Some(provider_id.as_str());
        let ordinary_bad_request = self.ordinary_bad_request;
        let model = request.target.model_id.clone();
        Box::pin(async move {
            if reject {
                return Err(crate::routes::execution::TaskExecutionFailure::new(
                    StatusCode::PRECONDITION_FAILED,
                    "headless_text_credential_rejected",
                    "Provider credential rejected",
                    "Upstream provider rejected the configured credential (HTTP 400)",
                ));
            }
            if ordinary_bad_request {
                return Err(crate::routes::execution::TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "headless_text_upstream_error",
                    "Upstream provider error",
                    "Upstream provider HTTP 400: {\"error\":{\"code\":400,\"message\":\"Invalid field\",\"status\":\"INVALID_ARGUMENT\"}}",
                ));
            }
            Ok(Some(crate::routes::execution::HeadlessTextResponse {
                text: "translated".to_owned(),
                model,
                input_tokens: 3,
                output_tokens: 2,
            }))
        })
    }
}

fn translate_test_candidate(provider_id: &str, model: &str) -> ResolvedProviderTarget {
    ResolvedProviderTarget {
        model_id: model.to_owned(),
        wire_model: model.to_owned(),
        provider_id: provider_id.to_owned(),
        base_url: "http://127.0.0.1:9/v1".to_owned(),
        protocol: "openai".to_owned(),
        api_key: "sk-test-not-a-real-key".to_owned(),
        extra_headers: Vec::new(),
        paid_chat: None,
    }
}

#[test]
fn translation_session_is_stable_scoped_and_preserves_explicit_headers() {
    let mut target = translate_test_candidate("opencode_go", "kimi-k3.2-flash");
    let headers = translation_headers(&target, 1, "a");
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].0, "x-opencode-session");
    assert!(!headers[0].1.is_empty());
    assert_eq!(headers, translation_headers(&target, 1, "a"));
    assert_ne!(headers, translation_headers(&target, 2, "a"));
    assert_ne!(headers, translation_headers(&target, 1, "b"));
    target.extra_headers = vec![("X-OpenCode-Session".into(), "explicit".into())];
    assert_eq!(translation_headers(&target, 1, "a"), target.extra_headers);
    let other = translate_test_candidate("other", "model");
    assert!(translation_headers(&other, 1, "a").is_empty());
}

#[tokio::test]
async fn rejected_provider_credential_routes_to_healthy_candidate_and_is_not_retried() {
    let routes = NativeRoutes::with_store(Arc::new(DummyStore::new()));
    let owner = 9501;
    let tenant = "tenant-translate-cred";
    let bad = translate_test_candidate("sub_credit_antigravity", "gemini-3.6-flash");
    let good = translate_test_candidate("healthy_provider", "healthy-model");
    let port = ScriptedTranslatePort::new(Some("sub_credit_antigravity"), false);

    let ok = execute_translate_candidates(
        &routes,
        owner,
        tenant,
        &port,
        &[bad.clone(), good],
        "sys",
        "hello",
        None,
    )
    .await
    .expect("healthy fallback candidate must succeed");
    assert_eq!(ok.1, "healthy-model");
    assert_eq!(
        port.calls(),
        vec![
            "sub_credit_antigravity".to_owned(),
            "healthy_provider".to_owned()
        ]
    );
    let health = routes.route_health_for_owner(owner, tenant).await;
    assert!(health.target_unavailable(
        &translate_credential_health_target("sub_credit_antigravity"),
        now_seconds()
    ));
    // The translate rejection is provider-scoped in its own namespace and
    // must not masquerade as canonical credential/deployment health used by
    // other routes (even when a real credential id equals the provider id).
    for other in [
        tofu_model_routing::health::HealthTarget::new("credential", "sub_credit_antigravity", ""),
        tofu_model_routing::health::HealthTarget::new("deployment", "dep_bad", ""),
        tofu_model_routing::health::HealthTarget::new("connection", "conn_bad", ""),
    ] {
        assert!(
            !health.target_unavailable(&other, now_seconds()),
            "translate rejection polluted canonical health target {other:?}"
        );
    }
    let mut routing_health = health.clone();
    let (unavailable, _, reasons) = routing_health.candidate_state(
        "sub_credit_antigravity",
        "dep_bad",
        "conn_bad",
        "sub_credit_antigravity",
        "",
        now_seconds(),
    );
    assert!(
        !unavailable,
        "canonical routing must not consume the translate pseudo-key: {reasons:?}"
    );

    let calls_before = port.calls().len();
    let err = execute_translate_candidates(
        &routes,
        owner,
        tenant,
        &port,
        &[bad],
        "sys",
        "hello again",
        None,
    )
    .await
    .expect_err("marked credential must fail with structured provider_unavailable");
    assert!(
        matches!(err, TranslateError::ProviderUnavailable(_)),
        "{err:?}"
    );
    assert_eq!(
        port.calls().len(),
        calls_before,
        "unhealthy provider must not be called again"
    );
}

#[tokio::test]
async fn ordinary_400_request_error_does_not_mark_provider_unhealthy() {
    let routes = NativeRoutes::with_store(Arc::new(DummyStore::new()));
    let owner = 9502;
    let tenant = "tenant-translate-400";
    let candidate = translate_test_candidate("provider_ok", "model-ok");
    let port = ScriptedTranslatePort::new(None, true);
    for expected_calls in [1usize, 2] {
        let err = execute_translate_candidates(
            &routes,
            owner,
            tenant,
            &port,
            std::slice::from_ref(&candidate),
            "sys",
            "hello",
            None,
        )
        .await
        .expect_err("ordinary upstream 400 remains an upstream error");
        assert!(matches!(err, TranslateError::Upstream(_)), "{err:?}");
        assert_eq!(port.calls().len(), expected_calls);
    }
    let health = routes.route_health_for_owner(owner, tenant).await;
    assert!(!health.target_unavailable(
        &translate_credential_health_target("provider_ok"),
        now_seconds()
    ));
}

#[test]
fn provider_unavailable_translate_error_is_structured_problem_not_bare_502() {
    let err = TranslateError::ProviderUnavailable(translate_credential_rejected_detail(
        "sub_credit_antigravity",
    ));
    let response = translate_error_response(&Method::POST, &err, "/api/v4/translate", "req-cred");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let bytes = rt
        .block_on(response.into_body().collect())
        .expect("body")
        .to_bytes();
    let value: Value = serde_json::from_slice(&bytes).expect("json body");
    assert_eq!(value["code"], "provider_unavailable");
    let detail = value["detail"].as_str().unwrap_or("");
    assert!(detail.contains("sub_credit_antigravity"), "{detail}");
    assert!(!detail.contains("sk-test"), "{detail}");
}

fn translate_routing_doc() -> Value {
    json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "providers": [
            {"provider_id": "healthy_provider", "name": "Healthy", "scope": "owner"},
            {"provider_id": "sub_credit_antigravity", "name": "Bad", "scope": "owner"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa_healthy", "provider_id": "healthy_provider", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "pa_bad", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "conn_healthy", "provider_access_id": "pa_healthy", "provider_id": "healthy_provider", "base_url": "http://127.0.0.1:9/v1", "protocol": "openai", "enabled": true, "priority": 1},
            {"connection_id": "conn_bad", "provider_access_id": "pa_bad", "provider_id": "sub_credit_antigravity", "base_url": "http://127.0.0.1:10/v1", "protocol": "openai", "enabled": true, "priority": 1}
        ],
        "credentials": [],
        "offerings": [
            {"offering_id": "off_healthy", "provider_access_id": "pa_healthy", "enabled": true, "identity_state": "confirmed",
             "model": {"creator_id": "local", "model_id": "healthy-model"}, "capabilities": ["text"], "priority": 1,
             "actual_pricing": {"currency": "USD", "unit": "per_million_tokens", "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}},
            {"offering_id": "off_bad", "provider_access_id": "pa_bad", "enabled": true, "identity_state": "confirmed",
             "model": {"creator_id": "google", "model_id": "gemini-3.6-flash"}, "capabilities": ["text", "cheap"], "priority": 2,
             "actual_pricing": {"currency": "USD", "unit": "per_million_tokens", "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}}
        ],
        "deployments": [
            {"deployment_id": "dep_healthy", "offering_id": "off_healthy", "connection_id": "conn_healthy", "wire_model_id": "healthy-model", "priority": 1, "enabled": true},
            {"deployment_id": "dep_bad", "offering_id": "off_bad", "connection_id": "conn_bad", "wire_model_id": "gemini-3.6-flash", "priority": 1, "enabled": true}
        ]
    })
}

#[tokio::test]
async fn background_translate_credential_rejection_is_shared_with_sync_requests() {
    let store = Arc::new(DummyStore::new());
    *store.routing_doc.lock().unwrap() = Some(translate_routing_doc());
    let port = Arc::new(ScriptedTranslatePort::new(
        Some("sub_credit_antigravity"),
        false,
    ));
    let routes = NativeRoutes::with_store(store.clone() as Arc<dyn ApiStoragePort>)
        .with_task_execution(port.clone());
    let owner = 9601;
    let tenant = "tenant-translate-bg-health";
    let principal = test_principal(owner, tenant, &["agents:translate"]);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());

    let start_body = serde_json::to_vec(&json!({
        "text": "hello from background translation",
        "targetLang": "English",
    }))
    .unwrap();
    let started = handle(
        &routes,
        &Method::POST,
        "/api/v4/translate/start",
        &headers,
        &start_body,
        Some(&principal),
        "req-translate-bg-start",
    )
    .await
    .unwrap();
    assert_eq!(started.status(), StatusCode::OK);
    let started: Value =
        serde_json::from_slice(&started.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let task_id = started["data"]["taskId"].as_str().unwrap().to_owned();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(record) = load_translate_task_record(&routes, owner, tenant, &task_id).await {
            if record.status == "done" {
                break;
            }
            assert_ne!(record.status, "error", "{:?}", record.error);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "background translate task did not finish"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Background cheap tier was rejected, its route health was recorded in
    // the shared owner table, and the healthy chat candidate succeeded.
    assert_eq!(
        port.calls(),
        vec![
            "sub_credit_antigravity".to_owned(),
            "healthy_provider".to_owned()
        ]
    );
    let health = routes.route_health_for_owner(owner, tenant).await;
    assert!(health.target_unavailable(
        &translate_credential_health_target("sub_credit_antigravity"),
        now_seconds()
    ));

    // A foreground sync request resolves the same cheap tier, skips the
    // background-marked provider without touching the port, and succeeds
    // on the healthy candidate.
    let sync_body = serde_json::to_vec(&json!({
        "text": "hello from foreground translation",
        "targetLang": "English",
    }))
    .unwrap();
    let synced = handle(
        &routes,
        &Method::POST,
        "/api/v4/translate",
        &headers,
        &sync_body,
        Some(&principal),
        "req-translate-sync-after-bg",
    )
    .await
    .unwrap();
    assert_eq!(synced.status(), StatusCode::OK);
    let synced: Value =
        serde_json::from_slice(&synced.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(synced["data"]["model"], "healthy-model");
    assert_eq!(
        port.calls(),
        vec![
            "sub_credit_antigravity".to_owned(),
            "healthy_provider".to_owned(),
            "healthy_provider".to_owned()
        ],
        "foreground request must not call the provider marked rejected by background work"
    );
}

#[tokio::test]
async fn translate_registry_start_poll_batch_and_abort_lifecycle() {
    let store = Arc::new(DummyStore::new());
    let routes = NativeRoutes::with_store(store.clone());
    let owner_a = 9101;
    let owner_b = 9102;
    let tenant = "tenant-reg-test";
    let task_id = format!("tr_unit_lifecycle_{}", now_millis());
    let abort_rx =
        register_translate_task(&routes, owner_a, tenant.to_owned(), task_id.clone()).await;
    assert!(!*abort_rx.borrow());

    // Owner + tenant isolation on single poll.
    let polled = get_translate_task(&routes, owner_a, tenant, &task_id)
        .await
        .expect("owner can poll");
    assert_eq!(polled["status"], json!("running"));
    assert_eq!(polled["taskId"], json!(task_id));
    assert!(get_translate_task(&routes, owner_b, tenant, &task_id)
        .await
        .is_none());
    assert!(
        get_translate_task(&routes, owner_a, "other-tenant", &task_id)
            .await
            .is_none()
    );

    // Partial update surfaces on poll and poll-batch.
    update_translate_task_partial(
        &routes,
        owner_a,
        tenant,
        &task_id,
        "阶段译文".to_owned(),
        "test-model".to_owned(),
        "Translating (1/2)…".to_owned(),
    )
    .await;
    let batch = poll_translate_batch(
        &routes,
        owner_a,
        tenant,
        &[json!(task_id.clone()), json!("tr_missing_task")],
    )
    .await;
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0]["status"], json!("running"));
    assert_eq!(batch[0]["partial"], json!("阶段译文"));
    assert_eq!(batch[0]["model"], json!("test-model"));
    assert_eq!(batch[1]["taskId"], json!("tr_missing_task"));
    assert_eq!(batch[1]["status"], json!("not_found"));

    // Foreign owner cannot abort; owning user aborts cleanly and signals watch channel.
    assert!(!abort_translate_task(&routes, owner_b, tenant, &task_id).await);
    assert!(!*abort_rx.borrow());
    assert!(abort_translate_task(&routes, owner_a, tenant, &task_id).await);
    assert!(*abort_rx.borrow());

    let after_abort = get_translate_task(&routes, owner_a, tenant, &task_id)
        .await
        .expect("record retained");
    assert_eq!(after_abort["status"], json!("aborted"));

    // Terminal abort cannot be overwritten by late completion.
    finish_translate_task(
        &routes,
        owner_a,
        tenant,
        &task_id,
        TranslateTaskOutcome::Done {
            translated: "should not overwrite".to_owned(),
            model: "test-model".to_owned(),
            usage: TranslationUsage::default(),
        },
    )
    .await;
    let still_aborted = get_translate_task(&routes, owner_a, tenant, &task_id)
        .await
        .expect("record still aborted");
    assert_eq!(still_aborted["status"], json!("aborted"));

    // Simulate restart: a fresh NativeRoutes backed by the same durable store still polls the record.
    let restarted_routes = NativeRoutes::with_store(store.clone());
    let principal_a = test_principal(owner_a, tenant, &["agents:translate"]);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());

    let poll_resp = handle(
        &restarted_routes,
        &Method::GET,
        &format!("/api/v4/translate/poll/{task_id}"),
        &headers,
        b"",
        Some(&principal_a),
        "req-poll",
    )
    .await
    .unwrap();
    assert_eq!(poll_resp.status(), StatusCode::OK);
    let poll_bytes = poll_resp.into_body().collect().await.unwrap().to_bytes();
    let poll_json: Value = serde_json::from_slice(&poll_bytes).unwrap();
    assert_eq!(poll_json["data"]["status"], json!("aborted"));

    let missing_resp = handle(
        &routes,
        &Method::GET,
        "/api/v4/translate/poll/nonexistent-id",
        &headers,
        b"",
        Some(&principal_a),
        "req-miss",
    )
    .await
    .unwrap();
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    let miss_bytes = missing_resp.into_body().collect().await.unwrap().to_bytes();
    let miss_json: Value = serde_json::from_slice(&miss_bytes).unwrap();
    assert_eq!(miss_json["status"], json!("not_found"));

    // Verify HTTP poll-batch and HTTP abort endpoints.
    let task_id_2 = format!("tr_unit_http_abort_{}", now_millis());
    let abort_rx_2 =
        register_translate_task(&routes, owner_a, tenant.to_owned(), task_id_2.clone()).await;
    let batch_body = serde_json::to_vec(&json!({
        "taskIds": [task_id_2, "nonexistent-batch-id"],
    }))
    .unwrap();
    let batch_resp = handle(
        &routes,
        &Method::POST,
        "/api/v4/translate/poll-batch",
        &headers,
        &batch_body,
        Some(&principal_a),
        "req-batch",
    )
    .await
    .unwrap();
    assert_eq!(batch_resp.status(), StatusCode::OK);
    let batch_bytes = batch_resp.into_body().collect().await.unwrap().to_bytes();
    let batch_json: Value = serde_json::from_slice(&batch_bytes).unwrap();
    assert_eq!(batch_json["data"]["items"][0]["status"], json!("running"));
    assert_eq!(batch_json["data"]["items"][1]["status"], json!("not_found"));

    let abort_resp = handle(
        &routes,
        &Method::POST,
        &format!("/api/v4/translate/abort/{task_id_2}"),
        &headers,
        b"",
        Some(&principal_a),
        "req-abort",
    )
    .await
    .unwrap();
    assert_eq!(abort_resp.status(), StatusCode::OK);
    assert!(*abort_rx_2.borrow());
    let abort_missing = handle(
        &routes,
        &Method::POST,
        "/api/v4/translate/abort/nonexistent-abort-id",
        &headers,
        b"",
        Some(&principal_a),
        "req-abort-miss",
    )
    .await
    .unwrap();
    assert_eq!(abort_missing.status(), StatusCode::NOT_FOUND);

    // Verify sync translate passthrough for <notranslate>-only text needs no provider.
    let sync_body = serde_json::to_vec(&json!({
        "text": "<notranslate>纯不翻译中文内容</notranslate>",
        "targetLang": "English",
    }))
    .unwrap();
    let sync_resp = handle(
        &routes,
        &Method::POST,
        "/api/v4/translate",
        &headers,
        &sync_body,
        Some(&principal_a),
        "req-sync-nt",
    )
    .await
    .unwrap();
    assert_eq!(sync_resp.status(), StatusCode::OK);
    let sync_bytes = sync_resp.into_body().collect().await.unwrap().to_bytes();
    let sync_json: Value = serde_json::from_slice(&sync_bytes).unwrap();
    assert_eq!(sync_json["data"]["translated"], json!("纯不翻译中文内容"));
    assert_eq!(sync_json["data"]["model"], json!("passthrough"));

    // Verify targets_differ distinguishes distinct fallback tiers.
    let cheap = ResolvedProviderTarget {
        model_id: "cheap-m".into(),
        wire_model: "cheap-m".into(),
        provider_id: "p1".into(),
        base_url: "https://a.invalid".into(),
        protocol: "openai".into(),
        api_key: String::new(),
        extra_headers: Vec::new(),
        paid_chat: None,
    };
    let chat_same = cheap.clone();
    let mut chat_other = cheap.clone();
    chat_other.wire_model = "chat-m".into();
    assert!(!targets_differ(&cheap, &chat_same));
    assert!(targets_differ(&cheap, &chat_other));
}

#[tokio::test]
async fn agents_browser_fetch_refuses_ssrf_private_and_loopback_urls() {
    let routes = NativeRoutes::with_store(Arc::new(DummyStore::new()));
    let principal = test_principal(77, "tenant-ssrf", &["agents:browser"]);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());

    for blocked_url in [
        "http://127.0.0.1:8080/secret",
        "http://localhost/admin",
        "http://169.254.169.254/latest/meta-data/",
        "http://10.0.0.1/internal",
        "http://[::1]/private",
        "file:///etc/passwd",
    ] {
        let body = serde_json::to_vec(&json!({ "url": blocked_url })).unwrap();
        let resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/agents/browser/fetch",
            &headers,
            &body,
            Some(&principal),
            "req-ssrf",
        )
        .await
        .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 SSRF refusal for {blocked_url}"
        );
    }
}

#[tokio::test]
async fn translate_registry_never_evicts_running_tasks_and_tracks_usage() {
    let routes = NativeRoutes::with_store(Arc::new(DummyStore::new()));
    let prefix = format!("tr_no_cap_{}_", now_millis());
    let mut ids = Vec::with_capacity(520);
    for idx in 0..520 {
        let id = format!("{prefix}{idx}");
        let _rx = register_translate_task(&routes, 999, "t-cap".into(), id.clone()).await;
        ids.push(id);
    }
    // Every single registered running task must remain present (no 512 cap).
    for id in &ids {
        assert!(
            get_translate_task(&routes, 999, "t-cap", id)
                .await
                .is_some(),
            "live translate task {id} must never be evicted"
        );
    }
    let usage = TranslationUsage::from_value(&json!({
        "prompt_tokens": 120,
        "completion_tokens": 45,
    }));
    finish_translate_task(
        &routes,
        999,
        "t-cap",
        &ids[0],
        TranslateTaskOutcome::Done {
            translated: "ok".into(),
            model: "cheap-1".into(),
            usage,
        },
    )
    .await;
    let polled = get_translate_task(&routes, 999, "t-cap", &ids[0])
        .await
        .unwrap();
    assert_eq!(polled["usage"]["prompt_tokens"], json!(120));
    assert_eq!(polled["usage"]["completion_tokens"], json!(45));
    assert_eq!(polled["usage"]["total_tokens"], json!(165));

    // Clean up live abort senders.
    let mut guard = active_translate_aborts().lock().unwrap();
    for id in &ids {
        guard.remove(&(999, id.clone()));
    }
}

#[test]
fn translate_record_put_command_id_is_content_addressed_and_bounded() {
    let p1 = Map::from_iter([
        ("namespace".into(), json!("translation_usage_v1")),
        ("key".into(), json!("u7:task-1:1000")),
        (
            "value".into(),
            json!({
                "ownerUserId": 7,
                "taskId": "task-1",
                "promptTokens": 10,
                "nested": {"a": 1, "b": 2},
            }),
        ),
    ]);
    let p2 = Map::from_iter([
        (
            "value".into(),
            json!({
                "nested": {"b": 2, "a": 1},
                "promptTokens": 10,
                "taskId": "task-1",
                "ownerUserId": 7,
            }),
        ),
        ("key".into(), json!("u7:task-1:1000")),
        ("namespace".into(), json!("translation_usage_v1")),
    ]);
    let mut p_diff = p1.clone();
    p_diff["value"]["promptTokens"] = json!(11);
    let expected_digest = sorted_json_sha256_hex(&json!({
        "operation": "record.put",
        "owner_user_id": 7,
        "payload": Value::Object(p1.clone()),
    }));

    // 1. translation-usage site.
    let (ret, u1) = translation_usage_command_id(7, "task-1", 1000, p1.clone());
    let (_, u2) = translation_usage_command_id(7, "task-1", 1000, p2.clone());
    let (_, u_diff) = translation_usage_command_id(7, "task-1", 1000, p_diff.clone());
    let (_, u_owner) = translation_usage_command_id(8, "task-1", 1000, p1.clone());
    assert_eq!(ret, p1);
    assert_eq!(u1, u2);
    assert_eq!(
        u1,
        format!("translation-usage:task-1:1000:{}", &expected_digest[..16])
    );
    assert_ne!(u1, u_diff);
    assert_ne!(u1, u_owner);

    let exact_u = "t".repeat(160);
    let (_, u_200) = translation_usage_command_id(7, &exact_u, 1000, p1.clone());
    assert_eq!(u_200.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
    assert!(u_200.starts_with(&format!("translation-usage:{exact_u}:1000:")));
    let over_u = "t".repeat(161);
    let (_, u_201) = translation_usage_command_id(7, &over_u, 1000, p1.clone());
    assert!(u_201.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    assert!(u_201.ends_with(&format!(":{expected_digest}")));

    // 2. translate-task site.
    let (ret, t1) = translate_task_command_id(7, "task-1", 1000, p1.clone());
    let (_, t2) = translate_task_command_id(7, "task-1", 1000, p2);
    let (_, t_diff) = translate_task_command_id(7, "task-1", 1000, p_diff.clone());
    let (_, t_owner) = translate_task_command_id(8, "task-1", 1000, p1.clone());
    assert_eq!(ret, p1);
    assert_eq!(t1, t2);
    assert_eq!(
        t1,
        format!("translate-task:7:task-1:1000:{}", &expected_digest[..16])
    );
    assert_ne!(t1, t_diff);
    assert_ne!(t1, t_owner);

    let exact_t = "t".repeat(161);
    let (_, t_200) = translate_task_command_id(7, &exact_t, 1000, p1.clone());
    assert_eq!(t_200.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
    assert!(t_200.starts_with(&format!("translate-task:7:{exact_t}:1000:")));
    let over_t = "t".repeat(162);
    let (_, t_201) = translate_task_command_id(7, &over_t, 1000, p1.clone());
    assert!(t_201.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    assert!(t_201.ends_with(&format!(":{expected_digest}")));

    for bad in [
        "t".repeat(250),
        "译".repeat(100),
        "task\0nul".to_owned(),
        "task\r\n".to_owned(),
        "task\x7fdel".to_owned(),
    ] {
        let bad_hex = sha256_hex(bad.as_bytes());
        for (prefix, fb1, fb2, fb_diff) in [
            (
                "translation-usage:7:1000:",
                translation_usage_command_id(7, &bad, 1000, p1.clone()).1,
                translation_usage_command_id(7, &format!("{bad}x"), 1000, p1.clone()).1,
                translation_usage_command_id(7, &bad, 1000, p_diff.clone()).1,
            ),
            (
                "translate-task:7:1000:",
                translate_task_command_id(7, &bad, 1000, p1.clone()).1,
                translate_task_command_id(7, &format!("{bad}x"), 1000, p1.clone()).1,
                translate_task_command_id(7, &bad, 1000, p_diff.clone()).1,
            ),
        ] {
            assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
            let rest = fb1.strip_prefix(prefix).unwrap();
            let (task_hex, body_hex) = rest.split_once(':').unwrap();
            assert_eq!(task_hex, bad_hex);
            assert_eq!(body_hex, expected_digest);
            assert_ne!(fb1, fb2);
            assert_ne!(fb1, fb_diff);
        }
    }

    let (_, u_extreme) =
        translation_usage_command_id(i64::MIN, &"t".repeat(250), i64::MIN, p1.clone());
    let (_, t_extreme) = translate_task_command_id(i64::MIN, &"t".repeat(250), i64::MIN, p1);
    assert!(u_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    assert!(t_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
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
async fn run_async_without_blocking<T, F>(fifo: &Path, label: &str, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    match tokio::time::timeout(std::time::Duration::from_secs(2), fut).await {
        Ok(val) => val,
        Err(_) => {
            let _ = rustix::fs::open(
                fifo,
                rustix::fs::OFlags::WRONLY
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            );
            panic!("{label} blocked on FIFO");
        }
    }
}

#[tokio::test]
async fn bounded_nofollow_translate_server_config_reads_reject_oversize_symlink_and_fifo() {
    let tmp = tempfile::tempdir().unwrap();
    let make_routes = |data_dir: &Path| {
        NativeRoutes::with_store(Arc::new(DummyStore::new())).with_data_dir(data_dir.to_path_buf())
    };

    // Missing file preserves None for MT config and Ok(_) for search config.
    let empty = tmp.path().join("empty");
    assert!(load_mt_provider_config(&empty.join("config"))
        .await
        .is_none());
    assert!(load_search_runtime_config(&make_routes(&empty), None)
        .await
        .is_ok());

    // Normal regular file loads cleanly.
    let ok_data = tmp.path().join("ok");
    let ok_cfg = ok_data.join("config");
    std::fs::create_dir_all(&ok_cfg).unwrap();
    let ok_file = ok_cfg.join("server_config.json");
    std::fs::write(
        &ok_file,
        r#"{"mt_provider":{"enabled":true,"api_key":"mt-key","provider":"niutrans"},"search":{"skip_domains":["example.test"]}}"#,
    )
    .unwrap();
    assert_eq!(
        load_mt_provider_config(&ok_cfg).await.unwrap().api_key,
        "mt-key"
    );
    let search_cfg = load_search_runtime_config(&make_routes(&ok_data), None)
        .await
        .unwrap();
    assert!(search_cfg
        .safety
        .skip_domains
        .iter()
        .any(|d| d == "example.test"));

    // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) is rejected.
    let big_data = tmp.path().join("big");
    let big_cfg = big_data.join("config");
    std::fs::create_dir_all(&big_cfg).unwrap();
    let prefix = r#"{"mt_provider":{"enabled":true,"api_key":"mt-key"},"search":{"skip_domains":["example.test"]},"pad":""#;
    let suffix = r#""}"#;
    let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
    std::fs::write(
        big_cfg.join("server_config.json"),
        format!("{prefix}{pad}{suffix}"),
    )
    .unwrap();
    assert!(load_mt_provider_config(&big_cfg).await.is_none());
    assert!(load_search_runtime_config(&make_routes(&big_data), None)
        .await
        .is_err());

    #[cfg(unix)]
    {
        let link_data = tmp.path().join("link");
        let link_cfg = link_data.join("config");
        std::fs::create_dir_all(&link_cfg).unwrap();
        std::os::unix::fs::symlink(&ok_file, link_cfg.join("server_config.json")).unwrap();
        assert!(load_mt_provider_config(&link_cfg).await.is_none());
        assert!(load_search_runtime_config(&make_routes(&link_data), None)
            .await
            .is_err());

        let fifo_data = tmp.path().join("fifo");
        let fifo_cfg = fifo_data.join("config");
        std::fs::create_dir_all(&fifo_cfg).unwrap();
        let fifo_file = fifo_cfg.join("server_config.json");
        make_fifo(&fifo_file);
        assert!(run_async_without_blocking(
            &fifo_file,
            "load_mt_provider_config",
            load_mt_provider_config(&fifo_cfg),
        )
        .await
        .is_none());
        let fifo_routes = make_routes(&fifo_data);
        assert!(run_async_without_blocking(
            &fifo_file,
            "load_search_runtime_config",
            load_search_runtime_config(&fifo_routes, None),
        )
        .await
        .is_err());
    }
}

#[tokio::test]
async fn agents_translate_poll_missing_returns_canonical_v4_problem_details() {
    let store = Arc::new(DummyStore::new());
    let routes = NativeRoutes::with_store(store);
    let ctx = AuthContext {
        key_id: "k-test".to_owned(),
        name: "test".to_owned(),
        scopes: ["agents:translate".to_owned()].into_iter().collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(1),
        account_user_id: String::new(),
        tenant_id: None,
    };
    let resp = handle(
        &routes,
        &Method::GET,
        "/api/v4/agents/translate/poll/missing-task",
        &HeaderMap::new(),
        b"",
        Some(&ctx),
        "req-poll-404",
    )
    .await
    .expect("matched route");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["status"], json!(404));
    assert_eq!(parsed["title"], json!("Resource not found"));
    assert_eq!(parsed["detail"], json!("Task not found"));
}
