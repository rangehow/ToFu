//! Native Rust handlers for log aggregates, differential log digest,
//! log noise cleaning, storage-independent diagnostics,
//! file-change extraction, and language detection
//! (mirrors `routes/api_v1/logs.py` + `lib/logging_pkg/{log_aggregates,log_signals,log_diagnostics}.py`
//! + `lib/log_clean/` + `lib/tool_results/tool_changes.py` + `lib/text_lang/`):
//! - `GET` / `HEAD` `/api/v4/logs/aggregates` (`log_aggregate.query`, fail-open)
//! - `GET` / `HEAD` `/api/v4/logs/digest` (`log_aggregate.query` + `data/config/log_digest_baseline.json`;
//!   storage outages use the native incident-journal reader)
//! - `POST` `/api/v4/logs/client` (private browser relay with durable append)
//! - `POST` `/api/v4/logs/clean` (pure 7-pass log-noise cleaning pipeline)
//! - `GET` / `HEAD` `/api/v4/logs/diagnostics` (admin, storage-independent
//!   `incident.jsonl` + bounded legacy `error.log` fallback + inventory + maintenance)
//! - `POST` `/api/v4/messages/cost` (pure single cost engine via `pricing::compute_cost`)
//! - `POST` `/api/v4/messages/cost/batch` (batch cost calculation up to 5,000 items)
//! - `POST` `/api/v4/logs/compress` (validates empty text natively; non-empty falls through to LLM)
//! - `POST` `/api/v4/messages/extract-file-changes` (pure stateless projection)
//! - `POST` `/api/v4/messages/extract-file-changes/batch` (pure batch projection)
//! - `POST` `/api/v4/text/detect-language` (Tier-0 script fast-path + heuristic;
//!   falls through cleanly when ambiguous text requests fastText Tier-1)

#[path = "client_log_relay.rs"]
mod client_relay;
#[path = "log_fingerprint.rs"]
mod log_fingerprint;

use crate::auth::AuthContext;
use crate::routes::{
    civil_from_unix_secs, now_millis, optional_str, parse_json_body, pricing, query_param,
    require_owner_id, unix_secs_from_civil, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_forbidden, v4_json_response, v4_unauthorized, CivilDateTime,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use log_fingerprint::{fingerprint_text, incident_fingerprint, replay_log_lines_slice};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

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
    Clean,
    Compress,
    ClientRelay,
    Diagnostics,
    MessageCost,
    MessageCostBatch,
    ExtractFileChanges,
    ExtractFileChangesBatch,
    DetectLanguage,
}

fn match_route(method: &Method, path: &str) -> Option<LogsRoute> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/logs/aggregates") => Some(LogsRoute::Aggregates),
        (&Method::GET | &Method::HEAD, "/api/v4/logs/digest") => Some(LogsRoute::Digest),
        (&Method::POST, "/api/v4/logs/clean") => Some(LogsRoute::Clean),
        (&Method::POST, "/api/v4/logs/compress") => Some(LogsRoute::Compress),
        (&Method::POST, "/api/v4/logs/client") => Some(LogsRoute::ClientRelay),
        (&Method::GET | &Method::HEAD, "/api/v4/logs/diagnostics") => Some(LogsRoute::Diagnostics),
        (&Method::POST, "/api/v4/messages/cost") => Some(LogsRoute::MessageCost),
        (&Method::POST, "/api/v4/messages/cost/batch") => Some(LogsRoute::MessageCostBatch),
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
            LogsRoute::Clean
                | LogsRoute::Compress
                | LogsRoute::ClientRelay
                | LogsRoute::MessageCost
                | LogsRoute::MessageCostBatch
                | LogsRoute::ExtractFileChanges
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
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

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
                Err(_) => {
                    let data = incident_digest(
                        routes,
                        owner_id,
                        principal.is_some_and(|context| context.has_scope("admin")),
                        window_hours,
                        max_items as usize,
                    )
                    .await;
                    return Some(v4_conditional_read_response(method, headers, &data, request_id));
                }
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
        LogsRoute::Clean => {
            let parsed = match parse_json_body(body, headers, false, false, Some(&["text"])) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let text = match parsed.get("text") {
                None | Some(Value::Null) => {
                    return Some(v4_bad_request(method, "text is required", path, request_id));
                }
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        return Some(v4_bad_request(
                            method,
                            "text must not be empty",
                            path,
                            request_id,
                        ));
                    }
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
            match detect_log_noise(text) {
                None => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"no_noise": true}),
                    request_id,
                )),
                Some(res) => Some(v4_json_response(method, StatusCode::OK, &res, request_id)),
            }
        }
        LogsRoute::Compress => {
            let parsed = match parse_json_body(body, headers, false, false, Some(&["text"])) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let text = parsed
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return Some(v4_bad_request(method, "No text provided", path, request_id));
            }
            let noise = detect_log_noise(text);
            let compressed = noise
                .as_ref()
                .and_then(|value| value.get("cleanedText"))
                .and_then(Value::as_str)
                .unwrap_or(text);
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "compressed": compressed,
                    "model": "heuristic",
                    "originalChars": text.chars().count(),
                    "compressedChars": compressed.chars().count(),
                    "ops": noise
                        .as_ref()
                        .and_then(|value| value.get("ops"))
                        .cloned()
                        .unwrap_or(Value::Array(Vec::new())),
                }),
                request_id,
            ))
        }
        LogsRoute::MessageCost => {
            if let Some(ctx) = principal {
                if !ctx.has_scope("chat") {
                    return Some(v4_forbidden(
                        method,
                        "Missing required scope: chat",
                        path,
                        request_id,
                    ));
                }
            }
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["model", "providerId", "provider_id", "usage"]),
            ) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let usage = match parsed.get("usage") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(o)) => o.clone(),
                Some(_) => {
                    return Some(v4_bad_request(
                        method,
                        "usage must be an object",
                        path,
                        request_id,
                    ));
                }
            };
            let model = match optional_str(&parsed, "model", "", Some(200)) {
                Ok(s) => s,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let provider_snake = match optional_str(&parsed, "provider_id", "", Some(80)) {
                Ok(s) => s,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let provider_camel = match optional_str(&parsed, "providerId", "", Some(80)) {
                Ok(s) => s,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let provider_id = if !provider_snake.is_empty() {
                Some(provider_snake.as_str())
            } else if !provider_camel.is_empty() {
                Some(provider_camel.as_str())
            } else {
                None
            };
            let pdata = pricing::load_pricing_data(routes).await;
            match pricing::compute_cost(&usage, &model, provider_id, &pdata) {
                Some(cost) => Some(v4_json_response(method, StatusCode::OK, &cost, request_id)),
                None => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"no_charge": true}),
                    request_id,
                )),
            }
        }
        LogsRoute::MessageCostBatch => {
            if let Some(ctx) = principal {
                if !ctx.has_scope("chat") {
                    return Some(v4_forbidden(
                        method,
                        "Missing required scope: chat",
                        path,
                        request_id,
                    ));
                }
            }
            let parsed = match parse_json_body(body, headers, false, false, Some(&["items"])) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let items = match parsed.get("items") {
                Some(Value::Array(arr)) => {
                    if arr.len() > 5000 {
                        return Some(v4_bad_request(
                            method,
                            "items exceeds maximum length (5000)",
                            path,
                            request_id,
                        ));
                    }
                    arr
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
                        "items must be an array",
                        path,
                        request_id,
                    ));
                }
            };
            let pdata = pricing::load_pricing_data(routes).await;
            let mut costs = Vec::with_capacity(items.len());
            for item in items {
                let Some(obj) = item.as_object() else {
                    costs.push(Value::Null);
                    continue;
                };
                let Some(usage) = obj.get("usage").and_then(Value::as_object) else {
                    costs.push(Value::Null);
                    continue;
                };
                let model = obj.get("model").and_then(Value::as_str).unwrap_or("");
                let pid = obj
                    .get("provider_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        obj.get("providerId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    });
                costs.push(pricing::compute_cost(usage, model, pid, &pdata).unwrap_or(Value::Null));
            }
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"costs": costs}),
                request_id,
            ))
        }
        LogsRoute::ClientRelay => {
            let disabled = std::env::var("TOFU_CLIENT_LOG_RELAY")
                .map(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "0" | "false" | "no" | "off"
                    )
                })
                .unwrap_or(false);
            if disabled {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"relayed": 0, "disabled": true}),
                    request_id,
                ));
            }
            let mut parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["entries", "session", "url"]),
            ) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let Some(Value::Array(entries)) = parsed.remove("entries") else {
                return Some(v4_bad_request(
                    method,
                    "entries must be a list",
                    path,
                    request_id,
                ));
            };
            if let Some(session_v) = parsed.get("session") {
                if !session_v.is_null() {
                    let Some(s) = session_v.as_str() else {
                        return Some(v4_bad_request(
                            method,
                            "session must be a string",
                            path,
                            request_id,
                        ));
                    };
                    if s.chars().count() > 64 {
                        return Some(v4_bad_request(
                            method,
                            "session too long (max 64 chars)",
                            path,
                            request_id,
                        ));
                    }
                }
            }
            if let Some(url_v) = parsed.get("url") {
                if !url_v.is_null() && !url_v.is_string() {
                    return Some(v4_bad_request(
                        method,
                        "url must be a string",
                        path,
                        request_id,
                    ));
                }
            }
            if entries.is_empty() {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"relayed": 0, "dropped": 0}),
                    request_id,
                ));
            }
            let session = match parsed.remove("session") {
                Some(Value::String(session)) => session,
                _ => String::new(),
            };
            let log_dir = routes.logs_dir();
            let correlation = request_id.to_owned();
            let result = tokio::task::spawn_blocking(move || {
                client_relay::append(&log_dir, &correlation, &session, &entries)
            })
            .await;
            Some(match result {
                Ok(Ok((relayed, dropped))) => v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"relayed":relayed,"dropped":dropped}),
                    request_id,
                ),
                Ok(Err(_)) | Err(_) => super::v4_problem_with_code(
                    method, StatusCode::SERVICE_UNAVAILABLE, "client_log_storage_unavailable",
                    "The browser log batch could not be durably stored.", path, request_id,
                ),
            })
        }
        LogsRoute::Diagnostics => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if !ctx.has_scope("admin") {
                return Some(v4_forbidden(
                    method,
                    "Missing required scope admin",
                    path,
                    request_id,
                ));
            }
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
            let max_bytes: i64 = match query_param(query, "max_bytes").filter(|s| !s.is_empty()) {
                None => 32 * 1024,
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
            if !(0.05..=720.0).contains(&window_hours) {
                return Some(v4_bad_request(
                    method,
                    "invalid window_hours (0.05..720)",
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
            if !(4096..=131_072).contains(&max_bytes) {
                return Some(v4_bad_request(
                    method,
                    "invalid max_bytes (4096..131072)",
                    path,
                    request_id,
                ));
            }
            let mut selectors = Map::new();
            for key in ["request_id", "conversation_id", "task_id", "trace_id"] {
                if let Some(val) = query_param(query, key) {
                    let cleaned: String = val.trim().chars().take(128).collect();
                    if !cleaned.is_empty() {
                        selectors.insert(key.to_owned(), Value::String(cleaned));
                    }
                }
            }
            let req_user_id = ctx
                .owner_user_id
                .map(|id| id.to_string())
                .unwrap_or_default();
            let log_dir = routes.logs_dir();
            let data_dir = routes.data_dir();
            let report = tokio::task::spawn_blocking(move || {
                diagnose_logs_native(
                    &log_dir,
                    &data_dir,
                    window_hours,
                    max_items as usize,
                    max_bytes as usize,
                    &selectors,
                    &req_user_id,
                    true,
                )
            })
            .await
            .ok()
            .flatten()?;
            Some(v4_conditional_read_response(
                method, headers, &report, request_id,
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
                // No fastText runtime is composed; use the script heuristic.
                (lang_guess, if lang_guess == "zh" { cjk.min(1.0) } else { latin.min(1.0) }, "heuristic")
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

// ── Log-noise cleaning pipeline (mirrors `lib/log_clean/`) ────────────

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_path_seg_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')
}

fn match_digits_exact(bytes: &[u8], pos: usize, count: usize) -> Option<usize> {
    if pos + count > bytes.len() {
        return None;
    }
    if bytes[pos..pos + count].iter().all(u8::is_ascii_digit) {
        Some(pos + count)
    } else {
        None
    }
}

fn match_digits_range(bytes: &[u8], pos: usize, min: usize, max: usize) -> Option<usize> {
    let mut i = pos;
    let limit = (pos + max).min(bytes.len());
    while i < limit && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i - pos >= min {
        Some(i)
    } else {
        None
    }
}

fn match_digits_1plus(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut i = pos;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > pos {
        Some(i)
    } else {
        None
    }
}

fn skip_ws(s: &str, pos: usize) -> usize {
    let mut i = pos;
    for ch in s[pos..].chars() {
        if ch.is_whitespace() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    i
}

fn skip_ws_1plus(s: &str, pos: usize) -> Option<usize> {
    let next = skip_ws(s, pos);
    (next > pos).then_some(next)
}

fn match_non_ws_1plus(s: &str, pos: usize) -> Option<usize> {
    let mut i = pos;
    for ch in s[pos..].chars() {
        if ch.is_whitespace() {
            break;
        }
        i += ch.len_utf8();
    }
    (i > pos).then_some(i)
}

fn match_ipv4(bytes: &[u8], pos: usize) -> Option<usize> {
    let mut i = match_digits_range(bytes, pos, 1, 3)?;
    for _ in 0..3 {
        if bytes.get(i) != Some(&b'.') {
            return None;
        }
        i = match_digits_range(bytes, i + 1, 1, 3)?;
    }
    Some(i)
}

fn match_worker_tag(line: &str) -> Option<usize> {
    if !line.starts_with('(') {
        return None;
    }
    let mut i = 1;
    let start_name = i;
    for ch in line[1..].chars() {
        if is_word_char(ch) {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    if i == start_name {
        return None;
    }
    if !line[i..].starts_with(" pid=") {
        return None;
    }
    i += 5;
    let end_digits = match_digits_1plus(line.as_bytes(), i)?;
    if line.as_bytes().get(end_digits) == Some(&b')') {
        Some(end_digits + 1)
    } else {
        None
    }
}

fn match_level_4(s: &str, pos: usize) -> Option<usize> {
    for kw in ["ERROR", "WARNING", "INFO", "DEBUG"] {
        if s[pos..].starts_with(kw) {
            return Some(pos + kw.len());
        }
    }
    None
}

fn match_level_5(s: &str, pos: usize) -> Option<usize> {
    for kw in ["ERROR", "WARNING", "INFO", "DEBUG", "CRITICAL"] {
        if s[pos..].starts_with(kw) {
            return Some(pos + kw.len());
        }
    }
    None
}

/// Match one of the 10 prefix regexes from `lib/log_clean/_patterns.py`.
fn match_log_prefix(pattern_idx: usize, line: &str) -> Option<usize> {
    let b = line.as_bytes();
    match pattern_idx {
        // 0: `^\([\w_]+ pid=\d+\)\s+(?:ERROR|WARNING|INFO|DEBUG)\s+\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}\s+\[[^\]]+\]\s*`
        0 => {
            let mut i = match_worker_tag(line)?;
            i = skip_ws_1plus(line, i)?;
            i = match_level_4(line, i)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'[') {
                return None;
            }
            let close = line[i + 1..].find(']')?;
            if close == 0 {
                return None;
            }
            Some(skip_ws(line, i + 1 + close + 1))
        }
        // 1: `^\([\w_]+ pid=\d+\) ?`
        1 => {
            let mut i = match_worker_tag(line)?;
            if b.get(i) == Some(&b' ') {
                i += 1;
            }
            Some(i)
        }
        // 2: `^(?:ERROR|WARNING|INFO|DEBUG)\s+\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}[.,]\d+\s+[\w.]+\s*`
        2 => {
            let mut i = match_level_4(line, 0)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 4)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if !matches!(b.get(i), Some(b'.' | b',')) {
                return None;
            }
            i = match_digits_1plus(b, i + 1)?;
            i = skip_ws_1plus(line, i)?;
            let start_mod = i;
            for ch in line[i..].chars() {
                if is_word_char(ch) || ch == '.' {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            if i == start_mod {
                return None;
            }
            Some(skip_ws(line, i))
        }
        // 3: `^\[\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}[.,]?\d*\]\s*(?:ERROR|WARNING|INFO|DEBUG|CRITICAL)?\s*`
        3 => {
            if b.first() != Some(&b'[') {
                return None;
            }
            let mut i = match_digits_exact(b, 1, 4)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if !matches!(b.get(i), Some(b'T' | b' ')) {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if matches!(b.get(i), Some(b'.' | b',')) {
                i += 1;
            }
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if b.get(i) != Some(&b']') {
                return None;
            }
            i = skip_ws(line, i + 1);
            if let Some(after_lvl) = match_level_5(line, i) {
                i = skip_ws(line, after_lvl);
            }
            Some(i)
        }
        // 4: `^\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}[.,]\d+\s+-\s+[\w.]+\s+-\s+\w+\s+-\s*`
        4 => {
            let mut i = match_digits_exact(b, 0, 4)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if !matches!(b.get(i), Some(b'.' | b',')) {
                return None;
            }
            i = match_digits_1plus(b, i + 1)?;
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = skip_ws_1plus(line, i + 1)?;
            let start_name = i;
            for ch in line[i..].chars() {
                if is_word_char(ch) || ch == '.' {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            if i == start_name {
                return None;
            }
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = skip_ws_1plus(line, i + 1)?;
            let start_lvl = i;
            for ch in line[i..].chars() {
                if is_word_char(ch) {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            if i == start_lvl {
                return None;
            }
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            Some(skip_ws(line, i + 1))
        }
        // 5: `^[IWEF]\d{4}\s+\d{2}:\d{2}:\d{2}\.\d+\s+\S+\]\s*`
        5 => {
            if !matches!(b.first(), Some(b'I' | b'W' | b'E' | b'F')) {
                return None;
            }
            let mut i = match_digits_exact(b, 1, 4)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'.') {
                return None;
            }
            i = match_digits_1plus(b, i + 1)?;
            i = skip_ws_1plus(line, i)?;
            let end_tok = match_non_ws_1plus(line, i)?;
            let tok = &line[i..end_tok];
            let rbr = tok.rfind(']')?;
            if rbr == 0 {
                return None;
            }
            Some(skip_ws(line, i + rbr + 1))
        }
        // 6: `^\[Task\s+[0-9a-f]+\]\s*`
        6 => {
            if !line.starts_with("[Task") {
                return None;
            }
            let mut i = skip_ws_1plus(line, 5)?;
            let start_hex = i;
            while i < b.len() && matches!(b[i], b'0'..=b'9' | b'a'..=b'f') {
                i += 1;
            }
            if i == start_hex || b.get(i) != Some(&b']') {
                return None;
            }
            Some(skip_ws(line, i + 1))
        }
        // 7: `^\d{1,3}(?:\.\d{1,3}){3}\s+-\s+\S+\s+\[.*?\]\s*`
        7 => {
            let mut i = match_ipv4(b, 0)?;
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = skip_ws_1plus(line, i + 1)?;
            i = match_non_ws_1plus(line, i)?;
            i = skip_ws_1plus(line, i)?;
            if b.get(i) != Some(&b'[') {
                return None;
            }
            let close = line[i + 1..].find(']')?;
            Some(skip_ws(line, i + 1 + close + 1))
        }
        // 8: `^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z?\s+`
        8 => {
            let mut i = match_digits_exact(b, 0, 4)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'-') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b'T') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) == Some(&b'.') {
                i = match_digits_1plus(b, i + 1)?;
            }
            if b.get(i) == Some(&b'Z') {
                i += 1;
            }
            skip_ws_1plus(line, i)
        }
        // 9: `^[A-Z][a-z]{2}\s+\d{1,2}\s+\d{2}:\d{2}:\d{2}\s+\S+\s+\S+(?:\[\d+\])?:\s*`
        9 => {
            if b.len() < 3
                || !b[0].is_ascii_uppercase()
                || !b[1].is_ascii_lowercase()
                || !b[2].is_ascii_lowercase()
            {
                return None;
            }
            let mut i = skip_ws_1plus(line, 3)?;
            i = match_digits_range(b, i, 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            i = match_digits_exact(b, i, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = match_digits_exact(b, i + 1, 2)?;
            i = skip_ws_1plus(line, i)?;
            i = match_non_ws_1plus(line, i)?;
            i = skip_ws_1plus(line, i)?;
            let end_prog = match_non_ws_1plus(line, i)?;
            let tok = &line[i..end_prog];
            let colon = tok.rfind(':')?;
            if colon == 0 {
                return None;
            }
            Some(skip_ws(line, i + colon + 1))
        }
        _ => None,
    }
}

const LOG_PREFIX_LABELS: [&str; 10] = [
    "Worker日志前缀",
    "Worker前缀",
    "Python日志前缀",
    "时间戳前缀",
    "日志前缀",
    "Go日志前缀",
    "Task ID前缀",
    "HTTP日志前缀",
    "ISO时间戳前缀",
    "syslog前缀",
];

fn is_http_2xx_noise_line(line: &str) -> bool {
    let Some(mut i) = match_log_prefix(7, line) else {
        return false;
    };
    let b = line.as_bytes();
    if b.get(i) != Some(&b'"') {
        return false;
    }
    i += 1;
    let m_start = i;
    while i < b.len() && b[i].is_ascii_uppercase() {
        i += 1;
    }
    if i == m_start {
        return false;
    }
    let Some(next) = skip_ws_1plus(line, i) else {
        return false;
    };
    let Some(path_end) = match_non_ws_1plus(line, next) else {
        return false;
    };
    let Some(http_start) = skip_ws_1plus(line, path_end) else {
        return false;
    };
    if !line[http_start..].starts_with("HTTP/") {
        return false;
    }
    i = http_start + 5;
    let v_start = i;
    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
        i += 1;
    }
    if i == v_start || b.get(i) != Some(&b'"') {
        return false;
    }
    let Some(st_start) = skip_ws_1plus(line, i + 1) else {
        return false;
    };
    if !matches!(b.get(st_start), Some(b'2' | b'3')) {
        return false;
    }
    let Some(st_end) = match_digits_exact(b, st_start + 1, 2) else {
        return false;
    };
    let Some(sz_start) = skip_ws_1plus(line, st_end) else {
        return false;
    };
    i = sz_start;
    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'-') {
        i += 1;
    }
    if i == sz_start {
        return false;
    }
    skip_ws(line, i) == line.len()
}

fn is_pointer_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty() && trimmed.bytes().all(|b| matches!(b, b'^' | b'~'))
}

fn shorten_long_paths(line: &str) -> String {
    let b = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'/' {
            let mut segs: Vec<(usize, usize)> = Vec::new();
            let mut j = i;
            while j < b.len() && b[j] == b'/' {
                let s_start = j + 1;
                let mut s_end = s_start;
                while s_end < b.len() && is_path_seg_char(b[s_end]) {
                    s_end += 1;
                }
                if s_end == s_start {
                    break;
                }
                segs.push((s_start, s_end));
                j = s_end;
            }
            if segs.len() >= 6 {
                let full_len = j - i;
                if full_len >= 50 {
                    let tail_start = segs[segs.len() - 2].0;
                    out.push_str(".../");
                    out.push_str(&line[tail_start..j]);
                    i = j;
                    continue;
                }
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_tqdm_pct(line: &str) -> Option<i64> {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let d_start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if b.get(i) == Some(&b'%') && b.get(i + 1) == Some(&b'|') {
                if let Some(bar_rel) = line[i + 2..].find('|') {
                    let mut p = skip_ws(line, i + 2 + bar_rel + 1);
                    let n1 = p;
                    while p < b.len() && (b[p].is_ascii_digit() || b[p] == b'.') {
                        p += 1;
                    }
                    if p > n1 {
                        if matches!(b.get(p), Some(b'k' | b'K' | b'M' | b'G' | b'T')) {
                            p += 1;
                        }
                        p = skip_ws(line, p);
                        if b.get(p) == Some(&b'/') {
                            p = skip_ws(line, p + 1);
                            let n2 = p;
                            while p < b.len() && (b[p].is_ascii_digit() || b[p] == b'.') {
                                p += 1;
                            }
                            if p > n2 {
                                return line[d_start..i].parse::<i64>().ok();
                            }
                        }
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

fn is_tqdm_line(line: &str) -> bool {
    let trimmed = line.trim_end();
    (trimmed.ends_with("/s]") || trimmed.ends_with("/it]")) && find_tqdm_pct(line).is_some()
}

fn extract_device_ids(lines: &[&str]) -> Vec<i64> {
    let mut ids = BTreeSet::new();
    for line in lines {
        let lower = line.to_ascii_lowercase();
        let bytes = lower.as_bytes();
        let orig = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let prev_word = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_word {
                if orig[i..].starts_with(b"cuda:") {
                    if let Some(end) = match_digits_1plus(bytes, i + 5) {
                        if let Ok(n) = lower[i + 5..end].parse::<i64>() {
                            ids.insert(n);
                        }
                    }
                }
                for kw in ["worker", "gpu", "rank", "device"] {
                    if lower[i..].starts_with(kw) {
                        let mut p = i + kw.len();
                        if kw == "worker" {
                            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                                p += 1;
                            }
                        } else {
                            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                                p += 1;
                            }
                            if matches!(bytes.get(p), Some(b':' | b'_')) {
                                p += 1;
                            }
                            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                                p += 1;
                            }
                        }
                        if let Some(end) = match_digits_1plus(bytes, p) {
                            if let Ok(n) = lower[p..end].parse::<i64>() {
                                ids.insert(n);
                            }
                        }
                    }
                }
            }
            i += 1;
        }
    }
    ids.into_iter().collect()
}

fn describe_numbered_variants(ids: &[i64]) -> String {
    if ids.len() < 2 {
        return String::new();
    }
    let mut ranges = Vec::new();
    let mut start = ids[0];
    let mut end = ids[0];
    for &x in &ids[1..] {
        if x == end + 1 {
            end = x;
        } else {
            ranges.push(if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            });
            start = x;
            end = x;
        }
    }
    ranges.push(if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    });
    format!("×{} numbered variants: {}", ids.len(), ranges.join(", "))
}

fn log_clean_fingerprint(line: &str) -> String {
    // Pass 1: 0x[0-9a-fA-F]+ -> ⊕
    let mut s = String::with_capacity(line.len());
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if i + 2 < b.len() && b[i] == b'0' && b[i + 1] == b'x' && b[i + 2].is_ascii_hexdigit() {
            i += 2;
            while i < b.len() && b[i].is_ascii_hexdigit() {
                i += 1;
            }
            s.push('⊕');
        } else {
            let ch = line[i..].chars().next().unwrap();
            s.push(ch);
            i += ch.len_utf8();
        }
    }
    // Pass 2: UUID -> ⊕
    let s1 = {
        let mut out = String::with_capacity(s.len());
        let sb = s.as_bytes();
        let mut idx = 0;
        while idx < sb.len() {
            if idx + 36 <= sb.len()
                && sb[idx + 8] == b'-'
                && sb[idx + 13] == b'-'
                && sb[idx + 18] == b'-'
                && sb[idx + 23] == b'-'
                && sb[idx..idx + 36]
                    .iter()
                    .enumerate()
                    .all(|(k, &c)| matches!(k, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
            {
                out.push('⊕');
                idx += 36;
            } else {
                let ch = s[idx..].chars().next().unwrap();
                out.push(ch);
                idx += ch.len_utf8();
            }
        }
        out
    };
    // Pass 3: IPv4(:port)? -> ⊛
    let s2 = {
        let mut out = String::with_capacity(s1.len());
        let sb = s1.as_bytes();
        let mut idx = 0;
        while idx < sb.len() {
            if sb[idx].is_ascii_digit() {
                if let Some(mut end) = match_ipv4(sb, idx) {
                    if sb.get(end) == Some(&b':') {
                        if let Some(p_end) = match_digits_1plus(sb, end + 1) {
                            end = p_end;
                        }
                    }
                    out.push('⊛');
                    idx = end;
                    continue;
                }
            }
            let ch = s1[idx..].chars().next().unwrap();
            out.push(ch);
            idx += ch.len_utf8();
        }
        out
    };
    // Pass 4: \b(?:cuda|gpu|device|worker|rank)\s*[:_]?\s*\d+ -> ⊗
    let s3 = {
        let mut out = String::with_capacity(s2.len());
        let lower = s2.to_ascii_lowercase();
        let lb = lower.as_bytes();
        let mut idx = 0;
        while idx < lb.len() {
            let prev_word = idx > 0 && (lb[idx - 1].is_ascii_alphanumeric() || lb[idx - 1] == b'_');
            let mut matched = None;
            if !prev_word {
                for kw in ["cuda", "gpu", "device", "worker", "rank"] {
                    if lower[idx..].starts_with(kw) {
                        let mut p = idx + kw.len();
                        while p < lb.len() && lb[p].is_ascii_whitespace() {
                            p += 1;
                        }
                        if matches!(lb.get(p), Some(b':' | b'_')) {
                            p += 1;
                        }
                        while p < lb.len() && lb[p].is_ascii_whitespace() {
                            p += 1;
                        }
                        if let Some(end) = match_digits_1plus(lb, p) {
                            matched = Some(end);
                            break;
                        }
                    }
                }
            }
            if let Some(end) = matched {
                out.push('⊗');
                idx = end;
            } else {
                let ch = s2[idx..].chars().next().unwrap();
                out.push(ch);
                idx += ch.len_utf8();
            }
        }
        out
    };
    // Pass 5: \b\d{6,}\b -> ⊘
    let mut out = String::with_capacity(s3.len());
    let sb = s3.as_bytes();
    let mut idx = 0;
    while idx < sb.len() {
        let prev_word = idx > 0 && (sb[idx - 1].is_ascii_alphanumeric() || sb[idx - 1] == b'_');
        if !prev_word && sb[idx].is_ascii_digit() {
            let mut end = idx;
            while end < sb.len() && sb[end].is_ascii_digit() {
                end += 1;
            }
            let next_word = end < sb.len() && (sb[end].is_ascii_alphanumeric() || sb[end] == b'_');
            if end - idx >= 6 && !next_word {
                out.push('⊘');
                idx = end;
                continue;
            }
        }
        let ch = s3[idx..].chars().next().unwrap();
        out.push(ch);
        idx += ch.len_utf8();
    }
    out.trim().to_owned()
}

fn py_round_half_to_even(v: f64) -> i64 {
    let floor = v.floor();
    let frac = v - floor;
    if (frac - 0.5).abs() < 1e-12 {
        let f = floor as i64;
        if f % 2 == 0 {
            f
        } else {
            f + 1
        }
    } else {
        v.round() as i64
    }
}

fn deduplicate_worker_blocks(lines: Vec<String>) -> (Vec<String>, usize, usize) {
    let mut worker_ids: HashSet<String> = HashSet::new();
    for l in &lines {
        if let Some(end) = match_worker_tag(l) {
            worker_ids.insert(l[..end].to_owned());
        }
    }
    if worker_ids.len() < 2 {
        return (lines, 0, worker_ids.len());
    }
    let mut blocks: Vec<(String, Vec<String>)> = Vec::new();
    for l in &lines {
        let wid = match_worker_tag(l).map(|e| l[..e].to_owned());
        if let Some(w) = wid {
            if blocks.last().is_none_or(|(last_w, _)| last_w != &w) {
                blocks.push((w, vec![l.clone()]));
            } else {
                blocks.last_mut().unwrap().1.push(l.clone());
            }
        } else if let Some((_, blines)) = blocks.last_mut() {
            blines.push(l.clone());
        } else {
            blocks.push(("__none__".to_owned(), vec![l.clone()]));
        }
    }
    let block_content = |blines: &[String]| -> String {
        let mut out = Vec::with_capacity(blines.len());
        for l in blines {
            let mut stripped = l.as_str();
            for p_idx in 0..LOG_PREFIX_LABELS.len() {
                if let Some(end) = match_log_prefix(p_idx, l) {
                    stripped = &l[end..];
                    break;
                }
            }
            out.push(stripped);
        }
        out.join("\n").trim().to_owned()
    };
    let mut content_map: HashMap<String, Vec<String>> = HashMap::new();
    for (w, blines) in &blocks {
        if w == "__none__" {
            continue;
        }
        let c = block_content(blines);
        content_map.entry(c).or_default().push(w.clone());
    }
    let total_deduped: usize = content_map
        .values()
        .map(|ws| ws.len().saturating_sub(1))
        .sum();
    if total_deduped == 0 {
        return (lines, 0, worker_ids.len());
    }
    let mut used: HashSet<String> = HashSet::new();
    let mut result = Vec::new();
    for (w, blines) in blocks {
        if w == "__none__" {
            result.extend(blines);
            continue;
        }
        let c = block_content(&blines);
        let Some(ws) = content_map.get(&c) else {
            result.extend(blines);
            continue;
        };
        if !used.insert(c) {
            continue;
        }
        let first_worker = &ws[0];
        for l in blines {
            match match_worker_tag(&l) {
                Some(end) if &l[..end] != first_worker => {}
                _ => result.push(l),
            }
        }
    }
    (result, total_deduped, worker_ids.len())
}

fn collapse_progress_bars(lines: Vec<String>) -> (Vec<String>, usize) {
    let mut result = Vec::new();
    let mut collapsed = 0usize;
    let mut i = 0;
    let n = lines.len();
    while i < n {
        if !is_tqdm_line(&lines[i]) {
            result.push(lines[i].clone());
            i += 1;
            continue;
        }
        let mut group: Vec<(usize, i64)> = Vec::new();
        let mut j = i;
        while j < n {
            if is_tqdm_line(&lines[j]) {
                group.push((j, find_tqdm_pct(&lines[j]).unwrap_or(-1)));
                j += 1;
            } else if lines[j].trim().is_empty() && j + 1 < n && is_tqdm_line(&lines[j + 1]) {
                j += 1;
            } else {
                break;
            }
        }
        if group.len() < 4 {
            result.extend(lines[i..j].iter().cloned());
            i = j;
            continue;
        }
        let min_pct = group.iter().map(|g| g.1).min().unwrap_or(0);
        let max_pct = group.iter().map(|g| g.1).max().unwrap_or(0);
        let mid_pct = py_round_half_to_even(((min_pct + max_pct) as f64) / 2.0);
        let closest_to = |target: i64| -> (usize, i64) {
            let mut best = group[0];
            let mut best_dist = (best.1 - target).abs();
            for &g in &group {
                let d = (g.1 - target).abs();
                if d < best_dist || (d == best_dist && g.0 > best.0) {
                    best = g;
                    best_dist = d;
                }
            }
            best
        };
        let p0 = closest_to(min_pct);
        let mid = closest_to(mid_pct);
        let end = closest_to(max_pct);
        let mut picks = vec![p0];
        if mid.0 != p0.0 && mid.0 != end.0 {
            picks.push(mid);
        }
        if end.0 != p0.0 {
            picks.push(end);
        }
        picks.sort_by_key(|p| p.0);
        let group_refs: Vec<&str> = group.iter().map(|g| lines[g.0].as_str()).collect();
        let dev_ids = extract_device_ids(&group_refs);
        let dropped = group.len() - picks.len();
        result.push(lines[picks[0].0].clone());
        let mut summary = format!("  … ({dropped} more progress updates");
        let variants = describe_numbered_variants(&dev_ids);
        if !variants.is_empty() {
            summary.push_str(", ");
            summary.push_str(&variants);
        }
        summary.push_str(") …");
        result.push(summary);
        for p in &picks[1..] {
            result.push(lines[p.0].clone());
        }
        collapsed += dropped;
        i = j;
    }
    (result, collapsed)
}

fn collapse_similar_lines(lines: Vec<String>) -> (Vec<String>, usize) {
    let mut pass_a: Vec<String> = Vec::new();
    let mut collapsed = 0usize;
    let mut i = 0;
    let n = lines.len();
    let fps: Vec<String> = lines.iter().map(|l| log_clean_fingerprint(l)).collect();
    while i < n {
        let fp = &fps[i];
        let mut j = i + 1;
        while j < n && fps[j] == *fp {
            j += 1;
        }
        let run_len = j - i;
        if run_len >= 5 && !fp.is_empty() {
            pass_a.push(lines[i].clone());
            let run_refs: Vec<&str> = lines[i..j].iter().map(String::as_str).collect();
            let dev_ids = extract_device_ids(&run_refs);
            let dropped = run_len - 1;
            let mut summary = format!("  … ({dropped} more similar");
            let variants = describe_numbered_variants(&dev_ids);
            if !variants.is_empty() {
                summary.push_str(", ");
                summary.push_str(&variants);
            }
            summary.push_str(") …");
            pass_a.push(summary);
            collapsed += dropped;
        } else {
            pass_a.extend(lines[i..j].iter().cloned());
        }
        i = j;
    }

    let pass_a_fps: Vec<String> = pass_a.iter().map(|l| log_clean_fingerprint(l)).collect();
    let mut fp_count: HashMap<&str, usize> = HashMap::new();
    let mut fp_all: HashMap<&str, Vec<&str>> = HashMap::new();
    for (idx, fp) in pass_a_fps.iter().enumerate() {
        if !fp.is_empty() {
            *fp_count.entry(fp.as_str()).or_insert(0) += 1;
            fp_all
                .entry(fp.as_str())
                .or_default()
                .push(pass_a[idx].as_str());
        }
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut pass_b = Vec::new();
    for (idx, l) in pass_a.iter().enumerate() {
        let fp = pass_a_fps[idx].as_str();
        if fp.is_empty() {
            pass_b.push(l.clone());
            continue;
        }
        let total = *fp_count.get(fp).unwrap_or(&0);
        if total < 5 {
            pass_b.push(l.clone());
            continue;
        }
        let entry = seen.entry(fp).or_insert(0);
        let kept = *entry;
        *entry += 1;
        if kept == 0 {
            pass_b.push(l.clone());
            let all_refs = fp_all.get(fp).map(Vec::as_slice).unwrap_or(&[]);
            let dev_ids = extract_device_ids(all_refs);
            let dropped = total - 1;
            let mut summary = format!("  … ({dropped} more similar");
            let variants = describe_numbered_variants(&dev_ids);
            if !variants.is_empty() {
                summary.push_str(", ");
                summary.push_str(&variants);
            }
            summary.push_str(") …");
            pass_b.push(summary);
            collapsed += dropped;
        }
    }
    (pass_b, collapsed)
}

fn detect_log_noise(text: &str) -> Option<Value> {
    if text.is_empty() {
        return None;
    }
    let orig_lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    if orig_lines.len() < 5 {
        return None;
    }
    let mut ops: Vec<Value> = Vec::new();
    let (mut working, workers_deduplicated, worker_count) =
        deduplicate_worker_blocks(orig_lines.clone());
    if workers_deduplicated > 0 {
        ops.push(json!({
            "name": "dedup",
            "desc": format!("合并{workers_deduplicated}个Worker的重复堆栈（{worker_count}个Worker）"),
        }));
    }

    // Pass 0.5: HTTP 2xx/3xx access log noise lines
    let before = working.len();
    working.retain(|l| l.trim().is_empty() || !is_http_2xx_noise_line(l));
    let noise_lines_removed = before - working.len();
    if noise_lines_removed > 0 {
        ops.push(json!({
            "name": "noise",
            "desc": format!("移除{noise_lines_removed}行HTTP成功请求日志"),
        }));
    }

    // Pass 1: per-line prefixes
    let total_non_empty = working.iter().filter(|l| !l.trim().is_empty()).count();
    let mut prefix_lines_stripped = 0usize;
    let mut applied_labels: Vec<String> = Vec::new();
    for (p_idx, label) in LOG_PREFIX_LABELS.iter().enumerate() {
        let cnt = working
            .iter()
            .filter(|l| !l.trim().is_empty() && match_log_prefix(p_idx, l).is_some())
            .count();
        if cnt >= 3 && (cnt as f64) / (total_non_empty.max(1) as f64) >= 0.15 {
            prefix_lines_stripped += cnt;
            working = working
                .into_iter()
                .map(|l| match match_log_prefix(p_idx, &l) {
                    Some(end) => l[end..].to_owned(),
                    None => l,
                })
                .collect();
            applied_labels.push(format!("{cnt}行{label}"));
        }
    }
    let prefix_label = applied_labels.join("、");
    if !applied_labels.is_empty() {
        ops.push(json!({
            "name": "prefix",
            "desc": format!("去除{prefix_label}"),
        }));
    }

    // Pass 2: pointer lines
    let before = working.len();
    working.retain(|l| !is_pointer_line(l));
    let pointer_lines_removed = before - working.len();
    if pointer_lines_removed > 0 {
        ops.push(json!({
            "name": "pointer",
            "desc": format!("移除{pointer_lines_removed}行指向箭头(^^^)"),
        }));
    }

    // Pass 3: shorten long paths
    let mut total_path_chars_shaved = 0usize;
    let mut new_working = Vec::with_capacity(working.len());
    for l in &working {
        let shortened = shorten_long_paths(l);
        total_path_chars_shaved += l.chars().count().saturating_sub(shortened.chars().count());
        new_working.push(shortened);
    }
    let mut paths_shortened_count = 0usize;
    if total_path_chars_shaved > 50 {
        paths_shortened_count = new_working
            .iter()
            .enumerate()
            .filter(|(idx, l)| *idx < orig_lines.len() && l.as_str() != orig_lines[*idx].as_str())
            .count();
        working = new_working;
        ops.push(json!({
            "name": "paths",
            "desc": format!("缩短长路径，节省{total_path_chars_shaved}字符"),
        }));
    }

    // Pass 3.3: tqdm bars
    let (w2, progress_bars_collapsed) = collapse_progress_bars(working);
    working = w2;
    if progress_bars_collapsed > 0 {
        ops.push(json!({
            "name": "progress",
            "desc": format!("压缩{progress_bars_collapsed}行进度条（保留首/中/末）"),
        }));
    }

    // Pass 3.5: similar lines
    let (w3, similar_lines_collapsed) = collapse_similar_lines(working);
    working = w3;
    if similar_lines_collapsed > 0 {
        ops.push(json!({
            "name": "similar",
            "desc": format!("合并{similar_lines_collapsed}行重复/近似日志"),
        }));
    }

    // Pass 4: collapse blank lines
    let before = working.len();
    let mut collapsed_blanks = Vec::with_capacity(working.len());
    let mut prev_blank = false;
    for l in working {
        let blank = l.trim().is_empty();
        if blank && prev_blank {
            continue;
        }
        collapsed_blanks.push(l);
        prev_blank = blank;
    }
    let blank_lines_removed = before - collapsed_blanks.len();
    if blank_lines_removed > 2 {
        ops.push(json!({
            "name": "blanks",
            "desc": format!("合并{blank_lines_removed}个连续空行"),
        }));
    }
    if ops.is_empty() {
        return None;
    }

    let cleaned_text = collapsed_blanks.join("\n");
    let orig_len = text.chars().count();
    let cleaned_len = cleaned_text.chars().count();
    let saved_chars = orig_len.saturating_sub(cleaned_len);
    if saved_chars == 0 {
        return None;
    }
    let saved_pct = py_round_half_to_even((saved_chars as f64) / (orig_len as f64) * 100.0);
    if saved_pct < 8 || saved_chars < 80 {
        return None;
    }

    let mut prefix_example = String::new();
    if prefix_lines_stripped > 0 {
        'outer: for l in &orig_lines {
            for p_idx in 0..LOG_PREFIX_LABELS.len() {
                if let Some(end) = match_log_prefix(p_idx, l) {
                    prefix_example = l[..end].trim().to_owned();
                    break 'outer;
                }
            }
        }
    }

    Some(json!({
        "originalText": text,
        "cleanedText": cleaned_text,
        "ops": ops,
        "prefixExample": prefix_example,
        "prefixLabel": prefix_label,
        "prefixLinesStripped": prefix_lines_stripped,
        "noiseLinesRemoved": noise_lines_removed,
        "pointerLinesRemoved": pointer_lines_removed,
        "pathsShortenedCount": paths_shortened_count,
        "similarLinesCollapsed": similar_lines_collapsed,
        "progressBarsCollapsed": progress_bars_collapsed,
        "workersDeduplicated": workers_deduplicated,
        "workerCount": worker_count,
        "totalLines": total_non_empty,
        "savedChars": saved_chars,
        "savedPct": saved_pct,
    }))
}

async fn incident_digest(
    routes: &NativeRoutes,
    owner_id: i64,
    is_admin: bool,
    window_hours: f64,
    max_items: usize,
) -> Value {
    let log_dir = routes.logs_dir();
    let data_dir = routes.data_dir();
    let report = tokio::task::spawn_blocking(move || {
        diagnose_logs_native(
            &log_dir,
            &data_dir,
            window_hours,
            max_items,
            32 * 1024,
            &Map::new(),
            &owner_id.to_string(),
            is_admin,
        )
    })
    .await
    .ok()
    .flatten();
    let Some(Value::Object(mut report)) = report else {
        return json!({
            "new": [], "escalating": [], "recurring_top": [], "resolved": [],
            "summary": {}, "unavailable": true, "fallback": "unavailable",
        });
    };
    if !is_admin {
        for key in ["inventory", "maintenance", "policy", "evidence_paths", "output_bytes"] {
            report.remove(key);
        }
        if let Some(summary) = report.get_mut("summary").and_then(Value::as_object_mut) {
            for key in ["bytes_scanned", "invalid_lines", "scan_read_errors"] {
                summary.remove(key);
            }
        }
    }
    json!({
        "new": [], "escalating": [], "resolved": [],
        "recurring_top": report.get("incidents").cloned().unwrap_or_else(|| json!([])),
        "summary": report.get("summary").cloned().unwrap_or_else(|| json!({})),
        "unavailable": true,
        "fallback": "incident_journal",
        "diagnostics": report,
    })
}

// ── Storage-independent log diagnostics (`lib/logging_pkg/log_diagnostics.py`) ──

const DIAG_POLICY_STREAMS: [(&str, &str); 23] = [
    ("app", "app.log"),
    ("access", "access.log"),
    ("error", "error.log"),
    ("vendor", "vendor.log"),
    ("frontend", "frontend.log"),
    ("desktop_client_diag", "desktop_client_diag.log"),
    ("incident", "incident.jsonl"),
    ("audit", "audit.log"),
    ("server_console", "server-console.log"),
    ("server_manager", "server-manager.log"),
    ("supervisor_tofu", "supervisor_tofu.log"),
    ("supervisor_watchdog", "supervisor-watchdog.log"),
    ("watchdog", "watchdog.log"),
    ("storage_postgres", "storage-postgresql.log"),
    ("raw_sse_anomaly", "raw_sse_anomaly.log"),
    ("raw_sse", "raw_sse.log"),
    ("cgroup_pressure", "cgroup_pressure.log"),
    ("faulthandler_legacy", "faulthandler.log"),
    ("faulthandler_process", "tofu_faulthandler_*.log"),
    ("desktop_console", "desktop.log"),
    ("desktop_agent_console", "desktop-agent.log"),
    ("desktop_adapter_console", "adapter.log"),
    ("supervisor_server_console", "supervisor-server.log"),
];

fn diag_total_budget_bytes() -> u64 {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    let default_mb: u64 = 1024;
    if let Ok(raw) = std::env::var("TOFU_LOG_TOTAL_BUDGET_BYTES") {
        if !raw.is_empty() {
            let v = raw.trim().parse::<u64>().unwrap_or(default_mb * MIB);
            return v.clamp(64 * MIB, 16 * GIB);
        }
    }
    if let Ok(raw) = std::env::var("TOFU_LOG_TOTAL_BUDGET_MB") {
        if !raw.is_empty() {
            let v = raw.trim().parse::<u64>().unwrap_or(default_mb);
            return v.clamp(64, 16 * 1024) * MIB;
        }
    }
    default_mb * MIB
}

fn bound_diag_text(text: &str, max_chars: usize) -> String {
    let limit = max_chars.max(128);
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_owned();
    }
    let reserve = format!("\n… <log policy omitted {} chars> …\n", chars.len())
        .chars()
        .count();
    let available = limit.saturating_sub(reserve).max(32);
    let head = ((available as f64) * 0.62) as usize;
    let tail = available - head;
    let head_str: String = chars[..head].iter().collect();
    let tail_str: String = chars[chars.len() - tail..].iter().collect();
    let omitted = chars.len() - head - tail;
    format!("{head_str}\n… <log policy omitted {omitted} chars> …\n{tail_str}")
}

fn diag_level_number(level: &str) -> i32 {
    match level {
        "DEBUG" => 10,
        "INFO" => 20,
        "WARNING" => 30,
        "ERROR" => 40,
        "CRITICAL" => 50,
        _ => 0,
    }
}

fn parse_diag_timestamp(val: Option<&Value>) -> f64 {
    const MAX_SAFE: f64 = 253_402_300_799.0;
    match val {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite() && (0.0..=MAX_SAFE).contains(f))
            .unwrap_or(0.0),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.len() < 19 {
                return 0.0;
            }
            let b = t.as_bytes();
            let parse2 = |o: usize| t.get(o..o + 2).and_then(|x| x.parse::<i32>().ok());
            let Some(year) = t.get(0..4).and_then(|x| x.parse::<i32>().ok()) else {
                return 0.0;
            };
            let (Some(month), Some(day), Some(hour), Some(minute), Some(second)) =
                (parse2(5), parse2(8), parse2(11), parse2(14), parse2(17))
            else {
                return 0.0;
            };
            if b.get(4) != Some(&b'-')
                || b.get(7) != Some(&b'-')
                || !matches!(b.get(10), Some(b'T' | b' '))
                || b.get(13) != Some(&b':')
                || b.get(16) != Some(&b':')
            {
                return 0.0;
            }
            let dt = CivilDateTime {
                year,
                month: month as u32,
                day: day as u32,
                hour: hour as u32,
                minute: minute as u32,
                second: second as u32,
                microsecond: 0,
                weekday: 0,
            };
            let mut secs = unix_secs_from_civil(&dt) as f64;
            let rest = &t[19..];
            let mut pos = 0;
            if rest.starts_with('.') {
                let mut end = 1;
                while end < rest.len() && rest.as_bytes()[end].is_ascii_digit() {
                    end += 1;
                }
                if let Ok(frac) = format!("0{}", &rest[..end]).parse::<f64>() {
                    secs += frac;
                }
                pos = end;
            }
            let tz = &rest[pos..];
            if tz.len() >= 6 && matches!(tz.as_bytes()[0], b'+' | b'-') && tz.as_bytes()[3] == b':'
            {
                if let (Some(th), Some(tm)) = (
                    tz.get(1..3).and_then(|x| x.parse::<i64>().ok()),
                    tz.get(4..6).and_then(|x| x.parse::<i64>().ok()),
                ) {
                    let off = (th * 3600 + tm * 60) as f64;
                    if tz.as_bytes()[0] == b'+' {
                        secs -= off;
                    } else {
                        secs += off;
                    }
                }
            }
            if secs.is_finite() && (0.0..=MAX_SAFE).contains(&secs) {
                secs
            } else {
                0.0
            }
        }
        _ => 0.0,
    }
}

fn diag_rotation_family(base: &Path) -> Vec<PathBuf> {
    let Some(parent) = base.parent() else {
        return Vec::new();
    };
    let Some(fname) = base.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let prefix = format!("{fname}.");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut candidates: Vec<(bool, u128, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let is_active = name == fname;
        let is_backup = name
            .strip_prefix(&prefix)
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
        if !is_active && !is_backup {
            continue;
        }
        let Ok(sym) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if sym.file_type().is_symlink() || !sym.is_file() {
            continue;
        }
        let mtime = sym
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        candidates.push((is_active, mtime, name, p));
    }
    candidates.sort_by(|a, b| (b.0, b.1, &b.2).cmp(&(a.0, a.1, &a.2)));
    candidates.into_iter().map(|c| c.3).collect()
}

fn diag_tail_lines(path: &Path, max_bytes: usize) -> (Vec<String>, usize, bool, bool) {
    let Ok(mut file) = std::fs::File::open(path) else {
        return (Vec::new(), 0, false, true);
    };
    let Ok(size) = file.seek(SeekFrom::End(0)) else {
        return (Vec::new(), 0, false, true);
    };
    let keep = (size as usize).min(max_bytes);
    let start = size.saturating_sub(keep as u64);
    let mut starts_on_boundary = false;
    if start > 0 && file.seek(SeekFrom::Start(start - 1)).is_ok() {
        let mut b = [0u8; 1];
        if file.read_exact(&mut b).is_ok() {
            starts_on_boundary = b[0] == b'\n';
        }
    }
    if file.seek(SeekFrom::Start(start)).is_err() {
        return (Vec::new(), 0, false, true);
    }
    let mut buf = vec![0u8; keep];
    let Ok(used) = file.read(&mut buf) else {
        return (Vec::new(), 0, false, true);
    };
    buf.truncate(used);
    let slice = if start > 0 && !starts_on_boundary {
        match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => &[][..],
        }
    } else {
        &buf[..]
    };
    let text = String::from_utf8_lossy(slice);
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    (lines, used, size > keep as u64, false)
}

fn utc_iso_from_f64(secs: f64) -> String {
    let whole = secs.floor() as i64;
    let micros = ((secs - secs.floor()) * 1_000_000.0).round() as u32;
    let (s, us) = if micros >= 1_000_000 {
        (whole + 1, 0)
    } else {
        (whole, micros)
    };
    format!("{}+00:00", civil_from_unix_secs(s, us).format_iso())
}

#[derive(Default)]
struct DiagScan {
    remaining: usize,
    scanned: usize,
    paths: Vec<String>,
    truncated: bool,
    read_errors: i64,
}

impl DiagScan {
    fn read(&mut self, file: &Path) -> Option<Vec<String>> {
        if self.remaining == 0 {
            self.truncated = true;
            return None;
        }
        let (lines, used, omitted, failed) = diag_tail_lines(file, self.remaining);
        self.remaining = self.remaining.saturating_sub(used);
        self.scanned += used;
        self.truncated |= omitted;
        if failed {
            self.read_errors += 1;
        }
        self.paths.push(file.to_string_lossy().into_owned());
        Some(lines)
    }
}

#[allow(clippy::too_many_arguments)]
fn diagnose_logs_native(
    log_dir: &Path,
    data_dir: &Path,
    window_hours: f64,
    max_items: usize,
    max_output_bytes: usize,
    selectors: &Map<String, Value>,
    requesting_user_id: &str,
    include_all_users: bool,
) -> Option<Value> {
    let current = (now_millis() as f64) / 1000.0;
    let hours = window_hours.clamp(0.05, 720.0);
    let cutoff = current - hours * 3600.0;
    let scan_limit = 8 * 1024 * 1024usize;
    let root = std::fs::canonicalize(log_dir).unwrap_or_else(|_| log_dir.to_path_buf());

    struct DiagBucket {
        fingerprint: String,
        level: String,
        logger: String,
        template: String,
        exception: String,
        source: String,
        event: String,
        count: i64,
        checkpoints: i64,
        first_seen_epoch: f64,
        last_seen_epoch: f64,
        sample: String,
        correlations: [BTreeSet<String>; 4],
    }

    let sel_keys = ["request_id", "conversation_id", "task_id", "trace_id"];
    let mut buckets: HashMap<String, DiagBucket> = HashMap::new();
    let mut timeline: Vec<(f64, i64, Value)> = Vec::new();
    let mut invalid = 0i64;
    let mut records = 0i64;
    let mut corr_occ = [0i64; 4];
    let mut scan = DiagScan {
        remaining: scan_limit,
        ..DiagScan::default()
    };

    let mut add_entry = |buckets: &mut HashMap<String, DiagBucket>,
                         fp: &str,
                         entry: &Map<String, Value>,
                         ts: f64,
                         delta: i64| {
        let lvl = {
            let s = val_str(entry.get("level"));
            if s.is_empty() {
                "WARNING".to_owned()
            } else {
                s
            }
        };
        let logger_name = {
            let s = val_str(entry.get("logger"));
            if s.is_empty() {
                "unknown".to_owned()
            } else {
                s
            }
        };
        let bucket = buckets.entry(fp.to_owned()).or_insert_with(|| DiagBucket {
            fingerprint: fp.chars().take(64).collect(),
            level: lvl.chars().take(16).collect(),
            logger: logger_name.chars().take(256).collect(),
            template: bound_diag_text(&val_str(entry.get("template")), 300),
            exception: bound_diag_text(&val_str(entry.get("exception")), 160),
            source: val_str(entry.get("source")).chars().take(200).collect(),
            event: val_str(entry.get("event")).chars().take(128).collect(),
            count: 0,
            checkpoints: 0,
            first_seen_epoch: ts,
            last_seen_epoch: ts,
            sample: bound_diag_text(&val_str(entry.get("sample")), 700),
            correlations: Default::default(),
        });
        bucket.count += delta;
        bucket.checkpoints += 1;
        if ts < bucket.first_seen_epoch {
            bucket.first_seen_epoch = ts;
        }
        if ts >= bucket.last_seen_epoch {
            bucket.last_seen_epoch = ts;
            bucket.sample = bound_diag_text(&val_str(entry.get("sample")), 700);
            let src = val_str(entry.get("source"));
            if !src.is_empty() {
                bucket.source = src.chars().take(200).collect();
            }
            let exc = val_str(entry.get("exception"));
            if !exc.is_empty() {
                bucket.exception = exc.chars().take(200).collect();
            }
            let ev = val_str(entry.get("event"));
            if !ev.is_empty() {
                bucket.event = ev.chars().take(200).collect();
            }
        }
        if diag_level_number(&lvl) > diag_level_number(&bucket.level) {
            bucket.level = lvl.clone();
        }
        for (k_idx, key) in sel_keys.iter().enumerate() {
            let val: String = val_str(entry.get(*key)).chars().take(128).collect();
            if !val.is_empty() {
                corr_occ[k_idx] += delta;
                if bucket.correlations[k_idx].len() < 8 {
                    bucket.correlations[k_idx].insert(val);
                }
            }
        }
    };

    for file_path in diag_rotation_family(&root.join("incident.jsonl")) {
        let Some(lines) = scan.read(&file_path) else {
            break;
        };
        for line in lines {
            let Ok(Value::Object(mut entry)) = serde_json::from_str::<Value>(&line) else {
                invalid += 1;
                continue;
            };
            let ts = parse_diag_timestamp(entry.get("timestamp"));
            if ts < cutoff {
                continue;
            }
            let sel_ok = selectors.iter().all(|(k, expected)| {
                let Some(exp) = expected.as_str() else {
                    return true;
                };
                entry.get(k).and_then(Value::as_str).unwrap_or("") == exp
            });
            if !sel_ok {
                continue;
            }
            if !include_all_users && !requesting_user_id.is_empty() {
                let entry_user = val_str(entry.get("user_id"));
                if entry_user != requesting_user_id {
                    continue;
                }
            }
            let (fp, recovered_template) = incident_fingerprint(&entry);
            if let Some(template) = recovered_template {
                if val_str(entry.get("sample")).is_empty()
                    && val_str(entry.get("template")).is_empty()
                {
                    return None;
                }
                entry.insert("template".to_owned(), Value::String(template));
            }
            let delta = val_i64(entry.get("occurrence_delta")).clamp(1, 1_000_000_000);
            add_entry(&mut buckets, &fp, &entry, ts, delta);
            records += 1;
            let checkpoint = json!({
                "timestamp": entry.get("timestamp").cloned().unwrap_or(Value::Null),
                "level": entry.get("level").cloned().unwrap_or(Value::Null),
                "fingerprint": entry.get("fingerprint").cloned().unwrap_or(Value::Null),
                "event": val_str(entry.get("event")),
                "request_id": val_str(entry.get("request_id")),
                "sample": bound_diag_text(&val_str(entry.get("sample")), 240),
            });
            timeline.push((ts, records, checkpoint));
        }
    }

    let fallback_allowed =
        selectors.is_empty() && (requesting_user_id.is_empty() || include_all_users);
    let mut used_legacy = false;
    if buckets.is_empty() && fallback_allowed && scan.remaining > 0 {
        for file_path in diag_rotation_family(&root.join("error.log")) {
            let Some(lines) = scan.read(&file_path) else {
                break;
            };
            used_legacy = true;
            for (level, logger, text, timestamp_ms) in replay_log_lines_slice(&lines) {
                let ts = timestamp_ms as f64 / 1000.0;
                if ts < cutoff {
                    continue;
                }
                let sample = bound_diag_text(&text, 2_000);
                let (fingerprint, template) = fingerprint_text(&level, &logger, &sample, None);
                let entry = Map::from_iter([
                    ("level".to_owned(), Value::String(level)),
                    ("logger".to_owned(), Value::String(logger)),
                    ("template".to_owned(), Value::String(template)),
                    ("sample".to_owned(), Value::String(sample)),
                ]);
                add_entry(&mut buckets, &fingerprint, &entry, ts, 1);
                records += 1;
            }
        }
    }

    let mut ordered: Vec<DiagBucket> = buckets.into_values().collect();
    ordered.sort_by(|a, b| {
        diag_level_number(&b.level)
            .cmp(&diag_level_number(&a.level))
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| {
                b.last_seen_epoch
                    .partial_cmp(&a.last_seen_epoch)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.fingerprint.cmp(&b.fingerprint))
    });
    let total_occurrences: i64 = ordered.iter().map(|b| b.count).sum();
    let unique_fingerprints = ordered.len();

    let incidents: Vec<Value> = ordered
        .into_iter()
        .take(max_items)
        .map(|b| {
            let mut m = Map::new();
            let push_ne = |m: &mut Map<String, Value>, k: &str, v: String| {
                if !v.is_empty() {
                    m.insert(k.to_owned(), Value::String(v));
                }
            };
            push_ne(&mut m, "fingerprint", b.fingerprint);
            push_ne(&mut m, "level", b.level);
            push_ne(&mut m, "logger", b.logger);
            push_ne(&mut m, "template", b.template);
            push_ne(&mut m, "exception", b.exception);
            push_ne(&mut m, "source", b.source);
            push_ne(&mut m, "event", b.event);
            m.insert("count".to_owned(), Value::from(b.count));
            m.insert("checkpoints".to_owned(), Value::from(b.checkpoints));
            push_ne(&mut m, "sample", bound_diag_text(&b.sample, 500));
            m.insert(
                "first_seen".to_owned(),
                Value::String(utc_iso_from_f64(b.first_seen_epoch)),
            );
            m.insert(
                "last_seen".to_owned(),
                Value::String(utc_iso_from_f64(b.last_seen_epoch)),
            );
            m.insert(
                "age_seconds".to_owned(),
                Value::from(((current - b.last_seen_epoch) as i64).max(0)),
            );
            let mut corr_map = Map::new();
            for (k_idx, key) in sel_keys.iter().enumerate() {
                if !b.correlations[k_idx].is_empty() {
                    corr_map.insert(
                        (*key).to_owned(),
                        Value::Array(
                            b.correlations[k_idx]
                                .iter()
                                .cloned()
                                .map(Value::String)
                                .collect(),
                        ),
                    );
                }
            }
            if !corr_map.is_empty() {
                m.insert("correlations".to_owned(), Value::Object(corr_map));
            }
            Value::Object(m)
        })
        .collect();

    timeline.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.1.cmp(&a.1))
    });
    let tl_out: Vec<Value> = timeline
        .into_iter()
        .take(20.min(max_items))
        .map(|(_, _, cp)| cp)
        .collect();

    // Build log directory inventory
    let budget_bytes = diag_total_budget_bytes();
    let mut inv_files: Vec<(u64, String, Value)> = Vec::new();
    let mut inv_unmanaged: Vec<Value> = Vec::new();
    let mut inv_insecure: Vec<Value> = Vec::new();
    let mut inv_total = 0u64;
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(sym) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if sym.file_type().is_symlink() || !sym.is_file() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            let size = sym.len();
            inv_total = inv_total.saturating_add(size);
            let mut family = "";
            for &(stream, fname) in &DIAG_POLICY_STREAMS {
                if name == fname {
                    family = stream;
                    break;
                }
            }
            if family.is_empty() {
                for &(stream, fname) in &DIAG_POLICY_STREAMS {
                    if !fname.contains('*') && name.starts_with(&format!("{fname}.")) {
                        family = stream;
                        break;
                    }
                }
            }
            if family.is_empty()
                && name
                    .strip_prefix("tofu_faulthandler_")
                    .and_then(|r| r.strip_suffix(".log"))
                    .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
            {
                family = "faulthandler_process";
            }
            let mtime = sym
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let row = json!({
                "name": name,
                "bytes": size,
                "modified": utc_iso_from_f64(mtime),
                "family": if family.is_empty() { "unmanaged" } else { family },
            });
            if family.is_empty() {
                inv_unmanaged.push(row.clone());
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = sym.permissions().mode() & 0o7777;
                    if mode != 0o600 {
                        inv_insecure.push(json!({
                            "name": name,
                            "mode": format!("{mode:04o}"),
                            "expected_mode": "0600",
                        }));
                    }
                }
            }
            inv_files.push((size, name, row));
        }
    }
    inv_files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let file_count = inv_files.len();
    let largest_files: Vec<Value> = inv_files.into_iter().take(16).map(|x| x.2).collect();
    let insecure_count = inv_insecure.len();
    inv_unmanaged.truncate(24);
    inv_insecure.truncate(24);
    let over_budget_bytes = inv_total.saturating_sub(budget_bytes);

    let maintenance_val: Value = std::fs::read_to_string(data_dir.join("log-maintenance-last.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .map(|v| {
            let count_arr = |k: &str| {
                v.get(k)
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0)
            };
            let errs: Vec<Value> = v
                .get("errors")
                .and_then(Value::as_array)
                .map(|a| a.iter().take(10).cloned().collect())
                .unwrap_or_default();
            json!({
                "timestamp": v.get("timestamp").cloned().unwrap_or(Value::Null),
                "dry_run": v.get("dry_run").and_then(Value::as_bool).unwrap_or(false),
                "skipped": v.get("skipped").and_then(Value::as_bool).unwrap_or(false),
                "before_bytes": v.get("before_bytes").cloned().unwrap_or(json!(0)),
                "after_bytes_estimate": v.get("after_bytes_estimate").cloned().unwrap_or(json!(0)),
                "reclaimed_bytes_estimate": v.get("reclaimed_bytes_estimate").cloned().unwrap_or(json!(0)),
                "budget_bytes": v.get("budget_bytes").cloned().unwrap_or(json!(0)),
                "over_budget_bytes": v.get("over_budget_bytes").cloned().unwrap_or(json!(0)),
                "rotated_count": count_arr("rotated"),
                "compacted_count": count_arr("compacted"),
                "removed_count": count_arr("removed"),
                "permissions_hardened_count": count_arr("permissions_hardened"),
                "unmanaged_count": count_arr("unmanaged"),
                "errors": errs,
            })
        })
        .unwrap_or_else(|| json!({}));

    let mut joined = String::new();
    for item in incidents.iter().take(10) {
        joined.push_str(&val_str(item.get("logger")));
        joined.push(' ');
        joined.push_str(&val_str(item.get("template")));
        joined.push(' ');
        joined.push_str(&val_str(item.get("exception")));
        joined.push(' ');
    }
    let joined_low = joined.to_ascii_lowercase();
    let mut hints: Vec<Value> = Vec::new();
    if over_budget_bytes > 0 {
        hints.push(Value::String(
            "Run log maintenance; the direct log directory is over budget.".to_owned(),
        ));
    }
    if insecure_count > 0 {
        hints.push(Value::String(
            "Run log maintenance; managed evidence has non-private file modes.".to_owned(),
        ));
    }
    if ["storage", "postgres", "database", "sqlite"]
        .iter()
        .any(|t| joined_low.contains(t))
    {
        hints.push(Value::String(
            "Check storage-sidecar/PG health first; this report does not depend on either."
                .to_owned(),
        ));
    }
    if ["queue recovered", "shed", "logbudget"]
        .iter()
        .any(|t| joined_low.contains(t))
    {
        hints.push(Value::String(
            "A flood-control signal fired; fix the leading fingerprint, not the shed notices."
                .to_owned(),
        ));
    }
    if ["oom", "cgroup", "sigkill", "memory"]
        .iter()
        .any(|t| joined_low.contains(t))
    {
        hints.push(Value::String(
            "Correlate the timestamp with cgroup_pressure.log and worker restart state.".to_owned(),
        ));
    }
    if hints.is_empty() && !incidents.is_empty() {
        hints.push(Value::String(
            "Start with the highest-count/highest-level fingerprint and use its correlation ids for a narrow evidence lookup.".to_owned(),
        ));
    }
    hints.truncate(4);

    let mut report = json!({
        "schema_version": 1,
        "generated_at": utc_iso_from_f64(current),
        "scope": {
            "window_hours": hours,
            "selectors": Value::Object(selectors.clone()),
            "requesting_user_id": requesting_user_id.chars().take(128).collect::<String>(),
            "include_all_users": include_all_users,
            "max_output_bytes": max_output_bytes,
        },
        "summary": {
            "source": if used_legacy { "error_log_fallback" } else { "incident_journal" },
            "storage_independent": true,
            "bytes_scanned": scan.scanned,
            "physical_checkpoints": records,
            "occurrences": total_occurrences,
            "unique_fingerprints": unique_fingerprints,
            "returned_fingerprints": incidents.len(),
            "invalid_lines": invalid,
            "scan_truncated": scan.truncated,
            "scan_read_errors": scan.read_errors,
            "correlation_occurrences": if used_legacy {
                Value::Null
            } else {
                json!({
                    "request_id": corr_occ[0],
                    "conversation_id": corr_occ[1],
                    "task_id": corr_occ[2],
                    "trace_id": corr_occ[3],
                })
            },
        },
        "incidents": incidents,
        "timeline": tl_out,
        "inventory": {
            "total_bytes": inv_total,
            "budget_bytes": budget_bytes,
            "over_budget_bytes": over_budget_bytes,
            "file_count": file_count,
            "largest_files": largest_files,
            "unmanaged_files": inv_unmanaged,
            "insecure_managed_count": insecure_count,
            "insecure_managed_files": inv_insecure,
        },
        "maintenance": maintenance_val,
        "policy": {
            "schema_version": 1,
            "stream_count": DIAG_POLICY_STREAMS.len(),
            "total_budget_bytes": budget_bytes,
        },
        "action_hints": hints,
        "evidence_paths": scan.paths,
        "truncated": false,
    });

    // Fit report under `max_output_bytes` mirroring `_fit_report`.
    let target_bytes = max_output_bytes.saturating_sub(64).max(1024);
    let encoded_len = |v: &Value| serde_json::to_vec(v).map(|b| b.len()).unwrap_or(0);
    while encoded_len(&report) > target_bytes {
        report["truncated"] = Value::Bool(true);
        if report["timeline"]
            .as_array_mut()
            .is_some_and(|a| a.pop().is_some())
        {
            continue;
        }
        if report["inventory"]["unmanaged_files"]
            .as_array_mut()
            .is_some_and(|a| a.pop().is_some())
        {
            continue;
        }
        if report["inventory"]["insecure_managed_files"]
            .as_array_mut()
            .is_some_and(|a| a.pop().is_some())
        {
            continue;
        }
        if report["inventory"]["largest_files"]
            .as_array_mut()
            .is_some_and(|a| a.len() > 5 && a.pop().is_some())
        {
            continue;
        }
        if report["maintenance"]
            .as_object()
            .is_some_and(|m| m.len() > 2)
        {
            let ob = report["maintenance"]
                .get("over_budget_bytes")
                .cloned()
                .unwrap_or(json!(0));
            report["maintenance"] = json!({"available": true, "over_budget_bytes": ob});
            continue;
        }
        let needs_trim = report["incidents"].as_array().is_some_and(|arr| {
            arr.iter().any(|item| {
                item.get("sample")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.chars().count() > 240)
            })
        });
        if needs_trim {
            if let Some(arr) = report["incidents"].as_array_mut() {
                for item in arr {
                    if let Some(s) = item.get("sample").and_then(Value::as_str) {
                        item["sample"] = Value::String(bound_diag_text(s, 240));
                    }
                }
            }
            continue;
        }
        if report["incidents"]
            .as_array_mut()
            .is_some_and(|a| a.len() > 3 && a.pop().is_some())
        {
            continue;
        }
        if report["action_hints"]
            .as_array_mut()
            .is_some_and(|a| a.len() > 2 && a.pop().is_some())
        {
            continue;
        }
        if report["incidents"]
            .as_array_mut()
            .is_some_and(|a| a.len() > 1 && a.pop().is_some())
        {
            continue;
        }
        let first_inc: Vec<Value> = report["incidents"]
            .as_array()
            .map(|a| a.iter().take(1).cloned().collect())
            .unwrap_or_default();
        report = json!({
            "schema_version": 1,
            "generated_at": report["generated_at"],
            "summary": report["summary"],
            "incidents": first_inc,
            "truncated": true,
        });
        break;
    }
    let ret_len = report["incidents"].as_array().map(Vec::len).unwrap_or(0);
    if let Some(summary) = report.get_mut("summary").and_then(Value::as_object_mut) {
        summary.insert("returned_fingerprints".to_owned(), Value::from(ret_len));
    }
    let sz1 = encoded_len(&report);
    report["output_bytes"] = Value::from(sz1);
    let sz2 = encoded_len(&report);
    report["output_bytes"] = Value::from(sz2);
    Some(report)
}
