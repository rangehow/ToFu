//! Headless HTTP admission and callback through the real Rust execution/store.

use super::*;
use crate::execution_host::{
    CoreSessionLauncher, EnginePortsFactory, EventSink, NativeEngineConfig,
    NativeEnginePortsFactory,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::NativeRoutes;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const OWNER: u64 = 7;
const TOKEN: &[u8] = b"0123456789abcdef0123456789abcdef";
const DEADLINE: Duration = Duration::from_secs(10);

struct Events(mpsc::Sender<Value>);
impl EventSink for Events {
    fn publish(&self, event: &Value) {
        let _ = self.0.send(event.clone());
    }
}

fn principal(owner: u64) -> AuthContext {
    AuthContext {
        key_id: format!("test-{owner}"),
        name: "headless test".into(),
        scopes: ["agents:run", "tasks"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner as i64),
        account_user_id: String::new(),
        tenant_id: Some("1".into()),
    }
    .validate()
    .unwrap()
}

fn next_event(rx: &mpsc::Receiver<Value>, expected: &str) -> Value {
    let end = Instant::now() + DEADLINE;
    loop {
        let event = rx
            .recv_timeout(end.saturating_duration_since(Instant::now()))
            .unwrap();
        if event["type"] == expected {
            return event;
        }
        assert_ne!(event["type"], "error", "{event}");
    }
}

#[tokio::test]
async fn headless_client_tool_http_round_trip() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "tofu-headless-client-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir(&root).unwrap();
    let db = root.join("db");
    drop(Engine::initialize(&db).unwrap());
    let config = DaemonConfig::new(&db, OWNER, Some(1), &mut TOKEN.to_vec()).unwrap();
    let (lease, lease_reader) = UnixStream::pair().unwrap();
    let (ready, mut readiness_writer) = UnixStream::pair().unwrap();
    let authority = std::thread::spawn(move || {
        serve_supervised(config, lease_reader, &mut readiness_writer).unwrap()
    });
    let mut line = String::new();
    BufReader::new(ready).read_line(&mut line).unwrap();
    let storage_port = serde_json::from_str::<Value>(&line).unwrap()["port"]
        .as_u64()
        .unwrap() as u16;
    let client = Arc::new(
        StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            storage_port,
            TOKEN,
            OWNER,
            Some(1),
        ))
        .unwrap(),
    );

    client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));

    let provider = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let base = format!("http://{}/v1", provider.local_addr().unwrap());
    let routing = json!({
        "contract_version": "tofu.model-routing/v2", "revision": 1,
        "creators": [{"creator_id":"openai","name":"OpenAI"}],
        "models": [{
            "creator_id":"openai","model_id":"gpt-4.1","display_name":"GPT-4.1",
            "capabilities":["text"],"context_window":128000,
        }],
        "providers": [{"provider_id":"testing","name":"Test","scope":"public"}],
        "provider_accesses": [{"provider_access_id":"access","provider_id":"testing","enabled":true,"quota_policy":{}}],
        "connections": [{
            "connection_id":"connection","provider_access_id":"access",
            "base_url":base,"protocol":"openai","enabled":true,
        }],
        "credentials": [{
            "credential_id":"credential","provider_access_id":"access","kind":"local_identity","enabled":true,
            "authorization":{"connection_ids":["connection"],"models":[{"creator_id":"openai","model_id":"gpt-4.1"}]},
            "quota_policy":{},
        }],
        "offerings": [{
            "offering_id":"offering","provider_access_id":"access","identity_state":"confirmed",
            "model":{"creator_id":"openai","model_id":"gpt-4.1"},
            "capabilities":["text"],"context_window":128000,"enabled":true,"stale":false,
        }],
        "deployments": [{
            "deployment_id":"deployment","offering_id":"offering","connection_id":"connection",
            "wire_model_id":"upstream-alias","identity_confidence":"high","probe_status":"passed",
        }],
        "revocation_history":[],
    });
    let put = json!({"owner_user_id":OWNER,"tenant_id":"1","expected_revision":0,"document":routing,"updated_at":11.0});
    client
        .command(
            "model_routing.commit",
            put.as_object(),
            Some("test-headless-routing"),
            None,
        )
        .unwrap();
    let service = std::thread::spawn(move || {
        let call = json!({"choices":[{"delta":{"tool_calls":[{
            "index":0, "id":"lookup-1", "type":"function",
            "function":{"name":"custom__lookup","arguments":"{\"query\":\"sample\"}"}
        }]},"finish_reason":"tool_calls"}]});
        let done =
            json!({"choices":[{"delta":{"content":"lookup complete"},"finish_reason":"stop"}]});
        for (resumed, response) in [(false, call), (true, done)] {
            let (mut socket, _) = provider.accept().unwrap();
            socket.set_read_timeout(Some(DEADLINE)).unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut len = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        len = value.trim().parse().unwrap();
                    }
                }
            }
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            let request = serde_json::from_slice::<Value>(&body).unwrap();
            assert_eq!(request["model"], "upstream-alias");
            assert_eq!(request["tools"][0]["function"]["name"], "custom__lookup");
            assert!(request["tools"][0].get("execution").is_none());
            let result = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["role"] == "tool");
            if resumed {
                let result = result.expect("callback was passed to the resumed provider call");
                assert_eq!(result["tool_call_id"], "lookup-1");
                assert_eq!(result["content"], "owned reply");
            } else {
                assert!(result.is_none());
            }
            let body = format!("data: {response}\n\ndata: [DONE]\n\n");
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let factory = Arc::new(NativeEnginePortsFactory::new(NativeEngineConfig {
        data_root: root.join("data"),
        storage_client: Some(Arc::clone(&client)),
        ..Default::default()
    }));
    let registry = Arc::clone(factory.command_registry().unwrap());
    let (send, events) = mpsc::channel();
    let host = Arc::new(NativeExecutionHost::with_event_sink(
        Arc::new(CoreSessionLauncher::new(factory)),
        Arc::new(Events(send)),
    ));
    let execution =
        Arc::new(NativeExecution::new(Arc::clone(&host)).with_command_registry(registry));
    let routes =
        NativeRoutes::with_storage_client(Arc::clone(&client)).with_task_execution(execution);
    let owner = principal(OWNER);
    let foreign = principal(OWNER + 1);
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        "application/json".parse().unwrap(),
    );
    let request = json!({
        "model": {"creator_id":"openai","model_id":"gpt-4.1"}, "async": true, "prompt": "Look up the sample.",
        "tools": [{
            "type": "function",
            "function": {"name": "custom__lookup", "description": "Lookup", "parameters": {"type": "object"}},
            "execution": {"mode": "client"}
        }]
    });
    for mismatched in [
        json!({"creator_id":"wrong-creator","model_id":"upstream-alias"}),
        json!({"provider_id":"wrong-provider","offering_id":"offering"}),
    ] {
        let mut refused = request.clone();
        refused["model"] = mismatched;
        let response = routes
            .handle(
                &Method::POST,
                "/api/v4/agent/run",
                None,
                &headers,
                refused.to_string().into(),
                Some(&owner),
                "headless-route-mismatch",
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let response = routes
        .handle(
            &Method::POST,
            "/api/v4/agent/run",
            None,
            &headers,
            request.to_string().into(),
            Some(&owner),
            "headless-start",
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let task = response.headers()["x-tofu-task-id"].to_str().unwrap();
    let event = next_event(&events, "custom_tool_call");
    assert_eq!(event["arguments"], json!({"query":"sample"}));
    let replay_filter = json!({"task_id": task, "limit": 100});
    let replay = || {
        client
            .query("event.list", replay_filter.as_object(), None, None)
            .unwrap()
    };
    assert!(
        replay().as_array().unwrap().iter().any(|row| {
            row["event"]["type"] == "custom_tool_call" && row["event"]["callId"] == event["callId"]
        }),
        "the callback is published only after the event is durable"
    );
    let path = format!("/api/v4/tasks/{task}/tool_result");
    let reply = json!({"call_id": event["callId"], "content": "owned reply"}).to_string();
    for (principal, status) in [
        (&foreign, StatusCode::NOT_FOUND),
        (&owner, StatusCode::OK),
        (&owner, StatusCode::NOT_FOUND),
    ] {
        let response = routes
            .handle(
                &Method::POST,
                &path,
                None,
                &headers,
                reply.clone().into(),
                Some(principal),
                "headless-reply",
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    next_event(&events, "done");
    let lookup = json!({"key": task, "user_id": OWNER, "include_terminal_payload": true});
    let record = client
        .query("task_results.replay_get", lookup.as_object(), None, None)
        .unwrap();
    assert_eq!(record["status"], "done");
    assert_eq!(record["content"], "lookup complete");
    let replay = replay();
    let events = replay.as_array().unwrap();
    assert_eq!(events.last().unwrap()["event"]["type"], "done");
    for (index, row) in events.iter().enumerate() {
        assert_eq!(row["sequence"], index + 1);
        assert_eq!(row["event"]["seq"], index + 1);
    }
    service.join().unwrap();
    host.shutdown("test completed");
    drop(lease);
    authority.join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn headless_agent_run_with_workspace_uses_agent_runner_and_exports_real_atif() {
    use tofu_front_host::routes::execution::HeadlessAgentRunRequest;

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let ws = std::env::temp_dir().join(format!(
        "tofu-headless-agent-ws-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&ws).unwrap();

    // Minimal loopback OpenAI SSE mock: Round 1 calls `write_file`, Round 2 finishes.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let responses = [
            format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({
                    "id": "cmpl-1",
                    "object": "chat.completion.chunk",
                    "model": "mock-coder",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_ws_1",
                                "type": "function",
                                "function": {
                                    "name": "write_file",
                                    "arguments": json!({"path":"note.txt","content":"unified runner ok\n"}).to_string()
                                }
                            }]
                        },
                        "finish_reason": null
                    }]
                }),
                json!({
                    "id": "cmpl-1",
                    "object": "chat.completion.chunk",
                    "model": "mock-coder",
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                    "usage": { "prompt_tokens": 250, "completion_tokens": 30, "total_tokens": 280 }
                })
            ),
            format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({
                    "id": "cmpl-2",
                    "object": "chat.completion.chunk",
                    "model": "mock-coder",
                    "choices": [{
                        "index": 0,
                        "delta": { "role": "assistant", "content": "Wrote note.txt successfully." },
                        "finish_reason": null
                    }]
                }),
                json!({
                    "id": "cmpl-2",
                    "object": "chat.completion.chunk",
                    "model": "mock-coder",
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 310, "completion_tokens": 18, "total_tokens": 328 }
                })
            ),
        ];
        for sse in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                for line in String::from_utf8_lossy(&raw[..pos]).lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(he) = header_end {
                            if raw.len() >= he + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(reply.as_bytes()).unwrap();
        }
    });

    let host = Arc::new(NativeExecutionHost::new(Arc::new(
        CoreSessionLauncher::new(Arc::new(NativeEnginePortsFactory::new(
            NativeEngineConfig::default(),
        ))),
    )));
    let execution = NativeExecution::new(Arc::clone(&host));

    // 1. Missing workspace fails closed with 400 `invalid_workspace`.
    let bad_req = HeadlessAgentRunRequest {
        task_id: "task-bad".into(),
        conversation_id: "conv-bad".into(),
        workspace: ws.join("does-not-exist").to_string_lossy().into_owned(),
        profile: "minimal".into(),
        model_id: "mock-coder".into(),
        wire_model: "mock-coder".into(),
        provider_id: "direct".into(),
        protocol: "openai_chat".into(),
        base_url: format!("http://127.0.0.1:{}/v1", addr.port()),
        api_key: "sk-test".into(),
        extra_headers: Vec::new(),
        system_prompt: None,
        messages: vec![json!({"role":"user","content":"hi"})],
        temperature: None,
        reasoning_effort: None,
        max_tokens: Some(1024),
        trajectory_mode: "atif".into(),
        allowed_tool_names: None,
    };
    let bad_err = execution
        .run_headless_agent(OWNER as i64, &bad_req)
        .unwrap_err();
    assert_eq!(bad_err.status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_err.code, "invalid_workspace");

    // 2. Valid workspace runs the real built-in 4-tool AgentRunner loop and returns ATIF-v1.7.
    let req = HeadlessAgentRunRequest {
        task_id: "task-unified-1".into(),
        conversation_id: "conv-unified-1".into(),
        workspace: ws.to_string_lossy().into_owned(),
        profile: "minimal".into(),
        model_id: "mock-coder".into(),
        wire_model: "mock-coder".into(),
        provider_id: "direct".into(),
        protocol: "openai_chat".into(),
        base_url: format!("http://127.0.0.1:{}/v1", addr.port()),
        api_key: "sk-test".into(),
        extra_headers: Vec::new(),
        system_prompt: None,
        messages: vec![json!({"role":"user","content":"Write note.txt"})],
        temperature: None,
        reasoning_effort: Some("low".into()),
        max_tokens: Some(1024),
        trajectory_mode: "atif".into(),
        allowed_tool_names: None,
    };
    let out = execution
        .run_headless_agent(OWNER as i64, &req)
        .expect("unified headless agent run succeeds");
    server.join().unwrap();

    assert_eq!(out["status"], "done");
    assert_eq!(out["content"], "Wrote note.txt successfully.");
    assert_eq!(out["wire_tools"], 4);
    assert!(out["tool_schema_bytes"].as_u64().unwrap() <= 2_200);
    assert!(out["system_prompt_bytes"].as_u64().unwrap() < 3_500);
    assert_eq!(
        std::fs::read_to_string(ws.join("note.txt")).unwrap(),
        "unified runner ok\n"
    );
    assert_eq!(out["trajectory"]["schema_version"], "ATIF-v1.7");
    assert_eq!(
        out["trajectory"]["agent"]["extra"]["reasoning_effort"],
        "low"
    );
    let steps = out["trajectory"]["steps"].as_array().unwrap();
    assert!(
        steps.iter().any(|s| s
            .pointer("/tool_calls/0/function_name")
            .and_then(Value::as_str)
            == Some("write_file")),
        "ATIF trajectory must contain the real write_file tool step: {}",
        out["trajectory"]
    );

    host.shutdown("test completed");
    let _ = std::fs::remove_dir_all(&ws);
}
