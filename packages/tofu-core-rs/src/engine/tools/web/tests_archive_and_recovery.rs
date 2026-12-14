use std::io::{Read, Write};
use std::time::Duration;

use serde_json::json;

use crate::engine::cancel::CancelToken;
use crate::engine::tools::browser::BrowserPageReader;
use crate::engine::types::ToolRun;

use super::fetch_tool::*;
use super::http_fetch::*;
use super::http_wire::*;
use super::search_tool::*;
use super::*;

pub(super) fn response(content_type: &str, body: &[u8]) -> HttpResponse {
    HttpResponse {
        final_url: "https://example.test/original".into(),
        status: 200,
        content_type: content_type.into(),
        body: body.to_vec(),
        truncated: false,
        etag: String::new(),
        last_modified: String::new(),
    }
}

#[test]
fn public_reader_reloads_fetch_quality_without_changing_other_http_clients() {
    let directory = archive_root("quality-reload");
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("server_config.json");
    std::fs::write(&path, r#"{"search":{"fetch_skip_domains":["127.0.0.1"]}}"#).unwrap();
    let config = WebToolConfig {
        fetch_quality_settings: Some(path.clone()),
        allow_private_ips: true,
        ..WebToolConfig::default()
    };
    let (address, server) = spawn_search_fixture(
        |_, _| ("text/plain".into(), "Verified local page".into()),
        2,
    );
    let cancel = CancelToken::new();
    let arguments = json!({"url":address});
    assert!(matches!(
        tool_web_fetch(&config, &arguments, &cancel, false),
        ToolRun::RefusedBeforeEntry { reason } if reason.contains("fetch_skip")
    ));
    let api = http_fetch(&config, "GET", &address, &[], None, false, &cancel).unwrap();
    assert_eq!(api.body, b"Verified local page");
    std::fs::write(path, "{}").unwrap();
    assert!(matches!(
        tool_web_fetch(&config, &arguments, &cancel, false),
        ToolRun::Finished { output, is_error: false } if output.contains("Verified local page")
    ));
    server.join().unwrap();
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn public_reader_checks_fetch_quality_before_following_a_redirect() {
    let directory = archive_root("quality-redirect");
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("server_config.json");
    std::fs::write(&path, r#"{"search":{"fetch_skip_domains":["localhost"]}}"#).unwrap();
    let config = WebToolConfig {
        fetch_quality_settings: Some(path),
        allow_private_ips: true,
        ..WebToolConfig::default()
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (target, thread) = spawn_search_fixture(
        |_, _| ("text/plain".into(), "Redirect landed unexpectedly".into()),
        1,
    );
    // Keep the unused redirected server entirely local. Its test-only
    // shutdown request below also makes an unexpected fetch observable.
    let redirected = target.replace("127.0.0.1", "localhost");
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = socket.read(&mut request).unwrap();
        write!(socket, "HTTP/1.1 302 Found\r\nLocation: {redirected}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let cancel = CancelToken::new();
    let run = tool_web_fetch(
        &config,
        &json!({"url":format!("http://{address}")}),
        &cancel,
        false,
    );
    server.join().unwrap();
    assert!(matches!(
        run, ToolRun::Finished { output, is_error: true }
            if output.contains("fetch_skip") && !output.contains("Redirect landed unexpectedly")
    ));
    http_fetch(&config, "GET", &target, &[], None, false, &cancel).unwrap();
    thread.join().unwrap();
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn binary_pdf_bytes_are_not_presented_as_original_text() {
    let result = project_web_response(
        response("application/pdf", b"%PDF-1.7\nunreadable-stream"),
        Some("translation results"),
        20_000,
        &CancelToken::new(),
        false,
        &[],
    );
    assert!(
        matches!(result, ToolRun::Finished { is_error: true, output }
        if output.contains("No text was extracted") && !output.contains("unreadable-stream"))
    );
}

pub(super) fn spawn_search_fixture(
    handle: impl Fn(&str, &str) -> (String, String) + Send + Sync + 'static,
    requests: usize,
) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let server = address.clone();
    let thread = std::thread::spawn(move || {
        for _ in 0..requests {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]);
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (content_type, body) = handle(path, &server);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (address, thread)
}

pub(super) fn spawn_status_fixture(
    handle: impl Fn(&str, &str, &str) -> (u16, String, String) + Send + Sync + 'static,
    requests: usize,
) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let server = address.clone();
    let thread = std::thread::spawn(move || {
        for _ in 0..requests {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 8192];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]);
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, content_type, body) = handle(path, &server, &request);
            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (address, thread)
}

pub(super) fn archive_config(base: &str, root: &std::path::Path) -> WebToolConfig {
    WebToolConfig {
        search_endpoint: Some(format!("{base}/search")),
        allow_private_ips: true,
        timeout: Duration::from_secs(5),
        home_resources: Some(HomeResourceEndpoint {
            data_dir: root.to_path_buf(),
            owner: 7,
        }),
        wayback_endpoint: String::new(),
        ..WebToolConfig::default()
    }
}

pub(super) fn archive_root(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "tofu-search-evidence-{}-{name}-{nanos}",
        std::process::id()
    ))
}

#[test]
fn cached_page_is_revalidated_and_reused() {
    let (base, server) = spawn_status_fixture(
        |path, base, request| {
            if path.starts_with("/search") {
                (
                    200,
                    "application/json".into(),
                    format!(
                        "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                    ),
                )
            } else if request
                .to_ascii_lowercase()
                .contains("if-none-match: \"v1\"")
            {
                (304, "text/plain".into(), String::new())
            } else {
                (
                    200,
                    "text/html".into(),
                    "<html><body><article><h1>Official fact</h1><p>The controlling value is 42 units.</p></article></body></html>".into(),
                )
            }
        },
        4,
    );
    let root = archive_root("revalidate");
    let config = archive_config(&base, &root);
    let first = tool_web_search(
        &config,
        None,
        &json!({
            "query": "controlling value",
            "max_chars": 8000,
        }),
        &CancelToken::new(),
    );
    let second = tool_web_search(
        &config,
        None,
        &json!({
            // A new facet keeps the exact archive preflight from answering,
            // so this exercises the page revalidation path.
            "query": "controlling value documented",
            "max_chars": 8000,
        }),
        &CancelToken::new(),
    );
    server.join().unwrap();
    let ToolRun::Finished {
        output: first,
        is_error: false,
    } = first
    else {
        panic!("{first:?}");
    };
    let ToolRun::Finished {
        output: second,
        is_error: false,
    } = second
    else {
        panic!("{second:?}");
    };
    assert!(first.contains("Source: search"), "{first}");
    assert!(second.contains("Source: cache"), "{second}");
    assert!(
        second.contains("The controlling value is 42 units."),
        "{second}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

pub(super) struct FixtureBrowser;

impl BrowserPageReader for FixtureBrowser {
    fn read_page(&self, _owner: u64, _url: &str, _cancel: &CancelToken) -> Result<String, String> {
        Ok("The controlling value is 42 units.".into())
    }
}

#[test]
fn wikidata_official_site_adds_primary_evidence() {
    let (base, server) = spawn_status_fixture(
        |path, base, _| {
            if path.starts_with("/search") {
                (200, "application/json".into(), "{\"results\":[]}".into())
            } else if path.starts_with("/wikidata") {
                (
                    200,
                    "application/json".into(),
                    "{\"search\":[{\"id\":\"Q42\",\"label\":\"FixtureDB\"}]}".into(),
                )
            } else if path.starts_with("/entity/Q42.json") {
                (
                    200,
                    "application/json".into(),
                    format!(
                        "{{\"entities\":{{\"Q42\":{{\"claims\":{{\"P856\":[{{\"rank\":\"normal\",\"mainsnak\":{{\"datavalue\":{{\"value\":\"{base}/official/\"}}}}}}]}}}}}}}}"
                    ),
                )
            } else if path == "/llms.txt" {
                (
                    200,
                    "text/plain".into(),
                    format!("# FixtureDB\n- [Repeatable Read documentation]({base}/docs/fact)\n"),
                )
            } else {
                (
                    200,
                    "text/html".into(),
                    "<html><body><article><h1>FixtureDB isolation</h1><p>Repeatable Read prevents phantom reads in FixtureDB.</p></article></body></html>".into(),
                )
            }
        },
        5,
    );
    let root = archive_root("wikidata");
    let config = WebToolConfig {
        search_endpoint: Some(format!("{base}/search")),
        allow_private_ips: true,
        timeout: Duration::from_secs(5),
        home_resources: Some(HomeResourceEndpoint {
            data_dir: root.clone(),
            owner: 7,
        }),
        wayback_endpoint: String::new(),
        wikidata_api: format!("{base}/wikidata"),
        wikidata_entity: format!("{base}/entity"),
        ..WebToolConfig::default()
    };
    let run = tool_web_search(
        &config,
        None,
        &json!({
            "query": "FixtureDB repeatable read phantom",
            "depth": "deep",
            "max_chars": 8000
        }),
        &CancelToken::new(),
    );
    server.join().unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = run
    else {
        panic!("{run:?}");
    };
    assert!(
        output.contains("Source: official site (Wikidata Q42)"),
        "{output}"
    );
    assert!(
        output.contains("Repeatable Read prevents phantom reads in FixtureDB."),
        "{output}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn eu_act_number_routes_to_the_official_eli_address() {
    let (base, server) = spawn_status_fixture(
        |path, _base, _| {
            if path.starts_with("/search") {
                (200, "application/json".into(), "{\"results\":[]}".into())
            } else {
                assert_eq!(path, "/eli/reg/2023/2854/oj/eng");
                (
                    200,
                    "text/html".into(),
                    "<html><body><article><h1>Regulation (EU) 2023/2854</h1><p>Article 50: it applies from 12 September 2025 and Article 3(1) from 12 September 2026.</p></article></body></html>".into(),
                )
            }
        },
        2,
    );
    let root = archive_root("eu-eli");
    let config = WebToolConfig {
        search_endpoint: Some(format!("{base}/search")),
        allow_private_ips: true,
        timeout: Duration::from_secs(5),
        home_resources: Some(HomeResourceEndpoint {
            data_dir: root.clone(),
            owner: 7,
        }),
        wayback_endpoint: String::new(),
        eurlex_eli_base: format!("{base}/eli"),
        ..WebToolConfig::default()
    };
    let run = tool_web_search(
        &config,
        None,
        &json!({
            "query": "Regulation (EU) 2023/2854 Article 50 application date 12 September 2025 2026",
            "depth": "deep",
            "max_chars": 8000
        }),
        &CancelToken::new(),
    );
    server.join().unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = run
    else {
        panic!("{run:?}");
    };
    assert!(output.contains("Source: official ELI"), "{output}");
    assert!(output.contains("12 September 2025"), "{output}");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn paired_browser_recovers_a_blocked_source() {
    let (base, server) = spawn_status_fixture(
        |path, base, _| {
            if path.starts_with("/search") {
                (
                    200,
                    "application/json".into(),
                    format!(
                        "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                    ),
                )
            } else {
                (403, "text/plain".into(), "blocked".into())
            }
        },
        2,
    );
    let root = archive_root("browser");
    let config = WebToolConfig {
        search_endpoint: Some(format!("{base}/search")),
        allow_private_ips: true,
        timeout: Duration::from_secs(5),
        home_resources: Some(HomeResourceEndpoint {
            data_dir: root.clone(),
            owner: 7,
        }),
        wayback_endpoint: String::new(),
        browser_reader: Some(std::sync::Arc::new(FixtureBrowser)),
        ..WebToolConfig::default()
    };
    let run = tool_web_search(
        &config,
        None,
        &json!({"query": "controlling value", "max_chars": 8000}),
        &CancelToken::new(),
    );
    server.join().unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = run
    else {
        panic!("{run:?}");
    };
    assert!(output.contains("Source: browser"), "{output}");
    assert!(
        output.contains("The controlling value is 42 units."),
        "{output}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn web_fetch_uses_paired_browser_on_blocked_response() {
    let (base, server) = spawn_status_fixture(
        |path, _base, _| {
            assert_eq!(path, "/doc");
            (403, "text/plain".into(), "blocked".into())
        },
        1,
    );
    let root = archive_root("web-fetch-browser");
    let config = WebToolConfig {
        allow_private_ips: true,
        timeout: Duration::from_secs(5),
        home_resources: Some(HomeResourceEndpoint {
            data_dir: root.clone(),
            owner: 7,
        }),
        wayback_endpoint: String::new(),
        browser_reader: Some(std::sync::Arc::new(FixtureBrowser)),
        ..WebToolConfig::default()
    };
    let fetch = tool_web_fetch(
        &config,
        &json!({"url": format!("{base}/doc"), "query": "controlling value"}),
        &CancelToken::new(),
        false,
    );
    server.join().unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = fetch
    else {
        panic!("{fetch:?}");
    };
    assert!(output.contains("Source: browser"), "{output}");
    assert!(
        output.contains("The controlling value is 42 units."),
        "{output}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn wayback_snapshot_recovers_a_blocked_source() {
    let (base, server) = spawn_status_fixture(
        |path, base, _| {
            if path.starts_with("/search") {
                (
                    200,
                    "application/json".into(),
                    format!(
                        "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                    ),
                )
            } else if path.starts_with("/cdx") {
                (
                    200,
                    "application/json".into(),
                    format!(
                        "[[\"urlkey\",\"timestamp\",\"original\",\"mimetype\",\"statuscode\"],[\"k\",\"20250101000000\",\"{base}/doc\",\"text/html\",\"200\"]]"
                    ),
                )
            } else if path == "/doc" {
                (403, "text/plain".into(), "blocked".into())
            } else {
                (
                    200,
                    "text/html".into(),
                    "<html><body><article><h1>Archived official fact</h1><p>The controlling value is 42 units.</p></article></body></html>".into(),
                )
            }
        },
        4,
    );
    let config = WebToolConfig {
        search_endpoint: Some(format!("{base}/search")),
        allow_private_ips: true,
        timeout: Duration::from_secs(5),
        wayback_endpoint: String::new(),
        wayback_cdx_endpoint: format!("{base}/cdx"),
        wayback_web_base: format!("{base}/web"),
        ..WebToolConfig::default()
    };
    let run = tool_web_search(
        &config,
        None,
        &json!({"query": "controlling value", "max_chars": 8000}),
        &CancelToken::new(),
    );
    server.join().unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = run
    else {
        panic!("{run:?}");
    };
    assert!(output.contains("Source: Internet Archive"), "{output}");
    assert!(output.contains("Archived: 20250101000000"), "{output}");
    assert!(
        output.contains("The controlling value is 42 units."),
        "{output}"
    );
}

#[test]
fn web_fetch_uses_the_revalidated_archive() {
    let (base, server) = spawn_status_fixture(
        |path, base, request| {
            if path.starts_with("/search") {
                (
                    200,
                    "application/json".into(),
                    format!(
                        "{{\"results\":[{{\"title\":\"Official fact\",\"url\":\"{base}/doc\",\"snippet\":\"The controlling value is 42 units.\"}}]}}"
                    ),
                )
            } else if request
                .to_ascii_lowercase()
                .contains("if-none-match: \"v1\"")
            {
                (304, "text/plain".into(), String::new())
            } else {
                (
                    200,
                    "text/html".into(),
                    "<html><body><article><h1>Official fact</h1><p>The controlling value is 42 units.</p></article></body></html>".into(),
                )
            }
        },
        3,
    );
    let root = archive_root("web-fetch-cache");
    let config = archive_config(&base, &root);
    let search = tool_web_search(
        &config,
        None,
        &json!({"query": "controlling value", "max_chars": 8000}),
        &CancelToken::new(),
    );
    assert!(
        matches!(
            search,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "{search:?}"
    );
    let fetch = tool_web_fetch(
        &config,
        &json!({"url": format!("{base}/doc"), "query": "controlling value"}),
        &CancelToken::new(),
        false,
    );
    server.join().unwrap();
    let ToolRun::Finished {
        output,
        is_error: false,
    } = fetch
    else {
        panic!("{fetch:?}");
    };
    assert!(output.contains("Status: cached"), "{output}");
    assert!(
        output.contains("The controlling value is 42 units."),
        "{output}"
    );
    std::fs::remove_dir_all(root).unwrap();
}
