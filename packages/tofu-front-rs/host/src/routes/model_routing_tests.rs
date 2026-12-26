use super::*;
use crate::routes::model_catalog_sync::CATALOG_TEST_LOCK;

#[test]
fn provider_id_matcher_excludes_reserved_routes() {
    for reserved in ["templates", "probe", "catpaw"] {
        assert!(match_route(&format!("/api/v4/providers/{reserved}")).is_none());
    }
    assert!(matches!(
        match_route("/api/v4/providers/openai"),
        Some(ModelRoutingRoute::ProviderGet(id)) if id == "openai"
    ));
}

#[test]
fn provider_bundle_partitions_aggregate_cleanly() {
    let doc = json!({
        "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
        "revision": 2,
        "creators": [],
        "models": [],
        "providers": [
            {"provider_id": "p1", "display_name": "One"},
            {"provider_id": "p2", "display_name": "Two"}
        ],
        "provider_accesses": [
            {"provider_access_id": "pa1", "provider_id": "p1"},
            {"provider_access_id": "pa2", "provider_id": "p2"}
        ],
        "connections": [
            {"connection_id": "c1", "provider_access_id": "pa1"},
            {"connection_id": "c2", "provider_access_id": "pa2"}
        ],
        "credentials": [
            {"credential_id": "cr1", "provider_access_id": "pa1"}
        ],
        "offerings": [
            {"offering_id": "o1", "provider_access_id": "pa1"}
        ],
        "deployments": [
            {"deployment_id": "d1", "offering_id": "o1", "connection_id": "c1"},
            {"deployment_id": "d2", "offering_id": "o1", "connection_id": "c2"}
        ]
    });
    let bundle = provider_bundle(doc.as_object().unwrap(), "p1").unwrap();
    assert_eq!(bundle["provider"]["provider_id"], "p1");
    assert_eq!(bundle["provider_access"]["provider_access_id"], "pa1");
    assert_eq!(bundle["connections"].as_array().unwrap().len(), 1);
    assert_eq!(bundle["credentials"].as_array().unwrap().len(), 1);
    assert_eq!(bundle["offerings"].as_array().unwrap().len(), 1);
    assert_eq!(bundle["deployments"].as_array().unwrap().len(), 1);
    assert!(provider_bundle(doc.as_object().unwrap(), "missing").is_none());
}

/// Opt-in probe against one real `model_routing.get` row: the read
/// projection and the admission/commit preparation must both accept the
/// owner's current authority.
#[test]
#[ignore = "live probe: set TOFU_LIVE_MODEL_ROUTING and TOFU_PROJECT_ROOT"]
fn live_authority_projects_and_reprepares() {
    let path = std::env::var("TOFU_LIVE_MODEL_ROUTING")
        .expect("set TOFU_LIVE_MODEL_ROUTING to a model_routing.get JSON row");
    let root =
        std::env::var("TOFU_PROJECT_ROOT").expect("set TOFU_PROJECT_ROOT to the checkout root");
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let document = raw["document"].as_object().unwrap().clone();
    struct EmptyStore;
    impl crate::routes::ApiStoragePort for EmptyStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
    }
    let routes = crate::routes::NativeRoutes::with_store(std::sync::Arc::new(EmptyStore))
        .with_project_root(std::path::PathBuf::from(root));
    let (public, controls) = project_model_routing_document(&routes, &document);
    assert_eq!(public.get("subscription_accounts"), None);
    assert_eq!(public.get("subscription_tiers"), None);
    assert!(public["models"].as_array().unwrap().iter().any(|row| {
        row.get("official_pricing").is_some()
            || row.get("release_date").is_some()
            || row.get("list_pricing").is_some()
    }));
    assert!(controls.iter().all(Value::is_object));

    let inputs = projection_inputs(&routes);
    let current = Value::Object(document.clone());
    let release_dates = release_dates_for(&document);
    let pricing_rows = pricing_rows_for(&document, &inputs.official_pricing_rows);
    let pricing_model_ids: BTreeSet<String> = pricing_rows.keys().cloned().collect();
    let retained =
        tofu_model_routing::subscriptions::retain_private_accounts(&current, &current, false)
            .unwrap();
    let retained =
        tofu_oauth::subscriptions::retain_private_tiers(&retained, &current, false).unwrap();
    let mut admitted = tofu_model_routing::registration::prepare_registration_document(
        &retained,
        &current,
        &inputs.defaults,
        &[],
        &release_dates,
        &pricing_rows,
        &pricing_model_ids,
        &inputs.media_facts,
        &BTreeSet::new(),
    )
    .unwrap();
    tofu_model_routing::revocation::record_explicit_revocations(&current, &mut admitted).unwrap();
    tofu_model_routing::domain::normalize_document(&admitted, Some(321), &inputs.defaults, &[])
        .unwrap();
}

struct RecordingRoutingStore {
    state: std::sync::Mutex<HashMap<(i64, String), Value>>,
    get_count: AtomicU64,
    commit_count: AtomicU64,
}

impl RecordingRoutingStore {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(HashMap::new()),
            get_count: AtomicU64::new(0),
            commit_count: AtomicU64::new(0),
        }
    }

    fn set_row(&self, owner: i64, tenant: &str, row: Value) {
        self.state
            .lock()
            .unwrap()
            .insert((owner, tenant.to_owned()), row);
    }

    fn reset_counts(&self) {
        self.get_count.store(0, Ordering::SeqCst);
        self.commit_count.store(0, Ordering::SeqCst);
    }
}

impl crate::routes::ApiStoragePort for RecordingRoutingStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, crate::routes::RouteStorageError> {
        if operation == "model_routing.get" {
            self.get_count.fetch_add(1, Ordering::SeqCst);
            let owner = payload
                .get("owner_user_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let tenant = payload
                .get("tenant_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            return Ok(self
                .state
                .lock()
                .unwrap()
                .get(&(owner, tenant))
                .cloned()
                .unwrap_or(Value::Null));
        }
        Ok(Value::Null)
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, crate::routes::RouteStorageError> {
        if operation == "model_routing.commit" {
            self.commit_count.fetch_add(1, Ordering::SeqCst);
            let owner = payload
                .get("owner_user_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let tenant = payload
                .get("tenant_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let doc = payload.get("document").cloned().unwrap_or(Value::Null);
            let rev = doc.get("revision").and_then(Value::as_i64).unwrap_or(0);
            let row = json!({"revision": rev, "document": doc});
            self.state
                .lock()
                .unwrap()
                .insert((owner, tenant), row.clone());
            return Ok(row);
        }
        Ok(Value::Null)
    }
}

fn test_principal(owner_id: i64, tenant_id: Option<&str>) -> AuthContext {
    AuthContext {
        key_id: "test-key".to_owned(),
        name: "test".to_owned(),
        scopes: BTreeSet::from(["admin".to_owned()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: true,
        owner_user_id: Some(owner_id),
        account_user_id: format!("u{owner_id}"),
        tenant_id: tenant_id.map(str::to_owned),
    }
}

fn sample_routing_row(revision: i64, display_name: &str, verified_ag: bool) -> Value {
    let mut doc = json!({
        "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
        "revision": revision,
        "creators": [{"creator_id": "acme", "name": "Acme"}],
        "models": [{
            "creator_id": "acme",
            "model_id": "alpha",
            "display_name": display_name,
            "capabilities": ["text"],
            "context_window": 128000,
            "quality_rank": 1,
            "lifecycle": "active"
        }],
        "providers": [],
        "provider_accesses": [],
        "connections": [],
        "credentials": [],
        "offerings": [],
        "deployments": []
    });
    if verified_ag {
        let bound = tofu_oauth::accounts::accounts_bind_local_cli(
            &[],
            "antigravity",
            "test-antigravity-subject",
            4_102_444_800.0,
        )
        .unwrap();
        doc["subscription_accounts"] = bound["rows"].clone();
    }
    json!({"revision": revision, "document": doc})
}

async fn read_body_bytes(resp: Response<BoxBody>) -> Bytes {
    resp.into_body().collect().await.unwrap().to_bytes()
}

fn strip_server_time_ms(body: &[u8]) -> Value {
    let mut val: Value = serde_json::from_slice(body).unwrap();
    val["meta"]["serverTimeMs"] = json!(0);
    val
}

fn extract_raw_data_slice(body: &[u8]) -> &[u8] {
    let rest = body.strip_prefix(b"{\"data\":").unwrap();
    let pos = rest
        .windows(b",\"meta\":".len())
        .rposition(|w| w == b",\"meta\":")
        .unwrap();
    &rest[..pos]
}

#[tokio::test]
async fn model_routing_cache_hits_and_exact_invalidations() {
    let _catalog = CATALOG_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let model_info_dir = tmp.path().join("lib/model_info");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&model_info_dir).unwrap();
    let defaults_path = model_info_dir.join("model_inference_defaults.json");
    std::fs::write(
        &defaults_path,
        r#"{"contract_version":"tofu.model-inference-defaults/v1","models":[]}"#,
    )
    .unwrap();

    let store = Arc::new(RecordingRoutingStore::new());
    let owner_a = 9_100_001;
    let owner_b = 9_100_002;
    store.set_row(
        owner_a,
        "tenant-a",
        sample_routing_row(1, "Alpha One", false),
    );
    store.set_row(
        owner_a,
        "tenant-b",
        sample_routing_row(1, "Alpha TenantB", false),
    );
    store.set_row(
        owner_b,
        "tenant-a",
        sample_routing_row(1, "Beta One", false),
    );

    let routes = NativeRoutes::with_store(store.clone())
        .with_project_root(tmp.path().to_path_buf())
        .with_data_dir(data_dir);
    let p_a = test_principal(owner_a, Some("tenant-a"));
    let p_b_tenant = test_principal(owner_a, Some("tenant-b"));
    let p_other_owner = test_principal(owner_b, Some("tenant-a"));

    // `projection_inputs_cached_at` returns the exact same Arc when stamps match.
    let (_, inputs1) = projection_inputs_cached_at(tmp.path());
    let (_, inputs2) = projection_inputs_cached_at(tmp.path());
    assert!(Arc::ptr_eq(&inputs1, &inputs2));

    // Cold miss -> projects once and matches direct `v4_conditional_read_response`.
    let resp1 = handle_get_model_routing(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&p_a),
        "req-1",
    )
    .await
    .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let etag1 = resp1
        .headers()
        .get(ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let body1 = read_body_bytes(resp1).await;
    assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 1);

    let raw_row = sample_routing_row(1, "Alpha One", false);
    let (exp_doc, exp_controls) =
        project_model_routing_document(&routes, raw_row["document"].as_object().unwrap());
    let exp_resp = v4_conditional_read_response(
        &Method::GET,
        &HeaderMap::new(),
        &json!({
            "metadata_inheritance_supported": true,
            "model_routing": Value::Object(exp_doc),
            "reasoning_controls": exp_controls,
            "revision": 1,
        }),
        "req-1",
    );
    assert_eq!(
        exp_resp.headers().get(ETAG).unwrap().to_str().unwrap(),
        etag1
    );
    let exp_body = read_body_bytes(exp_resp).await;
    assert_eq!(
        extract_raw_data_slice(&body1),
        extract_raw_data_slice(&exp_body)
    );
    assert_eq!(
        strip_server_time_ms(&body1),
        strip_server_time_ms(&exp_body)
    );

    // Warm hit -> byte-identical `data`, single `model_routing.get`, no re-projection.
    store.reset_counts();
    let resp2 = handle_get_model_routing(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&p_a),
        "req-1",
    )
    .await
    .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(resp2.headers().get(ETAG).unwrap().to_str().unwrap(), etag1);
    let body2 = read_body_bytes(resp2).await;
    assert_eq!(
        extract_raw_data_slice(&body2),
        extract_raw_data_slice(&body1)
    );
    assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 1);
    assert_eq!(store.get_count.load(Ordering::SeqCst), 1);

    // Conditional `If-None-Match` -> `304 Not Modified` without re-projecting.
    let mut inm = HeaderMap::new();
    inm.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag1).unwrap());
    let resp304 = handle_get_model_routing(&routes, &Method::GET, &inm, Some(&p_a), "req-3")
        .await
        .unwrap();
    assert_eq!(resp304.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        resp304.headers().get(ETAG).unwrap().to_str().unwrap(),
        etag1
    );
    assert!(read_body_bytes(resp304).await.is_empty());
    assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 1);

    // Multi-tenant isolation: same owner_id, different tenant_id must not collide.
    let resp_tb = handle_get_model_routing(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&p_b_tenant),
        "req-tb",
    )
    .await
    .unwrap();
    let body_tb: Value = serde_json::from_slice(&read_body_bytes(resp_tb).await).unwrap();
    assert_eq!(
        body_tb["data"]["model_routing"]["models"][0]["display_name"],
        "Alpha TenantB"
    );

    // Warm other owner to confirm per-owner invalidation isolation.
    let _ = handle_get_model_routing(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&p_other_owner),
        "req-b",
    )
    .await
    .unwrap();
    assert_eq!(projection_run_count(&routes, owner_b, "tenant-a"), 1);

    // 1. Invalidate via revision bump.
    store.set_row(
        owner_a,
        "tenant-a",
        sample_routing_row(2, "Alpha Two", false),
    );
    let resp_rev2 = handle_get_model_routing(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&p_a),
        "req-r2",
    )
    .await
    .unwrap();
    let val_rev2: Value = serde_json::from_slice(&read_body_bytes(resp_rev2).await).unwrap();
    assert_eq!(val_rev2["data"]["revision"], 2);
    assert_eq!(
        val_rev2["data"]["model_routing"]["models"][0]["display_name"],
        "Alpha Two"
    );
    assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 2);

    // 2. Invalidate via `notify_model_routing_changed` even without bumping revision.
    store.set_row(
        owner_a,
        "tenant-a",
        sample_routing_row(2, "Alpha Notified", false),
    );
    routes.notify_model_routing_changed(owner_a);
    let resp_notified = handle_get_model_routing(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&p_a),
        "req-n",
    )
    .await
    .unwrap();
    let val_notified: Value =
        serde_json::from_slice(&read_body_bytes(resp_notified).await).unwrap();
    assert_eq!(
        val_notified["data"]["model_routing"]["models"][0]["display_name"],
        "Alpha Notified"
    );
    assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 3);
    // Other owner's cache stayed warm.
    let _ = handle_get_model_routing(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&p_other_owner),
        "req-b2",
    )
    .await
    .unwrap();
    assert_eq!(projection_run_count(&routes, owner_b, "tenant-a"), 1);

    // 3. Invalidate via `model_inference_defaults.json` stamp change.
    std::fs::write(
        &defaults_path,
        r#"{"contract_version":"tofu.model-inference-defaults/v1","models":[{"creator_id":"acme","model_id":"alpha","inference_profile":{"reasoning":{"support":"unsupported"}}}]}"#,
    )
    .unwrap();
    let (_, inputs3) = projection_inputs_cached_at(tmp.path());
    assert!(!Arc::ptr_eq(&inputs1, &inputs3));
    let _ = handle_get_model_routing(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&p_a),
        "req-d",
    )
    .await
    .unwrap();
    assert_eq!(projection_run_count(&routes, owner_a, "tenant-a"), 4);
}

#[cfg(unix)]
#[tokio::test]
async fn sync_cached_local_cli_catalogs_skips_unchanged_and_shares_single_get() {
    // A signed sync in another test invalidates the global overlays
    // between the warm request and the one-read assertion.
    let _catalog = CATALOG_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let cache_dir = data_dir.join("runtime-catalog-cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let ag_cache = cache_dir.join(format!(
        "antigravity_u{}.json",
        crate::auth::PERSONAL_USER_ID
    ));
    std::fs::write(
        &ag_cache,
        serde_json::to_vec(&json!({
            "subscription": "antigravity",
            "models": [{"id": "ag-model-1", "name": "AG One"}]
        }))
        .unwrap(),
    )
    .unwrap();

    let owner = crate::auth::PERSONAL_USER_ID;
    let store = Arc::new(RecordingRoutingStore::new());
    let mut initial_doc = empty_model_routing_document(1);
    initial_doc["subscription_accounts"] = tofu_oauth::accounts::accounts_bind_local_cli(
        &[],
        "antigravity",
        "test-antigravity-subject",
        4_102_444_800.0,
    )
    .unwrap()["rows"]
        .clone();
    tofu_model_routing::domain::normalize_document(
        &initial_doc,
        Some(1),
        &tofu_model_routing::model_defaults::ModelDefaultsTable::default(),
        &[],
    )
    .unwrap();
    let initial_row = json!({"revision": 1, "document": initial_doc});
    store.set_row(owner, "", initial_row.clone());

    let routes = NativeRoutes::with_store(store.clone())
        .with_project_root(tmp.path().to_path_buf())
        .with_data_dir(data_dir);
    let principal = test_principal(owner, None);

    // First call syncs antigravity catalog using the passed-in row (0 extra gets!).
    store.reset_counts();
    let after1 = crate::routes::oauth::sync_cached_local_cli_catalogs(
        &routes,
        Some(&principal),
        initial_row,
    )
    .await;
    assert_eq!(store.get_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        crate::routes::oauth::cli_catalog_sync_run_count(&routes, owner, ""),
        1
    );

    // Second call with unchanged cache file & revision hits skip-cache (0 gets, 0 runs).
    let after2 = crate::routes::oauth::sync_cached_local_cli_catalogs(
        &routes,
        Some(&principal),
        after1.clone(),
    )
    .await;
    assert_eq!(after2["revision"], after1["revision"]);
    assert_eq!(store.get_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        crate::routes::oauth::cli_catalog_sync_run_count(&routes, owner, ""),
        1
    );

    // Editing `antigravity_u1.json` immediately invalidates the skip-cache and re-syncs.
    std::fs::write(
        &ag_cache,
        serde_json::to_vec(&json!({
            "subscription": "antigravity",
            "models": [
                {"id": "ag-model-1", "name": "AG One"},
                {"id": "ag-model-2", "name": "AG Two Extended"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let after3 =
        crate::routes::oauth::sync_cached_local_cli_catalogs(&routes, Some(&principal), after2)
            .await;
    assert_eq!(store.get_count.load(Ordering::SeqCst), 0);
    assert_eq!(
        crate::routes::oauth::cli_catalog_sync_run_count(&routes, owner, ""),
        2
    );
    assert_eq!(after3["revision"].as_i64(), Some(3));
    assert_eq!(store.commit_count.load(Ordering::SeqCst), 2);

    // End-to-end `handle_get_model_routing` issues only 1 `model_routing.get` once warm.
    let _ = handle_get_model_routing(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&principal),
        "warm",
    )
    .await
    .unwrap();
    store.reset_counts();
    let _ = handle_get_model_routing(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&principal),
        "hit",
    )
    .await
    .unwrap();
    assert_eq!(store.get_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn handle_get_model_routing_with_raw_returns_snapshot_for_empty_tenant_only() {
    let _catalog = CATALOG_TEST_LOCK.lock().await;
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let store = Arc::new(RecordingRoutingStore::new());
    let owner = 9_100_051;
    let owner_empty = 9_100_052;
    store.set_row(owner, "", sample_routing_row(1, "Alpha Raw", true));
    store.set_row(
        owner,
        "tenant-x",
        sample_routing_row(1, "Alpha TenantX", true),
    );

    let routes = NativeRoutes::with_store(store)
        .with_project_root(tmp.path().to_path_buf())
        .with_data_dir(data_dir);
    let personal = test_principal(owner, None);
    let tenant = test_principal(owner, Some("tenant-x"));
    let missing = test_principal(owner_empty, None);

    // Cache miss with empty tenant returns minimal snapshot (offerings + accounts, no credentials).
    let (resp_miss, raw_miss) = handle_get_model_routing_with_raw(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&personal),
        "req-raw-miss",
    )
    .await;
    assert_eq!(resp_miss.unwrap().status(), StatusCode::OK);
    assert_eq!(projection_run_count(&routes, owner, ""), 1);
    let raw_miss = raw_miss.unwrap();
    assert!(raw_miss["document"]["offerings"].is_array());
    assert!(raw_miss["document"]["subscription_accounts"].is_array());
    assert!(raw_miss["document"].get("credentials").is_none());

    // Projection-cache hit with empty tenant still returns the snapshot because
    // `load_model_routing_row` runs before the cache lookup.
    let (resp_hit, raw_hit) = handle_get_model_routing_with_raw(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&personal),
        "req-raw-hit",
    )
    .await;
    assert_eq!(resp_hit.unwrap().status(), StatusCode::OK);
    assert_eq!(projection_run_count(&routes, owner, ""), 1);
    assert_eq!(raw_hit.unwrap(), raw_miss);

    // Non-empty tenant skips raw snapshot capture.
    let (resp_tenant, raw_tenant) = handle_get_model_routing_with_raw(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&tenant),
        "req-raw-tenant",
    )
    .await;
    assert_eq!(resp_tenant.unwrap().status(), StatusCode::OK);
    assert!(raw_tenant.is_none());

    // Absent stored row with empty tenant returns Some(Value::Null).
    let (resp_null, raw_null) = handle_get_model_routing_with_raw(
        &routes,
        &Method::GET,
        &HeaderMap::new(),
        Some(&missing),
        "req-raw-null",
    )
    .await;
    assert_eq!(resp_null.unwrap().status(), StatusCode::OK);
    assert_eq!(raw_null, Some(Value::Null));
}

#[test]
fn model_routing_cache_read_to_string_with_stamp_rejects_symlink_fifo_and_oversized() {
    let tmp = tempfile::tempdir().unwrap();
    let valid = tmp.path().join("defaults.json");
    std::fs::write(&valid, r#"{"ok":true}"#).unwrap();
    let (stamp, text) = read_to_string_with_stamp(&valid);
    assert!(stamp.is_some());
    assert_eq!(text.as_deref(), Some(r#"{"ok":true}"#));

    assert_eq!(
        read_to_string_with_stamp(&tmp.path().join("missing.json")),
        (None, None)
    );

    let bad_utf8 = tmp.path().join("bad.json");
    std::fs::write(&bad_utf8, [0xff, 0xfe]).unwrap();
    let (bad_stamp, bad_text) = read_to_string_with_stamp(&bad_utf8);
    assert!(bad_stamp.is_some());
    assert!(bad_text.is_none());

    let oversized = tmp.path().join("oversized.json");
    let f = std::fs::File::create(&oversized).unwrap();
    f.set_len((crate::MAX_NATIVE_JSON_BODY_BYTES + 1) as u64)
        .unwrap();
    let (over_stamp, over_text) = read_to_string_with_stamp(&oversized);
    assert!(over_stamp.is_some());
    assert!(
        over_text.is_none(),
        "oversized file must not be read into memory"
    );

    let dir = tmp.path().join("subdir");
    std::fs::create_dir(&dir).unwrap();
    assert_eq!(read_to_string_with_stamp(&dir), (None, None));

    #[cfg(unix)]
    {
        let link = tmp.path().join("link.json");
        std::os::unix::fs::symlink(&valid, &link).unwrap();
        assert_eq!(read_to_string_with_stamp(&link), (None, None));

        let fifo = tmp.path().join("pipe.json");
        crate::test_fs_helpers::make_fifo(&fifo);
        let fifo_clone = fifo.clone();
        let res = crate::test_fs_helpers::run_sync_no_fifo_block(
            &fifo,
            false,
            "read_to_string_with_stamp FIFO",
            move || read_to_string_with_stamp(&fifo_clone),
        );
        assert_eq!(res, (None, None));
    }
}

#[tokio::test]
async fn providers_and_model_routing_fail_closed_401_on_missing_principal_and_skip_get_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(RecordingRoutingStore::new());
    let owner = 9_100_099;
    store.set_row(owner, "", sample_routing_row(1, "Alpha Pure", true));
    let routes = NativeRoutes::with_store(store.clone())
        .with_project_root(tmp.path().to_path_buf())
        .with_data_dir(tmp.path().join("data"));

    // Missing principal fails closed with 401 on all three read endpoints.
    for path in [
        "/api/v4/model-routing",
        "/api/v4/providers",
        "/api/v4/providers/openai",
    ] {
        let resp = handle(
            &routes,
            &Method::GET,
            path,
            None,
            &HeaderMap::new(),
            None,
            "req-anon",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "path={path}");
    }

    // Safe GET on /api/v4/model-routing and /api/v4/providers issues zero commits.
    let principal = test_principal(owner, None);
    store.reset_counts();
    let resp = handle(
        &routes,
        &Method::GET,
        "/api/v4/model-routing",
        None,
        &HeaderMap::new(),
        Some(&principal),
        "req-read",
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(store.commit_count.load(Ordering::SeqCst), 0);
}
