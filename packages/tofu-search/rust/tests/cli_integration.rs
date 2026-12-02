//! Integration tests for the standalone pure-Rust `tofu-search-cli` binary.

use std::io::Write;
use std::process::{Command, Stdio};

use tofu_search_native::json_lite;

fn cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tofu-search-cli")
}

fn run_cli(args: &[&str], stdin_data: &str) -> (i32, String, String) {
    let mut child = Command::new(cli_bin())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tofu-search-cli");
    if let Some(mut sin) = child.stdin.take() {
        sin.write_all(stdin_data.as_bytes()).expect("write stdin");
    }
    let out = child.wait_with_output().expect("wait cli");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn cli_help_and_version_work() {
    let (code, stdout, _) = run_cli(&["--help"], "");
    assert_eq!(code, 0);
    assert!(stdout.contains("tofu-search-cli"));
    assert!(stdout.contains("query-plan"));
    assert!(stdout.contains("jsonl"));

    let (vcode, vout, _) = run_cli(&["--version"], "");
    assert_eq!(vcode, 0);
    assert!(vout.starts_with("tofu-search-cli "));
}

#[test]
fn cli_single_shot_query_plan_and_fuse_rank() {
    let (code, stdout, stderr) = run_cli(
        &["query-plan"],
        r#"{"query":"site:docs.rs rust tokio","language":"en"}"#,
    );
    assert_eq!(code, 0, "stderr={stderr}");
    let val = json_lite::parse(stdout.trim()).unwrap();
    assert_eq!(val.get_str("subject"), Some("rust tokio"));
    assert_eq!(val.get_bool("has_web_operators"), Some(true));
    assert_eq!(val.get_array("site_scopes").unwrap().len(), 1);

    let fuse_in = r#"{
        "action": "fuse_and_rank",
        "query": "rust tokio tutorial",
        "max_results": 3,
        "batches": [
            {"engine": "Bing", "rows": [
                {"title": "Tokio Guide", "snippet": "Rust tokio async runtime tutorial", "url": "https://tokio.rs/tutorial?utm_source=bing", "source": "Bing"},
                {"title": "Pasta Recipe", "snippet": "Boil water", "url": "https://food.example/pasta", "source": "Bing"}
            ]},
            {"engine": "Brave", "rows": [
                {"title": "Tokio Guide", "snippet": "Rust tokio async runtime tutorial", "url": "https://tokio.rs/tutorial", "source": "Brave"}
            ]}
        ]
    }"#;
    let (fcode, fout, ferr) = run_cli(&["fuse-rank"], fuse_in);
    assert_eq!(fcode, 0, "stderr={ferr}");
    let fval = json_lite::parse(fout.trim()).unwrap();
    let results = fval.get_array("results").unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].get_i64("engine_count"), Some(2));
    assert_eq!(fval.get_array("unverified").unwrap().len(), 1);
}

#[test]
fn cli_jsonl_streaming_handles_multiple_ops_and_errors() {
    let lines = [
        r#"{"id":1,"op":"parse-provider","payload":{"provider":"decode_bing_url","url":"https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9vaw"}}"#,
        r#"{"id":2,"op":"parse-vertical","payload":{"kind":"npm","identifier":"express","body":"{\"name\":\"express\",\"dist-tags\":{\"latest\":\"5.0.0\"},\"repository\":{\"url\":\"git+https://github.com/expressjs/express.git\"}}"}}"#,
        r#"{"id":3,"op":"extract-html","payload":{"action":"html_fragment_to_text","html":"<p>Hello &amp; <code>rust</code></p>"}}"#,
        r#"{"id":4,"op":"nonexistent","payload":{}}"#,
    ]
    .join("\n")
        + "\n";
    let (code, stdout, stderr) = run_cli(&["jsonl"], &lines);
    assert_eq!(code, 0, "stderr={stderr}");
    let out_lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(out_lines.len(), 4);

    let r1 = json_lite::parse(out_lines[0]).unwrap();
    assert_eq!(r1.get_bool("ok"), Some(true));
    assert_eq!(r1.get_str("result"), Some("https://example.com/ok"));

    let r2 = json_lite::parse(out_lines[1]).unwrap();
    assert_eq!(r2.get_bool("ok"), Some(true));
    assert!(r2
        .get("result")
        .unwrap()
        .get_str("content")
        .unwrap()
        .contains("https://github.com/expressjs/express"));

    let r3 = json_lite::parse(out_lines[2]).unwrap();
    assert_eq!(r3.get_bool("ok"), Some(true));
    assert_eq!(r3.get_str("result"), Some("Hello & `rust`"));

    let r4 = json_lite::parse(out_lines[3]).unwrap();
    assert_eq!(r4.get_bool("ok"), Some(false));
    assert!(r4.get_str("error").unwrap().contains("unknown operation"));
}

#[test]
fn cli_safety_extract_and_mcp_subcommands_work() {
    // 1. safety op (blocklist + SSRF + bot detection)
    let (scode, sout, serr) = run_cli(
        &["safety"],
        r#"{"action":"blocked_url","url":"https://sub.example.com/private/x","entries":["example.com/private/*"]}"#,
    );
    assert_eq!(scode, 0, "stderr={serr}");
    assert_eq!(
        json_lite::parse(sout.trim()).unwrap().as_str(),
        Some("example.com/private/*")
    );

    let (ipcode, ipout, iperr) = run_cli(
        &["safety"],
        r#"{"action":"ip_is_blocked","ip":"169.254.169.254"}"#,
    );
    assert_eq!(ipcode, 0, "stderr={iperr}");
    assert_eq!(
        json_lite::parse(ipout.trim()).unwrap().as_bool(),
        Some(true)
    );

    // 2. extract op (pure-Rust readability + publish date + quality)
    let extract_payload = r#"{"action":"extract_readable","url":"https://docs.example.test/rust","html":"<html><head><title>Rust Guide</title><meta property=\"article:published_time\" content=\"2025-04-10\"></head><body><nav>Menu</nav><main><h1>Rust Async</h1><p>Pure Rust extraction removes nav boilerplate and preserves structured markdown content.</p></main></body></html>"}"#;
    let (ecode, eout, eerr) = run_cli(&["extract"], extract_payload);
    assert_eq!(ecode, 0, "stderr={eerr}");
    let eval = json_lite::parse(eout.trim()).unwrap();
    assert!(eval.get_str("text").unwrap().contains("# Rust Async"));
    assert_eq!(
        eval.get("metadata").unwrap().get_str("publish_date"),
        Some("2025-04-10")
    );

    // 3. mcp subcommand (initialize + tools/list + resources/read + SSRF-blocked web_fetch)
    let mcp_in = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"web_fetch","arguments":{"url":"http://127.0.0.1:1/secret"}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"health://status"}}"#,
    ]
    .join("\n")
        + "\n";
    let (mcode, mout, merr) = run_cli(&["mcp"], &mcp_in);
    assert_eq!(mcode, 0, "stderr={merr}");
    let mlines: Vec<&str> = mout.lines().collect();
    assert_eq!(mlines.len(), 4, "stdout={mout}");
    let init = json_lite::parse(mlines[0]).unwrap();
    assert_eq!(
        init.get("result")
            .unwrap()
            .get("serverInfo")
            .unwrap()
            .get_str("name"),
        Some("tofu-search")
    );
    let fetch_resp = json_lite::parse(mlines[2]).unwrap();
    let fetch_text = fetch_resp
        .get("result")
        .unwrap()
        .get_array("content")
        .unwrap()[0]
        .get_str("text")
        .unwrap();
    assert!(
        fetch_text.contains("SSRF") || fetch_text.contains("Could not read"),
        "unexpected fetch_text={fetch_text}"
    );
}

#[test]
fn cli_async_fetch_and_search_against_local_mock_http() {
    use std::io::Read;
    use std::net::TcpListener;
    use std::thread;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        // Serve 2 requests (1 fetch + 1 searxng search)
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let resp = if req.contains("/page") {
                let body = "<html><head><title>Local Page</title></head><body><main><h1>Local Title</h1><p>This is a full-text HTML body served by a local test socket for async Rust fetch verification.</p></main></body></html>";
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                let body = r#"{"results":[{"title":"Rust Tokio","content":"Async runtime in Rust","url":"https://tokio.rs/","engines":["bing"]}]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let fetch_in =
        format!(r#"{{"url":"http://127.0.0.1:{port}/page","block_private_addresses":false}}"#);
    let (fcode, fout, ferr) = run_cli(&["fetch"], &fetch_in);
    assert_eq!(fcode, 0, "stderr={ferr}");
    let fval = json_lite::parse(fout.trim()).unwrap();
    assert_eq!(fval.get_bool("ok"), Some(true));
    assert_eq!(fval.get_str("title"), Some("Local Page"));
    assert!(fval
        .get_str("content")
        .unwrap()
        .contains("async Rust fetch verification"));

    let search_in = format!(
        r#"{{"query":"rust tokio","max_results":3,"fetch_pages":false,"engines":["SearXNG"],"searxng_url":"http://127.0.0.1:{port}","block_private_addresses":false}}"#
    );
    let (scode, sout, serr) = run_cli(&["search"], &search_in);
    assert_eq!(scode, 0, "stderr={serr}");
    let sval = json_lite::parse(sout.trim()).unwrap();
    assert_eq!(sval.get_array("results").unwrap().len(), 1);
    assert!(sval
        .get_str("formatted")
        .unwrap()
        .contains("[1] Rust Tokio"));

    let _ = handle.join();
}
