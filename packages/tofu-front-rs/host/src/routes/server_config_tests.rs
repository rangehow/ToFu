use super::*;
use crate::auth::{local_admin_context, AuthContext};
use crate::auth_mode::AuthModeState;
use crate::authz::{self, AuthDecision};
use crate::routes::{ApiStoragePort, RouteStorageError};
use crate::storage_auth::{AuthError, AuthGate, CredentialValidator, GateDecision};
use http_body_util::BodyExt;
use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;

struct StubStore;
impl ApiStoragePort for StubStore {
    fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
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

struct MapValidator(HashMap<&'static str, AuthContext>);
impl CredentialValidator for MapValidator {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(self.0.get(token).cloned())
    }
}

fn principal(scopes: &[&str], tenant_id: Option<&str>) -> AuthContext {
    AuthContext {
        key_id: "k".into(),
        name: "u".into(),
        scopes: scopes
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<BTreeSet<_>>(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(1),
        account_user_id: String::new(),
        tenant_id: tenant_id.map(str::to_owned),
    }
}

fn routes_with_mode(dir: &std::path::Path, mode: AuthMode) -> Arc<NativeRoutes> {
    NativeRoutes::with_store(Arc::new(StubStore))
        .with_data_dir(dir)
        .with_auth_mode_provider(Arc::new(move || AuthModeState {
            mode,
            since: 0.0,
            set_by: "test".into(),
            source: "test",
        }))
}

async fn read_json_resp(resp: Response<BoxBody>) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

fn json_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        http::header::CONTENT_TYPE,
        "application/json".parse().unwrap(),
    );
    h
}

#[tokio::test]
async fn admin_authz_gate_and_server_config_redaction_work_in_private_and_open_modes() {
    let member = principal(&["chat", "capabilities", "providers"], None);
    let admin = principal(&["admin"], None);
    let open = local_admin_context();

    for (method, path) in [
        ("POST", "/api/v4/server-config"),
        ("POST", "/api/v4/network/proxy-test"),
        ("POST", "/api/v4/site-packs"),
        ("DELETE", "/api/v4/site-packs/demo_pack"),
        ("POST", "/api/v4/browser/open-extensions"),
    ] {
        assert_eq!(
            authz::decide(method, path, Some(&member)),
            AuthDecision::Forbidden {
                missing_scope: "admin".into()
            },
            "{method} {path} must reject non-admin"
        );
        assert_eq!(
            authz::decide(method, path, Some(&admin)),
            AuthDecision::Allow,
            "{method} {path} must admit admin"
        );
        assert_eq!(
            authz::decide(method, path, Some(&open)),
            AuthDecision::Allow,
            "{method} {path} must admit open mode"
        );
    }
    assert_eq!(
        authz::decide("GET", "/api/v4/site-packs", Some(&member)),
        AuthDecision::Allow
    );
    assert_eq!(
        authz::decide("GET", "/api/v4/server-config", Some(&member)),
        AuthDecision::Allow
    );

    let mut tokens = HashMap::new();
    tokens.insert("tofu_live_member", member.clone());
    tokens.insert("tofu_admin_root", admin.clone());
    let validator = Arc::new(MapValidator(tokens));
    let private_gate = AuthGate::with_policy(validator.clone(), AuthMode::Private, false);
    let open_gate = AuthGate::with_policy(validator, AuthMode::Open, false);
    let peer = SocketAddr::from(([127, 0, 0, 1], 44444));
    let mut member_hdr = HeaderMap::new();
    member_hdr.insert(
        http::header::AUTHORIZATION,
        "Bearer tofu_live_member".parse().unwrap(),
    );
    assert_eq!(
        private_gate
            .authorize(
                &member_hdr,
                "POST",
                "/api/v4/server-config",
                None,
                peer,
                "127.0.0.1:15000"
            )
            .await,
        GateDecision::Forbidden {
            missing_scope: "admin".into()
        }
    );
    assert!(matches!(
        open_gate
            .authorize(
                &HeaderMap::new(),
                "POST",
                "/api/v4/server-config",
                None,
                peer,
                "127.0.0.1:15000"
            )
            .await,
        GateDecision::Allow(Some(ctx)) if ctx.via_open_mode
    ));

    // Defensive handler checks + GET /api/v4/server-config non-admin redaction.
    let tmp = tempfile::tempdir().unwrap();
    let routes = routes_with_mode(tmp.path(), AuthMode::Private);
    std::fs::create_dir_all(routes.config_dir()).unwrap();
    std::fs::write(
        routes.config_dir().join("server_config.json"),
        serde_json::to_vec(&json!({
            "feishu": {"app_id": "cli_secret_9999", "app_secret": "fs_sec"},
            "mt_provider": {"provider": "niutrans", "api_key": "mt_secret_key", "api_url": "https://mt.example", "enabled": true},
            "proxy_pool": [{"id": "p1", "url": "http://127.0.0.1:17890", "scope": "global", "enabled": true}],
            "search": {"skip_domains": ["secret.internal"], "gateway": {"id": "gw", "endpoint": "https://gw.example", "enabled": true}},
            "presets": {"opus": "gpt-6"},
        }))
        .unwrap(),
    )
    .unwrap();

    let (st, _) = read_json_resp(
        handle(
            &routes,
            &Method::POST,
            "/api/v4/server-config",
            None,
            &json_headers(),
            br#"{"hidden_models":["x"]}"#,
            Some(&member),
            "r-post-member",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, member_cfg) = read_json_resp(
        handle(
            &routes,
            &Method::GET,
            "/api/v4/server-config",
            None,
            &HeaderMap::new(),
            b"",
            Some(&member),
            "r-get-member",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let d = &member_cfg["data"];
    assert!(d["server_info"].get("Config Path").is_none());
    assert_eq!(d["mt_provider"]["api_key"], "");
    assert_eq!(d["feishu"]["app_id"], "");
    assert_eq!(d["network"]["proxy_pool"], json!([]));
    assert_eq!(d["search"]["skip_domains"], json!([]));
    assert_eq!(d["search"]["gateway"]["endpoint"], "");
    assert_eq!(d["presets"]["opus"], "gpt-6");

    let (st, admin_cfg) = read_json_resp(
        handle(
            &routes,
            &Method::GET,
            "/api/v4/server-config",
            None,
            &HeaderMap::new(),
            b"",
            Some(&admin),
            "r-get-admin",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(admin_cfg["data"]["server_info"]["Config Path"].is_string());
    assert_eq!(
        admin_cfg["data"]["server_info"]["Model Routing"],
        "/api/v4/model-routing"
    );
    assert_eq!(admin_cfg["data"]["mt_provider"]["api_key"], "");
    assert_eq!(admin_cfg["data"]["mt_provider"]["has_api_key"], true);
    assert!(!admin_cfg["data"]["mt_provider"]["api_key_hint"]
        .as_str()
        .unwrap_or("")
        .contains("mt_secret_key"));
    assert_eq!(admin_cfg["data"]["feishu"]["app_id_masked"], "***9999");
    assert_eq!(
        admin_cfg["data"]["network"]["proxy_pool"][0]["url"],
        "http://127.0.0.1:17890"
    );
}

#[tokio::test]
async fn proxy_test_blocks_ssrf_invalid_inputs_and_returns_closed_error_codes() {
    assert!(probe_target_is_public_https("https://api.openai.com/"));
    assert!(!probe_target_is_public_https("http://api.openai.com/"));
    assert!(!probe_target_is_public_https("https://127.0.0.1/"));
    assert!(!probe_target_is_public_https(
        "https://169.254.169.254/latest/meta-data/"
    ));
    assert!(!probe_target_is_public_https(
        "https://metadata.google.internal/"
    ));
    assert!(!probe_target_is_public_https(
        "https://user:pass@api.openai.com/"
    ));

    let tmp = tempfile::tempdir().unwrap();
    let private_routes = routes_with_mode(tmp.path(), AuthMode::Private);
    let multi_routes = routes_with_mode(tmp.path(), AuthMode::MultiUser);
    let member = principal(&["chat"], None);
    let admin = principal(&["admin"], None);
    let tenant_admin = principal(&["admin"], Some("tenant-a"));
    let hdrs = json_headers();

    // Non-admin -> 403
    let (st, _) = read_json_resp(
        handle(
            &private_routes,
            &Method::POST,
            "/api/v4/network/proxy-test",
            None,
            &hdrs,
            br#"{"url":"http://127.0.0.1:17890"}"#,
            Some(&member),
            "r-member",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Caller-supplied `target`, invalid schemes, path/query, port 0, and blocked SSRF hosts -> 400
    for (label, routes, actor, payload) in [
        (
            "unknown target field",
            &private_routes,
            &admin,
            r#"{"url":"http://127.0.0.1:17890","target":"http://169.254.169.254/"}"#,
        ),
        (
            "file scheme",
            &private_routes,
            &admin,
            r#"{"url":"file:///etc/passwd"}"#,
        ),
        (
            "gopher scheme",
            &private_routes,
            &admin,
            r#"{"url":"gopher://127.0.0.1:70"}"#,
        ),
        (
            "path in proxy",
            &private_routes,
            &admin,
            r#"{"url":"http://127.0.0.1:17890/admin"}"#,
        ),
        (
            "query in proxy",
            &private_routes,
            &admin,
            r#"{"url":"http://127.0.0.1:17890?a=1"}"#,
        ),
        (
            "port zero",
            &private_routes,
            &admin,
            r#"{"url":"http://127.0.0.1:0"}"#,
        ),
        (
            "imds ipv4",
            &private_routes,
            &admin,
            r#"{"url":"http://169.254.169.254:80"}"#,
        ),
        (
            "imds mapped ipv6",
            &private_routes,
            &admin,
            r#"{"url":"http://[::ffff:169.254.169.254]:80"}"#,
        ),
        (
            "rfc1918 10/8",
            &private_routes,
            &admin,
            r#"{"url":"http://10.0.0.1:8080"}"#,
        ),
        (
            "rfc1918 192.168",
            &private_routes,
            &admin,
            r#"{"url":"http://192.168.1.1:8080"}"#,
        ),
        (
            "unspecified",
            &private_routes,
            &admin,
            r#"{"url":"http://0.0.0.0:8080"}"#,
        ),
        (
            "internal suffix",
            &private_routes,
            &admin,
            r#"{"url":"http://metadata.google.internal:80"}"#,
        ),
        (
            "tenant loopback",
            &private_routes,
            &tenant_admin,
            r#"{"url":"http://127.0.0.1:17890"}"#,
        ),
        (
            "multi-user loopback",
            &multi_routes,
            &admin,
            r#"{"url":"http://127.0.0.1:17890"}"#,
        ),
    ] {
        let (st, body) = read_json_resp(
            handle(
                routes,
                &Method::POST,
                "/api/v4/network/proxy-test",
                None,
                &hdrs,
                payload.as_bytes(),
                Some(actor),
                "r-bad",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{label}: {body}");
    }

    // Personal admin targeting a closed loopback port passes SSRF validation,
    // redacts embedded proxy credentials, and returns closed error codes (no raw OS/reqwest text).
    let listener = tokio::net::TcpSocket::new_v4().unwrap();
    listener.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    let body_str = format!(
        r#"{{"url":"http://alice:super-secret-pw@127.0.0.1:{closed_port}","scope":"global"}}"#
    );
    let (st, resp_body) = read_json_resp(
        handle(
            &private_routes,
            &Method::POST,
            "/api/v4/network/proxy-test",
            None,
            &hdrs,
            body_str.as_bytes(),
            Some(&admin),
            "r-closed",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp_body}");
    assert_eq!(resp_body["data"]["any_ok"], false);
    let row = &resp_body["data"]["results"][0];
    assert_eq!(row["proxy"], format!("http://127.0.0.1:{closed_port}"));
    assert_eq!(row["verdict"], "network_error");
    let err_code = row["error_code"].as_str().unwrap_or("");
    assert!(
        matches!(
            err_code,
            "connect_failed" | "request_failed" | "network_error"
        ),
        "unexpected error_code: {err_code}"
    );
    let raw_text = resp_body.to_string();
    assert!(
        !raw_text.contains("super-secret-pw"),
        "proxy password leaked"
    );
    assert!(
        !raw_text.contains("Connection refused"),
        "raw OS error leaked: {raw_text}"
    );
    assert!(
        !raw_text.contains("tcp connect error"),
        "raw reqwest error leaked: {raw_text}"
    );
    assert!(
        !raw_text.contains("error sending request"),
        "raw reqwest error leaked: {raw_text}"
    );
}

struct RecordingRoutingStore {
    calls: std::sync::Mutex<Vec<(i64, String)>>,
    row: Value,
    fail: bool,
}

impl ApiStoragePort for RecordingRoutingStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        if operation == "model_routing.get" {
            let owner = payload
                .get("owner_user_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let tenant = payload
                .get("tenant_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            self.calls.lock().unwrap().push((owner, tenant.clone()));
            if self.fail {
                return Err(RouteStorageError::new(
                    "database_unavailable",
                    "boom",
                    true,
                    None,
                    None,
                ));
            }
            return Ok(self.row.clone());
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

fn routes_with_store(
    dir: &std::path::Path,
    mode: AuthMode,
    store: Arc<dyn ApiStoragePort>,
) -> Arc<NativeRoutes> {
    NativeRoutes::with_store(store)
        .with_data_dir(dir)
        .with_auth_mode_provider(Arc::new(move || AuthModeState {
            mode,
            since: 0.0,
            set_by: "test".into(),
            source: "test",
        }))
}

#[tokio::test]
async fn server_config_get_is_private_no_store_without_etag_or_gzip() {
    let tmp = tempfile::tempdir().unwrap();
    let routes = routes_with_mode(tmp.path(), AuthMode::Private);
    std::fs::create_dir_all(routes.config_dir()).unwrap();
    std::fs::write(
        routes.config_dir().join("server_config.json"),
        serde_json::to_vec(&json!({
            "mt_provider": {
                "provider": "niutrans",
                "api_key": "mt_live_secret",
                "api_url": "https://mt.example",
                "enabled": true,
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let admin = principal(&["admin"], None);
    let member = principal(&["chat"], None);
    let mut req_headers = HeaderMap::new();
    req_headers.insert(http::header::ACCEPT_ENCODING, "gzip".parse().unwrap());
    req_headers.insert(
        http::header::IF_NONE_MATCH,
        "W/\"anything\"".parse().unwrap(),
    );

    for (label, actor) in [("admin", &admin), ("member", &member)] {
        let resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/server-config",
            None,
            &req_headers,
            b"",
            Some(actor),
            "r-cache",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{label}");
        assert_eq!(
            resp.headers()
                .get(http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store"),
            "{label}"
        );
        assert!(resp.headers().get(http::header::ETAG).is_none(), "{label}");
        assert!(
            resp.headers().get(http::header::CONTENT_ENCODING).is_none(),
            "{label}"
        );
        let (_, body) = read_json_resp(resp).await;
        if label == "admin" {
            assert_eq!(body["data"]["mt_provider"]["api_key"], "");
            assert_eq!(body["data"]["mt_provider"]["has_api_key"], true);
            assert!(!body.to_string().contains("mt_live_secret"));
        } else {
            assert_eq!(body["data"]["mt_provider"]["api_key"], "");
            assert_eq!(body["data"]["mt_provider"]["has_api_key"], false);
        }
    }

    let head = handle(
        &routes,
        &Method::HEAD,
        "/api/v4/server-config",
        None,
        &req_headers,
        b"",
        Some(&admin),
        "r-head",
    )
    .await
    .unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(
        head.headers()
            .get(http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    assert!(head.headers().get(http::header::ETAG).is_none());
}

#[tokio::test]
async fn server_config_passes_tenant_id_and_queries_model_routing_once() {
    let bound = tofu_oauth::accounts::accounts_bind_local_cli(
        &[],
        "antigravity",
        "test-ag-subject",
        4_102_444_800.0,
    )
    .unwrap();
    let row = json!({
        "revision": 1,
        "document": {
            "offerings": [{
                "provider_id": "acme",
                "model": {"creator_id": "acme", "model_id": "alpha"},
                "context_window": 128_000,
                "enabled": true,
            }],
            "subscription_accounts": bound["rows"],
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(RecordingRoutingStore {
        calls: std::sync::Mutex::new(Vec::new()),
        row: row.clone(),
        fail: false,
    });
    let routes = routes_with_store(tmp.path(), AuthMode::Private, store.clone());

    // Tenant-scoped admin must forward its tenant_id (never "") and query once.
    let tenant_admin = principal(&["admin"], Some("tenant-alpha"));
    let (st, body) = read_json_resp(
        handle(
            &routes,
            &Method::GET,
            "/api/v4/server-config",
            None,
            &HeaderMap::new(),
            b"",
            Some(&tenant_admin),
            "r-tenant",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        *store.calls.lock().unwrap(),
        vec![(1, "tenant-alpha".to_owned())]
    );
    assert_eq!(body["data"]["context"]["per_model"]["alpha"], 128_000);
    assert_eq!(body["data"]["context"]["per_model"]["acme::alpha"], 128_000);

    // Personal admin (where supports_antigravity is true on unix) must still query only once
    // while projecting the verified Antigravity runtime from the same read.
    store.calls.lock().unwrap().clear();
    let personal_admin = principal(&["admin"], None);
    let (st, body) = read_json_resp(
        handle(
            &routes,
            &Method::GET,
            "/api/v4/server-config",
            None,
            &HeaderMap::new(),
            b"",
            Some(&personal_admin),
            "r-personal",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(*store.calls.lock().unwrap(), vec![(1, String::new())]);
    #[cfg(unix)]
    assert!(body["data"]["external_runtimes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["subscription"] == "antigravity" && item["connected"] == true));

    // Even when model_routing.get errors, server-config must not issue a second query.
    let err_store = Arc::new(RecordingRoutingStore {
        calls: std::sync::Mutex::new(Vec::new()),
        row,
        fail: true,
    });
    let err_routes = routes_with_store(tmp.path(), AuthMode::Private, err_store.clone());
    let (st, body) = read_json_resp(
        handle(
            &err_routes,
            &Method::GET,
            "/api/v4/server-config",
            None,
            &HeaderMap::new(),
            b"",
            Some(&personal_admin),
            "r-err",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(err_store.calls.lock().unwrap().len(), 1);
    assert_eq!(body["data"]["context"]["per_model"], json!({}));

    // Passing a preloaded routing row avoids issuing any model_routing.get query.
    store.calls.lock().unwrap().clear();
    let (st, pre_body) = read_json_resp(
        handle_get_with_model_routing(
            &routes,
            &Method::GET,
            "/api/v4/server-config",
            Some(&personal_admin),
            "r-preloaded",
            Some(&store.row),
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(store.calls.lock().unwrap().is_empty());
    assert_eq!(pre_body["data"]["context"]["per_model"]["alpha"], 128_000);
}

#[tokio::test]
async fn server_config_omits_python_and_exposes_read_only_sandbox_posture() {
    let tmp = tempfile::tempdir().unwrap();
    let routes = routes_with_mode(tmp.path(), AuthMode::Private);
    let admin = AuthContext {
        key_id: "k-admin".into(),
        name: "admin".into(),
        scopes: ["admin".to_owned()].into_iter().collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(1),
        account_user_id: String::new(),
        tenant_id: None,
    };
    let member = AuthContext {
        scopes: ["chat".to_owned()].into_iter().collect(),
        ..admin.clone()
    };

    for actor in [&admin, &member] {
        let (st, body) = read_json_resp(
            handle(
                &routes,
                &Method::GET,
                "/api/v4/server-config",
                None,
                &HeaderMap::new(),
                b"",
                Some(actor),
                "r-sandbox",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            body["data"]["server_info"].get("Python").is_none(),
            "stale Python version must not appear in server_info"
        );
        let sandbox = &body["data"]["sandbox"];
        assert_eq!(sandbox["mode"], json!("workspace"));
        assert!(matches!(
            sandbox["mechanism"].as_str(),
            Some("landlock" | "seatbelt" | "static_guards")
        ));
        assert!(sandbox["available"].is_boolean());
        assert_eq!(sandbox["read_only"], json!(true));
    }
}

#[tokio::test]
async fn server_config_vaults_and_preserves_mt_and_feishu_secrets_and_validates_before_vault_write()
{
    let tmp = tempfile::tempdir().unwrap();
    let routes = routes_with_mode(tmp.path(), AuthMode::Private);
    let admin = principal(&["admin"], None);
    let hdrs = json_headers();

    // 1. Save mt_provider.api_key and feishu.app_secret -> vaulted, never plaintext on disk or GET.
    let (st, _) = read_json_resp(
        handle(
            &routes,
            &Method::POST,
            "/api/v4/server-config",
            None,
            &hdrs,
            br#"{"mt_provider":{"provider":"niutrans","api_url":"https://mt.example","api_key":"mt_super_secret_1234","enabled":true},"feishu":{"app_id":"cli_123456","app_secret":"fs_super_secret_5678"}}"#,
            Some(&admin),
            "r-save-1",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let raw_disk = std::fs::read_to_string(routes.config_dir().join("server_config.json")).unwrap();
    assert!(!raw_disk.contains("mt_super_secret_1234"));
    assert!(!raw_disk.contains("fs_super_secret_5678"));
    assert_eq!(
        crate::routes::fernet::vault_get_entry(&routes.config_dir(), "mt_provider_api_key")
            .ok()
            .flatten()
            .as_deref(),
        Some("mt_super_secret_1234")
    );
    assert_eq!(
        crate::routes::fernet::vault_get_entry(&routes.config_dir(), "feishu_app_secret")
            .ok()
            .flatten()
            .as_deref(),
        Some("fs_super_secret_5678")
    );

    // 2. Saving blank app_secret / api_key preserves existing vault secrets unless explicit clear.
    let (st, _) = read_json_resp(
        handle(
            &routes,
            &Method::POST,
            "/api/v4/server-config",
            None,
            &hdrs,
            br#"{"mt_provider":{"provider":"niutrans","api_url":"https://mt2.example","api_key":"","enabled":true},"feishu":{"app_id":"cli_123456","app_secret":""}}"#,
            Some(&admin),
            "r-save-blank",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        crate::routes::fernet::vault_get_entry(&routes.config_dir(), "feishu_app_secret")
            .ok()
            .flatten()
            .as_deref(),
        Some("fs_super_secret_5678")
    );
    assert_eq!(
        crate::routes::fernet::vault_get_entry(&routes.config_dir(), "mt_provider_api_key")
            .ok()
            .flatten()
            .as_deref(),
        Some("mt_super_secret_1234")
    );

    // 3. Explicit clear deletes the vaulted secret.
    let (st, _) = read_json_resp(
        handle(
            &routes,
            &Method::POST,
            "/api/v4/server-config",
            None,
            &hdrs,
            br#"{"feishu":{"app_id":"cli_123456","clear_app_secret":true}}"#,
            Some(&admin),
            "r-clear-feishu",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        crate::routes::fernet::vault_get_entry(&routes.config_dir(), "feishu_app_secret")
            .ok()
            .flatten(),
        None
    );

    // 4. Invalid cost_experiment rejects the POST BEFORE mutating credentials_vault.json.
    let (st, _) = read_json_resp(
        handle(
            &routes,
            &Method::POST,
            "/api/v4/server-config",
            None,
            &hdrs,
            br#"{"cost_experiment":{"lifecycle":"invalid_state"},"mt_provider":{"provider":"niutrans","api_key":"should_not_persist"}}"#,
            Some(&admin),
            "r-invalid-cost",
        )
        .await
        .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        crate::routes::fernet::vault_get_entry(&routes.config_dir(), "mt_provider_api_key")
            .ok()
            .flatten()
            .as_deref(),
        Some("mt_super_secret_1234"),
        "vault must not be mutated when config validation fails"
    );
}
