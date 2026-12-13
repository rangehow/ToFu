//! Native pure-Rust stdio MCP server for `tofu-search` (zero CPython startup).
//!
//! Speaks JSON-RPC 2.0 over newline-delimited stdin/stdout implementing the MCP
//! `initialize`, `ping`, `tools/list`, `tools/call`, `resources/list`, and
//! `resources/read` methods directly atop `crate::http_fetch::SearchRuntime`.

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::http_fetch::{
    describe_vertical_domains_map, list_vertical_domains, FetchOptions, RuntimeConfig,
    SearchRequest, SearchRuntime,
};
use crate::query_plan::detect_vertical_intent;

pub const SERVER_NAME: &str = "tofu-search";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const SERVER_INSTRUCTIONS: &str = "\
Web research tools: multi-engine search with page content already fetched, \
single-page reading, authoritative lookups for structured identifiers, and a \
citation checker.\n\n\
Prefer `web_search` as the entry point — it fetches and cleans page content \
natively in Rust. Use `fetch_page` (or `web_fetch`) to read one specific URL \
in depth, `search_vertical` for specialist APIs without web results, and \
`verify_citations` to audit references against CrossRef/arXiv/Semantic Scholar.";

fn read_only_annotations() -> Value {
    json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": true
    })
}

fn tool_definitions() -> Value {
    let domains_desc: String = describe_vertical_domains_map()
        .into_iter()
        .map(|(k, v)| format!("- `{k}`: {v}"))
        .collect::<Vec<_>>()
        .join("\n");

    json!([
        {
            "name": "web_search",
            "description": "Search the web across configured engines (SearXNG, DuckDuckGo, Bing, Brave, Mwmbl, Marginalia, BYOK/gateway APIs) in parallel, fetch and clean top pages in pure Rust, and return ranked query-focused excerpts.",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query string" },
                    "max_results": { "type": "integer", "default": 6, "minimum": 1, "maximum": 12 },
                    "user_question": { "type": "string", "default": "" },
                    "freshness": { "type": "string", "default": "", "enum": ["", "day", "week", "month", "year"] },
                    "fetch_pages": { "type": "boolean", "default": true },
                    "content_budget_chars": { "type": "integer", "default": 18000 }
                },
                "required": ["query"]
            }
        },
        {
            "name": "fetch_page",
            "description": "Fetch and read one web page (HTML or text asset) in pure Rust with per-hop SSRF and URL blocklist enforcement, returning cleaned Markdown text with optional #fragment or query passage focusing.",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "HTTP(S) URL to fetch" },
                    "max_chars": { "type": "integer", "default": 200000, "minimum": 1000, "maximum": 500000 },
                    "reason": { "type": "string", "default": "" },
                    "query": { "type": "string", "default": "" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "web_fetch",
            "description": "Alias for `fetch_page`: fetch and extract readable Markdown text from a single URL with SSRF and URL blocklist enforcement.",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "HTTP(S) URL to fetch" },
                    "max_chars": { "type": "integer", "default": 200000, "minimum": 1000, "maximum": 500000 },
                    "reason": { "type": "string", "default": "" },
                    "query": { "type": "string", "default": "" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "search_vertical",
            "description": format!("Look up a structured identifier or domain-scoped topic in its authoritative API.\n\nSupported domains:\n{domains_desc}"),
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Identifier or topic query" },
                    "domain": { "type": "string", "default": "auto" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "verify_citations",
            "description": "Verify BibTeX or freeform references against CrossRef, arXiv, and Semantic Scholar without any LLM calls. Returns verified/suspicious/unverifiable verdicts with evidence.",
            "annotations": read_only_annotations(),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "BibTeX or plain reference text" },
                    "format": { "type": "string", "default": "auto", "enum": ["auto", "bibtex", "references"] }
                },
                "required": ["text"]
            }
        }
    ])
}

fn resource_definitions() -> Value {
    json!([
        {
            "uri": "health://status",
            "name": "search-health",
            "description": "Operational state of the Rust search stack: fetch cache stats, open domain circuit breakers, and vertical domains.",
            "mimeType": "application/json"
        }
    ])
}

async fn handle_tool_call(runtime: &SearchRuntime, name: &str, args: &Value) -> Value {
    match name {
        "web_search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let max_results = args
                .get("max_results")
                .and_then(Value::as_i64)
                .unwrap_or(6)
                .clamp(1, 12) as usize;
            let freshness = args
                .get("freshness")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let fetch_pages = args
                .get("fetch_pages")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let budget = args
                .get("content_budget_chars")
                .and_then(Value::as_i64)
                .unwrap_or(18_000);
            let budget = if budget <= 0 {
                18_000usize
            } else {
                budget.clamp(4_000, 60_000) as usize
            };
            let resp = runtime
                .web_search(&SearchRequest {
                    query,
                    max_results,
                    freshness,
                    fetch_pages,
                    content_budget_chars: Some(budget),
                    fetch_tool_name: "fetch_page".into(),
                    engines: Vec::new(),
                })
                .await;
            json!({
                "content": [{ "type": "text", "text": resp.formatted }],
                "isError": false
            })
        }
        "fetch_page" | "web_fetch" => {
            let url = args.get("url").and_then(Value::as_str).unwrap_or("");
            let max_chars = args
                .get("max_chars")
                .and_then(Value::as_i64)
                .unwrap_or(200_000)
                .clamp(1_000, 500_000) as usize;
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let res = runtime
                .fetch_page(
                    url,
                    &FetchOptions {
                        max_chars,
                        query,
                        timeout_secs: None,
                        bypass_cache: false,
                    },
                )
                .await;
            let text = match res.content {
                Some(body) if res.ok => body,
                _ => {
                    let detail = if !res.detail.is_empty() {
                        res.detail
                    } else if !res.reason.is_empty() {
                        format!("Fetch failed (reason: {}).", res.reason)
                    } else {
                        "Fetch failed.".to_string()
                    };
                    format!(
                        "Could not read {url}. {detail} This says nothing about whether the \
                         information exists; try web_search, or another URL."
                    )
                }
            };
            json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            })
        }
        "search_vertical" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let domain = args.get("domain").and_then(Value::as_str).unwrap_or("auto");
            let record = if !domain.is_empty() && domain != "auto" {
                runtime.search_vertical_domain(domain, query).await
            } else if let Some(intent) = detect_vertical_intent(query) {
                runtime
                    .fetch_vertical(&intent.kind, &intent.identifier, &intent.params)
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let text = match record {
                Some(rec) => rec.content,
                None => {
                    let known = list_vertical_domains().join(", ");
                    format!(
                        "No authoritative source matched {query:?}. This means the query carried \
                         no recognisable identifier — it does NOT mean the subject does not exist. \
                         Use web_search instead. Domains available here: {known}."
                    )
                }
            };
            json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            })
        }
        "verify_citations" => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            let fmt = args.get("format").and_then(Value::as_str).unwrap_or("auto");
            let (parsed_format, verdicts, summary) = runtime.verify_bibliography(text, fmt).await;
            let verdict_json: Vec<Value> = verdicts
                .iter()
                .map(|v| {
                    json!({
                        "state": v.state,
                        "tier": v.tier,
                        "method": v.method,
                        "citation": {
                            "key": v.citation.key,
                            "title": v.citation.title,
                            "authors": v.citation.authors,
                            "year": v.citation.year,
                            "doi": v.citation.doi,
                            "arxiv_id": v.citation.arxiv_id,
                            "entry_type": v.citation.entry_type,
                            "raw": v.citation.raw,
                        },
                        "evidence": {
                            "reason": v.reason,
                            "doi": v.doi,
                            "arxiv_id": v.arxiv_id,
                            "matched_title": v.matched_title,
                            "title_similarity": v.title_similarity,
                            "checked": v.checked,
                        }
                    })
                })
                .collect();
            let payload = json!({
                "summary": {
                    "total": summary.total,
                    "counts": {
                        "verified": summary.verified,
                        "suspicious": summary.suspicious,
                        "unverifiable": summary.unverifiable,
                    },
                    "has_suspicious": summary.has_suspicious,
                },
                "parsed_format": parsed_format,
                "results": verdict_json,
            });
            json!({
                "content": [{ "type": "text", "text": payload.to_string() }],
                "isError": false
            })
        }
        other => json!({
            "content": [{ "type": "text", "text": format!("Unknown tool: {other}") }],
            "isError": true
        }),
    }
}

/// Process a single JSON-RPC 2.0 MCP message. Returns `None` for notifications.
pub async fn handle_rpc_request(runtime: &SearchRuntime, req: &Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no `id`) receive no response.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id_val = id.unwrap();

    match method {
        "initialize" => {
            let client_ver = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-03-26");
            Some(json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": {
                    "protocolVersion": client_ver,
                    "capabilities": {
                        "tools": { "listChanged": false },
                        "resources": { "subscribe": false, "listChanged": false }
                    },
                    "serverInfo": {
                        "name": SERVER_NAME,
                        "version": SERVER_VERSION
                    },
                    "instructions": SERVER_INSTRUCTIONS
                }
            }))
        }
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "tools": tool_definitions()
            }
        })),
        "tools/call" => {
            let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = handle_tool_call(runtime, tool_name, &args).await;
            Some(json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": result
            }))
        }
        "resources/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "resources": resource_definitions()
            }
        })),
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            if uri == "health://status" {
                let (cache_size, cache_hits, cache_misses, open_breakers) =
                    runtime.health_snapshot();
                let body = json!({
                    "runtime": "rust",
                    "version": SERVER_VERSION,
                    "cache": {
                        "size": cache_size,
                        "hits": cache_hits,
                        "misses": cache_misses
                    },
                    "open_circuit_breakers": open_breakers,
                    "vertical_domains": list_vertical_domains()
                });
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": {
                        "contents": [{
                            "uri": "health://status",
                            "mimeType": "application/json",
                            "text": body.to_string()
                        }]
                    }
                }))
            } else {
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "error": {
                        "code": -32602,
                        "message": format!("Unknown resource URI: {uri}")
                    }
                }))
            }
        }
        other => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {other}")
            }
        })),
    }
}

/// Serve JSON-RPC 2.0 MCP messages over arbitrary async streams (stdin/stdout or test pipes).
pub async fn serve_streams<R, W>(
    runtime: Arc<SearchRuntime>,
    reader: R,
    mut writer: W,
) -> Result<(), String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = reader.lines();
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|e| format!("MCP read error: {e}"))?
    {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp_opt = match serde_json::from_str::<Value>(trimmed) {
            Ok(req) => handle_rpc_request(&runtime, &req).await,
            Err(err) => Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": -32700,
                    "message": format!("Parse error: {err}")
                }
            })),
        };
        if let Some(resp) = resp_opt {
            let mut out = resp.to_string();
            out.push('\n');
            writer
                .write_all(out.as_bytes())
                .await
                .map_err(|e| format!("MCP write error: {e}"))?;
            writer
                .flush()
                .await
                .map_err(|e| format!("MCP flush error: {e}"))?;
        }
    }
    Ok(())
}

/// Entry point for stdio MCP server (`tofu-search-cli mcp` / `tofu-search-mcp`).
pub async fn run_stdio_mcp(config: RuntimeConfig) -> Result<(), String> {
    let runtime = Arc::new(SearchRuntime::new(config)?);
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    serve_streams(runtime, stdin, stdout).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn mcp_stdio_lifecycle_tools_and_resources_work() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let html = "<html><head><title>MCP Demo</title></head><body><main><h1>Hello MCP</h1><p>This page was fetched directly by the native Rust MCP runtime without Python.</p></main></body></html>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                        html.len(),
                        html
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mut cfg = RuntimeConfig::default();
        cfg.safety.block_private_addresses = false;
        let rt = Arc::new(SearchRuntime::new(cfg).unwrap());
        let page_url = format!("http://127.0.0.1:{}/demo", addr.port());

        let input = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}).to_string(),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string(),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"web_fetch","arguments":{"url": page_url}}}).to_string(),
            json!({"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"health://status"}}).to_string(),
        ]
        .join("\n")
            + "\n";

        let mut output: Vec<u8> = Vec::new();
        serve_streams(rt, BufReader::new(input.as_bytes()), &mut output)
            .await
            .unwrap();
        let out_str = String::from_utf8(output).unwrap();
        let lines: Vec<Value> = out_str
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // 4 responses (notification produces no response)
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "tofu-search");
        assert_eq!(lines[1]["id"], 2);
        let tools = lines[1]["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "web_search"));
        assert!(tools.iter().any(|t| t["name"] == "web_fetch"));
        assert!(tools.iter().any(|t| t["name"] == "fetch_page"));
        assert_eq!(lines[2]["id"], 3);
        let fetched_text = lines[2]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(fetched_text.contains("native Rust MCP runtime"));
        assert_eq!(lines[3]["id"], 4);
        let health_text = lines[3]["result"]["contents"][0]["text"].as_str().unwrap();
        assert!(health_text.contains("\"runtime\":\"rust\""));
    }

    #[tokio::test]
    async fn mcp_rejects_malformed_json_unknown_methods_tools_resources_and_ssrf_fetch() {
        let rt = Arc::new(SearchRuntime::new(RuntimeConfig::default()).unwrap());
        let input = [
            "{not valid json".to_string(),
            json!({"jsonrpc":"2.0","id":10,"method":"ping"}).to_string(),
            json!({"jsonrpc":"2.0","id":11,"method":"resources/list"}).to_string(),
            json!({"jsonrpc":"2.0","id":12,"method":"unknown/method"}).to_string(),
            json!({"jsonrpc":"2.0","id":13,"method":"resources/read","params":{"uri":"health://nonexistent"}}).to_string(),
            json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"does_not_exist","arguments":{}}}).to_string(),
            json!({"jsonrpc":"2.0","id":15,"method":"tools/call","params":{"name":"web_fetch","arguments":{"url":"http://127.0.0.1:9/secret"}}}).to_string(),
            // Notification without id produces no response
            json!({"jsonrpc":"2.0","method":"notifications/cancelled"}).to_string(),
        ]
        .join("\n")
            + "\n";

        let mut output: Vec<u8> = Vec::new();
        serve_streams(rt, BufReader::new(input.as_bytes()), &mut output)
            .await
            .unwrap();
        let out_str = String::from_utf8(output).unwrap();
        let lines: Vec<Value> = out_str
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 7);

        // 0: JSON parse error (-32700)
        assert_eq!(lines[0]["id"], Value::Null);
        assert_eq!(lines[0]["error"]["code"], -32700);
        assert!(lines[0]["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Parse error:"));

        // 1: ping -> empty result object
        assert_eq!(lines[1]["id"], 10);
        assert_eq!(lines[1]["result"], json!({}));

        // 2: resources/list advertises health://status
        assert_eq!(lines[2]["id"], 11);
        assert!(lines[2]["result"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["uri"] == "health://status"));

        // 3: unknown method -> -32601
        assert_eq!(lines[3]["id"], 12);
        assert_eq!(lines[3]["error"]["code"], -32601);
        assert_eq!(
            lines[3]["error"]["message"],
            "Method not found: unknown/method"
        );

        // 4: unknown resource URI -> -32602
        assert_eq!(lines[4]["id"], 13);
        assert_eq!(lines[4]["error"]["code"], -32602);
        assert_eq!(
            lines[4]["error"]["message"],
            "Unknown resource URI: health://nonexistent"
        );

        // 5: unknown tool returns structured MCP tool error with isError: true
        assert_eq!(lines[5]["id"], 14);
        assert_eq!(lines[5]["result"]["isError"], true);
        assert_eq!(
            lines[5]["result"]["content"][0]["text"],
            "Unknown tool: does_not_exist"
        );

        // 6: SSRF-blocked loopback fetch under default safety config refuses read with explanatory failure note
        assert_eq!(lines[6]["id"], 15);
        assert_eq!(lines[6]["result"]["isError"], false);
        let ssrf_text = lines[6]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            ssrf_text.contains("Could not read http://127.0.0.1:9/secret"),
            "unexpected SSRF refusal text: {ssrf_text}"
        );
        assert!(
            ssrf_text.to_lowercase().contains("private")
                || ssrf_text.to_lowercase().contains("blocked")
                || ssrf_text.to_lowercase().contains("loopback")
                || ssrf_text.to_lowercase().contains("ssrf"),
            "missing SSRF cause detail in refusal text: {ssrf_text}"
        );
    }
}
