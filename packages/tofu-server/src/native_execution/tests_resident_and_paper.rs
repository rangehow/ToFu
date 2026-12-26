use super::start_request::*;
use super::tests::*;
use super::*;
use crate::execution_host::{CancelToken, NativeExecutionHost};
use std::sync::Arc;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn split_control_is_used_only_after_a_local_miss() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let root = std::env::temp_dir().join(format!("tofu-split-stdin-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let state = root.join("execution-service.json");
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let pid = std::process::id();
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let (_, tail) = stat.rsplit_once(')').unwrap();
    let start: u64 = tail.split_whitespace().nth(19).unwrap().parse().unwrap();
    let format = "tofu.execution-command-control/v1";
    let record = json!({
        "format": "tofu.execution-service/v1", "state": "ready", "serviceId": "split",
        "pid": pid, "processStartTime": start,
        "commandControl": {"format":format,"serviceId":"split","token":"test-control-token","host":"127.0.0.1","port":addr.port()}
    });
    std::fs::write(&state, record.to_string()).unwrap();
    let peer = std::thread::spawn(move || {
        for (method, id, owner, params, result) in [
            (
                "channel_outbox_wake",
                "",
                7,
                json!({}),
                json!({"woken":true}),
            ),
            (
                "guidance_answer",
                "remote-guidance",
                7,
                json!({"response":" answer "}),
                json!({"resolved":true}),
            ),
            (
                "stdin_response",
                "remote-input",
                7,
                json!({"input":" line "}),
                json!({"resolved":true}),
            ),
            (
                "stdin_response",
                "remote-eof",
                7,
                json!({"input":null}),
                json!({"resolved":true}),
            ),
            (
                "stdin_response",
                "remote-input",
                9,
                json!({"input":"foreign"}),
                Value::Null,
            ),
            (
                "interrupt",
                "resident-task",
                7,
                json!({}),
                json!({"interrupted":true,"pid":42}),
            ),
            (
                "background",
                "resident-task",
                7,
                json!({"round_num":2,"tool_call_id":"cmd"}),
                json!({"backgrounded":true,"commandId":"bg-42"}),
            ),
            (
                "stdin_response",
                "uncertain",
                7,
                json!({"input":null}),
                json!({"resolved":false}),
            ),
            (
                "client_tool_result",
                "resident-task",
                9,
                json!({"call_id":"ctool","content":"foreign","is_error":false}),
                Value::Null,
            ),
            (
                "client_tool_result",
                "resident-task",
                7,
                json!({"call_id":"ctool","content":"client reply","is_error":false}),
                json!({"resolved":true}),
            ),
            (
                "swarm_agent_stop",
                "swarm-exact",
                9,
                json!({"agent_id":"member"}),
                Value::Null,
            ),
            (
                "swarm_agent_stop",
                "swarm-exact",
                7,
                json!({"agent_id":"member"}),
                json!({"stopped":true,"status":"stopped"}),
            ),
            (
                "swarm_agent_stop",
                "swarm-exact",
                7,
                json!({"agent_id":"member"}),
                json!({"stopped":false,"reason":"not_running","status":"stopped"}),
            ),
            (
                "swarm_abort",
                "parent-task",
                7,
                json!({}),
                json!({"aborted":true}),
            ),
            (
                "swarm_abort",
                "parent-task",
                7,
                json!({}),
                json!({"aborted":false}),
            ),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0; 4];
            stream.read_exact(&mut header).unwrap();
            let mut body = vec![0; u32::from_be_bytes(header) as usize];
            stream.read_exact(&mut body).unwrap();
            let request: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["method"], method);
            assert_eq!(request["taskId"], id);
            assert_eq!(request["ownerId"], owner);
            assert_eq!(request["params"], params);
            assert_eq!(request["token"], "test-control-token");
            let body = json!({"format":format,"requestId":request["requestId"],"result":result,"error":null}).to_string();
            stream
                .write_all(&(body.len() as u32).to_be_bytes())
                .unwrap();
            stream.write_all(body.as_bytes()).unwrap();
        }
    });
    let gates = PendingHumanGateRegistry::new();
    let waiter = gates
        .open_gate(7, "local-guidance", &CancelToken::new())
        .unwrap();
    let execution = execution()
        .with_command_registry(ActiveTurnRegistry::new())
        .with_human_gates(gates)
        .with_resident_control(state.clone());
    assert_eq!(
        execution
            .answer_guidance(7, "local-guidance", "local")
            .unwrap(),
        json!({"guidanceId":"local-guidance"})
    );
    assert_eq!(
        waiter.wait_timeout(std::time::Duration::ZERO).as_deref(),
        Some("local")
    );
    assert!(execution.wake_channel_outbox(7));
    assert_eq!(
        execution
            .answer_guidance(7, "remote-guidance", " answer ")
            .unwrap(),
        json!({"guidanceId":"remote-guidance"})
    );
    assert_eq!(
        execution
            .send_stdin(7, "remote-input", Some(" line "))
            .unwrap(),
        json!({"stdinId":"remote-input"})
    );
    assert!(execution.send_stdin(7, "remote-eof", None).is_ok());
    assert_eq!(
        execution
            .send_stdin(9, "remote-input", Some("foreign"))
            .unwrap_err()
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        execution.interrupt_command(7, "resident-task").unwrap()["pid"],
        42
    );
    assert_eq!(
        execution
            .background_command(7, "resident-task", 2, "cmd")
            .unwrap()["commandId"],
        "bg-42"
    );
    assert_eq!(
        execution
            .send_stdin(7, "uncertain", None)
            .unwrap_err()
            .status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let execution = Arc::new(execution);
    let routes = tofu_front_host::routes::NativeRoutes::with_store(Arc::new(
        crate::storage::UnconfiguredStorage,
    ))
    .with_task_execution(execution.clone());
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        "application/json".parse().unwrap(),
    );
    for (owner, content, expected) in [
        (9, "foreign", StatusCode::NOT_FOUND),
        (7, "client reply", StatusCode::OK),
    ] {
        let principal = tofu_front_host::auth::AuthContext {
            key_id: format!("k-{owner}"),
            name: "client tool".into(),
            scopes: ["tasks"].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap();
        let body = json!({"call_id": "ctool", "content": content}).to_string();
        let response = routes
            .handle(
                &Method::POST,
                "/api/v4/tasks/resident-task/tool_result",
                None,
                &headers,
                body.into_bytes().into(),
                Some(&principal),
                "tool-result-test",
            )
            .await
            .expect("native client tool result route");
        assert_eq!(response.status(), expected);
    }
    let stop_path = "/api/v4/swarm/runs/swarm-exact/agents/member/stop";
    let public_abort_path = "/api/v4/agents/swarm/abort/parent-task";
    for (path, owner, tenant, scope, expected) in [
        (stop_path, 7, None, "chat", StatusCode::FORBIDDEN),
        (
            stop_path,
            7,
            Some("19"),
            "agents:swarm",
            StatusCode::NOT_FOUND,
        ),
        (stop_path, 9, None, "agents:swarm", StatusCode::NOT_FOUND),
        (stop_path, 7, None, "agents:swarm", StatusCode::OK),
        (stop_path, 7, None, "agents:swarm", StatusCode::CONFLICT),
        (public_abort_path, 7, None, "agents:swarm", StatusCode::OK),
        (
            "/api/v4/swarm/abort/parent-task",
            7,
            None,
            "agents:swarm",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let principal = tofu_front_host::auth::AuthContext {
            key_id: format!("k-{owner}"),
            name: "swarm control".into(),
            scopes: [scope].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: String::new(),
            tenant_id: tenant.map(str::to_owned),
        }
        .validate()
        .unwrap();
        let response = routes
            .handle(
                &Method::POST,
                path,
                None,
                &headers,
                Default::default(),
                Some(&principal),
                "swarm-test",
            )
            .await
            .expect("native swarm control");
        assert_eq!(response.status(), expected, "{path}");
    }

    peer.join().unwrap();

    let mut stale = record;
    stale["processStartTime"] = json!(start + 1);
    std::fs::write(&state, stale.to_string()).unwrap();
    assert!(ControlEndpoint::from_current_service_state(&state)
        .unwrap_err()
        .contains("no longer current"));
    assert_eq!(
        execution
            .send_stdin(7, "uncertain", None)
            .unwrap_err()
            .status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_python_task_kind_is_a_typed_unsupported_start() {
    let execution = execution();
    let failure = execution
        .start_task(
            7,
            &json!({"kind": "retired-python-task", "topic": "a topic"}),
        )
        .unwrap_err();
    assert_eq!(failure.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(failure.code, "execution_operation_unsupported");
    assert!(failure.detail.contains("not a supported native task kind"));

    let missing_kind = execution.start_task(7, &json!({})).unwrap_err();
    assert_eq!(missing_kind.status, StatusCode::BAD_REQUEST);
    assert_eq!(missing_kind.code, "invalid_request");
}

#[test]
fn native_start_requires_identity_and_messages() {
    let execution = execution();
    let failure = execution
        .start_task(7, &json!({"kind": "native-turn"}))
        .unwrap_err();
    assert_eq!(failure.status, StatusCode::BAD_REQUEST);
    assert!(failure.detail.contains("taskId"));
    let failure = execution
        .start_task(
            7,
            &json!({
                "kind": "native-turn",
                "taskId": "t",
                "conversationId": "c",
                "turnId": "turn",
                "attemptId": "a",
                "model": "m"
            }),
        )
        .unwrap_err();
    assert_eq!(failure.status, StatusCode::BAD_REQUEST);
    assert!(failure.detail.contains("messages"));
}

#[test]
fn abort_of_an_unknown_or_foreign_task_is_not_found() {
    let execution = execution();
    let failure = execution.abort_task(7, "missing").unwrap_err();
    assert_eq!(failure.status, StatusCode::NOT_FOUND);
    let failure = execution.abort_task(0, "missing").unwrap_err();
    assert_eq!(failure.status, StatusCode::UNAUTHORIZED);
}

#[test]
fn native_message_ingress_keeps_reasoning_metadata() {
    let input = json!({"messages":[{"role":"assistant","content":"hello", "reasoning_blocks":[{"signature":"must-survive"}]}]});
    let messages = parse_messages(&input).unwrap();
    assert_eq!(
        messages[0].reasoning_blocks[0].signature.as_deref(),
        Some("must-survive")
    );
}

#[test]
fn native_start_body_parses_roles_tool_calls_and_sanitizes_context() {
    let request = to_start_request(
        7,
        &json!({
            "kind": "native-turn",
            "taskId": "task",
            "conversationId": "conv",
            "turnId": "turn",
            "attemptId": "attempt",
            "model": "model",
            "provider": {"protocol": "openai", "maxTokens": 2048},
            "messages": [
                {"role": "system", "content": "rules"},
                {"role": "user", "content": "go"},
                {"role": "assistant", "content": "", "tool_calls": [
                    {"id": "c1", "name": "probe", "arguments": {"a": 1}}
                ]},
                {"role": "tool", "content": "ok", "tool_call_id": "c1"}
            ]
        }),
    )
    .unwrap();
    assert_eq!(request.identity.owner_user_id, 7);
    assert_eq!(request.messages.len(), 4);
    assert_eq!(request.messages[2].tool_calls[0].arguments, "{\"a\":1}");
    assert_eq!(request.messages[3].tool_call_id.as_deref(), Some("c1"));
    assert_eq!(request.context["provider"]["protocol"], "openai");
    assert_eq!(request.context["provider"]["maxTokens"], 2048);
    assert!(request.context.get("messages").is_none());
    assert_eq!(
        request.auto_turn_retry_max,
        tofu_core_rs::engine::fallback::AUTO_TURN_RETRY_MAX
    );

    // Privileged internal fields and SSRF provider overrides must be rejected.
    for forbidden in [
        json!({"sessionRole": "global_router_l0"}),
        json!({"dagNodeId": "node-1"}),
        json!({"dagRevision": 1}),
        json!({"dagSpawnAttempt": "att-1"}),
        json!({"writeScopes": ["src"]}),
        json!({"_delegatedWorkerScope": {"root": "/"}}),
        json!({"workerClaim": "x"}),
        json!({"_conversationExecutionIdentity": {}}),
        json!({"_workingFactsScope": {}}),
        json!({"provider": {"baseUrl": "http://169.254.169.254/latest"}}),
        json!({"provider": {"apiKey": "sk-spoof"}}),
    ] {
        let mut payload = json!({
            "kind": "native-turn",
            "taskId": "task",
            "conversationId": "conv",
            "turnId": "turn",
            "attemptId": "attempt",
            "model": "model",
            "prompt": "hi"
        });
        for (k, v) in forbidden.as_object().unwrap() {
            payload[k] = v.clone();
        }
        let err = to_start_request(7, &payload).unwrap_err();
        assert_eq!(
            err.status,
            StatusCode::BAD_REQUEST,
            "{forbidden} must fail 400"
        );
    }
}
#[tokio::test]
async fn paper_build_route_retains_receipt_through_resident_control_and_tofudb() {
    use http::header::{HeaderValue, CONTENT_TYPE};
    use http::{HeaderMap, Method, StatusCode};
    use http_body_util::BodyExt;
    use sha2::{Digest, Sha256};
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use tofu_core_rs::engine::resident::{CommandControlServer, ResidentControlHandler};
    use tofu_core_rs::engine::tools::McpHostClient;
    use tofu_db::daemon::{serve_supervised, DaemonConfig};
    use tofu_db::engine::Engine;
    use tofu_front_host::auth::AuthContext;
    use tofu_front_host::routes::NativeRoutes;
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("tofudb");
    drop(Engine::initialize(&db_dir).unwrap());
    let config = DaemonConfig::new(&db_dir, 7, Some(1), &mut SECRET.to_vec()).unwrap();
    let (lease, reader) = UnixStream::pair().unwrap();
    let (ready, mut writer) = UnixStream::pair().unwrap();
    let worker = std::thread::spawn(move || {
        serve_supervised(config, reader, &mut writer).unwrap();
    });
    let mut line = String::new();
    BufReader::new(ready).read_line(&mut line).unwrap();
    let readiness: Value = serde_json::from_str(&line).unwrap();
    let port = readiness["port"].as_u64().unwrap() as u16;
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, 7, Some(1))).unwrap(),
    );
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

    let lease_token = "e".repeat(64);
    let sha = format!("{:x}", Sha256::digest(b"pdf"));
    let ready_marker = root.path().join("overleaf-read-started");
    let gate = root.path().join("overleaf-read-blocked");
    let released = root.path().join("overleaf-read-released");
    let script = root.path().join("mock-mcp-host.sh");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
PATH=/bin:/usr/bin
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  project=$(printf '%s' "$line" | sed -n 's/.*"project_id":"\([0-9a-f]*\)".*/\1/p')
  request=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([0-9a-f]*\)".*/\1/p')
  case "$line" in
*paper_build_bundle*) result="{{\"schema_version\":1,\"owner_user_id\":7,\"project_id\":\"$project\",\"request_id\":\"$request\",\"lease_token\":\"{lease}\",\"remote_build_id\":\"$request\",\"compile_status\":\"success\",\"version_verified\":false,\"source_digest\":null,\"expires_in_seconds\":120,\"main_file\":\"main.tex\",\"artifacts\":[{{\"name\":\"document.pdf\",\"sha256\":\"{sha}\",\"size_bytes\":3}}]}}" ;;
*paper_read_artifact*)
  if [ -f '{gate}' ]; then
    : > '{ready_marker}'
    IFS= read -r cancellation || exit 0
    case "$cancellation" in
      *'"method":"cancel"'*'"id":"'"$id"'"'*) : > '{cancelled}'; continue ;;
      *) exit 1 ;;
    esac
  fi
  result="{{\"schema_version\":1,\"owner_user_id\":7,\"project_id\":\"$project\",\"request_id\":\"$request\",\"artifact\":\"document.pdf\",\"offset\":0,\"data\":\"cGRm\",\"eof\":true}}" ;;
*paper_release_build*) : > '{released}'; result='{{"released":true}}' ;;
*) result='null' ;;
  esac
  printf '{{"id":%s,"result":%s}}\n' "$id" "$result"
done
"#,
            lease = lease_token,
            sha = sha,
            gate = gate.display(),
            ready_marker = ready_marker.display(),
            released = released.display(),
            cancelled = root.path().join("overleaf-read-cancelled").display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let handler = ResidentControlHandler::new(ActiveTurnRegistry::new());
    handler.bind_storage_client(Arc::clone(&client));
    let mcp = McpHostClient::new(script);
    handler.bind_mcp_catalog(Arc::clone(&mcp));
    let control = CommandControlServer::start("paper-route-svc", handler, None).unwrap();
    let endpoint = control.endpoint().clone();
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let start = stat.rfind(')').unwrap();
    let ticks: u64 = stat[start + 2..]
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let state = root.path().join("execution-service.json");
    std::fs::write(
        &state,
        json!({
            "format": "tofu.execution-service/v1",
            "state": "ready",
            "serviceId": endpoint.service_id,
            "pid": std::process::id(),
            "processStartTime": ticks,
            "commandControl": endpoint.to_json(),
        })
        .to_string(),
    )
    .unwrap();

    let host = Arc::new(NativeExecutionHost::new(Arc::new(RejectingLauncher)));
    let execution = Arc::new(
        NativeExecution::new(host)
            .with_compaction_storage(Some(Arc::clone(&client)), root.path().join("config"))
            .with_resident_control(state),
    );
    let routes = NativeRoutes::with_storage_client(Arc::clone(&client))
        .with_task_execution(Arc::clone(&execution) as Arc<dyn TaskExecutionPort>);
    let principal = AuthContext {
        key_id: "fixture".into(),
        name: "fixture".into(),
        scopes: ["tasks"].into_iter().map(str::to_owned).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(7),
        account_user_id: "7".into(),
        tenant_id: None,
    };
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let start_build =
        |subscriber: &'static str| {
            let routes = &routes;
            let headers = &headers;
            let principal = &principal;
            async move {
                let response = routes.handle(
                &Method::POST,
                "/api/v4/paper/builds",
                None,
                headers,
                bytes::Bytes::from(json!({
                    "source": "overleaf", "conv_id": "conv-paper", "request_id": subscriber,
                    "subscriber_id": subscriber, "project_id": "a".repeat(24),
                    "mcp_server": "overleaf", "main_file": "main.tex",
                }).to_string()),
                Some(principal),
                "paper-e2e",
            ).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = response.into_body().collect().await.unwrap().to_bytes();
                let body: Value = serde_json::from_slice(&body).unwrap();
                body["data"]["task_id"].as_str().unwrap().to_owned()
            }
        };
    let task_id = start_build("sub-paper").await;
    let task = wait_paper_task(&routes, &principal, &task_id).await;
    assert_eq!(task["published"], true, "{task}");
    assert_eq!(task["receipt"]["status"], "success", "{task}");
    let document_id = task["document_id"].as_str().unwrap();
    let payload = json!({"user_id": 7, "document_id": document_id})
        .as_object()
        .cloned()
        .unwrap();
    let document = client
        .query("paper.document.get", Some(&payload), None, None)
        .unwrap();
    assert_eq!(document["receipt"]["build_id"], task["build_id"]);
    assert_eq!(document["receipt"]["status"], "success");
    let current_payload = json!({"user_id": 7, "conversation_id": "conv-paper"})
        .as_object()
        .cloned()
        .unwrap();
    let current = client
        .query("paper.document.current", Some(&current_payload), None, None)
        .unwrap();
    assert_eq!(current["receipt"]["build_id"], task["build_id"]);

    std::fs::remove_file(&released).unwrap();
    std::fs::write(&gate, "").unwrap();
    let stopped_id = start_build("sub-detach").await;
    let started = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !ready_marker.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    if started.is_err() {
        mcp.close();
        panic!("the second build never entered its artifact read");
    }
    let detach = routes
        .handle(
            &Method::POST,
            &format!("/api/v4/paper/builds/tasks/{stopped_id}/detach"),
            None,
            &headers,
            bytes::Bytes::from_static(br#"{"subscriber_id":"sub-detach"}"#),
            Some(&principal),
            "paper-e2e-detach",
        )
        .await;
    let cancelled = root.path().join("overleaf-read-cancelled");
    let stopped_transfer = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !cancelled.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    if stopped_transfer.is_err() {
        mcp.close();
        panic!("detachment did not cancel the exact pending artifact read");
    }
    let detach = detach.unwrap();
    assert_eq!(detach.status(), StatusCode::OK);
    let detached: Value =
        serde_json::from_slice(&detach.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(detached["data"]["detached"], true);
    let stopped = wait_paper_task(&routes, &principal, &stopped_id).await;
    assert_eq!(stopped["status"], "aborted", "{stopped}");
    assert!(stopped["receipt"].is_null(), "{stopped}");
    assert!(
        released.exists(),
        "the resident must release the verified exporter lease"
    );
    let retained = client
        .query("paper.document.get", Some(&payload), None, None)
        .unwrap();
    assert_eq!(retained["receipt"]["build_id"], task["build_id"]);

    control.close();
    drop(client);
    drop(mcp);
    drop(lease);
    worker.join().unwrap();
}

#[tokio::test]
async fn local_paper_build_route_compiles_and_retains_through_tofudb() {
    use http::header::{HeaderValue, CONTENT_TYPE};
    use http::{HeaderMap, Method, StatusCode};
    use http_body_util::BodyExt;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    use tofu_db::daemon::{serve_supervised, DaemonConfig};
    use tofu_db::engine::Engine;
    use tofu_front_host::auth::AuthContext;
    use tofu_front_host::routes::NativeRoutes;
    use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("paper");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join("main.tex"),
        "\\documentclass{article}\n\\begin{document}\nHello local paper.\n\\end{document}\n",
    )
    .unwrap();
    let db_dir = root.path().join("tofudb");
    drop(Engine::initialize(&db_dir).unwrap());
    let config = DaemonConfig::new(&db_dir, 7, Some(1), &mut SECRET.to_vec()).unwrap();
    let (lease, reader) = UnixStream::pair().unwrap();
    let (ready, mut writer) = UnixStream::pair().unwrap();
    let worker = std::thread::spawn(move || {
        serve_supervised(config, reader, &mut writer).unwrap();
    });
    let mut line = String::new();
    BufReader::new(ready).read_line(&mut line).unwrap();
    let readiness: Value = serde_json::from_str(&line).unwrap();
    let port = readiness["port"].as_u64().unwrap() as u16;
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new("127.0.0.1", port, SECRET, 7, Some(1))).unwrap(),
    );
    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
    client
        .command(
            "conversation.create",
            Some(
                &json!({
                    "conv_id": "conv-local",
                    "user_id": 7,
                    "settings": {"projectPath": project.to_string_lossy()},
                })
                .as_object()
                .cloned()
                .unwrap(),
            ),
            Some("seed-local-conversation"),
            None,
        )
        .unwrap();

    let host = Arc::new(NativeExecutionHost::new(Arc::new(RejectingLauncher)));
    let execution = Arc::new(
        NativeExecution::new(host)
            .with_compaction_storage(Some(Arc::clone(&client)), root.path().join("config")),
    );
    let routes = NativeRoutes::with_storage_client(Arc::clone(&client))
        .with_task_execution(Arc::clone(&execution) as Arc<dyn TaskExecutionPort>);
    let principal = AuthContext {
        key_id: "fixture".into(),
        name: "fixture".into(),
        scopes: ["tasks"].into_iter().map(str::to_owned).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(7),
        account_user_id: "7".into(),
        tenant_id: None,
    };
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let response = routes
        .handle(
            &Method::POST,
            "/api/v4/paper/builds",
            None,
            &headers,
            bytes::Bytes::from(
                json!({
                    "source": "local",
                    "conv_id": "conv-local",
                    "request_id": "req-local",
                    "subscriber_id": "sub-local",
                    "project_root": project.to_string_lossy(),
                    "main_file": "main.tex",
                })
                .to_string(),
            ),
            Some(&principal),
            "paper-local-e2e",
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let task_id = body["data"]["task_id"].as_str().unwrap();
    let task = wait_paper_task(&routes, &principal, task_id).await;
    assert_eq!(task["published"], true, "{task}");
    assert_eq!(task["receipt"]["target"], "host", "{task}");
    assert_eq!(task["receipt"]["status"], "success", "{task}");
    let document_id = task["document_id"].as_str().unwrap();
    let payload = json!({"user_id": 7, "document_id": document_id})
        .as_object()
        .cloned()
        .unwrap();
    let document = client
        .query("paper.document.get", Some(&payload), None, None)
        .unwrap();
    assert_eq!(document["receipt"]["status"], "success");
    assert_eq!(document["receipt"]["target"], "host");

    drop(client);
    drop(lease);
    worker.join().unwrap();
}

#[test]
fn postgres_backend_wires_native_execution_availability_without_returning_unsupported() {
    use crate::execution_host::{
        EventSink, SessionLauncher, SessionReport, StartRequest, TaskControl,
    };
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;
    use tofu_core_rs::engine::resident::{CommandControlServer, ControlHandler, ControlRequest};
    use tofu_front_host::routes::execution::{DurableJobAvailability, DurableOrchestrationRole};
    use tofu_storage_client::{ClientConfig, StorageBackend, StorageV2Client};

    struct NoopLauncher;
    impl SessionLauncher for NoopLauncher {
        fn launch(
            &self,
            task: &StartRequest,
            _control: Arc<TaskControl>,
            _cancel: CancelToken,
            _sink: Arc<dyn EventSink>,
        ) -> Result<SessionReport, HostError> {
            Ok(SessionReport {
                task_id: task.identity.task_id.clone(),
                attempt_id: task.identity.attempt_id.clone(),
                terminal: "done",
                terminal_committed: true,
                finish_reason: Some("stop".to_owned()),
                content: String::new(),
                error_kind: None,
                error_detail: None,
                requests: 1,
                tools: Vec::new(),
                published_events: 0,
            })
        }
    }

    struct PgHealthControlHandler {
        pg_port: u16,
        kinds: Vec<&'static str>,
    }

    impl ControlHandler for PgHealthControlHandler {
        fn handle(&self, request: &ControlRequest, _closing: bool) -> Result<Value, String> {
            assert_eq!(request.method, "health");
            Ok(json!({
                "state": "ready",
                "durableJobs": {
                    "storageEndpoint": ["127.0.0.1", self.pg_port],
                    "storageTenantId": Value::Null,
                    "kinds": self.kinds,
                }
            }))
        }
    }

    // Start a minimal storage.v1 SQL Sidecar answering system.health for postgres.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let pg_port = listener.local_addr().unwrap().port();
    let token = "postgres-native-execution-test-token-32b";
    let stop_sidecar = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_sidecar_bg = Arc::clone(&stop_sidecar);
    let sidecar = std::thread::spawn(move || {
        while !stop_sidecar_bg.load(std::sync::atomic::Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if stop_sidecar_bg.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            while !stop_sidecar_bg.load(std::sync::atomic::Ordering::SeqCst) {
                let mut hdr = [0u8; 4];
                match stream.read_exact(&mut hdr) {
                    Ok(()) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => break,
                }
                let len = u32::from_be_bytes(hdr) as usize;
                let mut body = vec![0u8; len];
                if stream.read_exact(&mut body).is_err() {
                    break;
                }
                let req: Value = serde_json::from_slice(&body).unwrap();
                let resp = json!({
                    "protocol": "storage.v1",
                    "request_id": req["request_id"],
                    "ok": true,
                    "result": {
                        "ready": true,
                        "backend": "postgres",
                        "protocol": "storage.v1",
                        "ownerScopedWorkerClaims": 1,
                        "ownerScopedProjectIntegration": 1,
                        "ownerScopedOrchestrationRoleExecution": 1,
                    },
                    "keep_alive": {},
                })
                .to_string();
                let _ = stream.write_all(&(resp.len() as u32).to_be_bytes());
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    });

    let mut cfg = ClientConfig::new("127.0.0.1", pg_port, token.as_bytes(), 7, None);
    cfg.backend = StorageBackend::Postgres;
    let client = Arc::new(StorageV2Client::new(cfg).unwrap());
    assert!(client.capabilities().supports_native_execution);
    assert!(client.capabilities().requires_health_capability_probe());

    let handler = Arc::new(PgHealthControlHandler {
        pg_port,
        kinds: vec![
            DurableOrchestrationRole::Single.worker_kind(),
            tofu_front_host::PROJECT_INTEGRATION_JOB_KIND,
            tofu_storage_client::trading_replay_job::kind(),
        ],
    });
    let control = CommandControlServer::start("pg-exec-svc", handler, None).unwrap();
    let endpoint = control.endpoint().clone();
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let start = stat.rfind(')').unwrap();
    let ticks: u64 = stat[start + 2..]
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("execution-service.json");
    std::fs::write(
        &state,
        json!({
            "format": "tofu.execution-service/v1",
            "state": "ready",
            "serviceId": endpoint.service_id,
            "pid": std::process::id(),
            "processStartTime": ticks,
            "commandControl": endpoint.to_json(),
        })
        .to_string(),
    )
    .unwrap();

    let host = Arc::new(NativeExecutionHost::new(Arc::new(NoopLauncher)));
    let exec = NativeExecution::new(host)
        .with_compaction_storage(Some(Arc::clone(&client)), dir.path().to_path_buf())
        .with_resident_control(state);

    assert_eq!(
        exec.orchestration_worker_availability(7, DurableOrchestrationRole::Single),
        DurableJobAvailability::Available
    );
    assert_eq!(
        exec.trading_replay_worker_availability(7),
        DurableJobAvailability::Available
    );
    assert!(exec.integration_worker_available(7));
    // Wrong owner still fails closed.
    assert_eq!(
        exec.orchestration_worker_availability(99, DurableOrchestrationRole::Single),
        DurableJobAvailability::Unsupported
    );

    drop(control);
    drop(client);
    stop_sidecar.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(("127.0.0.1", pg_port));
    let _ = sidecar.join();
}

#[cfg(target_os = "linux")]
#[test]
fn resident_control_accepts_additive_diagnostic_fields_on_resolved_and_aborted() {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let format = "tofu.execution-command-control/v1";
    let server = std::thread::spawn(move || {
        for response in [
            json!({"resolved": true, "diagnosticSource": "resident", "elapsedMs": 3}),
            json!({"aborted": true, "diagnosticSource": "resident"}),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0; 4];
            stream.read_exact(&mut header).unwrap();
            let mut body = vec![0; u32::from_be_bytes(header) as usize];
            stream.read_exact(&mut body).unwrap();
            let req: Value = serde_json::from_slice(&body).unwrap();
            let reply = json!({
                "format": format,
                "requestId": req["requestId"],
                "result": response,
                "error": null,
            })
            .to_string();
            stream
                .write_all(&(reply.len() as u32).to_be_bytes())
                .unwrap();
            stream.write_all(reply.as_bytes()).unwrap();
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("execution-service.json");
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let (_, tail) = stat.rsplit_once(')').unwrap();
    let ticks: u64 = tail.split_whitespace().nth(19).unwrap().parse().unwrap();
    std::fs::write(
        &state,
        json!({
            "format": "tofu.execution-service/v1",
            "state": "ready",
            "serviceId": "svc-additive",
            "pid": std::process::id(),
            "processStartTime": ticks,
            "commandControl": {
                "format": format,
                "host": "127.0.0.1",
                "port": port,
                "token": "tok-additive",
                "serviceId": "svc-additive",
            }
        })
        .to_string(),
    )
    .unwrap();

    let shared_cb = tofu_core_rs::engine::provider_wire::ProviderCircuitBreaker::new(
        3,
        std::time::Duration::from_secs(30),
    );
    let exec = execution()
        .with_circuit_breaker(Arc::clone(&shared_cb))
        .with_resident_control(state);
    assert!(Arc::ptr_eq(&exec.circuit_breaker(), &shared_cb));

    let resolved = exec
        .remote_control(
            "client_tool_result",
            7,
            "task-1",
            json!({"call_id": "c1", "content": "ok", "is_error": false}),
            "resolved",
        )
        .expect("additive fields on resolved must not 503");
    assert_eq!(resolved.unwrap()["resolved"], json!(true));

    let aborted = exec
        .remote_control("swarm_abort", 7, "task-1", json!({}), "aborted")
        .expect("additive fields on aborted must not 503");
    assert_eq!(aborted.unwrap()["aborted"], json!(true));

    server.join().unwrap();
}
