//! Pure-Rust search engine, vertical registry, proxy planning, engine selection,
//! diagnostics, and MCP description helpers.
//!
//! Ports pure-domain logic from `search/_common`, `search/engines/gateway`,
//! `search/engines/searxng`, `search/engines/xhs`, `search/vertical/stock`,
//! `search/vertical/registry`, `search/proxy_mode`,
//! `search/engine_selection`, `search/diagnostics`, and `mcp_server/server.py`.

use std::collections::HashSet;

use chrono::{DateTime, Days, NaiveDate};
use unicode_normalization::UnicodeNormalization;

use crate::html::entities::html_unescape;
use crate::html::tokenizer;
use crate::html::tree::{Data, Dom};
use crate::json_lite::JsonValue;
use crate::pyurl;
use crate::query_plan::has_web_operators;
use crate::readers::fetch_failure_observation;
use crate::travel::sha256_hex;
use crate::vertical_parsers::{decode_bing_redirect_url, parse_searxng_json};

// ═══════════════════════════════════════════════════════
//  Common text & result helpers (search/_common)
// ═══════════════════════════════════════════════════════

pub fn clean_text(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    // Strip `<[^>]+>` -> " " (matching Python `re.sub(r'<[^>]+>', ' ', s)`)
    let mut stripped = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('<') {
        stripped.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('>') {
            if close > 0 {
                stripped.push(' ');
                rest = &after_open[close + 1..];
            } else {
                stripped.push_str("<>");
                rest = &after_open[1..];
            }
        } else {
            stripped.push_str(&rest[open..]);
            rest = "";
            break;
        }
    }
    stripped.push_str(rest);
    let decoded = html_unescape(&stripped);
    let filtered: String = decoded
        .chars()
        .filter(|&c| {
            let code = c as u32;
            let is_ctrl = (code <= 0x08)
                || code == 0x0b
                || code == 0x0c
                || (0x0e..=0x1f).contains(&code)
                || code == 0x7f;
            let is_zw = matches!(
                c,
                '\u{200b}'
                    | '\u{200c}'
                    | '\u{200d}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{feff}'
                    | '\u{00ad}'
            );
            !is_ctrl && !is_zw
        })
        .nfc()
        .collect();
    let mut out = String::with_capacity(filtered.len());
    let mut prev_ws = false;
    for ch in filtered.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

pub fn make_result(
    title: &str,
    snippet: &str,
    url: &str,
    source: &str,
    title_max: usize,
    snippet_max: usize,
) -> JsonValue {
    let t: String = clean_text(title).chars().take(title_max).collect();
    let sn: String = clean_text(snippet).chars().take(snippet_max).collect();
    JsonValue::Object(vec![
        ("title".into(), JsonValue::Str(t)),
        ("snippet".into(), JsonValue::Str(sn)),
        ("url".into(), JsonValue::Str(url.to_string())),
        ("source".into(), JsonValue::Str(source.to_string())),
    ])
}

// ═══════════════════════════════════════════════════════
//  Stock vertical (search/vertical/stock)
// ═══════════════════════════════════════════════════════

const TICKER_BLOCKLIST: &[&str] = &[
    "AM", "AN", "AS", "AT", "BE", "BY", "DO", "GO", "IF", "IN", "IS", "IT", "ME", "MY", "NO", "OF",
    "OK", "ON", "OR", "SO", "TO", "UP", "US", "WE", "ALL", "AND", "ANY", "ARE", "ASK", "BAD",
    "BIG", "BUT", "BUY", "CAN", "DID", "END", "FAR", "FEW", "FOR", "GET", "GOD", "GOT", "HAD",
    "HAS", "HER", "HIM", "HIS", "HOT", "HOW", "ITS", "LET", "MAY", "MEN", "NEW", "NOR", "NOT",
    "NOW", "OFF", "OLD", "ONE", "OUR", "OUT", "OWN", "PUT", "RAN", "RUN", "SAD", "SAY", "SET",
    "SHE", "THE", "TOO", "TRY", "TWO", "USE", "WAY", "WHO", "WHY", "WON", "YET", "YOU", "API",
    "APP", "CPU", "CSS", "DNS", "GPU", "GUI", "URL", "USB", "HTML", "HTTP", "HTTPS", "JSON",
    "REST", "SQL", "SSH", "SSL", "TCP", "TLS", "NULL", "VOID", "YAML", "TODO", "WIFI", "RGBA",
    "SMTP", "IMAP", "CRUD", "GREP", "BASH", "CURL", "WGET", "MAKE", "DIFF", "EXEC", "EVAL", "ENUM",
    "BOOL", "CHAR", "SELF", "INIT", "MAIN", "TEST", "SPEC", "MOCK", "STUB", "SEED", "HASH", "TREE",
    "NODE", "LIST", "PUSH", "PULL", "READ", "SEND", "LOAD", "SAVE", "COPY", "SORT", "EDIT", "FILE",
    "CODE", "TEXT", "PAGE", "LINK", "PATH", "PIPE", "LOCK", "LOOP", "REPO", "TASK", "ITEM", "MENU",
    "CHAT", "MAIL", "TOOL", "RATE", "SIZE", "DATA", "TYPE", "ROLE", "GAME", "SITE", "RISK", "BILL",
    "DEAL", "LOSS", "CARE", "WALL", "PLAN", "TEAM", "TERM", "FOOD", "HALF", "CITY", "ROAD", "TRUE",
    "WORD", "BODY", "AREA", "BOOK", "HEAD", "IDEA", "LINE", "FORM", "FACE", "CASE", "NAME", "FACT",
    "SIDE", "PART", "HIGH", "HAND", "MANY", "SOME", "EVEN", "ALSO", "BACK", "LONG", "LAST", "MUCH",
    "JUST", "NEXT", "EACH", "SAME", "DONE", "PLAY", "NEED", "SHOW", "SEEM", "WANT", "LIVE", "MOVE",
    "TURN", "KEEP", "LOOK", "CALL", "TELL", "GIVE", "FIND", "COME", "TAKE", "KNOW", "YEAR", "TIME",
    "LIFE", "WORK", "GOOD", "BEST", "FREE", "STOP", "HOME", "HELP", "LOVE", "WHAT", "THAT", "THIS",
    "WILL", "FROM", "THEM", "THEN", "THAN", "WITH", "YOUR", "BEEN", "HAVE", "WERE", "DOES", "THEY",
    "SAID", "VERY", "WHEN", "ONLY", "OVER", "LIKE", "INTO", "MOST", "MORE",
];

fn is_upper_ticker(s: &str, min_len: usize, max_len: usize) -> bool {
    (min_len..=max_len).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_uppercase())
}

fn is_alpha_ticker(s: &str, min_len: usize, max_len: usize) -> bool {
    (min_len..=max_len).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphabetic())
}

pub fn stock_detect(q: &str) -> Option<String> {
    // 1. ^\$([A-Z]{1,5})$
    if let Some(rest) = q.strip_prefix('$') {
        if is_upper_ticker(rest, 1, 5) {
            return Some(rest.to_string());
        }
    }
    let low = q.to_lowercase();
    // 2. ^(?:stock|ticker|price|quote|shares?)[:\s]+([A-Z]{1,5})$ (icase)
    for prefix in ["shares", "share", "stock", "ticker", "price", "quote"] {
        if let Some(after) = low.strip_prefix(prefix) {
            let trimmed = after.trim_start_matches(|c: char| c == ':' || c.is_whitespace());
            if trimmed.len() < after.len() && is_alpha_ticker(trimmed, 1, 5) {
                return Some(trimmed.to_ascii_uppercase());
            }
        }
    }
    // 3. ^([A-Z]{1,5})\s+(?:stock|price|quote|chart|shares?)$ (icase)
    let parts: Vec<&str> = low.split_whitespace().collect();
    if parts.len() == 2
        && is_alpha_ticker(parts[0], 1, 5)
        && matches!(
            parts[1],
            "stock" | "price" | "quote" | "chart" | "share" | "shares"
        )
    {
        return Some(parts[0].to_ascii_uppercase());
    }
    // 4. ^[A-Z]{2,5}$ not in blocklist
    if is_upper_ticker(q, 2, 5) && !TICKER_BLOCKLIST.contains(&q) {
        return Some(q.to_string());
    }
    None
}

fn format_thousands_u64(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    let len = s.len();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn parse_yahoo_chart_json(data: &JsonValue, identifier: &str) -> Option<JsonValue> {
    let chart_result = data.get("chart")?.get_array("result")?;
    let first = chart_result.first()?;
    let meta = first.get("meta")?;
    let symbol = meta.get_str("symbol").unwrap_or(identifier);
    let currency = meta.get_str("currency").unwrap_or("USD");
    let exchange = meta.get_str("exchangeName").unwrap_or("");
    let full_name = meta
        .get_str("longName")
        .filter(|s| !s.is_empty())
        .or_else(|| meta.get_str("shortName").filter(|s| !s.is_empty()))
        .unwrap_or(symbol);
    let price = meta.get_f64("regularMarketPrice").unwrap_or(0.0);
    if price == 0.0 {
        return None;
    }
    let prev_close = meta
        .get_f64("previousClose")
        .filter(|&v| v != 0.0)
        .or_else(|| meta.get_f64("chartPreviousClose"))
        .unwrap_or(0.0);

    let mut parts = vec![
        format!("## {full_name} ({symbol})"),
        format!("**Exchange**: {exchange}  |  **Currency**: {currency}"),
        format!("**Price**: {price:.2} {currency}"),
    ];
    if prev_close != 0.0 {
        let change = price - prev_close;
        let pct = change / prev_close * 100.0;
        let arrow = if change >= 0.0 { "📈" } else { "📉" };
        parts.push(format!("**Change**: {arrow} {change:+.2} ({pct:+.2}%)"));
        parts.push(format!("**Previous Close**: {prev_close:.2}"));
    }

    let timestamps = first.get_array("timestamp").unwrap_or(&[]);
    let quote = first
        .get("indicators")
        .and_then(|ind| ind.get_array("quote"))
        .and_then(|arr| arr.first());
    let closes = quote.and_then(|q| q.get_array("close")).unwrap_or(&[]);
    let opens = quote.and_then(|q| q.get_array("open")).unwrap_or(&[]);
    let highs = quote.and_then(|q| q.get_array("high")).unwrap_or(&[]);
    let lows = quote.and_then(|q| q.get_array("low")).unwrap_or(&[]);
    let vols = quote.and_then(|q| q.get_array("volume")).unwrap_or(&[]);

    if !timestamps.is_empty() && !closes.is_empty() {
        parts.push("\n**Recent Prices** (5 trading days):".to_string());
        for (i, ts_val) in timestamps.iter().enumerate() {
            let Some(close_v) = closes.get(i).and_then(JsonValue::as_f64) else {
                continue;
            };
            let Some(ts) = ts_val.as_i64() else {
                continue;
            };
            let dt = DateTime::from_timestamp(ts, 0)
                .map(|d| d.format("%Y-%m-%d").to_string())
                .unwrap_or_default();
            let mut line = format!("  {dt}: Close={close_v:.2}");
            if let Some(o) = opens.get(i).and_then(JsonValue::as_f64) {
                line.push_str(&format!("  Open={o:.2}"));
            }
            if let (Some(h), Some(l)) = (
                highs.get(i).and_then(JsonValue::as_f64),
                lows.get(i).and_then(JsonValue::as_f64),
            ) {
                line.push_str(&format!("  H/L={h:.2}/{l:.2}"));
            }
            if let Some(v) = vols.get(i).and_then(JsonValue::as_f64) {
                let vn = v.round().max(0.0) as u64;
                line.push_str(&format!("  Vol={}", format_thousands_u64(vn)));
            }
            parts.push(line);
        }
    }
    Some(JsonValue::Object(vec![
        ("domain".into(), JsonValue::Str("finance".into())),
        ("type".into(), JsonValue::Str("stock".into())),
        ("identifier".into(), JsonValue::Str(symbol.to_string())),
        ("content".into(), JsonValue::Str(parts.join("\n"))),
        ("source".into(), JsonValue::Str("Yahoo Finance".into())),
    ]))
}

fn extract_attr_value<'a>(html: &'a str, attr: &str) -> Option<&'a str> {
    let needle = format!("{attr}=\"");
    let pos = html.find(&needle)?;
    let rest = &html[pos + needle.len()..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

pub fn parse_google_finance_html(html: &str, identifier: &str) -> Option<JsonValue> {
    let price_str = extract_attr_value(html, "data-last-price")?;
    let price: f64 = price_str.parse().ok()?;
    let mut parts = vec![
        format!("## {identifier}"),
        format!("**Price**: ${price:.2}"),
    ];
    if let (Some(cs), Some(ps)) = (
        extract_attr_value(html, "data-last-normal-market-change"),
        extract_attr_value(html, "data-last-normal-market-change-percent"),
    ) {
        if let (Ok(change), Ok(pct)) = (cs.parse::<f64>(), ps.parse::<f64>()) {
            let arrow = if change >= 0.0 { "📈" } else { "📉" };
            parts.push(format!("**Change**: {arrow} {change:+.2} ({pct:+.2}%)"));
        }
    }
    parts.push("\n_Data from Google Finance (limited — Yahoo rate-limited)_".to_string());
    Some(JsonValue::Object(vec![
        ("domain".into(), JsonValue::Str("finance".into())),
        ("type".into(), JsonValue::Str("stock".into())),
        ("identifier".into(), JsonValue::Str(identifier.to_string())),
        ("content".into(), JsonValue::Str(parts.join("\n"))),
        ("source".into(), JsonValue::Str("Google Finance".into())),
    ]))
}

// ═══════════════════════════════════════════════════════
//  Gateway engine helpers (search/engines/gateway)
// ═══════════════════════════════════════════════════════

pub fn gateway_cooldown_key(url: &str, api_key: &str, source_id: &str) -> (String, String, String) {
    let digest = sha256_hex(api_key.as_bytes());
    (
        url.to_string(),
        digest[..16].to_string(),
        source_id.to_string(),
    )
}

pub fn gateway_safe_message(value: &str, api_key: &str, limit: usize) -> String {
    let mut text = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if !api_key.is_empty() {
        text = text.replace(api_key, "***");
    }
    text.chars().take(limit).collect()
}

pub fn gateway_published_date(value: &str) -> String {
    let s = value.trim_start();
    let b = s.as_bytes();
    if b.len() < 8 || !b[0..4].iter().all(u8::is_ascii_digit) || !matches!(b[4], b'-' | b'/' | b'.')
    {
        return String::new();
    }
    let Ok(year) = s[..4].parse::<i32>() else {
        return String::new();
    };
    let rest = &s[5..];
    let mut mlen = 0;
    while mlen < rest.len() && mlen < 2 && rest.as_bytes()[mlen].is_ascii_digit() {
        mlen += 1;
    }
    if mlen == 0 || rest.len() <= mlen || !matches!(rest.as_bytes()[mlen], b'-' | b'/' | b'.') {
        return String::new();
    }
    let Ok(month) = rest[..mlen].parse::<u32>() else {
        return String::new();
    };
    let rest2 = &rest[mlen + 1..];
    let mut dlen = 0;
    while dlen < rest2.len() && dlen < 2 && rest2.as_bytes()[dlen].is_ascii_digit() {
        dlen += 1;
    }
    if dlen == 0 {
        return String::new();
    }
    let Ok(day) = rest2[..dlen].parse::<u32>() else {
        return String::new();
    };
    NaiveDate::from_ymd_opt(year, month, day)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

pub fn gateway_source_url(raw_url: &str) -> String {
    if let Ok(parts) = pyurl::urlsplit(raw_url, "") {
        if parts.path == "/ck/a" && !parts.query.is_empty() {
            let synthetic = format!("https://www.bing.com/ck/a?{}", parts.query);
            if let Some(decoded) = decode_bing_redirect_url(&synthetic) {
                if !decoded.is_empty() {
                    return decoded;
                }
            }
        }
    }
    decode_bing_redirect_url(raw_url).unwrap_or_default()
}

pub fn gateway_clean_body(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|&c| {
            let code = c as u32;
            !((code <= 0x08)
                || code == 0x0b
                || code == 0x0c
                || (0x0e..=0x1f).contains(&code)
                || code == 0x7f)
        })
        .nfc()
        .collect();
    cleaned.trim().to_string()
}

pub fn parse_gateway_payload(
    payload: &JsonValue,
    source_id: &str,
    tag: &str,
    api_key: &str,
    full_content: bool,
    freshness: &str,
    today: NaiveDate,
) -> Result<Option<Vec<JsonValue>>, String> {
    if payload.as_object().is_none() {
        return Err("malformed gateway response".to_string());
    }
    let status = payload.get("status");
    let status_ok = matches!(
        status,
        None | Some(JsonValue::Null) | Some(JsonValue::Int(0))
    );
    let data = payload.get("data");
    if !status_ok || data.and_then(JsonValue::as_object).is_none() {
        let st_str = match status {
            None | Some(JsonValue::Null) => "None".to_string(),
            Some(JsonValue::Int(n)) => n.to_string(),
            Some(JsonValue::Str(s)) => s.clone(),
            Some(other) => other.to_json_string(),
        };
        let msg = payload.get_str("message").unwrap_or("");
        return Err(format!(
            "gateway status {st_str}: {}",
            gateway_safe_message(msg, api_key, 160)
        ));
    }
    let data = data.unwrap();
    let code = data.get("code");
    if matches!(code, Some(JsonValue::Int(1029))) {
        return Ok(None);
    }
    let code_ok = matches!(code, None | Some(JsonValue::Null) | Some(JsonValue::Int(0)));
    if !code_ok {
        let code_str = match code {
            Some(JsonValue::Int(n)) => n.to_string(),
            Some(JsonValue::Str(s)) => s.clone(),
            Some(other) => other.to_json_string(),
            None => "None".to_string(),
        };
        let mut detail = gateway_safe_message(data.get_str("msg").unwrap_or(""), api_key, 160);
        if let Some(err_map) = data.get("internal_err_map") {
            let key = format!("[Main]{source_id}");
            if let Some(up) = err_map.get_str(&key).filter(|s| !s.is_empty()) {
                detail.push_str(&format!(" ({})", gateway_safe_message(up, api_key, 160)));
            }
        }
        return Err(format!("gateway code {code_str}: {detail}"));
    }

    let cutoff = match freshness {
        "day" => today.checked_sub_days(Days::new(1)),
        "week" => today.checked_sub_days(Days::new(7)),
        "month" => today.checked_sub_days(Days::new(31)),
        "year" => today.checked_sub_days(Days::new(366)),
        _ => None,
    };

    let rows = data.get_array("results").unwrap_or(&[]);
    let mut results = Vec::new();
    for row in rows {
        if row.as_object().is_none() {
            continue;
        }
        let raw_url = row.get_str("url").unwrap_or("").trim();
        let url = gateway_source_url(raw_url);
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            continue;
        }
        let published = gateway_published_date(row.get_str("publish_time").unwrap_or(""));
        if let (Some(c), true) = (cutoff, !published.is_empty()) {
            if let Ok(pd) = NaiveDate::parse_from_str(&published, "%Y-%m-%d") {
                if pd < c {
                    continue;
                }
            }
        }
        let title_raw = row.get_str("title").unwrap_or("");
        let title = if title_raw.is_empty() {
            url.as_str()
        } else {
            title_raw
        };
        let snippet_raw = row
            .get_str("snippet")
            .filter(|s| !s.is_empty())
            .or_else(|| row.get_str("content"))
            .unwrap_or("");
        let mut obj = match make_result(title, snippet_raw, &url, tag, 200, 500) {
            JsonValue::Object(pairs) => pairs,
            _ => Vec::new(),
        };
        let sn_len = obj
            .iter()
            .find(|(k, _)| k == "snippet")
            .and_then(|(_, v)| v.as_str())
            .map(|s| s.chars().count())
            .unwrap_or(0);
        if !published.is_empty() {
            obj.push(("published_date".into(), JsonValue::Str(published)));
        }
        if full_content && row.get_bool("content_filled") == Some(true) {
            let body = gateway_clean_body(row.get_str("content").unwrap_or(""));
            if body.chars().count() >= 200 && body.chars().count() > sn_len {
                obj.push(("full_content".into(), JsonValue::Str(body)));
            }
        }
        results.push(JsonValue::Object(obj));
    }
    Ok(Some(results))
}

// ═══════════════════════════════════════════════════════
//  SearXNG parser & outcome evaluator (search/engines/searxng)
// ═══════════════════════════════════════════════════════

pub fn searxng_valid_url(url: &str) -> bool {
    if url.is_empty() || url.len() > 8192 {
        return false;
    }
    if url.chars().any(|c| (c as u32) <= 32) {
        return false;
    }
    let Ok(parsed) = pyurl::urlsplit(url, "") else {
        return false;
    };
    if !matches!(parsed.scheme.as_str(), "http" | "https") {
        return false;
    }
    if pyurl::hostname(&parsed.netloc).is_none_or(|h| h.is_empty()) {
        return false;
    }
    if parsed.netloc.contains('@') {
        return false;
    }
    true
}

fn node_has_class(dom: &Dom, id: usize, class_name: &str) -> bool {
    dom.attr_str(id, "class")
        .map(|cls| cls.split_whitespace().any(|c| c == class_name))
        .unwrap_or(false)
}

fn collect_text(dom: &Dom, id: usize) -> String {
    let mut parts = Vec::new();
    let mut stack = vec![id];
    while let Some(nid) = stack.pop() {
        let node = &dom.nodes[nid];
        match &node.data {
            Data::Str { text, .. } => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
            Data::Element { .. } => {
                for &child in node.children.iter().rev() {
                    stack.push(child);
                }
            }
        }
    }
    parts.join(" ")
}

fn find_first_descendant<F>(dom: &Dom, root: usize, mut pred: F) -> Option<usize>
where
    F: FnMut(&Dom, usize) -> bool,
{
    let mut stack = Vec::new();
    for &c in dom.nodes[root].children.iter().rev() {
        stack.push(c);
    }
    while let Some(nid) = stack.pop() {
        if pred(dom, nid) {
            return Some(nid);
        }
        for &c in dom.nodes[nid].children.iter().rev() {
            stack.push(c);
        }
    }
    None
}

pub fn searxng_is_bot_wall(html: &str) -> bool {
    let dom = tokenizer::parse(html);
    let mut title_text = String::new();
    for nid in 0..dom.nodes.len() {
        if let Some(tag) = dom.name(nid) {
            if tag == "title" && title_text.is_empty() {
                title_text = collect_text(&dom, nid).to_lowercase();
            }
            if let Some(id_attr) = dom.attr_str(nid, "id") {
                if (tag == "form" && id_attr == "challenge-form")
                    || id_attr == "anubis_challenge"
                    || id_attr == "cf-challenge-running"
                {
                    return true;
                }
            }
        }
    }
    title_text.contains("making sure you")
        || title_text.contains("just a moment")
        || title_text.contains("attention required")
}

pub fn searxng_parse_html(html: &str, max_results: usize) -> Vec<JsonValue> {
    let dom = tokenizer::parse(html);
    let mut results = Vec::new();
    for nid in 0..dom.nodes.len() {
        if results.len() >= max_results {
            break;
        }
        let Some(tag) = dom.name(nid) else {
            continue;
        };
        if (tag == "article" || tag == "div") && node_has_class(&dom, nid, "result") {
            let mut link_id = find_first_descendant(&dom, nid, |t, c| {
                if t.name(c) != Some("a") {
                    return false;
                }
                let href_ok = t.attr_str(c, "href").is_some_and(|h| h.starts_with("http"));
                if !href_ok {
                    return false;
                }
                let mut cur = t.nodes[c].parent;
                while let Some(p) = cur {
                    if p == nid {
                        break;
                    }
                    if t.name(p) == Some("h3") {
                        return true;
                    }
                    cur = t.nodes[p].parent;
                }
                false
            });
            if link_id.is_none() {
                link_id = find_first_descendant(&dom, nid, |t, c| {
                    t.name(c) == Some("a")
                        && node_has_class(t, c, "url_header")
                        && t.attr_str(c, "href").is_some_and(|h| h.starts_with("http"))
                });
            }
            if link_id.is_none() {
                link_id = find_first_descendant(&dom, nid, |t, c| {
                    t.name(c) == Some("a")
                        && t.attr_str(c, "href").is_some_and(|h| h.starts_with("http"))
                });
            }
            let Some(a_id) = link_id else {
                continue;
            };
            let href = dom.attr_str(a_id, "href").unwrap_or_default();
            if !searxng_valid_url(&href) {
                continue;
            }
            let title = collect_text(&dom, a_id);
            if title.is_empty() {
                continue;
            }
            let snip = find_first_descendant(&dom, nid, |t, c| node_has_class(t, c, "content"))
                .map(|sid| collect_text(&dom, sid))
                .unwrap_or_default();
            results.push(make_result(&title, &snip, &href, "SearXNG", 200, 500));
        }
    }
    results
}

pub fn searxng_evaluate_outcome(
    status: i64,
    headers: &JsonValue,
    text: &str,
    max_results: usize,
) -> Result<(Vec<JsonValue>, Vec<String>), String> {
    let hdr = |k: &str| -> &str { headers.get_str(k).unwrap_or("") };
    if hdr("cf-mitigated") == "challenge" {
        return Err("bot-wall".to_string());
    }
    if matches!(status, 301 | 302 | 303 | 307 | 308) {
        let loc = hdr("location").trim();
        if loc.is_empty() || loc == "/" {
            return Err("limiter_redirect".to_string());
        }
        return Err(format!("http_status_{status}"));
    }
    if status != 200 {
        return Err(format!("http_status_{status}"));
    }
    if hdr("content-type").to_lowercase().contains("json") {
        let parsed = parse_searxng_json(text, max_results)?;
        let rows: Vec<JsonValue> = parsed
            .rows
            .into_iter()
            .map(|r| {
                let mut fields = vec![
                    ("title".into(), JsonValue::Str(r.title)),
                    ("snippet".into(), JsonValue::Str(r.snippet)),
                    ("url".into(), JsonValue::Str(r.url)),
                    ("source".into(), JsonValue::Str(r.source)),
                ];
                if !r.upstream_engines.is_empty() {
                    let count = r.upstream_engines.len() as i64;
                    fields.push((
                        "upstream_engines".into(),
                        JsonValue::Array(
                            r.upstream_engines.into_iter().map(JsonValue::Str).collect(),
                        ),
                    ));
                    fields.push(("engine_count".into(), JsonValue::Int(count)));
                }
                JsonValue::Object(fields)
            })
            .collect();
        let unavailable = parsed.warnings.iter().any(|w| w == "upstream_unavailable");
        if rows.is_empty() && unavailable {
            return Err("upstream_unavailable".to_string());
        }
        let warnings = if unavailable {
            vec!["upstream_unavailable".to_string()]
        } else {
            Vec::new()
        };
        return Ok((rows, warnings));
    }

    if searxng_is_bot_wall(text) {
        return Err("bot-wall".to_string());
    }
    let rows = searxng_parse_html(text, max_results);
    let dom = tokenizer::parse(text);
    // unavailable: #engines_msg .response-error
    let unavailable = (0..dom.nodes.len()).any(|nid| {
        dom.attr_str(nid, "id").as_deref() == Some("engines_msg")
            && find_first_descendant(&dom, nid, |t, c| node_has_class(t, c, "response-error"))
                .is_some()
    });
    // empty alert: #results #urls .dialog-error-block[role="alert"]
    let has_empty_alert = (0..dom.nodes.len()).any(|nid| {
        dom.attr_str(nid, "id").as_deref() == Some("results")
            && find_first_descendant(&dom, nid, |t, u| {
                t.attr_str(u, "id").as_deref() == Some("urls")
                    && find_first_descendant(t, u, |t2, c| {
                        node_has_class(t2, c, "dialog-error-block")
                            && t2.attr_str(c, "role").as_deref() == Some("alert")
                    })
                    .is_some()
            })
            .is_some()
    });
    if rows.is_empty() && !has_empty_alert {
        return Err("unrecognized_html".to_string());
    }
    if rows.is_empty() && unavailable {
        return Err("upstream_unavailable".to_string());
    }
    let warnings = if unavailable {
        vec!["upstream_unavailable".to_string()]
    } else {
        Vec::new()
    };
    Ok((rows, warnings))
}

// ═══════════════════════════════════════════════════════
//  XHS extraction helpers (search/engines/xhs)
// ═══════════════════════════════════════════════════════

pub fn xhs_probed_extractor(list_extractor_js: &str) -> String {
    format!(
        "(() => {{ const items = {list_extractor_js}; const anchors = document.querySelectorAll(  'a[href*=\"/explore/\"], a[href*=\"/search_result/\"]').length; return {{items: (Array.isArray(items) ? items : []),  probe: {{anchors: anchors, title: document.title || '',          url: location.href}}}}; }})()"
    )
}

pub fn xhs_normalize_items(items: &[JsonValue], max_results: usize) -> Vec<JsonValue> {
    let mut results = Vec::new();
    for it in items {
        if it.as_object().is_none() {
            continue;
        }
        let u = it.get_str("url").unwrap_or("").trim();
        let title = clean_text(it.get_str("title").unwrap_or(""));
        if u.is_empty() || title.is_empty() || !u.starts_with("http") {
            continue;
        }
        let title_cut: String = title.chars().take(200).collect();
        let snip_cut: String = clean_text(it.get_str("snippet").unwrap_or(""))
            .chars()
            .take(300)
            .collect();
        results.push(JsonValue::Object(vec![
            ("title".into(), JsonValue::Str(title_cut)),
            ("snippet".into(), JsonValue::Str(snip_cut)),
            ("url".into(), JsonValue::Str(u.to_string())),
            ("source".into(), JsonValue::Str("Xiaohongshu".into())),
        ]));
        if results.len() >= max_results {
            break;
        }
    }
    results
}

// ═══════════════════════════════════════════════════════
//  Proxy attempt planner (search/proxy_mode)
// ═══════════════════════════════════════════════════════

pub fn build_proxy_attempt_plan(
    urls: &[String],
    explicit_primary: bool,
    dual: bool,
    preferred: Option<&str>,
) -> Vec<(String, Option<JsonValue>)> {
    if urls.is_empty() {
        return vec![("direct".to_string(), None)];
    }
    let mut attempts: Vec<(String, Option<JsonValue>)> = Vec::new();
    for (i, url) in urls.iter().enumerate() {
        let label = if i == 0 {
            "proxy".to_string()
        } else {
            format!("proxy#{i}")
        };
        let kwarg = if explicit_primary || i > 0 {
            Some(JsonValue::Object(vec![
                ("http".into(), JsonValue::Str(url.clone())),
                ("https".into(), JsonValue::Str(url.clone())),
            ]))
        } else {
            None
        };
        attempts.push((label, kwarg));
    }
    if !dual {
        attempts.truncate(1);
        return attempts;
    }
    attempts.push((
        "direct".to_string(),
        Some(JsonValue::Object(vec![(
            "no_proxy".into(),
            JsonValue::Str("*".into()),
        )])),
    ));
    if let Some(pref) = preferred.filter(|s| !s.is_empty()) {
        if let Some(pos) = attempts.iter().position(|(m, _)| m == pref) {
            let item = attempts.remove(pos);
            attempts.insert(0, item);
        }
    }
    attempts
}

pub fn fetch_host_key(url: &str) -> String {
    let host = pyurl::urlsplit(url, "")
        .ok()
        .and_then(|s| pyurl::hostname(&s.netloc))
        .unwrap_or_default();
    let cut: String = host.chars().take(60).collect();
    format!("fetch:{cut}")
}

// ═══════════════════════════════════════════════════════
//  Engine selection planner (search/engine_selection)
// ═══════════════════════════════════════════════════════

pub type EngineSelectionPlan = Result<(Vec<String>, Vec<String>, bool, bool), (String, String)>;

#[allow(clippy::too_many_arguments)]
pub fn plan_engine_selection(
    query: &str,
    requested: Option<&[String]>,
    freshness: &str,
    free_engine_names: &[String],
    gateway_tags: &[String],
    site_tags: &[String],
    xhs_available: bool,
    free_policy_raw: &str,
) -> EngineSelectionPlan {
    // Returns (allow_names, deferred_names, allow_free_recovery, unknown_policy_warn)
    let native_requested = requested.is_some_and(|req| {
        req.iter()
            .any(|tag| tag == "Xiaohongshu" || tag.starts_with("Site:"))
    });
    if native_requested && (!freshness.is_empty() || has_web_operators(query)) {
        return Err((
            "unsupported_site_query".to_string(),
            "Native site search cannot enforce Web operators or freshness. Use plain native keywords, or select a Web engine to preserve these constraints.".to_string(),
        ));
    }
    let fp = free_policy_raw.trim().to_lowercase();
    let (free_policy, unknown_policy_warn) = match fp.as_str() {
        "fallback" | "free_first" | "parallel" | "off" => (fp.as_str(), false),
        "" => ("fallback", false),
        _ => ("fallback", true),
    };

    let mut all_names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for name in free_engine_names
        .iter()
        .chain(gateway_tags.iter())
        .chain(site_tags.iter())
    {
        if seen.insert(name.clone()) {
            all_names.push(name.clone());
        }
    }
    let xhs_on =
        requested.is_some_and(|req| req.iter().any(|t| t == "Xiaohongshu")) && xhs_available;
    if xhs_on && seen.insert("Xiaohongshu".to_string()) {
        all_names.push("Xiaohongshu".to_string());
    }

    let mut deferred: Vec<String> = Vec::new();
    let allow: Vec<String>;
    if let Some(req) = requested {
        let req_set: HashSet<&str> = req.iter().map(String::as_str).collect();
        let all_set: HashSet<&str> = all_names.iter().map(String::as_str).collect();
        let mut invalid: Vec<String> = req_set
            .iter()
            .filter(|r| !all_set.contains(**r))
            .map(|s| (*s).to_string())
            .collect();
        invalid.sort();
        if req_set.is_empty() || !invalid.is_empty() {
            let mut detail_items = if invalid.is_empty() {
                let mut r: Vec<String> = req.to_vec();
                r.sort();
                r
            } else {
                invalid
            };
            detail_items.dedup();
            return Err((
                "invalid_engines".to_string(),
                format!(
                    "Explicit engine selection is empty or contains unknown/unavailable engines: {}",
                    detail_items.join(", ")
                ),
            ));
        }
        allow = all_names
            .iter()
            .filter(|n| req_set.contains(n.as_str()))
            .cloned()
            .collect();
    } else {
        let free_set: HashSet<&str> = free_engine_names.iter().map(String::as_str).collect();
        let api_set: HashSet<&str> = gateway_tags.iter().map(String::as_str).collect();
        if !gateway_tags.is_empty() {
            if free_policy == "free_first" {
                allow = all_names
                    .iter()
                    .filter(|n| !api_set.contains(n.as_str()))
                    .cloned()
                    .collect();
                deferred = gateway_tags.to_vec();
            } else if free_policy != "parallel" {
                allow = all_names
                    .iter()
                    .filter(|n| !free_set.contains(n.as_str()))
                    .cloned()
                    .collect();
                if free_policy == "fallback" {
                    deferred = free_engine_names.to_vec();
                }
            } else {
                allow = all_names.clone();
            }
        } else {
            allow = all_names.clone();
        }
    }
    let allow_free_recovery =
        requested.is_none() && !(!gateway_tags.is_empty() && free_policy == "off");
    Ok((allow, deferred, allow_free_recovery, unknown_policy_warn))
}

// ═══════════════════════════════════════════════════════
//  Search diagnostics builder (search/diagnostics)
// ═══════════════════════════════════════════════════════

pub fn build_search_diagnostics(payload: &JsonValue) -> JsonValue {
    let usable_count = payload.get_i64("usable_count").unwrap_or(0);
    let engines_run_count = payload.get_i64("engines_run_count").unwrap_or(0);
    let engine_counts = payload.get_array("engine_ok").unwrap_or(&[]);
    let engine_errors = payload
        .get("engine_errors")
        .and_then(JsonValue::as_object)
        .unwrap_or(&[]);
    let engine_empty = payload.get_array("engine_empty").unwrap_or(&[]);
    let engine_unavailable = payload
        .get("engine_unavailable")
        .and_then(JsonValue::as_object)
        .unwrap_or(&[]);
    let engine_unrelated = payload
        .get("engine_unrelated")
        .and_then(JsonValue::as_object)
        .unwrap_or(&[]);
    let deadline_hit = payload.get_bool("deadline_hit").unwrap_or(false);
    let deadline_secs = payload.get_i64("deadline_secs").unwrap_or(0);
    let constraint_rejected = payload.get_i64("constraint_rejected").unwrap_or(0);
    let unverified_count = payload.get_i64("unverified_count").unwrap_or(0);
    let irrelevant_count = payload.get_i64("irrelevant_count").unwrap_or(0);

    let mut fields: Vec<(String, JsonValue)> = Vec::new();
    if let Some(existing) = payload.get("existing_diag").and_then(JsonValue::as_object) {
        fields.extend(existing.iter().cloned());
    }

    if usable_count == 0 {
        let errored = engine_errors.len() as i64;
        let empty = engine_empty.len() as i64;
        let (mut reason, mut reason_detail) = if errored == engines_run_count {
            (
                "network_error".to_string(),
                format!(
                    "All {engines_run_count} search engines reported errors; this does not establish a general Internet connectivity failure."
                ),
            )
        } else if errored > 0 && errored >= empty {
            let mut names: Vec<String> = engine_errors.iter().map(|(k, _)| k.clone()).collect();
            names.sort();
            (
                "partial_network_error".to_string(),
                format!(
                    "{errored}/{engines_run_count} engines reported errors ({}); other engines did not provide usable evidence.",
                    names.join(", ")
                ),
            )
        } else {
            (
                "no_matches".to_string(),
                "The available engines supplied no matching results; coverage is not exhaustive."
                    .to_string(),
            )
        };
        if !engine_unavailable.is_empty() && engine_counts.is_empty() {
            reason = "partial_network_error".to_string();
            reason_detail =
                "Some engines were unavailable; available engines supplied no usable evidence."
                    .to_string();
        }
        if !engine_unrelated.is_empty() && engine_counts.is_empty() {
            reason = "unrelated_serp".to_string();
            reason_detail = "The answering engine(s) returned only unrelated locale/trending results under this query; no distinctive query identifier was present. This is not proof of absence.".to_string();
        }
        if constraint_rejected > 0 || unverified_count > 0 || irrelevant_count > 0 {
            reason = "no_usable_evidence".to_string();
            reason_detail = "Returned candidates did not establish query-relevant evidence; this is not proof of absence.".to_string();
        }
        if deadline_hit {
            reason = "deadline".to_string();
            reason_detail = format!(
                "The search wall-clock budget ({deadline_secs}s) expired before any page could be fetched and cleaned (slow/unreachable hosts)."
            );
        }
        set_or_push(&mut fields, "reason", JsonValue::Str(reason));
        set_or_push(&mut fields, "reason_detail", JsonValue::Str(reason_detail));
    }

    for key in [
        "engine_ok",
        "engine_empty",
        "engine_errors",
        "engine_error_facts",
        "engine_unavailable",
        "engine_warnings",
        "deadline_hit",
        "site_constraints",
        "constraint_rejected",
        "fallback_attempts",
        "weak_match_count",
        "unverified_count",
        "unverified_candidates",
        "usable_count",
    ] {
        if let Some(val) = payload.get(key) {
            set_or_push(&mut fields, key, val.clone());
        }
    }
    if let Some(unrel) = payload.get("engine_unrelated") {
        set_or_push(&mut fields, "unrelated_serps", unrel.clone());
    }
    set_or_push(
        &mut fields,
        "source_coverage",
        JsonValue::Str("unknown".into()),
    );
    JsonValue::Object(fields)
}

fn set_or_push(fields: &mut Vec<(String, JsonValue)>, key: &str, val: JsonValue) {
    if let Some((_, existing)) = fields.iter_mut().find(|(k, _)| k == key) {
        *existing = val;
    } else {
        fields.push((key.to_string(), val));
    }
}

// ═══════════════════════════════════════════════════════
//  Vertical registry formatters (News RSS, Wikipedia, MCP descriptions)
// ═══════════════════════════════════════════════════════

pub fn format_news_rss_results(query: &str, rows: &[JsonValue]) -> Option<JsonValue> {
    if rows.is_empty() {
        return None;
    }
    let mut parts = vec![format!("## Latest News: \"{query}\""), String::new()];
    let mut structured = Vec::new();
    for item in rows.iter().take(15) {
        let title = item.get_str("title").unwrap_or("");
        let source = item.get_str("source").unwrap_or("");
        let url = item.get_str("url").unwrap_or("");
        let pub_date = item.get_str("published_date").unwrap_or("");
        let snippet = item.get_str("snippet").unwrap_or("");
        let pub_suffix = if pub_date.is_empty() {
            String::new()
        } else {
            format!(" ({pub_date})")
        };
        let mut line = format!("- **{title}** — {source}{pub_suffix}\n  {url}");
        if !snippet.is_empty() {
            let s220: String = snippet.chars().take(220).collect();
            line.push_str(&format!("\n  {s220}"));
        }
        parts.push(line);
        let s240: String = snippet.chars().take(240).collect();
        structured.push(JsonValue::Object(vec![
            ("title".into(), JsonValue::Str(title.to_string())),
            ("snippet".into(), JsonValue::Str(s240)),
            ("url".into(), JsonValue::Str(url.to_string())),
            (
                "published_date".into(),
                JsonValue::Str(pub_date.to_string()),
            ),
            ("type".into(), JsonValue::Str("news".into())),
            ("source".into(), JsonValue::Str(source.to_string())),
        ]));
    }
    Some(JsonValue::Object(vec![
        ("domain".into(), JsonValue::Str("news".into())),
        ("type".into(), JsonValue::Str("news".into())),
        ("identifier".into(), JsonValue::Str(query.to_string())),
        ("content".into(), JsonValue::Str(parts.join("\n"))),
        (
            "source".into(),
            JsonValue::Str("News RSS (Google/Bing)".into()),
        ),
        ("items".into(), JsonValue::Array(structured)),
    ]))
}

pub fn format_wikipedia_search_results(
    query: &str,
    lang: &str,
    lead: Option<&str>,
    hits: &[JsonValue],
) -> Option<JsonValue> {
    if hits.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(l) = lead.filter(|s| !s.is_empty()) {
        let cut: String = l.chars().take(3000).collect();
        parts.push(cut);
    }
    let mut structured = Vec::new();
    let mut other_lines = Vec::new();
    for h in hits.iter().take(5) {
        let title = h.get_str("title").unwrap_or("").trim();
        if title.is_empty() {
            continue;
        }
        let encoded_title = pyurl::quote_plus(&title.replace(' ', "_"));
        let url = format!("https://{lang}.wikipedia.org/wiki/{encoded_title}");
        let raw_snip = h.get_str("snippet").unwrap_or("");
        // Strip <[^>]+>
        let mut stripped = String::with_capacity(raw_snip.len());
        let mut in_tag = false;
        for ch in raw_snip.chars() {
            if ch == '<' {
                in_tag = true;
            } else if ch == '>' && in_tag {
                in_tag = false;
            } else if !in_tag {
                stripped.push(ch);
            }
        }
        let snip = stripped.trim();
        let s240: String = snip.chars().take(240).collect();
        let s200: String = snip.chars().take(200).collect();
        structured.push(JsonValue::Object(vec![
            ("title".into(), JsonValue::Str(title.to_string())),
            ("snippet".into(), JsonValue::Str(s240)),
            ("url".into(), JsonValue::Str(url.clone())),
            ("type".into(), JsonValue::Str("wikipedia".into())),
            (
                "source".into(),
                JsonValue::Str(format!("Wikipedia ({lang})")),
            ),
        ]));
        other_lines.push(format!("- **{title}**: {s200}\n  {url}"));
    }
    if !other_lines.is_empty() {
        parts.push(format!(
            "\n### Matching Wikipedia Articles\n{}",
            other_lines.join("\n")
        ));
    }
    let content = if parts.is_empty() {
        other_lines.join("\n")
    } else {
        parts.join("\n\n")
    };
    Some(JsonValue::Object(vec![
        ("domain".into(), JsonValue::Str("reference".into())),
        ("type".into(), JsonValue::Str("wikipedia".into())),
        ("identifier".into(), JsonValue::Str(query.to_string())),
        ("content".into(), JsonValue::Str(content)),
        (
            "source".into(),
            JsonValue::Str(format!("Wikipedia ({lang})")),
        ),
        ("items".into(), JsonValue::Array(structured)),
    ]))
}

pub fn format_mcp_vertical_description(domains_meta: &[JsonValue]) -> String {
    let mut lines = vec![
        "Look up a structured identifier in its authoritative source, bypassing web search. Supported domains:".to_string(),
        String::new(),
    ];
    for meta in domains_meta {
        let domain = meta.get_str("domain").unwrap_or("");
        let purpose = meta.get_str("purpose").unwrap_or("").trim_end_matches('.');
        let when = meta.get_str("when_to_use").unwrap_or("");
        let examples: Vec<&str> = meta
            .get_array("examples")
            .map(|arr| arr.iter().filter_map(JsonValue::as_str).collect())
            .unwrap_or_default();
        let mut line = format!("- `{domain}` — {purpose}. {when}");
        if !examples.is_empty() {
            line.push_str(&format!(" Examples: {}.", examples.join(", ")));
        }
        if let Some(unavail) = meta
            .get_array("unavailable_types")
            .filter(|a| !a.is_empty())
        {
            let mut parts = Vec::new();
            for item in unavail {
                let name = item.get_str("type").unwrap_or("?");
                let env = item
                    .get_str("credential_env")
                    .filter(|s| !s.is_empty())
                    .or_else(|| meta.get_str("credential_env").filter(|s| !s.is_empty()))
                    .unwrap_or("");
                if !env.is_empty() {
                    parts.push(format!("{name} (needs {env})"));
                } else {
                    parts.push(name.to_string());
                }
            }
            line.push_str(&format!(
                " NOTE: currently UNAVAILABLE here: {} — do not expect results from those sub-lookups.",
                parts.join(", ")
            ));
        }
        lines.push(line);
    }
    lines.push(String::new());
    lines.push("You usually do NOT need this tool: `web_search` auto-detects these identifiers and folds the same authoritative data into its results. Use `search_vertical` only when you want the specialist record ALONE, without web results, or when you want to force a specific domain.".to_string());
    lines.push(String::new());
    lines.push("With `domain` set you may also pass a free-text topic rather than an identifier (e.g. domain=\"academic\", query=\"state space models\") to get a domain-scoped lookup.".to_string());
    lines.join("\n")
}

pub fn format_mcp_fetch_failure_note(url: &str, cause: Option<&str>) -> String {
    let (reason, mut note, _status) = fetch_failure_observation(cause);
    if let Some(r) = reason {
        note = format!("{note} (reason: {r})");
    }
    format!(
        "Could not read {url}. {note} This says nothing about whether the information exists; try web_search, or another URL."
    )
}

pub fn merge_vertical_domain_records(domain: &str, sources: &[JsonValue]) -> Option<JsonValue> {
    if sources.is_empty() {
        return None;
    }
    let mut items = Vec::new();
    let mut content_parts = Vec::new();
    let mut source_summaries = Vec::new();
    for rec in sources {
        let rec_type = rec.get_str("type").unwrap_or("");
        let rec_source = rec.get_str("source").unwrap_or("");
        let rec_ident = rec.get_str("identifier");
        source_summaries.push(JsonValue::Object(vec![
            (
                "type".into(),
                rec.get("type").cloned().unwrap_or(JsonValue::Null),
            ),
            (
                "source".into(),
                rec.get("source").cloned().unwrap_or(JsonValue::Null),
            ),
            (
                "identifier".into(),
                rec_ident
                    .map(|s| JsonValue::Str(s.to_string()))
                    .unwrap_or(JsonValue::Null),
            ),
        ]));
        let sub_items: Vec<JsonValue> = match rec.get_array("items") {
            Some(arr) if !arr.is_empty() => arr.to_vec(),
            _ => {
                let first_line = rec
                    .get_str("content")
                    .unwrap_or("")
                    .lines()
                    .next()
                    .map(|l| l.trim_start_matches(['#', ' ']).trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        if !rec_source.is_empty() {
                            rec_source.to_string()
                        } else if !rec_type.is_empty() {
                            rec_type.to_string()
                        } else {
                            "Result".to_string()
                        }
                    });
                vec![JsonValue::Object(vec![
                    ("title".into(), JsonValue::Str(first_line)),
                    ("snippet".into(), JsonValue::Str(String::new())),
                    ("url".into(), JsonValue::Str(String::new())),
                    ("type".into(), JsonValue::Str(rec_type.to_string())),
                ])]
            }
        };
        for it in sub_items {
            if let JsonValue::Object(mut pairs) = it {
                if !pairs.iter().any(|(k, _)| k == "type") {
                    pairs.push(("type".into(), JsonValue::Str(rec_type.to_string())));
                }
                if !pairs.iter().any(|(k, _)| k == "source") {
                    pairs.push(("source".into(), JsonValue::Str(rec_source.to_string())));
                }
                items.push(JsonValue::Object(pairs));
            }
        }
        if let Some(content) = rec.get_str("content").filter(|s| !s.is_empty()) {
            let heading = if !rec_source.is_empty() {
                rec_source
            } else {
                rec_type
            };
            content_parts.push(format!("## {heading}\n\n{content}"));
        }
    }
    Some(JsonValue::Object(vec![
        ("domain".into(), JsonValue::Str(domain.to_string())),
        ("sources".into(), JsonValue::Array(source_summaries)),
        ("items".into(), JsonValue::Array(items)),
        ("content".into(), JsonValue::Str(content_parts.join("\n\n"))),
    ]))
}

pub fn build_engine_breakdown(all_results: &[JsonValue]) -> JsonValue {
    let mut order: Vec<String> = Vec::new();
    let mut map: std::collections::HashMap<String, Vec<JsonValue>> =
        std::collections::HashMap::new();
    for row in all_results {
        let eng = row.get_str("source").unwrap_or("Unknown").to_string();
        let url = row.get_str("url").unwrap_or("").to_string();
        let title: String = row
            .get_str("title")
            .unwrap_or("")
            .chars()
            .take(100)
            .collect();
        let entry = JsonValue::Object(vec![
            ("url".into(), JsonValue::Str(url)),
            ("title".into(), JsonValue::Str(title)),
        ]);
        if !map.contains_key(&eng) {
            order.push(eng.clone());
        }
        map.entry(eng).or_default().push(entry);
    }
    JsonValue::Object(
        order
            .into_iter()
            .map(|k| {
                let rows = map.remove(&k).unwrap_or_default();
                (k, JsonValue::Array(rows))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_text_and_stock_and_proxy_plan_work() {
        assert_eq!(
            clean_text("<b>Hello &amp;</b>  world\u{200b}!"),
            "Hello & world!"
        );
        assert_eq!(stock_detect("$AAPL"), Some("AAPL".to_string()));
        assert_eq!(stock_detect("stock tsla"), Some("TSLA".to_string()));
        assert_eq!(stock_detect("API"), None);
        assert_eq!(stock_detect("NVDA"), Some("NVDA".to_string()));

        let plan = build_proxy_attempt_plan(
            &["http://p1:8080".into(), "http://p2:8080".into()],
            true,
            true,
            Some("direct"),
        );
        assert_eq!(plan[0].0, "direct");
        assert_eq!(plan[1].0, "proxy");
        assert_eq!(plan[2].0, "proxy#1");
    }

    #[test]
    fn engine_selection_and_searxng_html_work() {
        let free = vec!["DDG".into(), "Bing".into()];
        let gw = vec!["API:tavily".into()];
        let (allow, deferred, rec, warn) =
            plan_engine_selection("rust lang", None, "", &free, &gw, &[], false, "fallback")
                .unwrap();
        assert_eq!(allow, vec!["API:tavily".to_string()]);
        assert_eq!(deferred, vec!["DDG".to_string(), "Bing".to_string()]);
        assert!(rec);
        assert!(!warn);

        let (err_code, err_msg) = plan_engine_selection(
            "site:x.com hello",
            Some(&["Xiaohongshu".into()]),
            "",
            &free,
            &[],
            &[],
            true,
            "fallback",
        )
        .unwrap_err();
        assert_eq!(err_code, "unsupported_site_query");
        assert!(err_msg.contains("cannot enforce Web operators"));

        let html = r#"<article class="result"><h3><a href="https://example.org/a">Rust Guide</a></h3><p class="content">Fast systems language.</p></article>"#;
        let rows = searxng_parse_html(html, 5);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_str("title"), Some("Rust Guide"));
    }

    #[test]
    fn gateway_payload_parsing_handles_errors_and_dates() {
        let today = NaiveDate::from_ymd_opt(2026, 8, 10).unwrap();
        let payload = crate::json_lite::parse(
            r#"{"status":0,"data":{"code":0,"results":[{"url":"https://example.com/1","title":"T1","snippet":"S1","publish_time":"2026-08-09"}]}}"#,
        )
        .unwrap();
        let rows = parse_gateway_payload(&payload, "s1", "API:s1", "secret", false, "week", today)
            .unwrap()
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get_str("published_date"), Some("2026-08-09"));
    }
}
