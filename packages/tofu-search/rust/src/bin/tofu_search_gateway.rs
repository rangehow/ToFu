//! Self-hosted zero-key search gateway.
//!
//! A small local HTTP service over the same native `SearchRuntime` used by the
//! agent. It is intended for a deployment that runs SearXNG/Mwmbl/Marginalia
//! and wants a single local endpoint instead of giving every user a search API
//! key. The gateway returns ranked discovery rows; the agent still reads and
//! verifies original pages through the common fetch path.
//!
//! `GET /search?q=...&max_results=6&freshness=week` returns
//! `{"results":[{"title","url","snippet","source","published_date"}]}`.
//! `GET /health` reports readiness.

use std::collections::HashMap;
use std::sync::Arc;

use percent_encoding::percent_decode_str;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use tofu_search_native::http_fetch::{RuntimeConfig, SearchRequest, SearchRuntime};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listen = std::env::var("TOFU_SEARCH_GATEWAY_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:18080".to_string());
    let runtime =
        Arc::new(SearchRuntime::new(RuntimeConfig::from_env()).map_err(std::io::Error::other)?);
    let listener = TcpListener::bind(&listen).await?;
    eprintln!("tofu-search-gateway listening on {listen}");
    loop {
        let (mut socket, _) = listener.accept().await?;
        let runtime = Arc::clone(&runtime);
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 16 * 1024];
            let Ok(Ok(read)) =
                tokio::time::timeout(std::time::Duration::from_secs(10), socket.read(&mut buffer))
                    .await
            else {
                return;
            };
            let request = String::from_utf8_lossy(&buffer[..read]);
            let Some(target) = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
            else {
                let _ = respond(&mut socket, 400, "text/plain", "bad request").await;
                return;
            };
            let (path, params) = parse_target(target);
            let (status, content_type, body) = match path.as_str() {
                "/health" => (
                    200,
                    "application/json",
                    json!({"ok": true, "service": "tofu-search-gateway"}).to_string(),
                ),
                "/search" => search(&runtime, &params).await,
                _ => (404, "text/plain", "not found".to_string()),
            };
            let _ = respond(&mut socket, status, content_type, &body).await;
        });
    }
}

async fn search(
    runtime: &SearchRuntime,
    params: &HashMap<String, String>,
) -> (u16, &'static str, String) {
    let Some(query) = params
        .get("q")
        .or_else(|| params.get("query"))
        .map(String::as_str)
        .map(str::trim)
        .filter(|query| !query.is_empty())
    else {
        return (
            400,
            "application/json",
            json!({"error": "missing q"}).to_string(),
        );
    };
    let max_results = params
        .get("max_results")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(6)
        .clamp(1, 20);
    let freshness = params.get("freshness").cloned().unwrap_or_default();
    let result = runtime
        .web_search(&SearchRequest {
            query: query.to_string(),
            max_results,
            freshness,
            fetch_pages: false,
            ..SearchRequest::default()
        })
        .await;
    let rows: Vec<_> = result
        .results
        .iter()
        .map(|row| {
            json!({
                "title": row.title,
                "url": row.url,
                "snippet": row.snippet,
                "source": row.source,
                "published_date": row.published_date,
            })
        })
        .collect();
    (
        200,
        "application/json",
        json!({"results": rows, "warnings": result.diagnostics.engine_unavailable}).to_string(),
    )
}

fn parse_target(target: &str) -> (String, HashMap<String, String>) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let decode = |value: &str| percent_decode_str(value).decode_utf8_lossy().into_owned();
    let params = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(key), decode(value))
        })
        .collect();
    (decode(path), params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_percent_encoded_queries_and_paths() {
        let (path, params) = parse_target("/search?q=PostgreSQL%20phantom&max_results=3");
        assert_eq!(path, "/search");
        assert_eq!(
            params.get("q").map(String::as_str),
            Some("PostgreSQL phantom")
        );
        assert_eq!(params.get("max_results").map(String::as_str), Some("3"));
    }
}

async fn respond(
    socket: &mut tokio::net::TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await
}
