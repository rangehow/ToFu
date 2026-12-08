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
        frame: Regex::new(r#"File "([^"]+)", line \d+, in (\S+)"#).expect("frame regex"),
        exc_token: Regex::new(r"^([A-Za-z_][\w.]*)").expect("exc_token regex"),
    })
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => text[..idx].to_string(),
        None => text.to_string(),
    }
}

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

pub(super) fn replay_log_lines_slice(lines: &[String]) -> Vec<(String, String, String, i64)> {
    let re = regexes();
    let mut out = Vec::new();
    let mut cur: Option<(String, String, i64, Vec<String>)> = None;

    for raw in lines {
        let line = raw.trim_end_matches('\n');
        if let Some(cap) = re.header.captures(line) {
            if let Some((level, name, ts_ms, parts)) = cur.take() {
                out.push((level, name, parts.join("\n"), ts_ms));
            }
            let ts_str = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let level = cap.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
            let name = cap.get(3).map(|m| m.as_str()).unwrap_or("").to_string();
            let msg = cap.get(4).map(|m| m.as_str()).unwrap_or("").to_string();
            let ts_ms = parse_local_log_ts_ms(ts_str);
            cur = Some((level, name, ts_ms, vec![msg]));
        } else if let Some((_, _, _, ref mut parts)) = cur {
            parts.push(line.to_string());
        }
    }
    if let Some((level, name, ts_ms, parts)) = cur {
        out.push((level, name, parts.join("\n"), ts_ms));
    }
    out
}
