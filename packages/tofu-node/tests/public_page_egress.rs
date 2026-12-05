//! A declared webpage is probed and read via the node's configured HTTP route.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;
use tofu_resource_fabric::network::public_page::FEATURE;

#[test]
fn the_node_reads_only_its_declared_page_on_its_configured_route() {
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("node.json");
    let target = "http://pages.example/article";
    let config = json!({
        "resource_fabric": {
            "exported_services": [{
                "service_id": "article", "target": target, "protocol": "http",
                "bridge_kind": "service_relay"
            }]
        }
    });
    std::fs::write(&config_path, config.to_string()).unwrap();
    std::env::set_var("TOFU_DESKTOP_CONFIG", config_path);
    std::env::set_var("http_proxy", proxy_url);
    std::env::set_var("no_proxy", "localhost");

    let read = |url: &str, method: &str| {
        tofu_node::commands::dispatch(
            "egress_http",
            &json!({"target": FEATURE, "url": url, "method": method}),
        )
    };
    for denied in [
        read(target, "POST"),
        read("http://pages.example/other", "GET"),
        read("http://pages.example/article?query=private", "GET"),
    ] {
        assert!(denied["error"].is_string());
    }

    let server = thread::spawn(move || {
        for (method, body) in [("HEAD", ""), ("GET", "from node")] {
            let (mut socket, _) = proxy.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            assert_eq!(request, format!("{method} {target} HTTP/1.1\r\n"));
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
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0]["target"], target);
    assert_eq!(observations[0]["state"], "reachable", "{observations:?}");
    let result: Value = read(target, "GET");
    assert_eq!(result["status"], 200, "{result}");
    assert_eq!(result["body_b64"], "ZnJvbSBub2Rl");
    server.join().unwrap();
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
