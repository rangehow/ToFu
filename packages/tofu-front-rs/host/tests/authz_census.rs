//! Behavioral auth census over the production front door.
//!
//! These tests do not inspect source text. They send real HTTP requests through
//! `FrontHost` + `AuthGate` and assert the security contract every published
//! operation promises:
//!
//! - a non-public operation rejects an unauthenticated request with 401;
//! - an operation with required scopes rejects an authenticated credential
//!   that lacks them with 403;
//! - a fully scoped credential is never denied by the auth boundary itself.
//!
//! WebSocket upgrades and bridge-secret operations authenticate through their
//! own doors and are covered by their dedicated suites; unpublished static
//! and documentation routes are served before the auth boundary by design.

use serde_json::{json, Map, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tofu_api_contracts::generated_api_v1::{Operation, Transport, OPERATIONS};
use tofu_core_utils::catalog_bundle::{sign_bundle_value, MODEL_CATALOG_BUNDLE_SCHEMA};
use tofu_core_utils::self_update::ReleaseSigningKeypair;
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::AuthMode;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct PermissiveStore;

impl ApiStoragePort for PermissiveStore {
    fn query(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        Ok(Value::Null)
    }

    fn command(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Ok(Value::Null)
    }
}

struct MapValidator {
    tokens: std::collections::HashMap<String, AuthContext>,
}

impl CredentialValidator for MapValidator {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(self.tokens.get(token).cloned())
    }
}

fn principal(scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: "census-key".to_owned(),
        name: "census".to_owned(),
        scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(1),
        account_user_id: "1".to_owned(),
        tenant_id: Some("default".to_owned()),
    }
}

struct TempRoot(PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_root(tag: &str) -> TempRoot {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "tofu-authz-census-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("project")).unwrap();
    TempRoot(dir)
}

fn init_isolated_git_project(root: &std::path::Path, bare_origin: &std::path::Path) {
    let run_git = |cwd: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .args([
                "-c",
                "user.name=Authz Census Fixture",
                "-c",
                "user.email=census@example.test",
            ])
            .args(args)
            .output()
            .expect("spawn git fixture");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    std::fs::create_dir_all(bare_origin).unwrap();
    run_git(bare_origin, &["init", "--bare"]);
    std::fs::create_dir_all(root).unwrap();
    run_git(root, &["init", "-b", "main"]);
    std::fs::write(root.join("VERSION"), "0.0.0-census\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "fixture"]);
    let origin_str = bare_origin.to_string_lossy().into_owned();
    run_git(root, &["remote", "add", "origin", &origin_str]);
    run_git(root, &["push", "-u", "origin", "main"]);
}

fn ensure_offline_catalog_fixture() {
    static FIXTURE_INIT: OnceLock<PathBuf> = OnceLock::new();
    let _ = FIXTURE_INIT.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(
            "tofu-authz-census-catalog-fixture-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create offline catalog fixture dir");
        let keypair = ReleaseSigningKeypair::generate().expect("generate test catalog keypair");
        let pub_file = dir.join("catalog_pub.json");
        keypair
            .save_public_file(&pub_file)
            .expect("save catalog pubkey fixture");
        let mut bundle = json!({
            "contract_version": MODEL_CATALOG_BUNDLE_SCHEMA,
            "catalog_version": "2026.12.15.0",
            "published_at": "2026-12-15T00:00:00Z",
            "min_schema_version": 1,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [],
            "pricing_tables": {"model_pricing": {}},
            "wire_mappings": {}
        });
        sign_bundle_value(&mut bundle, &keypair).expect("sign offline catalog fixture");
        let bundle_file = dir.join("model-catalog-bundle.json");
        std::fs::write(
            &bundle_file,
            serde_json::to_vec(&bundle).expect("serialize offline catalog fixture"),
        )
        .expect("write offline catalog fixture");
        std::env::set_var(
            "TOFU_MODEL_CATALOG_URL",
            format!("file://{}", bundle_file.display()),
        );
        std::env::set_var("TOFU_MODEL_CATALOG_PUBLIC_KEYS", pub_file.to_str().unwrap());
        dir
    });
}

async fn start_census_server(
    tag: &str,
) -> (SocketAddr, TempRoot, tokio::sync::oneshot::Sender<()>) {
    ensure_offline_catalog_fixture();
    let root = temp_root(tag);
    // Keep `/api/v4/update/check` deterministic and offline: a local bare
    // `origin` answers `git ls-remote` in milliseconds instead of waiting on
    // GitHub's network timeout.
    let project_root = root.0.join("project");
    init_isolated_git_project(&project_root, &root.0.join("census-origin.git"));
    let routes = NativeRoutes::with_store(Arc::new(PermissiveStore))
        .with_data_dir(root.0.join("data"))
        .with_logs_dir(root.0.join("logs"))
        .with_uploads_dir(root.0.join("uploads"))
        .with_project_root(project_root);
    let mut tokens = std::collections::HashMap::new();
    tokens.insert("census-full".to_owned(), principal(&["admin"]));
    tokens.insert("census-wrong".to_owned(), principal(&[]));
    tokens.insert("census-memory".to_owned(), principal(&["agents:memory"]));
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(MapValidator { tokens }),
        AuthMode::MultiUser,
        false,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let host = FrontHost::new(Config {
        listen: address,
        static_root: repo_root.clone(),
        index_file: repo_root.join("index.html"),
    })
    .unwrap()
    .with_auth(gate)
    .with_native_routes(routes);
    let (shutdown, receiver) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve(listener, host, receiver).await;
    });
    (address, root, shutdown)
}

fn fill_path_params(template: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let param = &rest[start + 1..start + end];
        if param.starts_with("int:") {
            if param.contains("year") {
                out.push_str("2026");
            } else if param.contains("month") {
                out.push_str("12");
            } else if param.contains("day") {
                out.push('8');
            } else {
                out.push('1');
            }
        } else if param.starts_with("path:") {
            out.push_str("nested/resource");
        } else if param.contains("date") {
            out.push_str("2026-12-08");
        } else if param.contains("domain") {
            out.push_str("example.com");
        } else if param.contains("filename") || param.contains("name") {
            out.push_str("sample.pdf");
        } else {
            out.push_str("test-id-1");
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

/// HTTP operations the auth census owns: published HTTP routes that pass
/// through the bearer auth boundary. Bridge-secret and WebSocket doors have
/// their own behavioral suites.
fn census_operations() -> Vec<&'static Operation> {
    OPERATIONS
        .iter()
        .filter(|operation| {
            operation.transport == Transport::Http && operation.path.is_some() && !operation.bridge
        })
        .collect()
}

fn is_streaming(rule: &str) -> bool {
    rule.contains("events") || rule.ends_with("/stream") || rule.contains("/stream/")
}

async fn request_response(
    address: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
) -> (u16, String) {
    let mut stream = match TcpStream::connect(address).await {
        Ok(stream) => stream,
        Err(_) => return (0, String::new()),
    };
    let body: &[u8] = if method == "GET" || method == "HEAD" {
        b""
    } else {
        b"{}"
    };
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if !body.is_empty() {
        request.push_str("Content-Type: application/json\r\n");
    }
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    request.push_str("\r\n");
    if stream.write_all(request.as_bytes()).await.is_err() {
        return (0, String::new());
    }
    if stream.write_all(body).await.is_err() {
        return (0, String::new());
    }
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut chunk)).await
        {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(count)) => {
                buffer.extend_from_slice(&chunk[..count]);
                if buffer.len() >= 256 * 1024 {
                    break;
                }
            }
            Ok(Err(_)) => break,
        }
    }
    let text = String::from_utf8_lossy(&buffer).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or(0);
    (status, text)
}

async fn request_status(address: SocketAddr, method: &str, path: &str, token: Option<&str>) -> u16 {
    request_response(address, method, path, token).await.0
}

#[tokio::test]
async fn unauthenticated_requests_are_only_accepted_on_public_operations() {
    let (address, _root, _shutdown) = start_census_server("anon").await;
    let mut failures = Vec::new();
    for operation in census_operations() {
        let path = fill_path_params(operation.rule);
        let status = request_status(address, operation.method, &path, None).await;
        if operation.public == Some(true) {
            if status == 401 || status == 0 {
                failures.push(format!(
                    "public {} {} answered {status} without a credential",
                    operation.method, operation.rule
                ));
            }
        } else if status != 401 {
            failures.push(format!(
                "non-public {} {} answered {status} without a credential (expected 401)",
                operation.method, operation.rule
            ));
        }
    }
    // Keep the temp root and server alive until the census is done.
    drop(_shutdown);
    assert!(
        failures.is_empty(),
        "unauthenticated behavior mismatches:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn under_scoped_credentials_are_forbidden_on_scoped_operations() {
    let (address, _root, _shutdown) = start_census_server("wrong").await;
    let mut failures = Vec::new();
    for operation in census_operations() {
        let Some(scopes) = operation.required_scopes else {
            continue;
        };
        if scopes.is_empty() || operation.public == Some(true) {
            continue;
        }
        let path = fill_path_params(operation.rule);
        let status = request_status(address, operation.method, &path, Some("census-wrong")).await;
        if status != 403 {
            failures.push(format!(
                "{} {} with scopes {scopes:?} answered {status} (expected 403)",
                operation.method, operation.rule
            ));
        }
    }
    drop(_shutdown);
    assert!(
        failures.is_empty(),
        "under-scoped behavior mismatches:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn fully_scoped_credentials_are_not_denied_by_the_auth_boundary() {
    let (address, _root, _shutdown) = start_census_server("full").await;
    let mut failures = Vec::new();
    for operation in census_operations() {
        if is_streaming(operation.rule) {
            continue;
        }
        let path = fill_path_params(operation.rule);
        let (status, body) =
            request_response(address, operation.method, &path, Some("census-full")).await;
        // Handler-level refusals for absent optional capabilities are not
        // auth-boundary denials. The gate's own denials carry these details.
        let auth_denied = (status == 401 && body.contains("Authentication required"))
            || (status == 403 && body.contains("Missing required scope"));
        if auth_denied || status == 0 {
            failures.push(format!(
                "{} {} answered {status} for a fully scoped credential: {body:.200}",
                operation.method, operation.rule
            ));
        }
    }
    drop(_shutdown);
    assert!(
        failures.is_empty(),
        "fully scoped behavior mismatches:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn memory_search_promote_and_channel_inbound_auth_contracts_are_enforced() {
    let (address, _root, _shutdown) = start_census_server("hardening").await;

    // 1. GET /api/v4/memory/search and POST /api/v4/memory/{id}/promote require `agents:memory`.
    for (method, path) in [
        ("GET", "/api/v4/memory/search?q=worktree"),
        ("POST", "/api/v4/memory/test-id-1/promote"),
    ] {
        assert_eq!(
            request_status(address, method, path, None).await,
            401,
            "{method} {path} must reject unauthenticated requests with 401"
        );
        assert_eq!(
            request_status(address, method, path, Some("census-wrong")).await,
            403,
            "{method} {path} must reject tokens lacking agents:memory with 403"
        );
        let (ok_status, ok_body) =
            request_response(address, method, path, Some("census-memory")).await;
        assert!(
            ok_status != 401 && ok_status != 403 && ok_status != 0,
            "{method} {path} must admit minimal agents:memory scope, got {ok_status}: {ok_body:.200}"
        );
    }

    // 2. Feishu & Generic Webhook inbound callbacks are public (no Bearer PAT deadlock)
    //    yet strictly fail-closed (403) when unconfigured.
    for path in [
        "/api/v4/channels/feishu/inbound",
        "/api/v4/channels/webhook/inbound",
    ] {
        let (status, body) = request_response(address, "POST", path, None).await;
        assert_eq!(
            status, 403,
            "public unconfigured POST {path} must fail closed with 403 (got {status}: {body:.200})"
        );
        assert!(
            !body.contains("Authentication required"),
            "public POST {path} must not be rejected by Bearer AuthGate"
        );
    }

    drop(_shutdown);
}
