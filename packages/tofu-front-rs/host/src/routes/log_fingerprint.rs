//! Log fingerprinting, template normalization, incident identity, and
//! offline error-log line replay used by `/api/v4/logs/*`.

use chrono::{Local, NaiveDateTime, TimeZone};
use regex::Regex;
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};
use std::sync::OnceLock;

const TEMPLATE_MAX: usize = 200;

const EXC_SUFFIXES: &[&str] = &[
    "Error",
    "Exception",
    "Warning",
    "Exit",
    "Interrupt",
    "Timeout",
    "Fault",
    "Abort",
    "Killed",
];

struct AggRegexes {
    mailbox_corr: Regex,
    coalesce_prefix: Regex,
    url: Regex,
    path: Regex,
    uuid: Regex,
    hex: Regex,
    num: Regex,
    ws: Regex,
    header: Regex,
    manager_header: Regex,
    console_header: Regex,
    utc_header: Regex,
    frame: Regex,
    exc_token: Regex,
}

fn regexes() -> &'static AggRegexes {
    static RE: OnceLock<AggRegexes> = OnceLock::new();
    RE.get_or_init(|| AggRegexes {
        mailbox_corr: Regex::new(
            r"^\[mailbox-correlation owner=[A-Za-z0-9_.:-]{1,256} conversation=[A-Za-z0-9_.:-]{1,256} run=[A-Za-z0-9_.:-]{1,256}(?: attempt=[A-Za-z0-9_.:-]{1,256} pid=(?:[0-9]{1,19}|-))?\] ",
        )
        .expect("mailbox_corr regex"),
        coalesce_prefix: Regex::new(
            r"^\[coalesced \d+ identical occurrences; window_total=\d+\]\s*",
        )
        .expect("coalesce_prefix regex"),
        url: Regex::new(r"https?://\S+").expect("url regex"),
        path: Regex::new(r"(?:/[\w.\-]+){2,}").expect("path regex"),
        uuid: Regex::new(
            r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b",
        )
        .expect("uuid regex"),
        hex: Regex::new(r"\b[0-9a-fA-F]{6,}(?:-\d+)*\b").expect("hex regex"),
        num: Regex::new(r"\d+").expect("num regex"),
        ws: Regex::new(r"\s+").expect("ws regex"),
        header: Regex::new(
            r"^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}) \[(\w+)\] ([\w.\-]+) \[[^\]]*\]: (.*)$",
        )
        .expect("header regex"),
        // Manager (`server-manager.log`) layout:
        // `YYYY-MM-DD HH:MM:SS,mmm LEVEL [logger] message`.
        manager_header: Regex::new(
            r"^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}),(\d{3}) ([A-Za-z]+) \[([^\]]+)\] (.*)$",
        )
        .expect("manager_header regex"),
        // Structured server console line: `ts=<epoch_seconds> level=LEVEL rest`.
        console_header: Regex::new(r"^ts=(\d{1,19}) level=([A-Za-z]+) (.*)$")
            .expect("console_header regex"),
        // UTC-Z layout (`native-storage-host.log` text lines):
        // `YYYY-MM-DDTHH:MM:SS(.mmm)?Z LEVEL [logger] message`.
        utc_header: Regex::new(
            r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?Z) ([A-Za-z]+) (?:\[([^\]]+)\] )?(.*)$",
        )
        .expect("utc_header regex"),
        frame: Regex::new(r#"File "([^"]+)", line \d+, in (\S+)"#).expect("frame regex"),
        exc_token: Regex::new(r"^([A-Za-z_][\w.]*)").expect("exc_token regex"),
    })
}

use tofu_bytes_util::truncate_chars;

fn value_or_empty_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_u64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Array(a)) if a.is_empty() => String::new(),
        Some(Value::Object(o)) if o.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

fn replace_long_quoted(text: &str) -> String {
    if !text.contains('"') && !text.contains('\'') {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < n {
        let ch = chars[i];
        if (ch == '"' || ch == '\'') && i + 81 < n {
            let mut found = None;
            for (j, &c) in chars.iter().enumerate().skip(i + 81) {
                if c == ch {
                    found = Some(j);
                    break;
                }
            }
            if let Some(close_idx) = found {
                out.push_str("'<payload>'");
                i = close_idx + 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn normalize_template(first_line: &str) -> String {
    let re = regexes();
    let s = re.mailbox_corr.replace(first_line, "");
    let s = re.coalesce_prefix.replace(&s, "");
    let s = replace_long_quoted(&s);
    let s = re.url.replace_all(&s, "<url>");
    let s = re.path.replace_all(&s, "<path>");
    let s = re.uuid.replace_all(&s, "<uuid>");
    let s = re.hex.replace_all(&s, "<hex>");
    let s = re.num.replace_all(&s, "<n>");
    let s = re.ws.replace_all(&s, " ");
    truncate_chars(s.trim(), TEMPLATE_MAX)
}

fn exc_signature(text: &str) -> String {
    if !text.contains("Traceback (most recent call last)") {
        return String::new();
    }
    let re = regexes();
    let mut frame_sig = String::new();
    if let Some(cap) = re.frame.captures_iter(text).last() {
        let path = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let func = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let normalized = path.replace('\\', "/");
        let base = normalized.rsplit('/').next().unwrap_or("");
        frame_sig = format!("{base}:{func}");
    }
    let mut exc_type = String::new();
    for line in text.trim().lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(cap) = re.exc_token.captures(trimmed) {
            let token = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            if EXC_SUFFIXES.iter().any(|sfx| token.contains(sfx)) {
                exc_type = token.to_string();
            }
        }
        break;
    }
    if exc_type.is_empty() && frame_sig.is_empty() {
        return String::new();
    }
    let left = if exc_type.is_empty() { "?" } else { &exc_type };
    let right = if frame_sig.is_empty() {
        "?"
    } else {
        &frame_sig
    };
    format!("{left}@{right}")
}

pub(super) fn fingerprint_text(
    level: &str,
    logger_name: &str,
    full_text: &str,
    exc_sig_override: Option<&str>,
) -> (String, String) {
    let first_line = full_text.split('\n').next().unwrap_or("");
    let template = normalize_template(first_line);
    let sig = match exc_sig_override {
        Some(override_sig) => override_sig.to_string(),
        None => exc_signature(full_text),
    };
    let raw = format!("{level}|{logger_name}|{template}|{sig}");
    let digest = Sha1::digest(raw.as_bytes());
    let fp = hex::encode(digest)[..16].to_string();
    let display = if sig.is_empty() {
        template
    } else {
        format!("{template} [{sig}]")
    };
    (fp, display)
}

pub(super) fn incident_fingerprint(entry: &Map<String, Value>) -> (String, Option<String>) {
    let persisted = value_or_empty_str(entry.get("fingerprint"));
    if !persisted.is_empty() {
        return (persisted, None);
    }
    let level = value_or_empty_str(entry.get("level"));
    let level = if level.is_empty() { "WARNING" } else { &level };
    let logger = value_or_empty_str(entry.get("logger"));
    let logger = if logger.is_empty() {
        "unknown"
    } else {
        &logger
    };
    let sample = value_or_empty_str(entry.get("sample"));
    let text = if sample.is_empty() {
        value_or_empty_str(entry.get("template"))
    } else {
        sample
    };
    let (fingerprint, template) = fingerprint_text(level, logger, &text, None);
    (fingerprint, Some(template))
}

fn parse_local_log_ts_ms(ts_str: &str) -> i64 {
    let Ok(naive) = NaiveDateTime::parse_from_str(ts_str, "%Y-%m-%d %H:%M:%S") else {
        return 0;
    };
    match Local.from_local_datetime(&naive).earliest() {
        Some(dt) => dt.timestamp() * 1000,
        None => 0,
    }
}

/// Normalize a level token from any managed stream (`warn`/`WARN`/`warning`,
/// `error`, `critical`, ...) onto the diagnostics level vocabulary.
fn normalize_log_level(raw: &str) -> String {
    match raw.trim().to_ascii_uppercase().as_str() {
        "" => "INFO".to_string(),
        "WARN" | "WARNING" => "WARNING".to_string(),
        "TRACE" | "DEBUG" => "DEBUG".to_string(),
        "INFO" | "INFORMATION" => "INFO".to_string(),
        "ERROR" | "ERR" => "ERROR".to_string(),
        "CRITICAL" | "FATAL" | "PANIC" => "CRITICAL".to_string(),
        other => other.to_string(),
    }
}

fn parse_epoch_secs_ms(raw: &str) -> i64 {
    raw.trim()
        .parse::<i64>()
        .ok()
        .and_then(|secs| secs.checked_mul(1000))
        .unwrap_or(0)
}

fn parse_rfc3339_utc_ms(raw: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0)
}

/// One recognized log header line from any managed stream.
struct ParsedHeader {
    level: String,
    logger: String,
    message: String,
    ts_ms: i64,
}

fn parse_console_header(line: &str) -> Option<ParsedHeader> {
    let cap = regexes().console_header.captures(line)?;
    let rest = cap.get(3).map(|m| m.as_str()).unwrap_or("");
    let logger = rest
        .split_whitespace()
        .next()
        .and_then(|tok| tok.strip_prefix("event="))
        .filter(|ev| !ev.is_empty())
        .map(|ev| {
            ev.split('.')
                .next()
                .filter(|root| !root.is_empty())
                .unwrap_or("tofu-server")
                .to_string()
        })
        .unwrap_or_else(|| "tofu-server".to_string());
    Some(ParsedHeader {
        ts_ms: parse_epoch_secs_ms(cap.get(1).map(|m| m.as_str()).unwrap_or("")),
        level: normalize_log_level(cap.get(2).map(|m| m.as_str()).unwrap_or("")),
        logger,
        message: rest.to_string(),
    })
}

fn is_engine_error_payload(message: &str) -> bool {
    message.contains("settled with error") || message.contains("panicked at")
}

/// Unwrap a `tofu-manager` console relay envelope
/// (`YYYY-MM-DD HH:MM:SS,mmm INFO [tofu-server|tofu-engine|tofu-db] <payload>`)
/// so inner structured severities (`level=ERROR`/`WARN`, engine JSON errors,
/// and `tofu-engine` settled-attempt errors) surface at their true level
/// instead of being buried as `INFO`.
fn unwrap_relayed_console_record(outer: ParsedHeader) -> ParsedHeader {
    if outer.level != "INFO"
        || !matches!(
            outer.logger.as_str(),
            "tofu-server" | "tofu-engine" | "tofu-db"
        )
    {
        return outer;
    }
    let payload = outer.message.trim_start();
    if let Some(mut inner) = parse_console_header(payload) {
        if outer.ts_ms > 0 {
            inner.ts_ms = outer.ts_ms;
        }
        return inner;
    }
    if let Some(mut inner) = parse_json_log_line(payload) {
        if inner.ts_ms <= 0 && outer.ts_ms > 0 {
            inner.ts_ms = outer.ts_ms;
        }
        return inner;
    }
    if outer.logger == "tofu-engine" && is_engine_error_payload(payload) {
        return ParsedHeader {
            level: "ERROR".to_string(),
            ..outer
        };
    }
    outer
}

fn parse_header_line(line: &str) -> Option<ParsedHeader> {
    let re = regexes();
    // Legacy layout: `YYYY-MM-DD HH:MM:SS [LEVEL] logger [thread]: message`.
    if let Some(cap) = re.header.captures(line) {
        return Some(ParsedHeader {
            ts_ms: parse_local_log_ts_ms(cap.get(1).map(|m| m.as_str()).unwrap_or("")),
            level: normalize_log_level(cap.get(2).map(|m| m.as_str()).unwrap_or("")),
            logger: cap.get(3).map(|m| m.as_str()).unwrap_or("").to_string(),
            message: cap.get(4).map(|m| m.as_str()).unwrap_or("").to_string(),
        });
    }
    // Manager layout: `YYYY-MM-DD HH:MM:SS,mmm LEVEL [logger] message`.
    if let Some(cap) = re.manager_header.captures(line) {
        let base = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let millis = cap
            .get(2)
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(0);
        let ts_ms = parse_local_log_ts_ms(base).checked_add(millis).unwrap_or(0);
        return Some(unwrap_relayed_console_record(ParsedHeader {
            ts_ms,
            level: normalize_log_level(cap.get(3).map(|m| m.as_str()).unwrap_or("")),
            logger: cap.get(4).map(|m| m.as_str()).unwrap_or("").to_string(),
            message: cap.get(5).map(|m| m.as_str()).unwrap_or("").to_string(),
        }));
    }
    // Server console structured layout: `ts=<epoch_secs> level=LEVEL event=...`.
    if let Some(parsed) = parse_console_header(line) {
        return Some(parsed);
    }
    // UTC-Z layout: `YYYY-MM-DDTHH:MM:SS(.mmm)?Z LEVEL [logger] message`.
    if let Some(cap) = re.utc_header.captures(line) {
        return Some(ParsedHeader {
            ts_ms: parse_rfc3339_utc_ms(cap.get(1).map(|m| m.as_str()).unwrap_or("")),
            level: normalize_log_level(cap.get(2).map(|m| m.as_str()).unwrap_or("")),
            logger: cap
                .get(3)
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| "native_storage_host".to_string()),
            message: cap.get(4).map(|m| m.as_str()).unwrap_or("").to_string(),
        });
    }
    None
}

/// Engine JSON record (`{"source":"tofu-db","timestamp":...,"level":...,
/// "target":...,"message":...}`) as written to `native-storage-host.log` and
/// raw engine lines mirrored into `server-console.log`.
fn parse_json_log_line(line: &str) -> Option<ParsedHeader> {
    if !line.starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    let obj = value.as_object()?;
    let ts_ms = obj
        .get("timestamp")
        .and_then(Value::as_str)
        .map(parse_rfc3339_utc_ms)
        .filter(|ms| *ms > 0)?;
    let level = normalize_log_level(obj.get("level").and_then(Value::as_str).unwrap_or(""));
    let logger = obj
        .get("target")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| obj.get("source").and_then(Value::as_str))
        .unwrap_or("log")
        .to_string();
    let message = obj
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| obj.get("event").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    if message.is_empty() {
        return None;
    }
    Some(ParsedHeader {
        level,
        logger,
        message,
        ts_ms,
    })
}

pub(super) fn replay_log_lines_slice(lines: &[String]) -> Vec<(String, String, String, i64)> {
    let mut out = Vec::new();
    let mut cur: Option<(String, String, i64, Vec<String>)> = None;

    let flush = |cur: &mut Option<(String, String, i64, Vec<String>)>,
                 out: &mut Vec<(String, String, String, i64)>| {
        if let Some((level, name, ts_ms, parts)) = cur.take() {
            out.push((level, name, parts.join("\n"), ts_ms));
        }
    };

    for raw in lines {
        let line = raw.trim_end_matches('\n');
        let parsed = parse_header_line(line).or_else(|| parse_json_log_line(line));
        if let Some(ParsedHeader {
            level,
            logger,
            message,
            ts_ms,
        }) = parsed
        {
            flush(&mut cur, &mut out);
            cur = Some((level, logger, ts_ms, vec![message]));
        } else if let Some((_, _, _, ref mut parts)) = cur {
            parts.push(line.to_string());
        }
    }
    flush(&mut cur, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_accepts_manager_legacy_console_and_utc_z_layouts() {
        let lines: Vec<String> = vec![
            "2026-12-18 13:10:26,971 WARNING [server_manager] worker restart failed for pid 42".to_string(),
            "second line of the same manager record".to_string(),
            "2026-12-18 13:10:27,100 INFO [supervisor] 127.0.0.1 \"GET /health HTTP/1.1\" 200 -".to_string(),
            "2026-12-18 13:11:00 [ERROR] fixture.legacy [MainThread]: Storage request 101 failed".to_string(),
            "ts=1797563448 level=WARN event=server.timer_recovery report=\"{\\\"service\\\":\\\"tofu-server\\\"}\"".to_string(),
            "2026-12-18T05:12:13.507Z ERROR [tofu-db] step=mark_built roots=1 walked_pages=69178".to_string(),
            "{\"level\":\"error\",\"message\":\"operation=turn.create_pair code=turn_in_progress\",\"source\":\"tofu-db\",\"target\":\"request_error\",\"timestamp\":\"2026-12-18T05:12:17.500Z\"}".to_string(),
            "{\"level\":\"info\",\"message\":\"step=published source=derive publication=1288\",\"source\":\"tofu-db\",\"target\":\"catalog_locations\",\"timestamp\":\"2026-12-18T05:12:20.328+00:00\"}".to_string(),
        ];
        let parsed = replay_log_lines_slice(&lines);
        assert_eq!(parsed.len(), 7, "{parsed:?}");
        assert_eq!(parsed[0].0, "WARNING");
        assert_eq!(parsed[0].1, "server_manager");
        assert_eq!(
            parsed[0].2,
            "worker restart failed for pid 42\nsecond line of the same manager record"
        );
        assert!(parsed[0].3 > 0);
        assert_eq!(parsed[1].1, "supervisor");
        assert_eq!(parsed[2].0, "ERROR");
        assert_eq!(parsed[2].1, "fixture.legacy");
        assert_eq!(parsed[3].0, "WARNING");
        assert_eq!(parsed[3].1, "server");
        assert!(parsed[3].3 == 1_797_563_448_000);
        assert_eq!(parsed[4].1, "tofu-db");
        assert!(parsed[4].3 > 0);
        assert_eq!(parsed[5].0, "ERROR");
        assert_eq!(parsed[5].1, "request_error");
        assert_eq!(parsed[6].1, "catalog_locations");
        assert!(parsed[6].3 > 0);
    }

    #[test]
    fn replay_unwraps_manager_relayed_console_errors_from_info_envelope() {
        let lines: Vec<String> = vec![
            "2026-12-21 11:03:27,106 INFO [tofu-server] ts=1797822207 level=ERROR event=http.request_error request_id=261618-2422 method=POST route=/api/v4/translate status=502 error_code=bad_gateway".to_string(),
            "2026-12-21 11:56:01,855 INFO [tofu-server] ts=1797825361 level=WARN event=http.request_error request_id=0ce86fcf064c method=GET route=/static/vite/assets/x.js status=404".to_string(),
            "2026-12-21 12:27:09,063 INFO [tofu-engine] tofu-engine serve: attempt 1b066754-e178-4f02-8293-908f24c49674 settled with error owner=1 conversation_id=mxwrpfi9t6o21w turn_id=dc627a91-c2f7-4529-94a8-8b98072b10e9 kind=internal detail=unsupported engine replay metadata".to_string(),
            "2026-12-21 12:27:10,000 INFO [tofu-engine] tofu-engine serve: event=worker.settled owner=1 target_state=completed".to_string(),
            "2026-12-21 12:27:11,000 INFO [tofu-db] {\"level\":\"error\",\"message\":\"operation=turn.create_pair code=turn_in_progress\",\"source\":\"tofu-db\",\"target\":\"request_error\",\"timestamp\":\"2026-12-21T04:27:11.000+00:00\"}".to_string(),
        ];
        let parsed = replay_log_lines_slice(&lines);
        assert_eq!(parsed.len(), 5, "{parsed:?}");
        assert_eq!(parsed[0].0, "ERROR");
        assert_eq!(parsed[0].1, "http");
        assert!(parsed[0].2.starts_with("event=http.request_error "));
        assert_eq!(parsed[1].0, "WARNING");
        assert_eq!(parsed[1].1, "http");
        assert_eq!(parsed[2].0, "ERROR");
        assert_eq!(parsed[2].1, "tofu-engine");
        assert!(parsed[2].2.contains("settled with error"));
        assert_eq!(parsed[3].0, "INFO");
        assert_eq!(parsed[3].1, "tofu-engine");
        assert_eq!(parsed[4].0, "ERROR");
        assert_eq!(parsed[4].1, "request_error");
    }
}
