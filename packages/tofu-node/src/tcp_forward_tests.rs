use super::*;
use serde_json::json;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::sync::mpsc;
use tofu_resource_fabric::NodeId;

fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).unwrap();
    let (server, _) = listener.accept().unwrap();
    (client, server)
}

fn read_http_head(reader: &mut BufReader<&mut TcpStream>) -> (String, HashMap<String, String>) {
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).unwrap();
    assert!(n > 0, "expected HTTP request line");
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (request_line.trim().to_string(), headers)
}

fn read_chunked_stream(
    reader: &mut BufReader<&mut TcpStream>,
    on_chunk: impl FnMut(&[u8]),
) -> Vec<u8> {
    let mut on_chunk = on_chunk;
    let mut collected = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader.read_line(&mut size_line).unwrap();
        assert!(n > 0, "unexpected EOF while reading chunk size");
        let size = usize::from_str_radix(size_line.trim(), 16).unwrap();
        if size == 0 {
            let mut trailer = String::new();
            reader.read_line(&mut trailer).unwrap();
            break;
        }
        let mut chunk = vec![0u8; size];
        reader.read_exact(&mut chunk).unwrap();
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).unwrap();
        assert_eq!(&crlf, b"\r\n");
        on_chunk(&chunk);
        collected.extend_from_slice(&chunk);
    }
    collected
}

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

#[test]
fn parse_args_accepts_named_web_and_flags_and_rejects_malformed_inputs() {
    let args = s(&["tofu://service/postgres"]);
    let (target, port, home) = parse_args(&args).unwrap();
    match target {
        Target::Named(id) => assert_eq!(id.as_str(), "postgres"),
        Target::Web(_) => panic!("expected named target"),
    }
    assert_eq!(port, 0);
    assert_eq!(home, None);

    let args = s(&["redis-cache", "--port", "5432", "--home", "office"]);
    let (target, port, home) = parse_args(&args).unwrap();
    match target {
        Target::Named(id) => assert_eq!(id.as_str(), "redis-cache"),
        Target::Web(_) => panic!("expected named target"),
    }
    assert_eq!(port, 5432);
    assert_eq!(home, Some("office"));

    let args = s(&[
        "--home",
        "lab",
        "--port",
        "8080",
        "https://example.com/docs",
    ]);
    let (target, port, home) = parse_args(&args).unwrap();
    match target {
        Target::Web(page) => assert_eq!(page.target(), "https://example.com/docs"),
        Target::Named(_) => panic!("expected web target"),
    }
    assert_eq!(port, 8080);
    assert_eq!(home, Some("lab"));

    for invalid in [
        &[][..],
        &["--port", "80"],
        &["db", "--port", "80", "--port", "81"],
        &["db", "--home", "a", "--home", "b"],
        &["db", "--port", "not-a-port"],
        &["db", "--home"],
        &["db", "--home", "-bad"],
        &["db", "--unknown"],
        &["db", "extra-target"],
        &["http://127.0.0.1:8080/"],
        &["bad/service"],
        &["tofu://service/bad space"],
    ] {
        assert!(
            parse_args(&s(invalid)).is_none(),
            "expected rejection for args {invalid:?}"
        );
    }

    assert_eq!(run(&s(&["-h"])), ExitCode::SUCCESS);
    assert_eq!(run(&s(&["--help"])), ExitCode::SUCCESS);
    assert_eq!(run(&s(&["--bogus"])), ExitCode::from(2));
}

#[test]
fn relay_sockets_tracks_legs_removes_timeout_and_closes_all_registered_sockets() {
    let (mut app_client, app_server) = tcp_pair();
    let (mut leg_client, leg_server) = tcp_pair();
    leg_server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let sockets = RelaySockets::new(&app_server).unwrap();
    {
        let tracked = sockets.track(Leg::Receive).unwrap();
        assert_eq!(
            tracked
                .remove_read_timeout()
                .expect_err("unregistered leg cannot clear timeout"),
            "The paired TCP relay closed."
        );
        tracked.register(&leg_server);
        tracked.remove_read_timeout().unwrap();
        assert_eq!(leg_server.read_timeout().unwrap(), None);
    }
    // Dropping TrackedSocket clears the leg slot without closing the relay.
    let tracked = sockets.track(Leg::Receive).unwrap();
    assert_eq!(
        tracked
            .remove_read_timeout()
            .expect_err("dropped leg slot must be empty"),
        "The paired TCP relay closed."
    );
    tracked.register(&leg_server);

    sockets.close();
    assert_eq!(
        sockets
            .track(Leg::Opening)
            .err()
            .expect("closed relay must refuse new legs"),
        "The paired TCP relay closed."
    );

    let mut buf = [0u8; 8];
    app_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    leg_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    assert_eq!(app_client.read(&mut buf).unwrap(), 0);
    assert_eq!(leg_client.read(&mut buf).unwrap(), 0);

    // Registering onto an already-closed relay shuts down the incoming socket immediately.
    let (mut late_client, late_server) = tcp_pair();
    tracked.register(&late_server);
    late_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    assert_eq!(late_client.read(&mut buf).unwrap(), 0);
}

#[test]
fn open_home_tunnel_classifies_http_statuses_and_validates_stream_ids() {
    let dl_id = "0123456789abcdef0123456789abcdef";
    let ul_id = "fedcba9876543210fedcba9876543210";
    let responses = vec![
        (
            "200 OK",
            json!({"download": dl_id, "upload": ul_id}).to_string(),
        ),
        (
            "200 OK",
            json!({"download": dl_id, "upload": dl_id}).to_string(),
        ),
        (
            "200 OK",
            json!({"download": "short", "upload": ul_id}).to_string(),
        ),
        ("401 Unauthorized", "{}".to_string()),
        ("403 Forbidden", "{}".to_string()),
        ("404 Not Found", "{}".to_string()),
        ("500 Internal Server Error", "{}".to_string()),
    ];
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let expected_count = responses.len();
    let (req_tx, req_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        for (status, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            let (line, headers) = read_http_head(&mut reader);
            let len: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut raw_body = vec![0u8; len];
            reader.read_exact(&mut raw_body).unwrap();
            req_tx.send((line, headers, raw_body)).unwrap();
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });

    let home = peer_page::PairedHome {
        base: format!("http://127.0.0.1:{port}"),
        secret: "tunnel-secret".into(),
        node_id: NodeId::parse("node-alpha").unwrap(),
    };
    let request = OpenRequest {
        node_id: NodeId::parse("node-alpha").unwrap(),
        service_id: ServiceId::parse("db").unwrap(),
    };
    let (_c, s_sock) = tcp_pair();
    let sockets = RelaySockets::new(&s_sock).unwrap();

    let ok = open_home_tunnel(&home, &request, &sockets).expect("valid 200 tunnel");
    assert_eq!(ok.download, dl_id);
    assert_eq!(ok.upload, ul_id);

    assert_eq!(
        open_home_tunnel(&home, &request, &sockets)
            .expect_err("identical stream ids must be rejected"),
        "The paired Home returned invalid stream IDs."
    );
    assert_eq!(
        open_home_tunnel(&home, &request, &sockets)
            .expect_err("non-32-hex stream ids must be rejected"),
        "The paired Home returned invalid stream IDs."
    );
    assert_eq!(
        open_home_tunnel(&home, &request, &sockets).expect_err("401 must fail"),
        "This node has no active pairing with the selected Home."
    );
    assert_eq!(
        open_home_tunnel(&home, &request, &sockets).expect_err("403 must fail"),
        "This node has no active pairing with the selected Home."
    );
    assert_eq!(
        open_home_tunnel(&home, &request, &sockets).expect_err("404 must fail"),
        "No authorized online node could open this TCP service."
    );
    assert_eq!(
        open_home_tunnel(&home, &request, &sockets).expect_err("500 must fail"),
        "The paired Home could not open the TCP service."
    );

    for _ in 0..expected_count {
        let (line, headers, raw_body) = req_rx.recv().unwrap();
        assert_eq!(line, format!("POST {OPEN_PATH} HTTP/1.1"));
        assert_eq!(
            headers.get("x-bridge-secret").map(String::as_str),
            Some("tunnel-secret")
        );
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        let decoded: OpenRequest = serde_json::from_slice(&raw_body).unwrap();
        assert_eq!(decoded.node_id.as_str(), "node-alpha");
        assert_eq!(decoded.service_id.as_str(), "db");
    }
    server.join().unwrap();

    let invalid_home = peer_page::PairedHome {
        base: "not-a-valid-url".into(),
        secret: "s".into(),
        node_id: NodeId::parse("node-alpha").unwrap(),
    };
    assert_eq!(
        open_home_tunnel(&invalid_home, &request, &sockets)
            .expect_err("invalid base URL must fail"),
        "The paired Home address is invalid."
    );

    // Bind-and-drop ephemeral port for guaranteed connection refusal.
    let closed_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let closed_home = peer_page::PairedHome {
        base: format!("http://127.0.0.1:{closed_port}"),
        secret: "s".into(),
        node_id: NodeId::parse("node-alpha").unwrap(),
    };
    assert_eq!(
        open_home_tunnel(&closed_home, &request, &sockets).expect_err("closed Home port must fail"),
        "The paired Home is unreachable."
    );
}

#[test]
fn relay_transfers_full_duplex_bytes_and_propagates_half_close_eof() {
    let dl_id = "11111111111111111111111111111111";
    let ul_id = "22222222222222222222222222222222";
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (first_upload_tx, first_upload_rx) = mpsc::channel();
    let (full_upload_tx, full_upload_rx) = mpsc::channel();

    let server = std::thread::spawn(move || {
        let mut workers = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let first_tx = first_upload_tx.clone();
            let full_tx = full_upload_tx.clone();
            workers.push(std::thread::spawn(move || {
                let mut reader = BufReader::new(&mut stream);
                let (line, headers) = read_http_head(&mut reader);
                assert_eq!(
                    headers.get("x-bridge-secret").map(String::as_str),
                    Some("duplex-secret")
                );
                if line == format!("GET {STREAM_PREFIX}{dl_id} HTTP/1.1") {
                    let reply = concat!(
                        "HTTP/1.1 200 OK\r\n",
                        "Transfer-Encoding: chunked\r\n",
                        "Connection: close\r\n\r\n",
                        "d\r\nserver-reply\n\r\n",
                        "0\r\n\r\n"
                    );
                    stream.write_all(reply.as_bytes()).unwrap();
                    stream.flush().unwrap();
                } else if line == format!("PUT {STREAM_PREFIX}{ul_id} HTTP/1.1") {
                    assert_eq!(
                        headers.get("transfer-encoding").map(String::as_str),
                        Some("chunked")
                    );
                    let mut notified = false;
                    let body = read_chunked_stream(&mut reader, |chunk| {
                        if !notified && !chunk.is_empty() {
                            notified = true;
                            first_tx.send(chunk.to_vec()).unwrap();
                        }
                    });
                    full_tx.send(body).unwrap();
                    stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .unwrap();
                    stream.flush().unwrap();
                } else {
                    panic!("unexpected fake Home request line: {line}");
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
    });

    let (mut app_client, app_server) = tcp_pair();
    let sockets = RelaySockets::new(&app_server).unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let streams = TunnelStreams {
        download: dl_id.into(),
        upload: ul_id.into(),
    };
    let relay_handle =
        std::thread::spawn(move || relay(&base, "duplex-secret", streams, app_server, &sockets));

    // Interactive upload flushes immediately before client write half-close.
    app_client.write_all(b"client-hello\n").unwrap();
    app_client.flush().unwrap();
    let first_chunk = first_upload_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("interactive upload chunk received before EOF");
    assert_eq!(first_chunk, b"client-hello\n");

    // Download finishes and propagates half-close EOF to the application reader.
    let mut downloaded = Vec::new();
    app_client.read_to_end(&mut downloaded).unwrap();
    assert_eq!(downloaded, b"server-reply\n");

    // Application write half remains open after download EOF and completes cleanly.
    app_client.write_all(b"after-download-eof").unwrap();
    app_client.shutdown(Shutdown::Write).unwrap();

    let uploaded = full_upload_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("full uploaded stream received");
    assert_eq!(uploaded, b"client-hello\nafter-download-eof");
    relay_handle
        .join()
        .expect("relay thread joined")
        .expect("full-duplex relay succeeded");
    server.join().unwrap();
}

#[test]
fn relay_isolates_concurrent_multi_streams() {
    let pairs: Vec<(String, String, Vec<u8>, Vec<u8>)> = (0..3u8)
        .map(|i| {
            (
                format!("{i:032x}"),
                format!("{:032x}", i + 0x10),
                format!("upload-stream-{i}").into_bytes(),
                format!("download-stream-{i}").into_bytes(),
            )
        })
        .collect();
    let dl_map: Arc<HashMap<String, Vec<u8>>> = Arc::new(
        pairs
            .iter()
            .map(|(dl, _, _, resp)| (format!("GET {STREAM_PREFIX}{dl} HTTP/1.1"), resp.clone()))
            .collect(),
    );
    let ul_map: Arc<HashMap<String, Vec<u8>>> = Arc::new(
        pairs
            .iter()
            .map(|(_, ul, req, _)| (format!("PUT {STREAM_PREFIX}{ul} HTTP/1.1"), req.clone()))
            .collect(),
    );

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let dl_server = dl_map.clone();
    let ul_server = ul_map.clone();
    let server = std::thread::spawn(move || {
        let mut handlers = Vec::new();
        for _ in 0..6 {
            let (mut stream, _) = listener.accept().unwrap();
            let dl = dl_server.clone();
            let ul = ul_server.clone();
            handlers.push(std::thread::spawn(move || {
                let mut reader = BufReader::new(&mut stream);
                let (line, _) = read_http_head(&mut reader);
                if let Some(payload) = dl.get(&line) {
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    stream.write_all(reply.as_bytes()).unwrap();
                    stream.write_all(payload).unwrap();
                    stream.flush().unwrap();
                } else if let Some(expected) = ul.get(&line) {
                    let got = read_chunked_stream(&mut reader, |_| {});
                    assert_eq!(&got, expected, "cross-talk on {line}");
                    stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .unwrap();
                    stream.flush().unwrap();
                } else {
                    panic!("unexpected request {line}");
                }
            }));
        }
        for h in handlers {
            h.join().unwrap();
        }
    });

    let base = format!("http://127.0.0.1:{port}");
    let mut clients = Vec::new();
    for (dl, ul, req, expected_resp) in pairs {
        let base = base.clone();
        clients.push(std::thread::spawn(move || {
            let (mut app_client, app_server) = tcp_pair();
            let sockets = RelaySockets::new(&app_server).unwrap();
            let streams = TunnelStreams {
                download: dl,
                upload: ul,
            };
            let relay_t = std::thread::spawn(move || {
                relay(&base, "multi-secret", streams, app_server, &sockets)
            });
            app_client.write_all(&req).unwrap();
            app_client.shutdown(Shutdown::Write).unwrap();
            let mut got = Vec::new();
            app_client.read_to_end(&mut got).unwrap();
            assert_eq!(got, expected_resp);
            relay_t.join().unwrap().unwrap();
        }));
    }
    for c in clients {
        c.join().unwrap();
    }
    server.join().unwrap();
}

#[test]
fn relay_revocation_via_sockets_close_unblocks_idle_streams() {
    let dl_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let ul_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));

    let server = std::thread::spawn(move || {
        let mut handlers = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let rx = release_rx.clone();
            handlers.push(std::thread::spawn(move || {
                let mut reader = BufReader::new(&mut stream);
                let (line, _) = read_http_head(&mut reader);
                if line == format!("GET {STREAM_PREFIX}{dl_id} HTTP/1.1") {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nopen\r\n",
                        )
                        .unwrap();
                    stream.flush().unwrap();
                    rx.lock()
                        .unwrap()
                        .recv()
                        .expect("test signals idle download shutdown");
                } else if line == format!("PUT {STREAM_PREFIX}{ul_id} HTTP/1.1") {
                    let mut sink = [0u8; 64];
                    // Drain until client closes/resets the upload leg.
                    while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
                } else {
                    panic!("unexpected request {line}");
                }
            }));
        }
        for h in handlers {
            h.join().unwrap();
        }
    });

    let (mut app_client, app_server) = tcp_pair();
    let sockets = Arc::new(RelaySockets::new(&app_server).unwrap());
    let relay_sockets = sockets.clone();
    let base = format!("http://127.0.0.1:{port}");
    let streams = TunnelStreams {
        download: dl_id.into(),
        upload: ul_id.into(),
    };
    let relay_t =
        std::thread::spawn(move || relay(&base, "revoke-sec", streams, app_server, &relay_sockets));

    // Wait deterministically for the idle download leg to be established.
    let mut first = [0u8; 4];
    app_client.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"open");

    let started = std::time::Instant::now();
    sockets.close();
    let relay_err = relay_t
        .join()
        .expect("relay thread joined")
        .expect_err("closing RelaySockets must abort idle relay");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "revocation took {:?}",
        started.elapsed()
    );
    assert!(
        relay_err.contains("paired Home")
            || relay_err.contains("paired TCP")
            || relay_err.contains("IncompleteRead")
            || relay_err.contains("reset")
            || relay_err.contains("Broken pipe"),
        "unexpected revocation error: {relay_err}"
    );
    let mut tail = [0u8; 16];
    app_client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let end = app_client.read(&mut tail);
    assert!(
        matches!(end, Ok(0) | Err(_)),
        "revoked client socket must hit EOF or error, got {end:?}"
    );
    release_tx.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn open_provider_refuses_malformed_and_unregistered_targets() {
    let valid_streams = json!({
        "download": "0123456789abcdef0123456789abcdef",
        "upload": "fedcba9876543210fedcba9876543210"
    });
    for params in [
        json!({}),
        json!({"target": "not-a-tcp-target", "streams": valid_streams}),
        json!({"target": "tcp-service:bad/id:tcp://127.0.0.1:5432", "streams": valid_streams}),
        json!({
            "target": "tcp-service:unregistered-svc-9f8e7d:tcp://127.0.0.1:5432",
            "streams": valid_streams
        }),
    ] {
        assert_eq!(
            open_provider("http://127.0.0.1:1", "sec", &params)
                .expect_err("malformed or unregistered target must be refused"),
            "The node does not offer this TCP endpoint."
        );
    }
}
