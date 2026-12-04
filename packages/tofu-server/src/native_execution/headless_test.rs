//! Headless HTTP admission and callback through the real Rust execution/store.

use super::*;
use serde_json::Map;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_execution_host::{
    CoreSessionLauncher, EnginePortsFactory, EventSink, NativeEngineConfig,
    NativeEnginePortsFactory,
};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const OWNER: u64 = 7;
const TOKEN: &[u8] = b"0123456789abcdef0123456789abcdef";
const DEADLINE: Duration = Duration::from_secs(10);

struct TestStore {
    storage: Arc<StorageV2Client>,
    route: Value,
}

impl ApiStoragePort for TestStore {
    fn query(&self, name: &str, body: &Map<String, Value>) -> Result<Value, RouteStorageError> {
        if name == "model_routing.get" {
            return Ok(self.route.clone());
        }
        self.storage
            .query(name, Some(body), None, None)
            .map_err(RouteStorageError::from_storage_error)
    }

    fn command(
        &self,
        name: &str,
        body: &Map<String, Value>,
        id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        self.storage
            .command(name, Some(body), id, None)
            .map_err(RouteStorageError::from_storage_error)
    }
}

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
    let route = json!({"document": {
        "providers": [{"provider_id": "test", "base_url": base, "protocol": "openai"}],
        "offerings": [{"provider_id": "test", "model_id": "gpt-4.1", "wire_model": "upstream-alias"}],
    }});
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
    let routes = NativeRoutes::with_store(Arc::new(TestStore {
        storage: Arc::clone(&client),
        route,
    }))
    .with_task_execution(execution);
    let owner = principal(OWNER);
    let foreign = principal(OWNER + 1);
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        "application/json".parse().unwrap(),
    );
    let request = json!({
        "model": "gpt-4.1", "async": true, "prompt": "Look up the sample.",
        "tools": [{
            "type": "function",
            "function": {"name": "custom__lookup", "description": "Lookup", "parameters": {"type": "object"}},
            "execution": {"mode": "client"}
        }]
    });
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
