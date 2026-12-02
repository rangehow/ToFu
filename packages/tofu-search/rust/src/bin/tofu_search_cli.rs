//! Pure-Rust CLI, JSON-lines RPC daemon, async HTTP search/fetch engine, and
//! native stdio MCP server for `tofu-search` (zero CPython linkage).

#![forbid(unsafe_code)]

use std::env;
use std::io::{self, BufRead, Read, Write};
use std::process;

use tofu_search_native::core::{dispatch_async_op, dispatch_op, is_async_op};
use tofu_search_native::http_fetch::{RuntimeConfig, SearchRuntime};
use tofu_search_native::json_lite::{self, JsonValue};
use tofu_search_native::mcp_server::run_stdio_mcp;

const USAGE: &str = "\
tofu-search-cli — pure-Rust async search/fetch/readability/MCP/ranking pipeline (no CPython)

USAGE:
  tofu-search-cli <OPERATION> [--json <PAYLOAD>]
  tofu-search-cli jsonl
  tofu-search-cli mcp

OPERATIONS:
  search           Async multi-engine web search (SearXNG/DDG/Bing/Brave/Marginalia/BYOK/Gateway)
  fetch            Async HTTP fetch with per-hop SSRF/blocklist guard & pure-Rust readability
  vertical         Async vertical lookup (arXiv, GitHub, Wikipedia, HN, PubMed, PyPI, npm, CVE, ...)
  verify           Async citation verifier (CrossRef, arXiv, Semantic Scholar)
  mcp              Native JSON-RPC 2.0 stdio MCP server (web_search, fetch_page/web_fetch, ...)
  extract          HTML readability, Markdown, publish date, fragment focusing, stream restore
  extract-html     Alias for extract (plus golden DOM extract_document & passages)
  plan             Intent detection, site constraints, Bing market, arXiv query builder
  query-plan       Alias for plan
  quality          Relevance classification, unrelated-SERP check, pre-fetch gate, deepen scoring
  fuse             Multi-engine CandidateAccumulator, dedup, BM25+RRF+authority+diversity ranking
  fuse-rank        Alias for fuse
  format           Model/MCP tool response formatting with query-focused excerpt budgeting
  format-results   Alias for format
  safety           URL blocklist policy, SSRF/private-IP guard, bot/login/SPA detection
  lexical          Unicode/CJK tokenization, matching text, query subject extraction
  authority        URL authority hint & brand token classification
  dedup            Canonical URL keys, content shingling, near-duplicate grouping
  rerank           BM25 scoring, scoring text assembly, domain/entity diversification
  parse-vertical   arXiv Atom XML, S2, OpenAlex, GitHub, crates, SO, HF, CrossRef, PyPI, npm, CVE, IP, RSS, Wiki, HN
  parse-provider   Tavily, Brave API, Exa, Serper, Bocha, SearXNG, Marginalia, DDG, Bing/DDG/Brave HTML, Gateway
  citations        BibTeX/reference parsing, identifier extraction, title similarity, Tier-1/2 verdicts
  jsonl            Streaming JSON-lines RPC: reads {\"op\":\"...\",\"payload\":{...}} per line
";

struct LazyAsync {
    rt: Option<tokio::runtime::Runtime>,
    search_rt: Option<SearchRuntime>,
}

impl LazyAsync {
    fn new() -> Self {
        Self {
            rt: None,
            search_rt: None,
        }
    }

    fn execute(&mut self, op: &str, payload: &JsonValue) -> Result<JsonValue, String> {
        if self.rt.is_none() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("failed to build tokio runtime: {e}"))?;
            self.rt = Some(rt);
        }
        if self.search_rt.is_none() {
            self.search_rt = Some(SearchRuntime::new(RuntimeConfig::from_env())?);
        }
        let rt = self.rt.as_ref().unwrap();
        let search_rt = self.search_rt.as_ref().unwrap();
        rt.block_on(dispatch_async_op(op, payload, search_rt))
    }
}

fn run_single(op: &str, inline_json: Option<&str>) -> Result<(), String> {
    let raw = match inline_json {
        Some(s) => s.to_string(),
        None => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("failed to read stdin: {e}"))?;
            buf
        }
    };
    let trimmed = raw.trim();
    let payload = if trimmed.is_empty() {
        JsonValue::Object(Vec::new())
    } else {
        json_lite::parse(trimmed)?
    };
    let result = if is_async_op(op) {
        let mut lazy = LazyAsync::new();
        lazy.execute(op, &payload)?
    } else {
        dispatch_op(op, &payload)?
    };
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{}", result.to_json_string())
        .map_err(|e| format!("failed to write stdout: {e}"))?;
    Ok(())
}

fn run_jsonl() -> Result<(), String> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    let mut lazy = LazyAsync::new();
    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("stdin read error: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match json_lite::parse(trimmed) {
            Err(err) => JsonValue::Object(vec![
                ("ok".into(), JsonValue::Bool(false)),
                ("error".into(), JsonValue::Str(err)),
            ]),
            Ok(req) => {
                let id = req.get("id").cloned();
                let op = req.get_str("op").unwrap_or("");
                let default_payload = JsonValue::Object(Vec::new());
                let payload = req.get("payload").unwrap_or(&default_payload);
                let outcome = if is_async_op(op) {
                    lazy.execute(op, payload)
                } else {
                    dispatch_op(op, payload)
                };
                match outcome {
                    Ok(res) => {
                        let mut fields =
                            vec![("ok".into(), JsonValue::Bool(true)), ("result".into(), res)];
                        if let Some(id_val) = id {
                            fields.push(("id".into(), id_val));
                        }
                        JsonValue::Object(fields)
                    }
                    Err(err) => {
                        let mut fields = vec![
                            ("ok".into(), JsonValue::Bool(false)),
                            ("error".into(), JsonValue::Str(err)),
                        ];
                        if let Some(id_val) = id {
                            fields.push(("id".into(), id_val));
                        }
                        JsonValue::Object(fields)
                    }
                }
            }
        };
        writeln!(stdout, "{}", response.to_json_string())
            .map_err(|e| format!("stdout write error: {e}"))?;
        stdout
            .flush()
            .map_err(|e| format!("stdout flush error: {e}"))?;
    }
    Ok(())
}

fn run_mcp() -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to build tokio runtime: {e}"))?;
    rt.block_on(run_stdio_mcp(RuntimeConfig::from_env()))
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("tofu-search-cli {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let op = args[0].as_str();
    let res = if op == "jsonl" {
        run_jsonl()
    } else if op == "mcp" {
        run_mcp()
    } else {
        let mut inline: Option<&str> = None;
        let mut i = 1;
        while i < args.len() {
            if args[i] == "--json" && i + 1 < args.len() {
                inline = Some(args[i + 1].as_str());
                i += 2;
            } else {
                eprintln!("unknown argument: {}", args[i]);
                process::exit(2);
            }
        }
        run_single(op, inline)
    };

    if let Err(err) = res {
        let err_obj = JsonValue::Object(vec![
            ("ok".into(), JsonValue::Bool(false)),
            ("error".into(), JsonValue::Str(err)),
        ]);
        eprintln!("{}", err_obj.to_json_string());
        process::exit(1);
    }
}
