//! Native Rust handlers for log aggregates, differential log digest,
//! file-change extraction, and language detection
//! (mirrors `routes/api_v1/logs.py` + `lib/logging_pkg/{log_aggregates,log_signals}.py`
//! + `lib/tool_results/tool_changes.py` + `lib/text_lang/`):
//! - `GET` / `HEAD` `/api/v4/logs/aggregates` (`log_aggregate.query`, fail-open)
//! - `GET` / `HEAD` `/api/v4/logs/digest` (`log_aggregate.query` + `data/config/log_digest_baseline.json`;
//!   storage outage falls through cleanly to Python's incident-journal fallback)
//! - `POST` `/api/v4/messages/extract-file-changes` (pure stateless projection)
//! - `POST` `/api/v4/messages/extract-file-changes/batch` (pure batch projection)
//! - `POST` `/api/v4/text/detect-language` (Tier-0 script fast-path + heuristic;
//!   falls through cleanly when ambiguous text requests fastText Tier-1)
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/logs/client` (feeds Python's `FingerprintHandler` & `QueueListener`)
//! - `POST /api/v4/messages/cost[/batch]` (reads live in-process pricing tables)
//! - `POST /api/v4/logs/clean` & `GET /api/v4/logs/diagnostics` (complex regex/budgeted report)

use crate::auth::AuthContext;
use crate::routes::{
    civil_from_unix_secs, now_millis, parse_json_body, query_param, require_owner_id,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_json_response,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;

const VALID_LEVELS: [&str; 5] = ["DEBUG", "INFO", "WARNING", "ERROR", "CRITICAL"];
const VALID_SORTS: [&str; 3] = ["count", "last_seen", "level"];
const BASELINE_CAP: usize = 5_000;
const SAMPLE_EXCERPT: usize = 240;
const MIN_SPAN_HOURS: f64 = 1.0 / 60.0;
const ESCALATE_FLOOR_PER_HOUR: f64 = 6.0;
const RESOLVE_HOURS: f64 = 24.0;

const CHINESE_RATIO_THRESHOLD: f64 = 0.30;
const ENGLISH_RATIO_THRESHOLD: f64 = 0.55;
const MIN_CHARS_FOR_DETECTION: usize = 8;
const SCRIPT_FASTPATH_RATIO: f64 = 0.50;

enum LogsRoute {
    Aggregates,
    Digest,
    ExtractFileChanges,
    ExtractFileChangesBatch,
    DetectLanguage,
}

fn match_route(method: &Method, path: &str) -> Option<LogsRoute> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/logs/aggregates") => Some(LogsRoute::Aggregates),
        (&Method::GET | &Method::HEAD, "/api/v4/logs/digest") => Some(LogsRoute::Digest),
        (&Method::POST, "/api/v4/messages/extract-file-changes") => {
            Some(LogsRoute::ExtractFileChanges)
        }
        (&Method::POST, "/api/v4/messages/extract-file-changes/batch") => {
            Some(LogsRoute::ExtractFileChangesBatch)
        }
        (&Method::POST, "/api/v4/text/detect-language") => Some(LogsRoute::DetectLanguage),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        match_route(method, path),
        Some(
            LogsRoute::ExtractFileChanges
                | LogsRoute::ExtractFileChangesBatch
                | LogsRoute::DetectLanguage
        )
    )
}

/// Mirror Python `datetime.fromtimestamp(ms / 1000, timezone.utc).isoformat()`.
fn utc_iso_from_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let sub_ms = ms.rem_euclid(1000) as u32;
    let dt = civil_from_unix_secs(secs, sub_ms * 1000);
    format!("{}+00:00", dt.format_iso())
}

fn val_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn project_aggregate_row(r: &Map<String, Value>) -> Option<Value> {
    let fp = r.get("fingerprint")?.as_str()?;
    let level = r.get("level")?.as_str()?;
    let logger = r.get("logger")?.as_str()?;
    let template = r.get("template")?.as_str()?;
    let sample = r.get("sample")?.as_str()?;
    let count = val_i64(r.get("count"));
    let first_seen = val_i64(r.get("first_seen"));
    let last_seen = val_i64(r.get("last_seen"));
    Some(json!({
        "fingerprint": fp,
        "level": level,
        "logger": logger,
        "template": template,
        "sample": sample,
        "count": count,
        "first_seen": first_seen,
        "last_seen": last_seen,
        "first_seen_iso": utc_iso_from_ms(first_seen),
        "last_seen_iso": utc_iso_from_ms(last_seen),
    }))
}

fn snapshot_interval_sec() -> f64 {
    std::env::var("TOFU_LOG_DIGEST_SNAPSHOT_SEC")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.max(60.0))
        .unwrap_or(3600.0)
}

fn is_uuid_36(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (idx, &ch) in b.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !matches!(ch, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

fn is_lower_hex_len(s: &str, lo: usize, hi: usize) -> bool {
    s.len() >= lo && s.len() <= hi && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Mirror `lib/logging_pkg/log_signals.py:_sample_rid`.
fn sample_rid(sample: &str) -> String {
    // Pattern 1: `[rid:([0-9A-Za-z._-]{1,64})]`
    let mut rest = sample;
    while let Some(pos) = rest.find("[rid:") {
        let after = &rest[pos + 5..];
        if let Some(end) = after.find(']') {
            let cand = &after[..end];
            if !cand.is_empty()
                && cand.len() <= 64
                && cand
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                return cand.to_owned();
            }
        }
        rest = &rest[pos + 5..];
    }
    // Pattern 2: `[Task (<uuid>|[0-9a-f]{6,12})]`
    rest = sample;
    while let Some(pos) = rest.find("[Task ") {
        let after = &rest[pos + 6..];
        if let Some(end) = after.find(']') {
            let cand = &after[..end];
            if is_uuid_36(cand) || is_lower_hex_len(cand, 6, 12) {
                return cand.to_owned();
            }
        }
        rest = &rest[pos + 6..];
    }
    // Pattern 3: `[(<uuid>|[0-9a-f]{8}(?:-\d+)?)]`
    rest = sample;
    while let Some(pos) = rest.find('[') {
        let after = &rest[pos + 1..];
        if let Some(end) = after.find(']') {
            let cand = &after[..end];
            if is_uuid_36(cand) {
                return cand.to_owned();
            }
            if let Some((head, tail)) = cand.split_once('-') {
                if is_lower_hex_len(head, 8, 8)
                    && !tail.is_empty()
                    && tail.bytes().all(|b| b.is_ascii_digit())
                {
                    return cand.to_owned();
                }
            } else if is_lower_hex_len(cand, 8, 8) {
                return cand.to_owned();
            }
        }
        rest = &rest[pos + 1..];
    }
    String::new()
}

fn grep_hint(template: &str) -> String {
    let prefix = template.split('<').next().unwrap_or("").trim();
    if prefix.chars().count() >= 8 {
        prefix.chars().take(60).collect()
    } else {
        template.chars().take(60).collect()
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

// ── File-change extraction (mirrors `lib/tool_results/tool_changes.py`) ──

fn split_root(raw_path: &str) -> (String, String) {
    if raw_path.is_empty() || raw_path.starts_with('/') || raw_path.starts_with('~') {
        return (String::new(), raw_path.to_owned());
    }
    let Some(ci) = raw_path.find(':') else {
        return (String::new(), raw_path.to_owned());
    };
    if ci == 0 || ci >= 40 {
        return (String::new(), raw_path.to_owned());
    }
    if let Some(si) = raw_path.find('/') {
        if si < ci {
            return (String::new(), raw_path.to_owned());
        }
    }
    let rest = &raw_path[ci + 1..];
    let rel = if rest.is_empty() { "." } else { rest };
    (raw_path[..ci].to_owned(), rel.to_owned())
}

fn coerce_args(raw: Option<&Value>) -> Option<Map<String, Value>> {
    match raw? {
        Value::Object(m) => Some(m.clone()),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_object().cloned()),
        _ => None,
    }
}

struct FileChangeEntry {
    path: String,
    action: String,
    ok: bool,
    count: i64,
    pending: bool,
    root: String,
}

fn extract_file_changes(tool_rounds: &[Value]) -> Vec<Value> {
    let mut order: Vec<String> = Vec::new();
    let mut map: HashMap<String, FileChangeEntry> = HashMap::new();

    let mut set_entry = |raw_path: &str,
                         action: &str,
                         ok: bool,
                         count: i64,
                         pending: bool,
                         only_if_absent: bool| {
        let (root, path) = split_root(raw_path);
        let key = format!("{root}|{path}");
        if let Some(prev) = map.get_mut(&key) {
            if only_if_absent {
                return;
            }
            let new_ok = prev.ok && ok;
            let new_count = prev.count + count;
            let new_action = if prev.action == "created" && action == "written" {
                "created"
            } else {
                action
            };
            prev.ok = new_ok;
            prev.count = new_count;
            prev.action = new_action.to_owned();
            prev.pending = pending;
        } else {
            order.push(key.clone());
            map.insert(
                key,
                FileChangeEntry {
                    path,
                    action: action.to_owned(),
                    ok: ok && !action.is_empty(),
                    count,
                    pending,
                    root,
                },
            );
        }
    };

    for round_val in tool_rounds {
        let Some(round) = round_val.as_object() else {
            continue;
        };
        let tn = round.get("toolName").and_then(Value::as_str).unwrap_or("");
        let results = round
            .get("results")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        if tn == "run_command" && !results.is_empty() {
            if let Some(file_changes) = results[0]
                .as_object()
                .and_then(|m| m.get("fileChanges"))
                .and_then(Value::as_array)
            {
                for fc in file_changes {
                    let Some(obj) = fc.as_object() else {
                        continue;
                    };
                    let p = obj.get("path").and_then(Value::as_str).unwrap_or("");
                    if p.is_empty() {
                        continue;
                    }
                    let act = obj
                        .get("action")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("modified");
                    set_entry(p, act, true, 1, false, false);
                }
            }
            continue;
        }

        let is_diff = matches!(tn, "apply_diff" | "apply_diffs");
        let is_insert = matches!(tn, "insert_content" | "insert_contents");
        let is_unified_edit = tn == "edit_file";
        let is_write = tn == "write_file" || is_diff || is_insert || is_unified_edit;
        if !is_write {
            continue;
        }

        if results.is_empty() {
            if round.get("status").and_then(Value::as_str) == Some("searching") {
                if let Some(args) = coerce_args(round.get("toolArgs")) {
                    let batch_path = args.get("path").and_then(Value::as_str);
                    let mut paths: Vec<&str> = Vec::new();
                    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
                        for e in edits {
                            if let Some(eo) = e.as_object() {
                                if let Some(p) = eo
                                    .get("path")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .or(batch_path.filter(|s| !s.is_empty()))
                                {
                                    paths.push(p);
                                }
                            }
                        }
                    } else if let Some(bp) = batch_path.filter(|s| !s.is_empty()) {
                        paths.push(bp);
                    }
                    for p in paths {
                        let pending_action = if is_unified_edit {
                            "editing…"
                        } else if is_diff {
                            "patching…"
                        } else if is_insert {
                            "inserting…"
                        } else {
                            "writing…"
                        };
                        set_entry(p, pending_action, true, 0, true, true);
                    }
                }
            }
            continue;
        }

        let meta = results[0].as_object();
        let ok = meta
            .and_then(|m| m.get("writeOk"))
            .is_none_or(|v| *v != Value::Bool(false));

        if is_diff || is_insert || is_unified_edit {
            if let Some(args) = coerce_args(round.get("toolArgs")) {
                let batch_path = args.get("path").and_then(Value::as_str);
                if let Some(edits) = args.get("edits").and_then(Value::as_array) {
                    let mut handled = false;
                    for e in edits {
                        let Some(eo) = e.as_object() else {
                            continue;
                        };
                        let Some(edit_path) = eo
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .or(batch_path.filter(|s| !s.is_empty()))
                        else {
                            continue;
                        };
                        let action = if is_unified_edit {
                            let op = eo.get("operation").and_then(Value::as_str).unwrap_or("");
                            if op.starts_with("insert_") {
                                "inserted"
                            } else {
                                "patched"
                            }
                        } else if is_insert {
                            "inserted"
                        } else {
                            "patched"
                        };
                        set_entry(edit_path, action, ok, 1, false, false);
                        handled = true;
                    }
                    if handled {
                        continue;
                    }
                }
                if let Some(bp) = batch_path.filter(|s| !s.is_empty()) {
                    let action = if is_insert { "inserted" } else { "patched" };
                    set_entry(bp, action, ok, 1, false, false);
                    continue;
                }
            }
        }

        if tn == "write_file" {
            if let Some(args) = coerce_args(round.get("toolArgs")) {
                if let Some(p) = args
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let badge = meta
                        .and_then(|m| m.get("badge"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let action = if badge.contains("created") {
                        "created"
                    } else {
                        "written"
                    };
                    set_entry(p, action, ok, 1, false, false);
                    continue;
                }
            }
        }

        let mut title = meta
            .and_then(|m| m.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(rest) = title
            .strip_prefix('✅')
            .or_else(|| title.strip_prefix('❌'))
            .or_else(|| title.strip_prefix('📝'))
        {
            title = rest.trim_start();
        }
        if !title.is_empty() && title != tn {
            let action = if is_diff {
                "patched"
            } else if is_insert {
                "inserted"
            } else {
                "written"
            };
            set_entry(title, action, ok, 1, false, false);
        }
    }

    order
        .into_iter()
        .filter_map(|k| map.remove(&k))
        .map(|fc| {
            json!({
                "path": fc.path,
                "action": fc.action,
                "ok": fc.ok,
                "count": fc.count,
                "pending": fc.pending,
                "root": fc.root,
            })
        })
        .collect()
}

// ── Language detection (mirrors `lib/text_lang/`) ───────────────────────

fn is_cjk_char(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF)
}

fn is_latin_char(c: char) -> bool {
    c.is_ascii_alphabetic() || matches!(c as u32, 0x00C0..=0x024F)
}

fn non_ws_chars(text: &str) -> Vec<char> {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn cjk_ratio_from(chars: &[char]) -> f64 {
    if chars.len() < MIN_CHARS_FOR_DETECTION {
        return 0.0;
    }
    let count = chars.iter().filter(|&&c| is_cjk_char(c)).count();
    if count == 0 {
        0.0
    } else {
        count as f64 / chars.len() as f64
    }
}

fn latin_ratio_from(chars: &[char]) -> f64 {
    if chars.len() < MIN_CHARS_FOR_DETECTION {
        return 0.0;
    }
    let count = chars.iter().filter(|&&c| is_latin_char(c)).count();
    if count == 0 {
        0.0
    } else {
        count as f64 / chars.len() as f64
    }
}

fn guess_language_from(cjk: f64, latin: f64) -> &'static str {
    if cjk == 0.0 && latin == 0.0 {
        return "unknown";
    }
    if cjk >= CHINESE_RATIO_THRESHOLD && latin >= 0.30 {
        return "mixed";
    }
    if cjk >= CHINESE_RATIO_THRESHOLD {
        return "zh";
    }
    if latin >= ENGLISH_RATIO_THRESHOLD {
        return "en";
    }
    "unknown"
}

/// Mirror `lib/text_lang/_fasttext.py:detect_script`.
fn detect_script_from(chars: &[char]) -> Option<&'static str> {
    if chars.len() < MIN_CHARS_FOR_DETECTION {
        return None;
    }
    let total = chars.len() as f64;
    type ScriptCheck = (&'static str, fn(u32) -> bool);
    let checks: &[ScriptCheck] = &[
        ("ja", |u| matches!(u, 0x3040..=0x30FF)),
        ("ko", |u| matches!(u, 0xAC00..=0xD7A3 | 0x1100..=0x11FF)),
        ("zh", |u| matches!(u, 0x4E00..=0x9FFF | 0x3400..=0x4DBF)),
        ("ar", |u| matches!(u, 0x0600..=0x06FF | 0x0750..=0x077F)),
        ("he", |u| matches!(u, 0x0590..=0x05FF)),
        ("el", |u| matches!(u, 0x0370..=0x03FF)),
        ("ru", |u| matches!(u, 0x0400..=0x04FF)),
        ("th", |u| matches!(u, 0x0E00..=0x0E7F)),
        ("hi", |u| matches!(u, 0x0900..=0x097F)),
    ];
    for &(code, pred) in checks {
        let count = chars.iter().filter(|&&c| pred(c as u32)).count();
        if (count as f64) / total >= SCRIPT_FASTPATH_RATIO {
            return Some(code);
        }
    }
    None
}

fn fasttext_backend_enabled() -> bool {
    std::env::var("TOFU_LANGDETECT_BACKEND")
        .map(|s| s.trim().eq_ignore_ascii_case("fasttext"))
        .unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }

    match route {
        LogsRoute::Aggregates => {
            let level = query_param(query, "level")
                .map(|s| s.trim().to_ascii_uppercase())
                .unwrap_or_default();
            if !level.is_empty() && !VALID_LEVELS.contains(&level.as_str()) {
                return Some(v4_bad_request(method, "invalid level", path, request_id));
            }
            let sort = query_param(query, "sort")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "count".to_owned());
            if !VALID_SORTS.contains(&sort.as_str()) {
                return Some(v4_bad_request(
                    method,
                    "invalid sort (count|last_seen|level)",
                    path,
                    request_id,
                ));
            }
            let limit: i64 = match query_param(query, "limit").filter(|s| !s.is_empty()) {
                None => 100,
                Some(raw) => match raw.trim().parse::<i64>() {
                    Ok(n) => n.clamp(1, 500),
                    Err(_) => {
                        return Some(v4_bad_request(method, "invalid limit", path, request_id));
                    }
                },
            };
            let q: String = query_param(query, "q")
                .unwrap_or_default()
                .chars()
                .take(100)
                .collect();

            let mut payload = Map::new();
            payload.insert("level".to_owned(), Value::String(level));
            payload.insert("sort".to_owned(), Value::String(sort));
            payload.insert("limit".to_owned(), Value::from(limit));
            payload.insert("q".to_owned(), Value::String(q));

            let data = match routes.query("log_aggregate.query", payload).await {
                Ok(raw) => {
                    let rows = raw
                        .get("items")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let items: Vec<Value> = rows
                        .iter()
                        .filter_map(|r| r.as_object().and_then(project_aggregate_row))
                        .collect();
                    json!({
                        "items": items,
                        "total_rows": val_i64(raw.get("total_rows")),
                        "total_events": val_i64(raw.get("total_events")),
                    })
                }
                Err(_) => json!({
                    "items": [],
                    "total_rows": 0,
                    "total_events": 0,
                    "unavailable": true,
                }),
            };
            Some(v4_conditional_read_response(
                method, headers, &data, request_id,
            ))
        }
        LogsRoute::Digest => {
            let window_hours: f64 =
                match query_param(query, "window_hours").filter(|s| !s.is_empty()) {
                    None => 24.0,
                    Some(raw) => match raw.trim().parse::<f64>() {
                        Ok(v) if v.is_finite() => v,
                        _ => {
                            return Some(v4_bad_request(
                                method,
                                "invalid numeric parameter",
                                path,
                                request_id,
                            ));
                        }
                    },
                };
            let max_items: i64 = match query_param(query, "max_items").filter(|s| !s.is_empty()) {
                None => 20,
                Some(raw) => match raw.trim().parse::<i64>() {
                    Ok(v) => v,
                    Err(_) => {
                        return Some(v4_bad_request(
                            method,
                            "invalid numeric parameter",
                            path,
                            request_id,
                        ));
                    }
                },
            };
            let escalate_factor: f64 =
                match query_param(query, "escalate_factor").filter(|s| !s.is_empty()) {
                    None => 3.0,
                    Some(raw) => match raw.trim().parse::<f64>() {
                        Ok(v) if v.is_finite() => v,
                        _ => {
                            return Some(v4_bad_request(
                                method,
                                "invalid numeric parameter",
                                path,
                                request_id,
                            ));
                        }
                    },
                };
            if !(1.0..=168.0).contains(&window_hours) {
                return Some(v4_bad_request(
                    method,
                    "invalid window_hours (1..168)",
                    path,
                    request_id,
                ));
            }
            if !(1..=100).contains(&max_items) {
                return Some(v4_bad_request(
                    method,
                    "invalid max_items (1..100)",
                    path,
                    request_id,
                ));
            }
            if !(1.5..=100.0).contains(&escalate_factor) {
                return Some(v4_bad_request(
                    method,
                    "invalid escalate_factor (1.5..100)",
                    path,
                    request_id,
                ));
            }

            let mut payload = Map::new();
            payload.insert("level".to_owned(), Value::String(String::new()));
            payload.insert("sort".to_owned(), Value::String("count".to_owned()));
            payload.insert("limit".to_owned(), Value::from(500));
            payload.insert("q".to_owned(), Value::String(String::new()));
            let raw = match routes.query("log_aggregate.query", payload).await {
                Ok(v) => v,
                // Fall through to Python's incident-journal fallback on storage outage.
                Err(_) => return None,
            };
            let rows = raw
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let total_rows = val_i64(raw.get("total_rows"));
            let total_events_raw = val_i64(raw.get("total_events"));

            let now_ms = now_millis();
            let baseline_path: PathBuf = routes.config_dir().join("log_digest_baseline.json");
            let interval_s = snapshot_interval_sec();
            let rows_for_baseline = rows.clone();
            let (baseline_doc, baseline_refreshed) = tokio::task::spawn_blocking(move || {
                let doc: Value = std::fs::read_to_string(&baseline_path)
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .filter(|v: &Value| v.is_object())
                    .unwrap_or_else(|| json!({}));
                let last_ts = doc
                    .get("_meta")
                    .and_then(|m| m.get("ts"))
                    .map(|v| val_i64(Some(v)))
                    .unwrap_or(0);
                let should_refresh =
                    last_ts == 0 || ((now_ms - last_ts) as f64) >= interval_s * 1000.0;
                let refreshed = if should_refresh {
                    let mut top: Vec<&Map<String, Value>> = rows_for_baseline
                        .iter()
                        .filter_map(Value::as_object)
                        .collect();
                    top.sort_by_key(|a| std::cmp::Reverse(val_i64(a.get("count"))));
                    let mut new_doc = Map::new();
                    new_doc.insert("_meta".to_owned(), json!({"ts": now_ms}));
                    for row in top.into_iter().take(BASELINE_CAP) {
                        if let Some(fp) = row
                            .get("fingerprint")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            new_doc.insert(
                                fp.to_owned(),
                                json!({
                                    "count": val_i64(row.get("count")).max(0),
                                    "ts": now_ms,
                                }),
                            );
                        }
                    }
                    update_json_file_atomic(
                        &baseline_path,
                        json!({}),
                        false,
                        |_| -> Result<(Option<Value>, bool), ()> {
                            Ok((Some(Value::Object(new_doc)), true))
                        },
                    )
                    .unwrap_or(false)
                } else {
                    false
                };
                (doc, refreshed)
            })
            .await
            .unwrap_or_else(|_| (json!({}), false));

            let baseline_ts_ms = baseline_doc
                .get("_meta")
                .and_then(|m| m.get("ts"))
                .map(|v| val_i64(Some(v)))
                .unwrap_or(0);
            let window_ms = window_hours * 3_600_000.0;
            let resolve_ms = RESOLVE_HOURS * 3_600_000.0;

            let mut sec_new: Vec<Value> = Vec::new();
            let mut sec_esc: Vec<Value> = Vec::new();
            let mut sec_rec: Vec<Value> = Vec::new();
            let mut sec_res: Vec<Value> = Vec::new();
            let mut sum_events: i64 = 0;

            for row_val in &rows {
                let Some(row) = row_val.as_object() else {
                    continue;
                };
                let fp = val_str(row.get("fingerprint"));
                let count = val_i64(row.get("count")).max(0);
                sum_events += count;
                let first_seen = val_i64(row.get("first_seen"));
                let last_seen = val_i64(row.get("last_seen"));
                let age_hours = if first_seen != 0 {
                    (((now_ms - first_seen) as f64) / 3_600_000.0).max(MIN_SPAN_HOURS)
                } else {
                    MIN_SPAN_HOURS
                };
                let lifetime_rate = (count as f64) / age_hours;

                let mut recent_rate: Option<f64> = None;
                let mut count_delta: Option<i64> = None;
                if baseline_ts_ms != 0 && now_ms > baseline_ts_ms {
                    if let Some(prev) = baseline_doc.get(&fp).and_then(Value::as_object) {
                        let delta = count - val_i64(prev.get("count"));
                        let hours = ((now_ms - baseline_ts_ms) as f64) / 3_600_000.0;
                        if delta > 0 && hours > 0.0 {
                            count_delta = Some(delta);
                            recent_rate = Some((delta as f64) / hours);
                        }
                    }
                }
                let sample = val_str(row.get("sample"));
                let template = val_str(row.get("template"));
                let excerpt: String = sample.chars().take(SAMPLE_EXCERPT).collect();
                let entry = json!({
                    "fingerprint": fp,
                    "level": val_str(row.get("level")),
                    "logger": val_str(row.get("logger")),
                    "template": template,
                    "count": count,
                    "count_since_baseline": count_delta,
                    "lifetime_rate_per_hour": round2(lifetime_rate),
                    "recent_rate_per_hour": recent_rate.map(round2),
                    "first_seen": utc_iso_from_ms(first_seen),
                    "last_seen": utc_iso_from_ms(last_seen),
                    "rid": sample_rid(&sample),
                    "grep_hint": grep_hint(&template),
                    "excerpt": excerpt,
                });

                if last_seen != 0 && ((last_seen as f64) < (now_ms as f64) - resolve_ms) {
                    sec_res.push(entry);
                } else if first_seen != 0 && ((first_seen as f64) >= (now_ms as f64) - window_ms) {
                    sec_new.push(entry);
                } else if let Some(rr) = recent_rate {
                    if rr >= ESCALATE_FLOOR_PER_HOUR && rr > escalate_factor * lifetime_rate {
                        sec_esc.push(entry);
                    } else {
                        sec_rec.push(entry);
                    }
                } else {
                    sec_rec.push(entry);
                }
            }

            sec_new.sort_by_key(|a| std::cmp::Reverse(val_i64(a.get("count"))));
            sec_esc.sort_by(|a, b| {
                let ra = a
                    .get("recent_rate_per_hour")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let rb = b
                    .get("recent_rate_per_hour")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                rb.total_cmp(&ra)
            });
            sec_rec.sort_by_key(|a| std::cmp::Reverse(val_i64(a.get("count"))));
            sec_res.sort_by(|a, b| {
                let la = a.get("last_seen").and_then(Value::as_str).unwrap_or("");
                let lb = b.get("last_seen").and_then(Value::as_str).unwrap_or("");
                lb.cmp(la)
            });

            let summary = json!({
                "new": sec_new.len(),
                "escalating": sec_esc.len(),
                "recurring": sec_rec.len(),
                "resolved": sec_res.len(),
                "unique_fingerprints": rows.len(),
                "total_events": sum_events,
            });
            let cap = max_items as usize;
            sec_new.truncate(cap);
            sec_esc.truncate(cap);
            sec_rec.truncate(cap);
            sec_res.truncate(cap);

            let baseline_age_s: Value = if baseline_ts_ms != 0 {
                Value::from((((now_ms - baseline_ts_ms) as f64) / 1000.0).round() as i64)
            } else {
                Value::Null
            };

            let data = json!({
                "generated_at": utc_iso_from_ms(now_ms),
                "window_hours": window_hours,
                "summary": summary,
                "baseline_age_s": baseline_age_s,
                "new": sec_new,
                "escalating": sec_esc,
                "recurring_top": sec_rec,
                "resolved": sec_res,
                "total_rows": total_rows,
                "total_events": total_events_raw,
                "baseline_refreshed": baseline_refreshed,
            });
            Some(v4_conditional_read_response(
                method, headers, &data, request_id,
            ))
        }
        LogsRoute::ExtractFileChanges => {
            let parsed = match parse_json_body(body, headers, false, false, Some(&["toolRounds"])) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let rounds = match parsed.get("toolRounds") {
                Some(Value::Array(arr)) if arr.len() <= 10_000 => arr,
                Some(Value::Array(_)) => {
                    return Some(v4_bad_request(
                        method,
                        "toolRounds too long (max 10000 items)",
                        path,
                        request_id,
                    ));
                }
                None | Some(Value::Null) => {
                    return Some(v4_bad_request(
                        method,
                        "toolRounds is required",
                        path,
                        request_id,
                    ));
                }
                Some(_) => {
                    return Some(v4_bad_request(
                        method,
                        "toolRounds must be a list",
                        path,
                        request_id,
                    ));
                }
            };
            let files = extract_file_changes(rounds);
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"files": files}),
                request_id,
            ))
        }
        LogsRoute::ExtractFileChangesBatch => {
            let parsed = match parse_json_body(body, headers, false, false, Some(&["items"])) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let items = match parsed.get("items") {
                Some(Value::Array(arr)) if arr.len() <= 1_000 => arr,
                Some(Value::Array(_)) => {
                    return Some(v4_bad_request(
                        method,
                        "items too long (max 1000 items)",
                        path,
                        request_id,
                    ));
                }
                None | Some(Value::Null) => {
                    return Some(v4_bad_request(
                        method,
                        "items is required",
                        path,
                        request_id,
                    ));
                }
                Some(_) => {
                    return Some(v4_bad_request(
                        method,
                        "items must be a list",
                        path,
                        request_id,
                    ));
                }
            };
            let mut results = Vec::with_capacity(items.len());
            for item in items {
                let extracted = item
                    .as_object()
                    .and_then(|o| o.get("toolRounds"))
                    .and_then(Value::as_array)
                    .map(|arr| extract_file_changes(arr))
                    .unwrap_or_default();
                results.push(Value::Array(extracted));
            }
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"results": results}),
                request_id,
            ))
        }
        LogsRoute::DetectLanguage => {
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["forceFasttext", "force_fasttext", "text"]),
            ) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let text = match parsed.get("text") {
                None | Some(Value::Null) => {
                    return Some(v4_bad_request(method, "text is required", path, request_id));
                }
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.chars().count() > 2_000_000 {
                        return Some(v4_bad_request(
                            method,
                            "text too long (max 2000000 chars)",
                            path,
                            request_id,
                        ));
                    }
                    trimmed
                }
                Some(_) => {
                    return Some(v4_bad_request(
                        method,
                        "text must be a string",
                        path,
                        request_id,
                    ));
                }
            };

            let force_ft = parsed
                .get("forceFasttext")
                .or_else(|| parsed.get("force_fasttext"))
                .map(|v| match v {
                    Value::Bool(b) => *b,
                    Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
                    Value::String(s) => !s.is_empty(),
                    Value::Null => false,
                    _ => true,
                })
                .unwrap_or(false);

            let chars = non_ws_chars(text);
            let cjk = cjk_ratio_from(&chars);
            let latin = latin_ratio_from(&chars);
            let lang_guess = guess_language_from(cjk, latin);
            let is_zh = cjk >= CHINESE_RATIO_THRESHOLD;

            let (det_code, det_conf, det_src) = if text.is_empty() {
                ("unknown", 0.0, "unknown")
            } else if let Some(script) = detect_script_from(&chars) {
                (script, 1.0, "script")
            } else if force_ft || fasttext_backend_enabled() {
                // Defer to Python's optional Tier-1 fastText model.
                return None;
            } else if lang_guess == "zh" {
                ("zh", cjk.min(1.0), "heuristic")
            } else if lang_guess == "en" {
                ("en", latin.min(1.0), "heuristic")
            } else {
                ("unknown", 0.0, "heuristic")
            };

            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "language": lang_guess,
                    "cjk_ratio": round4(cjk),
                    "latin_ratio": round4(latin),
                    "is_chinese": is_zh,
                    "detected": {
                        "code": det_code,
                        "confidence": round4(det_conf),
                        "source": det_src,
                    },
                }),
                request_id,
            ))
        }
    }
}
