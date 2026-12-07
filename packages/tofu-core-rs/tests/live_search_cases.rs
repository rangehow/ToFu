//! Live depth cases for the evidence-first web research path.
//!
//! Ignored by default. Run with a built `tofu-mcp-host` and an explicit proxy:
//!
//! ```sh
//! TOFU_LIVE_SEARCH=1 \
//! TOFU_MCP_HOST_BIN=/path/to/tofu-mcp-host \
//! HTTPS_PROXY=http://proxy:port \
//! cargo test --test live_search_cases -- --nocapture
//! ```
//!
//! The test writes full tool receipts under the system temp directory and
//! prints one summary line per case. It does not call a model, so the facts are
//! measured against exact tool output rather than generated prose.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::json;
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::tools::web::{tool_web_search, HomeResourceEndpoint, WebToolConfig};
use tofu_core_rs::engine::tools::McpHostClient;
use tofu_core_rs::engine::types::ToolRun;

struct Case {
    id: String,
    query: String,
    expect: Vec<String>,
}

/// Load the frozen case manifest. A different cohort is selected with
/// `TOFU_LIVE_MANIFEST`, so widening coverage never edits the harness.
fn cases() -> Vec<Case> {
    let manifest_path = std::env::var("TOFU_LIVE_MANIFEST")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../evaluations/search_quality/free-depth-cases.json")
        });
    let text = fs::read_to_string(&manifest_path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", manifest_path.display()));
    let manifest: serde_json::Value =
        serde_json::from_str(&text).expect("case manifest is valid JSON");
    manifest["cases"]
        .as_array()
        .expect("case manifest has a cases array")
        .iter()
        .map(|case| Case {
            id: case["id"].as_str().expect("case id").to_string(),
            query: case["query"].as_str().expect("case query").to_string(),
            expect: case["facts"]
                .as_array()
                .expect("case facts")
                .iter()
                .filter_map(|fact| fact.as_str().map(str::to_string))
                .collect(),
        })
        .collect()
}

#[test]
fn live_search_depth_cases() {
    if std::env::var("TOFU_LIVE_SEARCH").ok().as_deref() != Some("1") {
        eprintln!("skip: set TOFU_LIVE_SEARCH=1 and TOFU_MCP_HOST_BIN");
        return;
    }
    let depth = std::env::var("TOFU_LIVE_DEPTH").unwrap_or_else(|_| "deep".to_string());
    let binary = PathBuf::from(
        std::env::var("TOFU_MCP_HOST_BIN").expect("TOFU_MCP_HOST_BIN must name tofu-mcp-host"),
    );
    assert!(binary.is_file(), "missing host binary {}", binary.display());
    let proxy = std::env::var("TOFU_LIVE_PROXY")
        .or_else(|_| std::env::var("HTTPS_PROXY"))
        .or_else(|_| std::env::var("https_proxy"))
        .ok()
        .filter(|value| value.starts_with("http://"));
    let root = std::env::temp_dir().join(format!("tofu-live-search-cases-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let filter = std::env::var("TOFU_LIVE_CASE").ok();
    let config_dir = root.join("config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("server_config.json"), "{}\n").unwrap();
    // One long-lived host shares engine health across cases, matching the
    // resident execution host rather than paying first-call latency every time.
    let client = McpHostClient::with_native_network(binary.clone(), 7, config_dir);
    let repeat = std::env::var("TOFU_LIVE_REPEAT").ok().as_deref() == Some("1");
    let mut summary = String::new();
    let mut records = String::new();
    for case in cases()
        .into_iter()
        .filter(|case| filter.as_deref().is_none_or(|id| id == case.id.as_str()))
    {
        let case_root = root.join(&case.id);
        let archive_root = case_root.join("archive");
        fs::create_dir_all(&case_root).unwrap();
        for pass in 0..if repeat { 2 } else { 1 } {
            let label = if pass == 0 {
                case.id.clone()
            } else {
                format!("{}-repeat", case.id)
            };
            let pass_root = if pass == 0 {
                case_root.clone()
            } else {
                root.join(&label)
            };
            fs::create_dir_all(&pass_root).unwrap();
            let config = WebToolConfig {
                search_enabled: true,
                home_resources: Some(HomeResourceEndpoint {
                    data_dir: archive_root.clone(),
                    owner: 7,
                }),
                timeout: Duration::from_secs(25),
                max_output_chars: 18_000,
                proxy_url: proxy.clone(),
                ..WebToolConfig::default()
            };
            let started = Instant::now();
            let run = tool_web_search(
                &config,
                None,
                Some((client.as_ref(), 7)),
                &json!({
                    "query": &case.query,
                    "depth": depth,
                    "max_chars": 18000,
                }),
                &CancelToken::new(),
            );
            let elapsed_ms = started.elapsed().as_millis();
            let (output, is_error) = match run {
                ToolRun::Finished { output, is_error } => (output, is_error),
                other => (format!("{other:?}"), true),
            };
            let lower = output.to_lowercase();
            let matched = case
                .expect
                .iter()
                .filter(|term| lower.contains(&term.to_lowercase()))
                .count();
            let coverage = output
                .lines()
                .find(|line| line.starts_with("Coverage:"))
                .unwrap_or("Coverage: <missing>")
                .to_string();
            let sources = output
                .lines()
                .filter(|line| line.starts_with("URL: "))
                .count();
            let official = output.matches("Source: official").count();
            let archived = output.matches("Source: Internet Archive").count();
            let cached = output.matches("Source: cache").count();
            fs::write(pass_root.join("receipt.md"), &output).unwrap();
            records.push_str(
                &serde_json::to_string(&json!({
                    "case_id": &label,
                    "elapsed_ms": elapsed_ms,
                    "output": &output,
                    "error": is_error,
                    "provider": "tofu-free",
                    "cost_usd": 0,
                }))
                .unwrap(),
            );
            records.push('\n');
            let line = format!(
                "CASE {} error={} elapsed_ms={} chars={} sources={} official={} archived={} cached={} expected={}/{} {}\n",
                label,
                is_error,
                elapsed_ms,
                output.chars().count(),
                sources,
                official,
                archived,
                cached,
                matched,
                case.expect.len(),
                coverage
            );
            eprint!("{line}");
            summary.push_str(&line);
        }
    }
    client.close();
    fs::write(root.join("summary.txt"), summary).unwrap();
    fs::write(root.join("results.jsonl"), records).unwrap();
    eprintln!("receipts: {}", root.display());
}
