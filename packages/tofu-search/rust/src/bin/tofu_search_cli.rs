//! Lightweight pure-Rust CLI & JSON-lines pipeline entry point for `tofu-search`.
//!
//! Zero external crate dependencies and zero CPython linkage (`--no-default-features`).
//! Exposes query planning, lexical quality & pre-fetch gating, multi-engine fusion
//! & BM25/RRF ranking, result formatting, vertical/provider parsers, HTML extraction,
//! and citation verification over single-shot JSON stdin/stdout or streaming `jsonl`.

use std::env;
use std::io::{self, BufRead, Read, Write};
use std::process;

use tofu_search_native::core::dispatch_op;
use tofu_search_native::json_lite::{self, JsonValue};

const USAGE: &str = "\
tofu-search-cli — pure-Rust search/ranking/fusion/parser pipeline (no CPython)

USAGE:
  tofu-search-cli <OPERATION> [--json <PAYLOAD>]
  tofu-search-cli jsonl

OPERATIONS:
  query-plan       Intent detection, site constraints, Bing market, arXiv query builder
  quality          Relevance classification, unrelated-SERP check, pre-fetch gate, deepen scoring
  fuse-rank        Multi-engine CandidateAccumulator, dedup, BM25+RRF+authority+diversity ranking
  format-results   Model/MCP tool response formatting with query-focused excerpt budgeting
  parse-vertical   arXiv Atom XML, Semantic Scholar, OpenAlex, GitHub, crates, SO, HF, CrossRef, PyPI, npm, CVE, IP, RSS, Wiki, HN
  parse-provider   Tavily, Brave API, Exa, Serper, Bocha, SearXNG, Marginalia, DDG API, Gateway, URL unwrappers
  extract-html     Document extraction + rendering signals, HTML fragments, query passages
  citations        BibTeX/reference parsing, identifier extraction, title similarity, Tier-1/2 verification & summary
  jsonl            Streaming JSON-lines RPC: reads {\"op\":\"...\",\"payload\":{...}} per line
";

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
    let result = dispatch_op(op, &payload)?;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{}", result.to_json_string())
        .map_err(|e| format!("failed to write stdout: {e}"))?;
    Ok(())
}

fn run_jsonl() -> Result<(), String> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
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
                match dispatch_op(op, payload) {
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
