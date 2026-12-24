use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "support/host.rs"]
mod support_host;

#[test]
#[ignore = "internal subprocess entrypoint for native_network tests"]
fn __tofu_mcp_host_child() {
    support_host::run_child_from_env();
}

use async_trait::async_trait;
use serde_json::{json, Value};
use tofu_mcp::callback::{BindingCalls, NoBinding};
use tofu_mcp::errors::CallError;
use tofu_mcp::network::native::NativeNetworkBinding;
use tofu_mcp::network::{NetworkClient, NetworkError};

fn local_redirect() -> (SocketAddr, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let worker = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut stream = BufReader::new(socket);
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(stream.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        write!(
            stream.get_mut(),
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{address}/follow\r\nContent-Length: 0\r\n\r\n"
        ).unwrap();
        headers
    });
    (address, worker)
}

#[tokio::test]
async fn real_native_binding_uses_exact_local_direct_and_returns_redirects() {
    let config = tempfile::tempdir().unwrap();
    std::fs::write(config.path().join("server_config.json"), "{}").unwrap();
    let runtime = tokio::runtime::Handle::current();
    let invalid_owner =
        NativeNetworkBinding::for_process(0, config.path().to_path_buf(), runtime.clone(), None)
            .err()
            .expect("zero owner must be rejected");
    assert_eq!(invalid_owner.kind(), std::io::ErrorKind::InvalidInput);
    let binding =
        NativeNetworkBinding::for_process(7, config.path().to_path_buf(), runtime, None).unwrap();
    let (address, fixture) = local_redirect();
    let url = format!("http://{address}/first");
    let network = binding.exact_client(None);
    let result = network.send(&url, |client| client.get(&url)).await.unwrap();
    assert_eq!(result.status(), 307);
    assert!(fixture.join().unwrap().starts_with("GET /first HTTP/1.1"));
    binding.close();
    let result = network.send(&url, |client| client.get(&url)).await;
    assert!(matches!(result, Err(NetworkError::Authority(_))));
}

struct WireBinding {
    route: Value,
    reports: Mutex<Vec<Value>>,
}

#[test]
fn native_automation_mcp_reads_verify_owner_and_saved_declaration_before_transport() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let storage = root.join("mcp_servers");
    std::fs::create_dir(&storage).unwrap();
    let settings = storage.join("7.json");
    let fixture = root.join("stdio.json");
    let calls = root.join("calls.jsonl");
    let trace = root.join("trace");
    std::fs::write(&fixture, json!({
        "tools":[
            {"name":"read","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}},
            {"name":"write","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":false}},
        ],
        "calls":{"read":{"result":{"content":[{"type":"text","text":"owned data"}]}}},
    }).to_string()).unwrap();
    let replay = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/mcp_sessions/replay_server.mjs");
    let config = json!({"command":"node","args":[replay,fixture,calls,trace],"enabled":true});
    std::fs::write(&settings, json!({"owned":config}).to_string()).unwrap();
    let mut child = support_host::spawn_host(
        &[
            OsString::from("--native-network-owner"),
            OsString::from("7"),
            OsString::from("--native-network-config"),
            root.as_os_str().to_os_string(),
        ],
        true,
        &[("PATH", std::env::var_os("PATH").unwrap())],
        &[],
    );
    let (mut input, child_stdout) = child.take_io();
    let output = BufReader::new(child_stdout);
    let (sender, replies) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in output.lines() {
            let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if sender.send(message).is_err() {
                break;
            }
        }
    });
    let mut request = |id, method, params: Value| {
        writeln!(
            input,
            "{}",
            json!({"id":id,"method":method,"params":params})
        )
        .unwrap();
        input.flush().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let reply = replies
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            if let Some(callback) = reply.get("call") {
                let kind = if reply["method"]
                    .as_str()
                    .is_some_and(|name| name.starts_with("network."))
                {
                    "error"
                } else {
                    "unavailable"
                };
                writeln!(
                    input,
                    "{}",
                    json!({"reply":callback,"error":{"kind":kind,"message":"No fixture callback"}})
                )
                .unwrap();
                input.flush().unwrap();
                continue;
            }
            if reply.get("id").is_some() {
                assert_eq!(reply["id"], id);
                return reply;
            }
        }
    };
    let catalog = "native_automation_mcp_catalog";
    let read = "native_automation_mcp_read";
    assert_eq!(
        request(1, catalog, json!({"owner_user_id":8,"servers":["owned"]}))["error"]["kind"],
        "invalid"
    );
    let admitted = request(2, catalog, json!({"owner_user_id":7,"servers":["owned"]}));
    let entries = admitted["result"]
        .as_array()
        .unwrap_or_else(|| panic!("Missing scoped catalog: {admitted}"));
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]["definition"]["function"]["name"],
        "mcp__owned__read"
    );
    let payload = json!({"owner_user_id":7,"name":"mcp__owned__read","proof":entries[0]["proof"],"arguments":{}});
    let mut forged = payload.clone();
    forged["name"] = json!("mcp__owned__write");
    assert_eq!(request(3, read, forged)["error"]["kind"], "invalid");
    assert_eq!(
        request(4, read, payload.clone())["result"]["text"],
        "owned data"
    );
    std::fs::write(&settings, json!({"owned":{"enabled":false}}).to_string()).unwrap();
    assert_eq!(request(5, read, payload)["error"]["kind"], "invalid");
    let records = std::fs::read_to_string(calls).unwrap();
    assert_eq!(
        records
            .lines()
            .filter(|line| line.contains("\"method\":\"tools/call\""))
            .count(),
        1
    );
    drop(input);
    assert!(child.wait().unwrap().success());
    reader.join().unwrap();
}

#[async_trait]
impl BindingCalls for WireBinding {
    async fn ask(&self, method: &str, params: Value) -> Result<Value, CallError> {
        match method {
            "network.route_candidates" => Ok(json!([self.route])),
            "network.report" => {
                self.reports.lock().unwrap().push(params);
                Ok(json!({"accepted": true}))
            }
            _ => panic!("unexpected method"),
        }
    }
}

#[tokio::test]
async fn exact_proxy_request_keeps_origin_and_returns_redirect_through_existing_wire() {
    let (address, fixture) = local_redirect();
    let url = "http://destination.test/first";
    let binding = Arc::new(WireBinding {
        route: json!({
            "mode": "proxy", "route_id": "pool:local:g1", "report_token": "private-test-ticket",
            "proxy_url": format!("http://fixture:mock-secret@{address}"),
        }),
        reports: Mutex::new(Vec::new()),
    });
    let network = NetworkClient::exact(binding.clone(), None);
    let result = network.send(url, |client| client.get(url)).await.unwrap();
    assert_eq!(result.status(), 307);
    let wire = fixture.join().unwrap();
    assert!(wire.starts_with("GET http://destination.test/first HTTP/1.1"));
    assert!(wire
        .to_ascii_lowercase()
        .contains("proxy-authorization: basic "));
    assert!(!wire.to_ascii_lowercase().contains("\r\nauthorization:"));
    let reports = binding.reports.lock().unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["url"], url);
    assert_eq!(reports[0]["route"]["report_token"], "private-test-ticket");
    assert_eq!(reports[0]["ok"], true);
}

#[tokio::test]
async fn exact_requests_refuse_missing_malformed_or_mismatched_authority() {
    let url = "http://127.0.0.1:9";
    let network = NetworkClient::exact(Arc::new(NoBinding), None);
    assert!(matches!(
        network
            .send(url, |_| panic!("route authority failed open"))
            .await,
        Err(NetworkError::Authority(_))
    ));
    let malformed = Arc::new(WireBinding {
        route: json!({"mode":"proxy","route_id":"malformed","proxy_url":null}),
        reports: Mutex::new(Vec::new()),
    });
    let network = NetworkClient::exact(malformed, None);
    assert!(matches!(
        network
            .send(url, |_| panic!("proxy route interpreted as direct"))
            .await,
        Err(NetworkError::Authority(_))
    ));
    let direct = Arc::new(WireBinding {
        route: json!({"mode":"direct","route_id":"direct","proxy_url":null}),
        reports: Mutex::new(Vec::new()),
    });
    let network = NetworkClient::exact(direct, None);
    assert!(matches!(
        network
            .send(url, |client| client.get("http://127.0.0.1:8"))
            .await,
        Err(NetworkError::Authority(_))
    ));
}

#[test]
fn owner_pinned_child_serves_network_locally_and_failed_policy_never_hits_loopback() {
    use std::io::Read;

    let config = tempfile::tempdir().unwrap();
    let settings = config.path().join("server_config.json");
    std::fs::write(
        &settings,
        json!({"search":{"skip_domains":[
            "bing.com", "search.brave.com", "duckduckgo.com", "marginalia-search.com", "mwmbl.org", "exa.ai", "wikipedia.org"
        ]}})
        .to_string(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut child = support_host::spawn_host(
        &[
            OsString::from("--native-network-owner"),
            OsString::from("7"),
            OsString::from("--native-network-config"),
            config.path().as_os_str().to_os_string(),
        ],
        true,
        &[(
            "TOFU_SEARCH_SEARXNG_URL",
            OsString::from(format!("http://{address}")),
        )],
        &[],
    );
    let (mut input, output) = child.take_io();
    let (sender, replies) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            if let Ok(Value::Object(message)) =
                line.map(|line| serde_json::from_str(&line).unwrap())
            {
                if sender.send(Value::Object(message)).is_err() {
                    break;
                }
            }
        }
    });
    let fixture = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        for (path, body) in [
            ("GET /approved HTTP/1.1", "yes"),
            (
                "GET /search?q=public+transit&format=json HTTP/1.1",
                r#"{"results":[{"title":"Public transit report","url":"https://transit.example/report","content":"Public transit operating statistics"}]}"#,
            ),
        ] {
            let socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("expected approved local request {path}: {error}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).unwrap();
            assert!(request.starts_with(path), "{request}");
            let mut rest = [0; 1];
            socket.read_exact(&mut rest).unwrap();
            write!(
                socket.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        listener
    });

    let request = |input: &mut support_host::HostWriter, id, method, params: Value| {
        writeln!(
            input,
            "{}",
            json!({"id": id, "method": method, "params": params})
        )
        .unwrap();
        input.flush().unwrap();
        replies.recv_timeout(Duration::from_secs(3)).unwrap()
    };
    let wrong_owner = request(
        &mut input,
        1,
        "network_get",
        json!({"owner_user_id": 8, "url": format!("http://{address}/forbidden")}),
    );
    assert_eq!(wrong_owner["error"]["kind"], "invalid");
    let foreign_search = request(
        &mut input,
        21,
        "native_web_search",
        json!({"owner_user_id": 8, "query": "public transit"}),
    );
    assert_eq!(foreign_search["error"]["kind"], "invalid");

    let private = request(
        &mut input,
        2,
        "ask_binding",
        json!({"method": "network.route_candidates", "params": {"url": format!("http://{address}")}}),
    );
    assert_eq!(private["error"]["kind"], "invalid");

    let healthy = request(
        &mut input,
        3,
        "network_get",
        json!({"owner_user_id": 7, "url": format!("http://{address}/approved")}),
    );
    assert_eq!(healthy["result"], json!({"status":200,"body":"yes"}));
    let search = request(
        &mut input,
        23,
        "native_web_search",
        json!({"owner_user_id": 7, "query": "public transit"}),
    );
    assert_eq!(search["result"]["is_error"], false, "{search}");
    assert!(search["result"]["output"]
        .as_str()
        .unwrap()
        .contains("https://transit.example/report"));
    let listener = fixture.join().unwrap();

    std::fs::remove_file(settings).unwrap();
    let unconfigured_search = request(
        &mut input,
        22,
        "native_web_search",
        json!({"owner_user_id": 7, "query": "public transit"}),
    );
    assert_eq!(
        unconfigured_search["error"]["message"],
        "Web search settings cannot be verified"
    );
    let unavailable = request(
        &mut input,
        4,
        "network_get",
        json!({"owner_user_id": 7, "url": format!("http://{address}/unapproved")}),
    );
    assert_eq!(unavailable["error"]["kind"], "error");
    assert!(unavailable["error"]["message"]
        .as_str()
        .unwrap()
        .contains("policy"));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    drop(input);
    assert!(child.wait().unwrap().success());
    reader.join().unwrap();
}
