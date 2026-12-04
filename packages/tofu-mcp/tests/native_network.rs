use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tofu_core_lib::network_auth::route_specs::ProxyEnvironment;
use tofu_mcp::callback::{BindingCalls, NoBinding};
use tofu_mcp::errors::CallError;
use tofu_mcp::network::native::{NativeNetworkBinding, NativeNetworkOptions};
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
    let binding = NativeNetworkBinding::new(
        NativeNetworkOptions {
            owner_id: 7,
            config_dir: config.path().to_path_buf(),
            environment: ProxyEnvironment::default(),
            direct_hosts: Vec::new(),
            report_key: [31; 32],
            backoff_jitter: |delay| delay,
        },
        tokio::runtime::Handle::current(),
        None,
    );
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
    use std::process::{Command, Stdio};

    let config = tempfile::tempdir().unwrap();
    let settings = config.path().join("server_config.json");
    std::fs::write(&settings, "{}").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_tofu-mcp-host"))
        .args(["--native-network-owner", "7", "--native-network-config"])
        .arg(config.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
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
        let socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("expected one approved local request: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut socket = BufReader::new(socket);
        let mut request = String::new();
        socket.read_line(&mut request).unwrap();
        assert!(request.starts_with("GET /approved HTTP/1.1"));
        let mut rest = [0; 1];
        socket.read_exact(&mut rest).unwrap();
        write!(
            socket.get_mut(),
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nyes"
        )
        .unwrap();
        listener
    });

    let request = |input: &mut std::process::ChildStdin, id, method, params: Value| {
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
    let listener = fixture.join().unwrap();

    std::fs::remove_file(settings).unwrap();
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
