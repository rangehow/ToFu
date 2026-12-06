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
    id: &'static str,
    query: &'static str,
    expect: &'static [&'static str],
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            id: "wcag-target",
            query: "WCAG 2.2 Success Criterion 2.5.8 target size minimum spacing exception",
            expect: &["24 by 24 CSS pixels", "spacing"],
        },
        Case {
            id: "postgres-isolation",
            query: "PostgreSQL Repeatable Read transaction isolation phantom reads serialization anomalies",
            expect: &["phantom", "serialization"],
        },
        Case {
            id: "boe-ley-39-2015",
            query: "BOE Ley 39/2015 artículo 14 personas físicas canal electrónico administración",
            expect: &["personas físicas", "electrónico"],
        },
        Case {
            id: "hko-typhoon",
            query: "香港天文台 一號 八號 熱帶氣旋警告 信號 方向",
            expect: &["八號烈風或暴風信號", "方向"],
        },
        Case {
            id: "eu-data-act",
            query: "Regulation (EU) 2023/2854 Article 50 application date 12 September 2025 2026",
            expect: &["12 September 2025", "12 September 2026"],
        },
        Case {
            id: "databricks-university",
            query: "Databricks university recruiting students new graduates internships",
            expect: &["students", "new graduates"],
        },
    ]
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
    let mut summary = String::new();
    let mut records = String::new();
    for case in cases()
        .into_iter()
        .filter(|case| filter.as_deref().is_none_or(|id| id == case.id))
    {
        let case_root = root.join(case.id);
        let archive_root = case_root.join("archive");
        fs::create_dir_all(&case_root).unwrap();
        let config = WebToolConfig {
            search_enabled: true,
            home_resources: Some(HomeResourceEndpoint {
                data_dir: archive_root,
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
                "query": case.query,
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
        fs::write(case_root.join("receipt.md"), &output).unwrap();
        records.push_str(
            &serde_json::to_string(&json!({
                "case_id": case.id,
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
            case.id,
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
    client.close();
    fs::write(root.join("summary.txt"), summary).unwrap();
    fs::write(root.join("results.jsonl"), records).unwrap();
    eprintln!("receipts: {}", root.display());
}
