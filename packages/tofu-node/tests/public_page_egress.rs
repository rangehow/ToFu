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
