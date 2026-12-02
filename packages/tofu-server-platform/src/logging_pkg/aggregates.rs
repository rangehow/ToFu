#![forbid(unsafe_code)]
//! Log fingerprinting, normalization, offline replay, storage row sanitization,
//! and flusher backoff math (`lib/logging_pkg/log_aggregates.py`).

use crate::error::{RpcError, RpcResult};
use crate::logging_pkg::common::{
    bounded_int_val, format_python_utc_iso_ms, truncate_chars, value_or_empty_str,
};
use chrono::{Local, NaiveDateTime, TimeZone};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::sync::OnceLock;

pub const TEMPLATE_MAX: usize = 200;
pub const SAMPLE_MAX: usize = 2000;
pub const TTL_SWEEP_INTERVAL_SEC: f64 = 3600.0;
pub const FLUSH_BACKOFF_MAX_SEC: f64 = 300.0;
pub const OVERFLOW_FP: &str = "overflow";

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

/// Exact port of `re.sub(r'''(["'])[\s\S]{80,}?\1''', "'<payload>'", text)` without
/// regex backreferences.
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

pub fn normalize_template(first_line: &str) -> String {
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

pub fn exc_signature(text: &str) -> String {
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

pub fn fingerprint_text(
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

fn parse_local_log_ts_ms(ts_str: &str) -> i64 {
    let Ok(naive) = NaiveDateTime::parse_from_str(ts_str, "%Y-%m-%d %H:%M:%S") else {
        return 0;
    };
    match Local.from_local_datetime(&naive).earliest() {
        Some(dt) => dt.timestamp() * 1000,
        None => 0,
    }
}

pub fn replay_log_lines_slice(lines: &[String]) -> Vec<(String, String, String, i64)> {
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

fn split_physical_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0;
    for (idx, b) in text.as_bytes().iter().enumerate() {
        if *b == b'\n' {
            out.push(text[start..idx].to_string());
            start = idx + 1;
        }
    }
    if start < text.len() {
        out.push(text[start..].to_string());
    }
    out
}

#[derive(Debug, Clone)]
struct AggRow {
    fingerprint: String,
    level: String,
    logger: String,
    template: String,
    sample: String,
    count: i64,
    first_seen: i64,
    last_seen: i64,
}

impl AggRow {
    fn to_json(&self) -> Value {
        json!({
            "fingerprint": self.fingerprint,
            "level": self.level,
            "logger": self.logger,
            "template": self.template,
            "sample": self.sample,
            "count": self.count,
            "first_seen": self.first_seen,
            "last_seen": self.last_seen,
        })
    }
}

#[derive(Debug, Default)]
pub struct AggregateStoreMap {
    stores: HashMap<u64, HashMap<String, AggRow>>,
}

impl AggregateStoreMap {
    #[allow(clippy::too_many_arguments)]
    pub fn add(
        &mut self,
        store_id: u64,
        cap: usize,
        fp: &str,
        level: &str,
        logger_name: &str,
        template: &str,
        sample: &str,
        ts_ms: i64,
        occurrences: i64,
    ) -> bool {
        let occ = occurrences.clamp(1, 1_000_000_000);
        let rows = self.stores.entry(store_id).or_default();
        let became_nonempty = rows.is_empty();
        let mut eff_fp = fp.to_string();
        let mut eff_level = level.to_string();
        let mut eff_logger = logger_name.to_string();
        let mut eff_template = template.to_string();
        if !rows.contains_key(&eff_fp) && rows.len() >= cap {
            eff_fp = OVERFLOW_FP.to_string();
            eff_level = "*".to_string();
            eff_logger = "*".to_string();
            eff_template = "<overflow: too many distinct fingerprints>".to_string();
        }
        let bounded_sample = truncate_chars(sample, SAMPLE_MAX);
        rows.entry(eff_fp.clone())
            .and_modify(|row| {
                row.count += occ;
                row.last_seen = row.last_seen.max(ts_ms);
                row.first_seen = row.first_seen.min(ts_ms);
                row.sample = bounded_sample.clone();
            })
            .or_insert_with(|| AggRow {
                fingerprint: eff_fp,
                level: eff_level,
                logger: eff_logger,
                template: eff_template,
                sample: bounded_sample,
                count: occ,
                first_seen: ts_ms,
                last_seen: ts_ms,
            });
        became_nonempty
    }

    pub fn snapshot(&mut self, store_id: u64) -> Vec<Value> {
        self.stores
            .remove(&store_id)
            .map(|rows| rows.into_values().map(|r| r.to_json()).collect())
            .unwrap_or_default()
    }

    pub fn requeue(&mut self, store_id: u64, cap: usize, incoming: &[Value]) {
        if incoming.is_empty() {
            return;
        }
        let rows = self.stores.entry(store_id).or_default();
        for r in incoming {
            let fp = value_or_empty_str(r.get("fingerprint"));
            if fp.is_empty() {
                continue;
            }
            let count = bounded_int_val(r.get("count"), 1, 1, 1_000_000_000) as i64;
            let first_seen =
                bounded_int_val(r.get("first_seen"), 0, i64::MIN as i128, i64::MAX as i128) as i64;
            let last_seen =
                bounded_int_val(r.get("last_seen"), 0, i64::MIN as i128, i64::MAX as i128) as i64;
            if let Some(cur) = rows.get_mut(&fp) {
                cur.count += count;
                cur.last_seen = cur.last_seen.max(last_seen);
                cur.first_seen = cur.first_seen.min(first_seen);
            } else if rows.len() < cap {
                rows.insert(
                    fp.clone(),
                    AggRow {
                        fingerprint: fp,
                        level: value_or_empty_str(r.get("level")),
                        logger: value_or_empty_str(r.get("logger")),
                        template: value_or_empty_str(r.get("template")),
                        sample: truncate_chars(&value_or_empty_str(r.get("sample")), SAMPLE_MAX),
                        count,
                        first_seen,
                        last_seen,
                    },
                );
            }
        }
    }

    pub fn len(&self, store_id: u64) -> usize {
        self.stores.get(&store_id).map(HashMap::len).unwrap_or(0)
    }
}

fn replay_files_into_store(
    stores: &mut AggregateStoreMap,
    store_id: u64,
    cap: usize,
    paths: &[String],
) -> RpcResult<Value> {
    let mut total_lines: usize = 0;
    let mut total_records: usize = 0;

    for path in paths {
        let raw = fs::read(path).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                RpcError::file_not_found(format!("No such file or directory: '{path}'"))
            } else {
                RpcError::os_error(format!("{path}: {err}"))
            }
        })?;
        let content = String::from_utf8_lossy(&raw);
        let lines = split_physical_lines(&content);
        total_lines += lines.len();
        for (level, name, text, ts_ms) in replay_log_lines_slice(&lines) {
            let (fp, template) = fingerprint_text(&level, &name, &text, None);
            stores.add(
                store_id, cap, &fp, &level, &name, &template, &text, ts_ms, 1,
            );
            total_records += 1;
        }
    }

    Ok(json!({
        "paths": paths,
        "total_lines": total_lines,
        "total_records": total_records,
        "unique_fingerprints": stores.len(store_id),
    }))
}

fn sanitize_storage_row(row: &Value) -> Value {
    let fp_raw = value_or_empty_str(row.get("fingerprint"));
    let fp = truncate_chars(
        if fp_raw.is_empty() {
            OVERFLOW_FP
        } else {
            &fp_raw
        },
        64,
    );
    let level_raw = value_or_empty_str(row.get("level"));
    let level = truncate_chars(
        if level_raw.is_empty() {
            "WARNING"
        } else {
            &level_raw
        },
        32,
    );
    let logger = truncate_chars(&value_or_empty_str(row.get("logger")), 256);
    let template = truncate_chars(&value_or_empty_str(row.get("template")), TEMPLATE_MAX);
    let sample = truncate_chars(&value_or_empty_str(row.get("sample")), SAMPLE_MAX);
    let count = bounded_int_val(row.get("count"), 1, 1, 1_000_000_000) as i64;
    let first_seen = bounded_int_val(row.get("first_seen"), 0, 0, i64::MAX as i128) as i64;
    let last_seen = bounded_int_val(row.get("last_seen"), 0, 0, i64::MAX as i128) as i64;
    json!({
        "fingerprint": fp,
        "level": level,
        "logger": logger,
        "template": template,
        "sample": sample,
        "count": count,
        "first_seen": first_seen,
        "last_seen": last_seen,
    })
}

fn sanitize_and_chunk_rows(rows: &[Value], chunk_size: usize) -> Vec<Vec<Value>> {
    let size = chunk_size.max(1);
    let sanitized: Vec<Value> = rows.iter().map(sanitize_storage_row).collect();
    sanitized.chunks(size).map(|c| c.to_vec()).collect()
}

fn next_flush_delay(current: f64, base: f64, ok: bool) -> f64 {
    if ok {
        base
    } else {
        (current * 2.0)
            .max(base)
            .min(base.max(FLUSH_BACKOFF_MAX_SEC))
    }
}

fn idle_flush_delay(now: f64, last_sweep_at: f64, base: f64) -> f64 {
    if last_sweep_at <= 0.0 {
        return base;
    }
    let remaining = TTL_SWEEP_INTERVAL_SEC - (now - last_sweep_at).max(0.0);
    base.max(remaining)
}

fn project_query_rows(rows: &[Value], total_rows: i64, total_events: i64) -> Value {
    let items: Vec<Value> = rows
        .iter()
        .map(|r| {
            let first_seen =
                bounded_int_val(r.get("first_seen"), 0, i64::MIN as i128, i64::MAX as i128) as i64;
            let last_seen =
                bounded_int_val(r.get("last_seen"), 0, i64::MIN as i128, i64::MAX as i128) as i64;
            let mut obj = Map::new();
            obj.insert(
                "fingerprint".to_string(),
                r.get("fingerprint").cloned().unwrap_or(Value::Null),
            );
            obj.insert(
                "level".to_string(),
                r.get("level").cloned().unwrap_or(Value::Null),
            );
            obj.insert(
                "logger".to_string(),
                r.get("logger").cloned().unwrap_or(Value::Null),
            );
            obj.insert(
                "template".to_string(),
                r.get("template").cloned().unwrap_or(Value::Null),
            );
            obj.insert(
                "sample".to_string(),
                r.get("sample").cloned().unwrap_or(Value::Null),
            );
            obj.insert(
                "count".to_string(),
                r.get("count").cloned().unwrap_or(Value::Null),
            );
            obj.insert("first_seen".to_string(), json!(first_seen));
            obj.insert("last_seen".to_string(), json!(last_seen));
            obj.insert(
                "first_seen_iso".to_string(),
                Value::String(format_python_utc_iso_ms(first_seen)),
            );
            obj.insert(
                "last_seen_iso".to_string(),
                Value::String(format_python_utc_iso_ms(last_seen)),
            );
            Value::Object(obj)
        })
        .collect();
    json!({
        "items": items,
        "total_rows": total_rows,
        "total_events": total_events,
    })
}

fn format_cli_report(
    paths: &[String],
    total_lines: i64,
    total_records: i64,
    unique_fingerprints: i64,
    rows: &[Value],
    top: usize,
) -> String {
    let mut sorted: Vec<&Value> = rows.iter().collect();
    sorted.sort_by(|a, b| {
        let ca = a.get("count").and_then(Value::as_i64).unwrap_or(0);
        let cb = b.get("count").and_then(Value::as_i64).unwrap_or(0);
        cb.cmp(&ca)
    });
    let mut out = String::new();
    out.push_str(&format!("files={}\n", paths.join(",")));
    out.push_str(&format!("physical lines : {total_lines}\n"));
    out.push_str(&format!(
        "records        : {total_records} (continuation lines attached)\n"
    ));
    out.push_str(&format!("fingerprints   : {unique_fingerprints}\n"));
    if total_records > 0 {
        let top_sum: i64 = sorted
            .iter()
            .take(top)
            .map(|r| r.get("count").and_then(Value::as_i64).unwrap_or(0))
            .sum();
        let pct = 100.0 * (top_sum as f64) / (total_records as f64);
        out.push_str(&format!(
            "top-{top} coverage: {top_sum}/{total_records} = {pct:.1}%\n"
        ));
    }
    out.push('\n');
    for r in sorted.iter().take(top) {
        let count = r.get("count").and_then(Value::as_i64).unwrap_or(0);
        let level = r.get("level").and_then(Value::as_str).unwrap_or("");
        let logger = r.get("logger").and_then(Value::as_str).unwrap_or("");
        let tmpl = truncate_chars(r.get("template").and_then(Value::as_str).unwrap_or(""), 150);
        out.push_str(&format!("{count:6}  {level} | {logger} | {tmpl}\n"));
    }
    out
}

pub fn dispatch(stores: &mut AggregateStoreMap, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "logging_pkg.aggregates_normalize_template" => {
            let line = payload
                .get("first_line")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(Value::String(normalize_template(line)))
        }
        "logging_pkg.aggregates_exc_signature" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(Value::String(exc_signature(text)))
        }
        "logging_pkg.aggregates_fingerprint" => {
            let level = payload.get("level").and_then(Value::as_str).unwrap_or("");
            let logger_name = payload
                .get("logger_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let full_text = payload
                .get("full_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let exc_override = payload.get("exc_sig_override").and_then(Value::as_str);
            let (fp, display) = fingerprint_text(level, logger_name, full_text, exc_override);
            Ok(json!({ "fingerprint": fp, "template": display }))
        }
        "logging_pkg.aggregates_store_add" => {
            let store_id = payload
                .get("store_id")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing store_id"))?;
            let cap = payload.get("cap").and_then(Value::as_u64).unwrap_or(20_000) as usize;
            let fp = payload.get("fp").and_then(Value::as_str).unwrap_or("");
            let level = payload.get("level").and_then(Value::as_str).unwrap_or("");
            let logger_name = payload
                .get("logger_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let template = payload
                .get("template")
                .and_then(Value::as_str)
                .unwrap_or("");
            let sample = payload.get("sample").and_then(Value::as_str).unwrap_or("");
            let ts_ms =
                bounded_int_val(payload.get("ts_ms"), 0, i64::MIN as i128, i64::MAX as i128) as i64;
            let occurrences =
                bounded_int_val(payload.get("occurrences"), 1, 1, 1_000_000_000) as i64;
            Ok(json!(stores.add(
                store_id,
                cap,
                fp,
                level,
                logger_name,
                template,
                sample,
                ts_ms,
                occurrences,
            )))
        }
        "logging_pkg.aggregates_store_snapshot" => {
            let store_id = payload
                .get("store_id")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing store_id"))?;
            Ok(Value::Array(stores.snapshot(store_id)))
        }
        "logging_pkg.aggregates_store_requeue" => {
            let store_id = payload
                .get("store_id")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing store_id"))?;
            let cap = payload.get("cap").and_then(Value::as_u64).unwrap_or(20_000) as usize;
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            stores.requeue(store_id, cap, rows);
            Ok(Value::Null)
        }
        "logging_pkg.aggregates_store_len" => {
            let store_id = payload
                .get("store_id")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing store_id"))?;
            Ok(json!(stores.len(store_id)))
        }
        "logging_pkg.aggregates_sanitize_row" => {
            let row = payload.get("row").unwrap_or(&Value::Null);
            Ok(sanitize_storage_row(row))
        }
        "logging_pkg.aggregates_sanitize_chunks" => {
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let chunk_size = payload
                .get("chunk_size")
                .and_then(Value::as_u64)
                .unwrap_or(500) as usize;
            Ok(json!(sanitize_and_chunk_rows(rows, chunk_size)))
        }
        "logging_pkg.aggregates_replay_lines" => {
            let lines: Vec<String> = payload
                .get("lines")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| v.as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default();
            let records: Vec<Value> = replay_log_lines_slice(&lines)
                .into_iter()
                .map(|(level, name, text, ts_ms)| json!([level, name, text, ts_ms]))
                .collect();
            Ok(Value::Array(records))
        }
        "logging_pkg.aggregates_replay_into_store" => {
            let store_id = payload
                .get("store_id")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value_error("missing store_id"))?;
            let paths: Vec<String> = payload
                .get("paths")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let cap = payload.get("cap").and_then(Value::as_u64).unwrap_or(20_000) as usize;
            replay_files_into_store(stores, store_id, cap, &paths)
        }
        "logging_pkg.aggregates_next_flush_delay" => {
            let current = payload
                .get("current")
                .and_then(Value::as_f64)
                .unwrap_or(15.0);
            let base = payload.get("base").and_then(Value::as_f64).unwrap_or(15.0);
            let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
            Ok(json!(next_flush_delay(current, base, ok)))
        }
        "logging_pkg.aggregates_idle_flush_delay" => {
            let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
            let last_sweep_at = payload
                .get("last_sweep_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let base = payload.get("base").and_then(Value::as_f64).unwrap_or(15.0);
            Ok(json!(idle_flush_delay(now, last_sweep_at, base)))
        }
        "logging_pkg.aggregates_project_query" => {
            let rows = payload
                .get("items")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let total_rows =
                bounded_int_val(payload.get("total_rows"), 0, 0, i64::MAX as i128) as i64;
            let total_events =
                bounded_int_val(payload.get("total_events"), 0, 0, i64::MAX as i128) as i64;
            Ok(project_query_rows(rows, total_rows, total_events))
        }
        "logging_pkg.aggregates_format_cli" => {
            let paths: Vec<String> = payload
                .get("paths")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let total_lines = payload
                .get("total_lines")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let total_records = payload
                .get("total_records")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let unique_fingerprints = payload
                .get("unique_fingerprints")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let rows = payload
                .get("rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let top = payload.get("top").and_then(Value::as_u64).unwrap_or(15) as usize;
            Ok(Value::String(format_cli_report(
                &paths,
                total_lines,
                total_records,
                unique_fingerprints,
                rows,
                top,
            )))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown aggregates op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_uuid_url_path_hex_and_long_quotes() {
        let (_, t1) = fingerprint_text(
            "ERROR",
            "lib.x",
            "fetch https://a.b/c?d=1 via /mnt/data/x/y failed 3 times id=deadbeef",
            None,
        );
        let (_, t2) = fingerprint_text(
            "ERROR",
            "lib.x",
            "fetch https://z.z/q via /opt/other/path failed 9 times id=123456",
            None,
        );
        assert_eq!(t1, t2);
        let long_q = format!("msg \"{}\" end", "a".repeat(85));
        assert_eq!(normalize_template(&long_q), "msg '<payload>' end");
    }

    #[test]
    fn exc_signature_extracts_deepest_frame_and_type() {
        let tb = "boom\nTraceback (most recent call last):\n  File \"/a/b/c.py\", line 10, in go\n    fail()\nKeyError: 404";
        assert_eq!(exc_signature(tb), "KeyError@c.py:go");
        let (fp1, _) = fingerprint_text("ERROR", "lib.x", tb, None);
        let (fp2, _) = fingerprint_text("ERROR", "lib.x", tb, Some(""));
        assert_ne!(fp1, fp2);
    }

    #[test]
    fn replay_attaches_continuations_and_drops_leading_orphans() {
        let lines = vec![
            "  File \"/orphan.py\", line 1, in <module>\n".to_string(),
            "2026-08-06 10:00:00 [ERROR] lib.foo [Thread-1]: boom\n".to_string(),
            "Traceback (most recent call last):\n".to_string(),
            "KeyError: 404\n".to_string(),
            "2026-08-06 10:00:01 [WARNING] lib.bar [Main]: next\n".to_string(),
        ];
        let records = replay_log_lines_slice(&lines);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].0, "ERROR");
        assert!(records[0].2.ends_with("KeyError: 404"));
        assert_eq!(records[1].0, "WARNING");
    }
}
