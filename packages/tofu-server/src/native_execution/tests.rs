use super::*;
use crate::execution_host::{
    CancelToken, EventSink, HostError, NativeExecutionHost, SessionLauncher, SessionReport,
    StartRequest, TaskControl,
};
use std::sync::Arc;

pub(super) async fn wait_paper_task(
    routes: &tofu_front_host::routes::NativeRoutes,
    principal: &tofu_front_host::auth::AuthContext,
    task_id: &str,
) -> Value {
    use http::header::CONTENT_TYPE;
    use http::{HeaderMap, Method};
    use http_body_util::BodyExt;
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        http::header::HeaderValue::from_static("application/json"),
    );
    // This canary launches the installed compiler and waits for durable
    // settlement, including a cold toolchain and filesystem reads.
    let settlements = routes.paper_build_settlements();
    loop {
        // Register before reading so a settlement between the read and the
        // await still leaves the notification permit available.
        let notified = settlements.notified();
        let response = routes
            .handle(
                &Method::GET,
                &format!("/api/v4/paper/builds/tasks/{task_id}"),
                None,
                &headers,
                bytes::Bytes::new(),
                Some(principal),
                "paper-task-status",
            )
            .await
            .expect("status route must be handled");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, http::StatusCode::OK, "paper task {task_id}: {body}");
        if matches!(
            body["data"]["status"].as_str(),
            Some("done" | "error" | "aborted")
        ) {
            return body["data"].clone();
        }
        // The durable record is the deadline-free settlement signal; this
        // guard only keeps a broken worker from hanging the test binary.
        if tokio::time::timeout(std::time::Duration::from_secs(300), notified)
            .await
            .is_err()
        {
            panic!("paper task {task_id} produced no settlement signal: {body}");
        }
    }
}

pub(super) struct RejectingLauncher;

impl SessionLauncher for RejectingLauncher {
    fn launch(
        &self,
        _task: &StartRequest,
        _control: Arc<TaskControl>,
        _cancel: CancelToken,
        _sink: Arc<dyn EventSink>,
    ) -> Result<SessionReport, HostError> {
        Err(HostError::LaunchFailed {
            detail: "test launcher".to_owned(),
        })
    }
}

pub(super) fn execution() -> NativeExecution {
    let host = Arc::new(NativeExecutionHost::new(Arc::new(RejectingLauncher)));
    NativeExecution::new(host)
}

#[tokio::test]
async fn paper_headless_text_uses_subscription_proxy_for_an_unknown_model_host() {
    use tofu_core_utils::network_auth::route_specs::ProxyEnvironment;
    use tofu_front_host::routes::execution::{HeadlessTextRequest, HeadlessTextTarget};
    use tofu_mcp::network::native::NativeNetworkOptions;
    use tofu_storage_client::{ClientConfig, StorageV2Client};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = json!({"proxy_pool":[{"id":"paper", "enabled":true, "scope":"subscription",
        "url": format!("http://{}", proxy.local_addr().unwrap())}]});
    std::fs::write(dir.path().join("server_config.json"), config.to_string()).unwrap();
    let storage =
        StorageV2Client::new(ClientConfig::new("127.0.0.1", 1, &[9; 32], 7, Some(1))).unwrap();
    let exec = execution().with_compaction_storage(Some(Arc::new(storage)), dir.path().into());
    *exec.compaction_network.lock().unwrap() = Some(NativeNetworkBinding::new(
        NativeNetworkOptions {
            owner_id: 7,
            config_dir: dir.path().into(),
            environment: ProxyEnvironment::default(),
            direct_hosts: vec![],
            report_key: [31; 32],
            backoff_jitter: |d| d,
        },
        tokio::runtime::Handle::current(),
        None,
    ));
    let server = tokio::spawn(async move {
        for method in ["HEAD", "POST"] {
            let mut stream = BufReader::new(proxy.accept().await.unwrap().0);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
            }
            assert!(headers.starts_with(&format!("{method} http://paper.invalid/")));
            let body = if method == "HEAD" {
                assert!(!headers.contains("fixture-key"));
                ""
            } else {
                assert!(headers.contains("Bearer fixture-key"));
                let length: usize = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                    .unwrap()
                    .1
                    .trim()
                    .parse()
                    .unwrap();
                let mut payload = vec![0; length];
                stream.read_exact(&mut payload).await.unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&payload).unwrap()["model"],
                    "fixture"
                );
                r#"{"choices":[{"message":{"content":"via proxy"}}]}"#
            };
            stream.get_mut().write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
            ).as_bytes()).await.unwrap();
        }
    });
    let request = || HeadlessTextRequest {
        tenant_id: "1".into(),
        lineage: "paper".into(),
        target: HeadlessTextTarget {
            model_id: "fixture".into(),
            wire_model: "fixture".into(),
            provider_id: "fixture".into(),
            base_url: "http://paper.invalid/v1".into(),
            protocol: "openai".into(),
            api_key: "fixture-key".into(),
            extra_headers: vec![],
        },
        system_prompt: None,
        messages: vec![json!({"role":"user","content":"hello"})],
        temperature: None,
        max_output_tokens: None,
        cancel: None,
    };
    assert!(exec.execute_headless_text_impl(8, request()).await.is_err());
    let result = exec
        .execute_headless_text_impl(7, request())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.text, "via proxy");
    server.await.unwrap();
}

#[tokio::test]
async fn admin_can_cancel_then_remove_only_their_settled_task() {
    use std::time::Duration;
    use tofu_front_host::auth::AuthContext;
    use tofu_front_host::routes::NativeRoutes;

    struct CancellableLauncher;
    impl SessionLauncher for CancellableLauncher {
        fn launch(
            &self,
            task: &StartRequest,
            _control: Arc<TaskControl>,
            cancel: CancelToken,
            _sink: Arc<dyn EventSink>,
        ) -> Result<SessionReport, HostError> {
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(SessionReport {
                task_id: task.identity.task_id.clone(),
                attempt_id: task.identity.attempt_id.clone(),
                terminal: "aborted",
                terminal_committed: true,
                finish_reason: Some("aborted".to_owned()),
                content: String::new(),
                error_kind: None,
                error_detail: None,
                requests: 0,
                tools: Vec::new(),
                published_events: 0,
            })
        }
    }

    let host = Arc::new(NativeExecutionHost::new(Arc::new(CancellableLauncher)));
    let execution = Arc::new(NativeExecution::new(Arc::clone(&host)));
    execution
        .start_task(
            7,
            &json!({
                "kind": "native-turn",
                "taskId": "remove-me",
                "conversationId": "conv-7",
                "turnId": "turn-7",
                "attemptId": "attempt-7",
                "model": "test-model",
                "messages": [{"role": "user", "content": "hello"}]
            }),
        )
        .unwrap();
    let routes = NativeRoutes::with_store(Arc::new(crate::storage::UnconfiguredStorage))
        .with_task_execution(execution);
    let delete = |owner, scope| {
        let routes = Arc::clone(&routes);
        async move {
            let principal = AuthContext {
                key_id: "admin-test".into(),
                name: "admin-test".into(),
                scopes: [scope].into_iter().map(str::to_owned).collect(),
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(owner),
                account_user_id: String::new(),
                tenant_id: None,
            }
            .validate()
            .unwrap();
            routes
                .handle(
                    &Method::DELETE,
                    "/api/v4/tasks/remove-me",
                    None,
                    &http::HeaderMap::new(),
                    Default::default(),
                    Some(&principal),
                    "remove-request",
                )
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(delete(8, "admin").await, StatusCode::NOT_FOUND);
    assert_eq!(delete(7, "tasks").await, StatusCode::FORBIDDEN);
    assert_eq!(delete(7, "admin").await, StatusCode::CONFLICT);
    let report = crate::execution_host::wait_for_terminal(
        host.as_ref(),
        7,
        "remove-me",
        Duration::from_secs(5),
    )
    .unwrap()
    .unwrap();
    assert_eq!(report.terminal, "aborted");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = delete(7, "admin").await;
            if status == StatusCode::OK {
                break;
            }
            assert_eq!(status, StatusCode::CONFLICT);
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        host.status(7, "remove-me"),
        Err(HostError::TaskNotFound { .. })
    ));
    assert_eq!(delete(7, "admin").await, StatusCode::NOT_FOUND);
}

#[test]
fn capability_and_preflight_admit_only_native_start_and_abort() {
    let execution = execution();
    let capability = execution.capability();
    assert!(capability.available);
    assert_eq!(capability.owner.as_str(), "native-core");

    for path in [
        "/api/v4/tasks/start",
        "/api/v4/tasks/task-1/abort",
        "/api/v4/chat/abort/task-1",
    ] {
        execution
            .preflight(&ExecutionRequest {
                method: Method::POST,
                path: path.to_owned(),
                owner_user_id: None,
                body: None,
            })
            .unwrap_or_else(|error| panic!("{path} refused: {error}"));
    }
    let unsupported = execution
        .preflight(&ExecutionRequest {
            method: Method::POST,
            path: "/api/v4/tasks/t1/tool_result".to_owned(),
            owner_user_id: None,
            body: None,
        })
        .unwrap_err();
    assert_eq!(unsupported.code(), "execution_operation_unsupported");
    assert_eq!(unsupported.status(), StatusCode::NOT_IMPLEMENTED);
}

#[test]
fn the_gate_admits_native_start_and_returns_typed_unsupported_instead_of_503() {
    use tofu_front_host::RequestGate;
    let execution = Arc::new(execution());
    let gate = crate::execution::ExecutionGate::new(execution);
    assert!(gate.refuse(&Method::POST, "/api/v4/tasks/start").is_none());
    assert!(gate
        .refuse(&Method::POST, "/api/v4/tasks/t/abort")
        .is_none());
    assert!(gate.refuse(&Method::POST, "/api/v4/chat/abort/t").is_none());
    let refusal = gate
        .refuse(&Method::POST, "/api/v4/tasks/t/tool_result")
        .expect("tool_result is not native");
    assert_eq!(refusal.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(refusal.code, "execution_operation_unsupported");
    assert!(!refusal.detail.contains("execution_host_unavailable"));
}

#[tokio::test]
async fn human_response_route_delivers_only_the_authenticated_owners_reply() {
    use http::{header::CONTENT_TYPE, HeaderMap};
    use std::time::Duration;
    use tofu_front_host::auth::AuthContext;
    use tofu_front_host::routes::NativeRoutes;

    fn principal(owner: i64) -> AuthContext {
        AuthContext {
            key_id: format!("k-{owner}"),
            name: format!("owner-{owner}"),
            scopes: ["tasks"].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap()
    }

    let gates = PendingHumanGateRegistry::new();
    let waiter = gates
        .open_gate(7, "question-1", &CancelToken::new())
        .unwrap();
    let execution = Arc::new(execution().with_human_gates(gates));
    let routes = NativeRoutes::with_store(Arc::new(crate::storage::UnconfiguredStorage))
        .with_task_execution(execution);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
    let request = br#"{"guidanceId":"question-1","response":" Keep the spaces. "}"#;
    let owner = principal(7);
    let foreign = principal(8);
    for (principal, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(&foreign), StatusCode::NOT_FOUND),
        (Some(&owner), StatusCode::OK),
        (Some(&owner), StatusCode::NOT_FOUND),
    ] {
        let response = routes
            .handle(
                &Method::POST,
                "/api/v4/chat/human-response",
                None,
                &headers,
                request.as_slice().into(),
                principal,
                "guidance-test",
            )
            .await
            .expect("native guidance route");
        assert_eq!(response.status(), expected);
    }
    assert_eq!(
        waiter.wait_timeout(Duration::ZERO).as_deref(),
        Some(" Keep the spaces. ")
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_stdin_route_resumes_the_command_and_model() {
    use crate::execution_host::{
        CoreSessionLauncher, EnginePortsFactory, NativeEngineConfig, NativeEnginePortsFactory,
    };
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;
    use tofu_front_host::{auth::AuthContext, routes::NativeRoutes};

    struct Capture(mpsc::Sender<Value>);
    impl EventSink for Capture {
        fn publish(&self, event: &Value) {
            let _ = self.0.send(event.clone());
        }
    }
    let provider = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base_url = format!("http://{}/v1", provider.local_addr().unwrap());
    let (model, seen_by_model) = mpsc::channel();
    let service = std::thread::spawn(move || {
        for response in [
            json!({"choices":[{"delta":{"tool_calls":[{
                "index":0, "id":"read-1", "type":"function", "function":{
                    "name":"run_command",
                    "arguments": json!({
                        "command":"printf 'input: '; IFS= read -r line; printf '[%s]\n' \"$line\"",
                        "timeout_secs": 10,
                    }).to_string()
                }
            }]},"finish_reason":"tool_calls"}]}),
            json!({"choices":[{"delta":{"content":"command finished"},"finish_reason":"stop"}]}),
        ] {
            let (mut stream, _) = provider.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((header, value)) = line.split_once(':') {
                    if header.eq_ignore_ascii_case("Content-Length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            model
                .send(serde_json::from_slice::<Value>(&body).unwrap())
                .unwrap();
            let body = format!("data: {response}\n\ndata: [DONE]\n\n");
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let factory = Arc::new(NativeEnginePortsFactory::new(NativeEngineConfig {
        data_root: std::env::temp_dir(),
        default_provider_base_url: Some(base_url),
        default_provider_api_key: Some("test-key".into()),
        default_protocol: Some("openai".into()),
        ..Default::default()
    }));
    let commands = Arc::clone(factory.command_registry().unwrap());
    let (events, observed) = mpsc::channel();
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        Arc::new(CoreSessionLauncher::new(factory)),
        Arc::new(Capture(events)),
    ));
    let execution =
        Arc::new(NativeExecution::new(Arc::clone(&host)).with_command_registry(commands));
    let routes = NativeRoutes::with_store(Arc::new(crate::storage::UnconfiguredStorage))
        .with_task_execution(execution.clone());
    let owner = AuthContext {
        key_id: "k-7".into(),
        name: "test owner".into(),
        scopes: ["chat"].into_iter().map(str::to_owned).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(7),
        account_user_id: String::new(),
        tenant_id: None,
    }
    .validate()
    .unwrap();

    let task = json!({
        "kind":"native-turn", "taskId":"t-stdin", "conversationId":"c-stdin",
        "turnId":"turn-stdin", "attemptId":"attempt-stdin", "prompt":"Read my command input",
        "model":"gpt-4.1",
    });
    execution.start_task(7, &task).unwrap();
    let timeout = Duration::from_secs(5);
    let deadline = std::time::Instant::now() + timeout;
    let stdin_id = loop {
        let event = observed
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .unwrap();
        if event["type"] == "stdin_request" {
            assert_eq!(event["toolCallId"], "read-1");
            assert_eq!(event["roundNum"], 1);
            break event["stdinId"].as_str().unwrap().to_owned();
        }
    };
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        "application/json".parse().unwrap(),
    );
    let response = routes
        .handle(
            &Method::POST,
            "/api/v4/chat/stdin-response",
            None,
            &headers,
            json!({"stdinId":stdin_id,"input":"  native pipe  "})
                .to_string()
                .into(),
            Some(&owner),
            "stdin-test",
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    seen_by_model.recv_timeout(timeout).unwrap();
    let resumed = seen_by_model.recv_timeout(timeout).unwrap();
    assert!(resumed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("[  native pipe  ]"))
        }));
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let event = observed
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .unwrap();
        if event["type"] == "done" {
            break;
        }
    }
    service.join().unwrap();
    host.shutdown("test completed");
}
