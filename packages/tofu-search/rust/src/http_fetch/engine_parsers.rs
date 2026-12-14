use std::collections::HashSet;

use crate::vertical_parsers::EngineRow;

/// Extract the JSON-RPC payload from the Exa MCP response. The endpoint may
/// answer as a JSON body or as a `text/event-stream` `data:` frame.
pub(super) fn parse_exa_mcp_body(body: &str, max_results: usize) -> Result<Vec<EngineRow>, String> {
    let mut payload: Option<serde_json::Value> = None;
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
            continue;
        };
        if value.get("result").is_some() || value.get("error").is_some() {
            payload = Some(value);
            break;
        }
    }
    let payload = match payload {
        Some(value) => value,
        None => serde_json::from_str(body).map_err(|error| format!("Exa MCP JSON: {error}"))?,
    };
    if let Some(error) = payload.get("error") {
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown error");
        return Err(format!("Exa MCP error: {message}"));
    }
    let result = payload
        .get("result")
        .ok_or_else(|| "Exa MCP result missing".to_string())?;
    if result
        .get("_meta")
        .and_then(|meta| meta.get("ai.exa/rateLimited"))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return Err("rate_limited".into());
    }
    if result.get("isError").and_then(serde_json::Value::as_bool) == Some(true) {
        let message = result
            .get("content")
            .and_then(serde_json::Value::as_array)
            .and_then(|parts| {
                parts.iter().find_map(|part| {
                    (part.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                        .then(|| part.get("text").and_then(serde_json::Value::as_str))
                        .flatten()
                })
            })
            .unwrap_or("Exa MCP returned an error");
        return Err(message.to_string());
    }
    let text = result
        .get("content")
        .and_then(serde_json::Value::as_array)
        .and_then(|parts| {
            parts.iter().find_map(|part| {
                (part.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                    .then(|| part.get("text").and_then(serde_json::Value::as_str))
                    .flatten()
            })
        })
        .ok_or_else(|| "Exa MCP content missing".to_string())?;
    let rows = parse_exa_blocks(text, max_results);
    if rows.is_empty() {
        return Err("Exa MCP returned no rows".into());
    }
    Ok(rows)
}

pub(super) fn parse_exa_blocks(text: &str, max_results: usize) -> Vec<EngineRow> {
    let mut blocks: Vec<String> = Vec::new();
    let mut current = String::new();
    for line in text.lines() {
        if line.starts_with("Title: ") && !current.is_empty() {
            blocks.push(std::mem::take(&mut current));
        }
        current.push_str(line);
        current.push('\n');
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for block in blocks {
        let title = block
            .lines()
            .find_map(|line| line.strip_prefix("Title: "))
            .unwrap_or("")
            .trim();
        let url = block
            .lines()
            .find_map(|line| line.strip_prefix("URL: "))
            .unwrap_or("")
            .trim();
        if title.is_empty() || !url.starts_with("http") || !seen.insert(url.to_string()) {
            continue;
        }
        let content = if let Some(pos) = block.find("\nText: ") {
            block[pos + "\nText: ".len()..].trim()
        } else if let Some(pos) = block.find("\nHighlights:\n") {
            block[pos + "\nHighlights:\n".len()..].trim()
        } else {
            ""
        };
        let content = content.trim_end_matches("\n---").trim().to_string();
        let published = block
            .lines()
            .find_map(|line| line.strip_prefix("Published: "))
            .unwrap_or("")
            .trim();
        rows.push(EngineRow {
            title: title.to_string(),
            snippet: content.replace('\n', " ").chars().take(240).collect(),
            url: url.to_string(),
            source: "Exa MCP".into(),
            full_content: content,
            published_date: if published == "N/A" {
                String::new()
            } else {
                published.to_string()
            },
            upstream_engines: vec!["Exa MCP".into()],
            engine_count: 1,
        });
        if rows.len() >= max_results {
            break;
        }
    }
    rows
}

pub(super) fn strip_html_tags_inline(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extract search result rows from Sogou/Baidu Chinese SERP HTML pages using
/// heading/anchor (`<h3>...<a href="...">title</a>...</h3>`) blocks plus
/// trailing snippet text, filtering out internal navigation links.
pub(super) fn parse_generic_cjk_serp_html(
    html: &str,
    max_results: usize,
    source_name: &str,
    engine_host: &str,
) -> Vec<EngineRow> {
    let mut rows = Vec::new();
    let mut seen_urls = HashSet::new();
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0usize;
    while rows.len() < max_results {
        let Some(h3_rel) = lower[cursor..].find("<h3") else {
            break;
        };
        let h3_start = cursor + h3_rel;
        let Some(h3_end_rel) = lower[h3_start..].find("</h3>") else {
            break;
        };
        let h3_end = h3_start + h3_end_rel + 5;
        let h3_block = &html[h3_start..h3_end];
        let h3_lower = &lower[h3_start..h3_end];
        cursor = h3_end;

        let Some(a_rel) = h3_lower.find("<a ") else {
            continue;
        };
        let a_slice = &h3_block[a_rel..];
        let a_lower = &h3_lower[a_rel..];
        let Some(href_pos) = a_lower.find("href=") else {
            continue;
        };
        let after_href = &a_slice[href_pos + 5..];
        let quote = after_href.as_bytes().first().copied().unwrap_or(b'"');
        let raw_url = if quote == b'"' || quote == b'\'' {
            let rest = &after_href[1..];
            let end = rest.find(quote as char).unwrap_or(rest.len());
            &rest[..end]
        } else {
            let end = after_href
                .find(|c: char| c.is_ascii_whitespace() || c == '>')
                .unwrap_or(after_href.len());
            &after_href[..end]
        };
        let url = raw_url.trim().replace("&amp;", "&");
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            continue;
        }
        // Skip internal engine chrome/settings links while allowing Sogou/Baidu
        // outbound redirectors (`/link?url=` on Baidu/Sogou carry real results).
        let is_internal_chrome = url.contains(&format!("{engine_host}/help"))
            || url.contains(&format!("{engine_host}/home"))
            || url.contains("javascript:");
        if is_internal_chrome || !seen_urls.insert(url.clone()) {
            continue;
        }
        let title = strip_html_tags_inline(h3_block);
        if title.chars().count() < 2 {
            continue;
        }
        // Extract a compact snippet from the next ~900 bytes following `</h3>`.
        let next_end = (h3_end + 900).min(html.len());
        let mut snippet_end = next_end;
        while snippet_end > h3_end && !html.is_char_boundary(snippet_end) {
            snippet_end -= 1;
        }
        let trailing = &html[h3_end..snippet_end];
        let cut = trailing
            .to_ascii_lowercase()
            .find("<h3")
            .unwrap_or(trailing.len());
        let snippet: String = strip_html_tags_inline(&trailing[..cut])
            .chars()
            .take(280)
            .collect();
        rows.push(EngineRow {
            title,
            url,
            snippet,
            source: source_name.to_string(),
            full_content: String::new(),
            published_date: String::new(),
            ..EngineRow::default()
        });
    }
    rows
}
