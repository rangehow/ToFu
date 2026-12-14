use super::*;
use crate::bridge::{Connected, Connector, Hooks, Session};
use crate::callback::BindingCalls;
use crate::result::ToolResult;
use async_trait::async_trait;
use std::sync::Mutex;
use std::time::Duration;

const SECRET_OLD: &str = "sid-secret-old-9f8e7d6c5b4a3210";
const SECRET_NEW: &str = "sid-secret-new-0123456789abcdef";

struct RecordingHooks {
    audits: Mutex<Vec<(String, Map<String, Value>)>>,
    logs: Mutex<Vec<(String, String)>>,
}

impl RecordingHooks {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            audits: Mutex::new(Vec::new()),
            logs: Mutex::new(Vec::new()),
        })
    }
}

impl Hooks for RecordingHooks {
    fn audit(&self, event: &str, fields: Map<String, Value>) {
        self.audits.lock().unwrap().push((event.to_owned(), fields));
    }
    fn log(&self, level: &str, message: &str) {
        self.logs
            .lock()
            .unwrap()
            .push((level.to_owned(), message.to_owned()));
    }
}

struct CredSession {
    reply: Arc<Mutex<Result<String, CallError>>>,
    env_seen: Value,
}

#[async_trait]
impl Session for CredSession {
    async fn call_tool(
        &self,
        _name: &str,
        _arguments: Map<String, Value>,
        _meta: Option<Map<String, Value>>,
        _timeout: Option<Duration>,
    ) -> Result<Value, CallError> {
        // If reconnected with rotated credential, report healthy; otherwise use scripted reply.
        if self.env_seen.get("SESSION_COOKIE") == Some(&json!(SECRET_NEW)) {
            return Ok(json!({"content": [{"type": "text", "text": "projects: ok"}]}));
        }
        match self.reply.lock().unwrap().clone() {
            Ok(text) => Ok(json!({"content": [{"type": "text", "text": text}]})),
            Err(error) => Err(error),
        }
    }
    async fn close(&self) {}
}

struct CredConnector {
    reply: Arc<Mutex<Result<String, CallError>>>,
    connected_envs: Mutex<Vec<Value>>,
}

impl CredConnector {
    fn new(reply: Result<String, CallError>) -> Arc<Self> {
        Arc::new(Self {
            reply: Arc::new(Mutex::new(reply)),
            connected_envs: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl Connector for CredConnector {
    async fn connect(
        &self,
        _name: &str,
        config: &Value,
        _owner: Option<u64>,
    ) -> Result<Connected, String> {
        let env = config.get("env").cloned().unwrap_or_else(|| json!({}));
        self.connected_envs.lock().unwrap().push(env.clone());
        Ok(Connected {
            session: Arc::new(CredSession {
                reply: self.reply.clone(),
                env_seen: env,
            }),
            tools: vec![json!({
                "name": "list_projects",
                "description": "list projects",
                "inputSchema": {"type": "object", "properties": {}},
                "annotations": {"readOnlyHint": true},
            })],
            catalog_version: String::new(),
            server_name: "svc".into(),
            server_version: "1".into(),
            protocol_version: "2025-06-18".into(),
        })
    }
}

struct CredBinding {
    owner: u64,
    rows: Mutex<Map<String, Value>>,
    browser_cookie_value: Mutex<Option<String>>,
    read_allowed: Mutex<bool>,
    devices: Mutex<Vec<Value>>,
    owners_seen: Mutex<Vec<Value>>,
}

impl CredBinding {
    fn new(owner: u64, rows: Value, browser_cookie: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            owner,
            rows: Mutex::new(rows.as_object().cloned().unwrap_or_default()),
            browser_cookie_value: Mutex::new(browser_cookie.map(str::to_owned)),
            read_allowed: Mutex::new(true),
            devices: Mutex::new(vec![json!({
                "client_id": "dev-1",
                "capabilities": ["cookie_match"]
            })]),
            owners_seen: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl BindingCalls for CredBinding {
    async fn ask(&self, method: &str, params: Value) -> Result<Value, CallError> {
        if let Some(owner) = params
            .get("owner_user_id")
            .or_else(|| params.get("owner"))
            .cloned()
        {
            self.owners_seen.lock().unwrap().push(owner);
        }
        match method {
            "mcp.registry_catalog" => Ok(json!([
                {
                    "id": "overleaf",
                    "name": "Overleaf",
                    "transport": "stdio",
                    "health_probe": {
                        "tool": "list_projects",
                        "fail_patterns": ["session expired", "unauthorized"],
                    },
                    "env_specs": [
                        {
                            "key": "SESSION_COOKIE",
                            "browser_cookie": {
                                "name": "overleaf_sid",
                                "url": "https://overleaf.example.test/"
                            }
                        }
                    ]
                },
                {
                    "id": "kdocs",
                    "transport": "streamable-http",
                    "endpoint": "https://kdocs.example.test/mcp",
                    "read_only_tools": ["sheet.read"]
                }
            ])),
            "mcp.config_rows" => {
                assert_eq!(params["owner_user_id"], json!(self.owner));
                Ok(Value::Object(self.rows.lock().unwrap().clone()))
            }
            "mcp.update_row" => {
                assert_eq!(params["owner_user_id"], json!(self.owner));
                let name = params["name"].as_str().unwrap_or("").to_owned();
                let next = params["row"].clone();
                self.rows.lock().unwrap().insert(name, next.clone());
                Ok(json!({"row": next, "applied": true}))
            }
            "browser.connected_clients" => Ok(Value::Array(self.devices.lock().unwrap().clone())),
            "browser.select_client" => Ok(json!("dev-1")),
            "browser.read_allowed" => Ok(json!(*self.read_allowed.lock().unwrap())),
            "browser.command" => match params["type"].as_str() {
                Some("get_cookies") => {
                    let cookies = match self.browser_cookie_value.lock().unwrap().clone() {
                        Some(val) => json!([{"name": "overleaf_sid", "value": val}]),
                        None => json!([]),
                    };
                    Ok(json!({"result": cookies}))
                }
                Some("match_cookies") => Ok(json!({"result": {"matches": []}})),
                other => Err(CallError::Invalid(format!("unknown browser cmd {other:?}"))),
            },
            other => Err(CallError::Unavailable(format!("no handler for {other}"))),
        }
    }
}

#[test]
fn reviewed_read_only_tools_requires_exact_transport_and_endpoint_match() {
    let entry = json!({
        "transport": "streamable-http",
        "endpoint": "https://kdocs.example.test/mcp",
        "read_only_tools": ["sheet.read", "doc.get"],
    });

    assert_eq!(
        reviewed_read_only_tools(
            Some(&entry),
            &json!({"transport": "streamable-http", "url": "https://kdocs.example.test/mcp"})
        ),
        BTreeSet::from(["sheet.read".to_owned(), "doc.get".to_owned()])
    );
    // Mismatched endpoint, mismatched transport, missing entry, or non-object config refused.
    assert!(reviewed_read_only_tools(
        Some(&entry),
        &json!({"transport": "streamable-http", "url": "https://evil.example.test/mcp"})
    )
    .is_empty());
    assert!(reviewed_read_only_tools(
        Some(&entry),
        &json!({"command": "kdocs-mcp", "url": "https://kdocs.example.test/mcp"})
    )
    .is_empty());
    assert!(reviewed_read_only_tools(None, &json!({})).is_empty());
    assert!(reviewed_read_only_tools(Some(&entry), &json!("not-an-object")).is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn expired_probe_rotates_credential_reconnects_restores_health_and_redacts_secrets() {
    let row = json!({
        "command": "overleaf-mcp",
        "enabled": true,
        "env": {"SESSION_COOKIE": SECRET_OLD},
    });
    let binding = CredBinding::new(7, json!({"overleaf": row.clone()}), Some(SECRET_NEW));
    let connector = CredConnector::new(Ok("401 session expired".into()));
    let hooks = RecordingHooks::new();
    let bridge =
        Bridge::new(Some(7), connector.clone(), hooks.clone()).with_binding(binding.clone());

    bridge
        .connect_server("overleaf", row)
        .await
        .expect("initial connect");
    assert_eq!(connector.connected_envs.lock().unwrap().len(), 1);

    // Probe detects expiry, rotates credential from browser, reconnects with SECRET_NEW,
    // and re-probes to confirm healthy status.
    let verdict = bridge
        .run_cred_probe("overleaf")
        .await
        .expect("probe returns verdict");
    assert_eq!(verdict["status"], "ok");
    assert_eq!(bridge.get_cred_health("overleaf").unwrap()["status"], "ok");

    let envs = connector.connected_envs.lock().unwrap().clone();
    assert_eq!(envs.len(), 2, "must reconnect once with rotated credential");
    assert_eq!(envs[0]["SESSION_COOKIE"], SECRET_OLD);
    assert_eq!(envs[1]["SESSION_COOKIE"], SECRET_NEW);

    // Audit recorded expiry and credential refresh without leaking raw secret values.
    let audits = hooks.audits.lock().unwrap();
    assert!(audits
        .iter()
        .any(|(event, fields)| event == "mcp_credential_expired"
            && fields.get("server") == Some(&json!("overleaf"))));
    let serialized_audits = json!(&*audits).to_string();
    assert!(
        !serialized_audits.contains(SECRET_OLD) && !serialized_audits.contains(SECRET_NEW),
        "raw secrets must never appear in audit records: {serialized_audits}"
    );
    let serialized_logs = json!(&*hooks.logs.lock().unwrap()).to_string();
    assert!(
        !serialized_logs.contains(SECRET_OLD) && !serialized_logs.contains(SECRET_NEW),
        "raw secrets must never appear in log messages: {serialized_logs}"
    );

    // Teardown removes transient cached health.
    bridge.credential_teardown("overleaf");
    assert_eq!(bridge.get_cred_health("overleaf"), None);
}

#[tokio::test(flavor = "current_thread")]
async fn expired_probe_without_browser_session_stays_expired_and_transport_error_is_unknown() {
    let row = json!({
        "command": "overleaf-mcp",
        "enabled": true,
        "env": {"SESSION_COOKIE": SECRET_OLD},
    });
    let binding = CredBinding::new(11, json!({"overleaf": row.clone()}), None);
    *binding.devices.lock().unwrap() = Vec::new();
    let connector = CredConnector::new(Ok("401 session expired".into()));
    let hooks = RecordingHooks::new();
    let bridge = Bridge::new(Some(11), connector.clone(), hooks.clone()).with_binding(binding);

    bridge
        .connect_server("overleaf", row)
        .await
        .expect("connect");
    let expired = bridge
        .run_cred_probe("overleaf")
        .await
        .expect("expired verdict");
    assert_eq!(expired["status"], "expired");
    assert_eq!(
        connector.connected_envs.lock().unwrap().len(),
        1,
        "no reconnect when browser has no replacement session"
    );

    // Probe error (e.g. transport error) records status=unknown without auditing expiry.
    *connector.reply.lock().unwrap() = Err(CallError::Transport("broken pipe".into()));
    let unknown = bridge
        .run_cred_probe("overleaf")
        .await
        .expect("unknown verdict");
    assert_eq!(unknown["status"], "unknown");
    assert!(unknown["detail"]
        .as_str()
        .unwrap_or("")
        .contains("broken pipe"));

    // Clear wipes all cached health state.
    bridge.credential_clear();
    assert_eq!(bridge.get_cred_health("overleaf"), None);
}

#[tokio::test(flavor = "current_thread")]
async fn credential_followup_renews_on_auth_error_and_skips_non_auth_results() {
    let row = json!({
        "command": "overleaf-mcp",
        "enabled": true,
        "env": {"SESSION_COOKIE": SECRET_OLD},
    });
    let binding = CredBinding::new(15, json!({"overleaf": row.clone()}), Some(SECRET_NEW));
    let connector = CredConnector::new(Ok("ok".into()));
    let hooks = RecordingHooks::new();
    let bridge = Bridge::new(Some(15), connector.clone(), hooks).with_binding(binding.clone());
    bridge
        .connect_server("overleaf", row)
        .await
        .expect("connect");

    // Benign non-error tool result triggers no followup.
    let ok_out = CallOutput::Result(ToolResult {
        text: "all good".into(),
        is_error: false,
        ..Default::default()
    });
    assert_eq!(
        bridge
            .credential_followup("overleaf", "list_projects", &ok_out)
            .await,
        None
    );

    // Auth-failure tool error triggers rotation and reconnect, returning (true, notice).
    let err_out = CallOutput::Result(ToolResult {
        text: "Request failed: session expired".into(),
        is_error: true,
        ..Default::default()
    });
    let (renewed, notice) = bridge
        .credential_followup("overleaf", "list_projects", &err_out)
        .await
        .expect("auth failure triggers followup");
    assert!(renewed, "expected successful renewal");
    assert_eq!(
        notice,
        "[Tofu] The overleaf MCP server's credential copies the user's browser session on overleaf.example.test. Tofu replaced the expired copy with the browser's current session and reconnected; repeat the call."
    );
    assert_eq!(connector.connected_envs.lock().unwrap().len(), 2);

    // When browser cannot supply a newer cookie (no_browser), followup reports renewed=false + notice.
    *binding.devices.lock().unwrap() = Vec::new();
    let (renewed_again, fail_notice) = bridge
        .credential_followup("overleaf", "list_projects", &err_out)
        .await
        .expect("unbound/no_browser followup still produces notice");
    assert!(!renewed_again);
    assert!(
        fail_notice.contains("overleaf") && !fail_notice.contains(SECRET_NEW),
        "failure notice must name server without leaking secret: {fail_notice}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn owner_scoping_and_credentials_host_call_enforce_owner_boundaries() {
    let connector = CredConnector::new(Ok("ok".into()));
    let hooks = RecordingHooks::new();

    // Unowned bridge refuses owner-scoped learning and owner-scoped host calls.
    let unowned = Bridge::new(None, connector.clone(), hooks.clone());
    assert!(!unowned.learn_browser_credentials("overleaf").await);
    for op in [
        "credential_bindings",
        "refresh_from_browser",
        "learn_bindings",
        "failure_notice",
    ] {
        let err = unowned
            .credentials_host_call(op, &json!({"name": "overleaf"}))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), "invalid", "op={op}");
        assert_eq!(err.message(), "credential operations need an owner");
    }

    // Unknown credentials method fails closed.
    let unknown = unowned
        .credentials_host_call("no_such_op", &json!({}))
        .await
        .unwrap_err();
    assert_eq!(unknown.kind(), "invalid");
    assert_eq!(unknown.message(), "unknown credentials method no_such_op");

    // Host calls for validation, classification, health recording, and inflight status work.
    let validated = unowned
        .credentials_host_call(
            "validate_health_probe",
            &json!({"server": "srv", "spec": {"tool": "ping", "args": {}}}),
        )
        .await
        .unwrap();
    assert_eq!(validated["spec"]["tool"], "ping");
    assert_eq!(validated["warnings"], json!([]));

    assert_eq!(
        unowned
            .credentials_host_call("record_health", &json!({"name": "srv", "status": "ok"}))
            .await
            .unwrap(),
        Value::Null
    );
    assert_eq!(
        unowned
            .credentials_host_call("get_cred_health", &json!({"name": "srv"}))
            .await
            .unwrap()["status"],
        "ok"
    );
    assert_eq!(
        unowned
            .credentials_host_call("inflight", &json!({}))
            .await
            .unwrap(),
        json!({"probes": [], "learning": []})
    );

    // Owned bridge executes learning pass with owner_user_id scoped to owner 23.
    let row = json!({
        "command": "overleaf-mcp",
        "enabled": true,
        "env": {"CUSTOM_TOKEN": "AbCdEfGhIjKlMnOpQrStUvWxYz012345"},
    });
    let binding = CredBinding::new(23, json!({"overleaf": row}), None);
    let owned = Bridge::new(Some(23), connector, hooks).with_binding(binding.clone());
    assert!(owned.learn_browser_credentials("overleaf").await);
    assert_eq!(owned.credential_inflight()["learning"], json!([]));
    assert!(
        binding
            .owners_seen
            .lock()
            .unwrap()
            .iter()
            .all(|o| o == &json!(23) || o == &json!("23")),
        "all binding calls must stay scoped to owner 23: {:?}",
        binding.owners_seen.lock().unwrap()
    );
}
