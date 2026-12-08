//! A declared webpage is probed and read via the node's configured HTTP route.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;
use tofu_resource_fabric::network::public_page::{FEATURE, SITE_FEATURE};

#[test]
fn the_node_reads_only_its_declared_page_and_site_on_its_configured_route() {
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("node.json");
    let target = "http://pages.example/article";
    let site_root = "http://docs.example/";
    let site_target = "public-site:http://docs.example/";
    let site_page = "http://docs.example/chapter/intro";
    let config = json!({
        "resource_fabric": {
            "exported_services": [{
                "service_id": "article", "target": target, "protocol": "http",
                "bridge_kind": "service_relay"
            }, {
                "service_id": "docs-site", "target": site_target, "protocol": "http",
                "bridge_kind": "service_relay"
            }]
        }
    });
    std::fs::write(&config_path, config.to_string()).unwrap();
    std::env::set_var("TOFU_DESKTOP_CONFIG", config_path);
    std::env::set_var("http_proxy", proxy_url);
    std::env::set_var("no_proxy", "localhost");

    let read = |scope: &str, url: &str, method: &str| {
        tofu_node::commands::dispatch(
            "egress_http",
            &json!({"target": scope, "url": url, "method": method}),
        )
    };
    for denied in [
        read(FEATURE, target, "POST"),
        read(FEATURE, "http://pages.example/other", "GET"),
        read(FEATURE, site_page, "GET"),
        read(SITE_FEATURE, target, "GET"),
        read(SITE_FEATURE, "http://sub.docs.example/chapter/intro", "GET"),
        read(
            SITE_FEATURE,
            "http://docs.example:8081/chapter/intro",
            "GET",
        ),
        read(
            SITE_FEATURE,
            "http://docs.example/chapter/intro?query=private",
            "GET",
        ),
    ] {
        assert!(denied["error"].is_string());
    }

    let server = thread::spawn(move || {
        for (method, url, body) in [
            ("HEAD", target, ""),
            ("HEAD", site_root, ""),
            ("GET", target, "from node"),
            ("GET", site_page, "from node"),
        ] {
            let (mut socket, _) = proxy.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            assert_eq!(request, format!("{method} {url} HTTP/1.1\r\n"));
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                assert!(!header.is_empty());
                if header == "\r\n" {
                    break;
                }
                let header = header.to_ascii_lowercase();
                assert!(!header.starts_with("authorization:") && !header.starts_with("cookie:"));
            }
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            )
            .unwrap();
        }
    });

    let observations = tofu_node::inventory::network::collect_observations(
        config.as_object().unwrap(),
        "node-a",
        1.0,
        1,
    );
    assert_eq!(observations.len(), 2);
    for (observation, expected) in observations.iter().zip([target, site_target]) {
        assert_eq!(observation["target"], expected);
        assert_eq!(observation["state"], "reachable", "{observations:?}");
    }
    for (scope, url) in [(FEATURE, target), (SITE_FEATURE, site_page)] {
        let result = read(scope, url, "GET");
        assert_eq!(result["status"], 200, "{result}");
        assert_eq!(result["body_b64"], "ZnJvbSBub2Rl");
    }
    server.join().unwrap();
    // The approved route was reachable for the probe. Its proxy has since
    // closed, so the request can be placed on another approved node.
    for (scope, url) in [(FEATURE, target), (SITE_FEATURE, site_page)] {
        assert_eq!(
            read(scope, url, "GET"),
            json!({"failure":"connection_unavailable"}),
        );
    }
}

#[test]
fn share_and_unshare_page_commands_update_only_the_exact_declaration() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("node.json");
    let run = |action: &str| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_tofu-node"))
            .args([
                "config",
                action,
                "HTTPS://Pages.Example:443/article",
                "--json",
            ])
            .env("TOFU_DESKTOP_CONFIG", &config_path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };

    assert_eq!(run("share-page")["url"], "https://pages.example/article");
    assert_eq!(run("share-page")["changed"], false);
    assert_eq!(run("share-site")["url"], "https://pages.example/");
    assert_eq!(run("share-site")["changed"], false);
    assert_eq!(run("unshare-site")["changed"], true);
    assert_eq!(run("unshare-site")["changed"], false);
    let saved: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        saved["resource_fabric"]["exported_services"][0]["protocol"],
        "https"
    );
    assert_eq!(run("unshare-page")["changed"], true);
    assert_eq!(run("unshare-page")["changed"], false);
    let saved: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(saved["resource_fabric"]["exported_services"], json!([]));
}

#[test]
fn node_fetch_borrows_only_after_its_ordinary_connection_fails() {
    use std::io::Read;
    use std::process::Command;
    use tofu_resource_fabric::network::public_page::{
        PublicPageHead, MAX_REPLY_BYTES, PEER_PAGE_PATH, STREAM_MEDIA_TYPE,
    };

    let home = TcpListener::bind("127.0.0.1:0").unwrap();
    let home_url = format!("http://{}", home.local_addr().unwrap());
    let unavailable_proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let unavailable = format!("http://{}", unavailable_proxy.local_addr().unwrap());
    drop(unavailable_proxy);
    let denied_proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let denied = format!("http://{}", denied_proxy.local_addr().unwrap());
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("node.json");
    std::fs::write(&config, json!({
        "agent_id": "reader-node",
        "attachments": [{
            "id":"fixture-home","label":"Fixture","url":home_url,"state":"active","secret":"fixture-secret"
        }]
    }).to_string()).unwrap();
    let url = "http://pages.example/article";
    let run = |proxy: &str, as_json: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tofu-node"));
        command.args(["fetch", url]);
        if as_json {
            command.arg("--json");
        }
        command
            .env("TOFU_DESKTOP_CONFIG", &config)
            .env("http_proxy", proxy)
            .env("no_proxy", "127.0.0.1")
            .output()
            .unwrap()
    };

    let payload = (0..MAX_REPLY_BYTES * 2)
        .map(|offset| (offset % 251) as u8)
        .collect::<Vec<_>>();
    let fixture_payload = payload.clone();
    let provider = thread::spawn(move || {
        for (wants_stream, complete, legacy) in [
            (false, true, true),
            (true, true, false),
            (true, false, false),
            (true, false, true),
        ] {
            let (mut socket, _) = home.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, format!("POST {PEER_PAGE_PATH} HTTP/1.1\r\n"));
            let mut length = None;
            let mut authorized = false;
            let mut negotiated = false;
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                if name.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
                if name.eq_ignore_ascii_case("accept") {
                    negotiated = value.trim() == STREAM_MEDIA_TYPE;
                }
                if name.eq_ignore_ascii_case("x-bridge-secret") {
                    authorized = value.trim() == "fixture-secret";
                }
            }
            assert!(authorized);
            assert_eq!(negotiated, wants_stream);
            let mut request = vec![0; length.unwrap()];
            reader.read_exact(&mut request).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&request).unwrap(),
                json!({"node_id":"reader-node","url":url}),
            );
            if legacy {
                let reply = json!({
                    "status":200, "content_type":"text/plain", "location":null,
                    "body_b64":"c2hhcmVk", "truncated":!complete
                })
                .to_string();
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
                continue;
            }
            let head = PublicPageHead {
                status: 200,
                content_type: "application/octet-stream".into(),
                location: None,
                content_length: Some(fixture_payload.len() as u64),
            };
            let prefix = head.encode().unwrap();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: {STREAM_MEDIA_TYPE}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n", prefix.len() + fixture_payload.len()).unwrap();
            socket.write_all(&prefix).unwrap();
            socket.write_all(&fixture_payload).unwrap();
            socket.write_all(b"\r\n").unwrap();
            if complete {
                socket.write_all(b"0\r\n\r\n").unwrap();
            }
        }
    });

    let shared = run(&unavailable, true);
    assert!(shared.status.success(), "{shared:?}");
    let response: Value = serde_json::from_slice(&shared.stdout).unwrap();
    assert_eq!(response["route"], "shared");
    assert_eq!(response["response"]["body_b64"], "c2hhcmVk");
    let downloaded = run(&unavailable, false);
    assert!(
        downloaded.status.success(),
        "{}",
        String::from_utf8_lossy(&downloaded.stderr)
    );
    assert_eq!(downloaded.stdout, payload);
    let interrupted = run(&unavailable, false);
    assert_eq!(interrupted.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&interrupted.stderr).contains("did not finish"));
    let legacy = run(&unavailable, false);
    assert_eq!(legacy.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&legacy.stderr).contains("truncated"));
    provider.join().unwrap();

    let proxy = thread::spawn(move || {
        let (mut socket, _) = denied_proxy.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            assert!(!line.to_ascii_lowercase().starts_with("x-bridge-secret:"));
        }
        socket
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let forbidden = run(&denied, true);
    assert_eq!(forbidden.status.code(), Some(1));
    let response: Value = serde_json::from_slice(&forbidden.stdout).unwrap();
    assert_eq!(response["route"], "direct");
    assert_eq!(response["response"]["status"], 403);
    proxy.join().unwrap();
}
