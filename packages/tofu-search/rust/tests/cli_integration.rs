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
