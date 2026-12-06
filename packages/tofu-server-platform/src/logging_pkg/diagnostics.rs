#![forbid(unsafe_code)]
//! Database-independent, byte-bounded log diagnostics engine
//! (`lib/logging_pkg/log_diagnostics.py`).

use crate::error::{RpcError, RpcResult};
use crate::logging_pkg::aggregates::{fingerprint_text, replay_log_lines_slice};
use crate::logging_pkg::common::{
    bound_text, bounded_int_val, format_python_utc_iso, is_truthy, sanitize_json_value,
    truncate_chars, value_or_empty_str, LOG_FILE_MODE, MAX_SAFE_EPOCH,
};
use crate::logging_pkg::policy::{find_policy_by_filename, POLICIES};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const SCHEMA_VERSION: i64 = 1;
const MAX_SCAN_BYTES: i128 = 64 * 1024 * 1024;
const DEFAULT_SCAN_BYTES: i128 = 8 * 1024 * 1024;
const SELECTOR_KEYS: [&str; 4] = ["request_id", "conversation_id", "task_id", "trace_id"];

fn level_number(level: &str) -> i32 {
    match level {
        "DEBUG" => 10,
        "INFO" => 20,
        "WARNING" => 30,
        "ERROR" => 40,
        "CRITICAL" => 50,
        _ => 0,
    }
}

fn fault_process_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^tofu_faulthandler_\d+\.log$").expect("fault_process_re"))
}

#[derive(Debug, Clone, Copy)]
struct OrdF64(f64);

impl PartialEq for OrdF64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}
impl Eq for OrdF64 {}
impl PartialOrd for OrdF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for OrdF64 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

fn parse_timestamp(value: Option<&Value>) -> f64 {
    let Some(val) = value else {
        return 0.0;
    };
    match val {
        Value::Bool(b) => return if *b { 1.0 } else { 0.0 },
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                return if f.is_finite() && (0.0..=MAX_SAFE_EPOCH).contains(&f) {
                    f
                } else {
                    0.0
                };
            }
            return 0.0;
        }
        Value::Null => return 0.0,
        _ => {}
    }
    let raw_str = match val {
        Value::String(s) => s.trim().to_string(),
        other => other.to_string(),
    };
    if raw_str.is_empty() {
        return 0.0;
    }

    // Try RFC3339 / ISO-8601 with timezone (also allowing space separator).
    let mut iso_candidate = raw_str.clone();
    if iso_candidate.len() > 10 && iso_candidate.as_bytes()[10] == b' ' {
        iso_candidate.replace_range(10..11, "T");
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(&iso_candidate) {
        let ts = dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64 / 1e9);
        return if ts.is_finite() && (0.0..=MAX_SAFE_EPOCH).contains(&ts) {
            ts
        } else {
            0.0
        };
    }

    // Try naive ISO-8601 (local time, matching Python datetime.fromisoformat).
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(&raw_str, fmt) {
            if let Some(dt) = Local.from_local_datetime(&ndt).earliest() {
                let ts = dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64 / 1e9);
                if ts.is_finite() && (0.0..=MAX_SAFE_EPOCH).contains(&ts) {
                    return ts;
                }
            }
        }
    }

    // Fallback: first 19 chars as UTC '%Y-%m-%d %H:%M:%S'.
    if raw_str.len() >= 19 && raw_str.is_char_boundary(19) {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(&raw_str[..19], "%Y-%m-%d %H:%M:%S") {
            let ts = ndt.and_utc().timestamp() as f64;
            if ts.is_finite() && (0.0..=MAX_SAFE_EPOCH).contains(&ts) {
                return ts;
            }
        }
    }
    0.0
}

/// Replace bare non-standard JSON `NaN`/`Infinity`/`-Infinity` tokens outside strings
/// with `null` so Python-written JSONL lines containing `NaN` parse cleanly.
fn sanitize_nonstandard_json_tokens(line: &str) -> String {
    let bytes = line.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < n {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            out.push(b as char);
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }
        let rest = &line[i..];
        let matched_len = if rest.starts_with("-Infinity") {
            Some(9)
        } else if rest.starts_with("Infinity") {
            Some(8)
        } else if rest.starts_with("NaN") {
            Some(3)
        } else {
            None
        };
        if let Some(len) = matched_len {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_';
            let next_ok =
                i + len >= n || (!bytes[i + len].is_ascii_alphanumeric() && bytes[i + len] != b'_');
            if prev_ok && next_ok {
                out.push_str("null");
                i += len;
                continue;
            }
        }
        // Safe to advance by full UTF-8 char.
        if let Some(ch) = line[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn parse_json_line(line: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(line) {
        return Some(v);
    }
    if line.contains("NaN") || line.contains("Infinity") {
        let cleaned = sanitize_nonstandard_json_tokens(line);
        if let Ok(v) = serde_json::from_str::<Value>(&cleaned) {
            return Some(v);
        }
    }
    None
}

fn is_numbered_backup_name(candidate: &str, base: &str) -> bool {
    let Some(rest) = candidate.strip_prefix(base) else {
        return false;
    };
    let Some(digits) = rest.strip_prefix('.') else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn mtime_f64(meta: &fs::Metadata) -> f64 {
    meta.mtime() as f64 + (meta.mtime_nsec() as f64 / 1e9)
}

fn rotation_family(path: &Path) -> Vec<PathBuf> {
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    let Some(base_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut candidates: Vec<(bool, f64, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let candidate = entry.path();
        let Some(name) = candidate.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_active = name == base_name;
        let is_numbered = !is_active && is_numbered_backup_name(name, base_name);
        if !is_active && !is_numbered {
            continue;
        }
        let Ok(info) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        if info.file_type().is_symlink() || !info.file_type().is_file() {
            continue;
        }
        candidates.push((is_active, mtime_f64(&info), name.to_string(), candidate));
    }
    candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
    });
    candidates.into_iter().map(|item| item.3).collect()
}

fn tail_lines(
    path: &Path,
    max_bytes: usize,
    simulated_errors: &HashSet<String>,
) -> (Vec<String>, usize, bool, bool) {
    let path_str = path.to_string_lossy();
    if simulated_errors.contains(path_str.as_ref()) {
        return (Vec::new(), 0, false, true);
    }
    let Ok(mut handle) = File::open(path) else {
        return (Vec::new(), 0, false, true);
    };
    let Ok(size_u64) = handle.seek(SeekFrom::End(0)) else {
        return (Vec::new(), 0, false, true);
    };
    let size = size_u64 as usize;
    let keep = size.min(max_bytes);
    let start = size.saturating_sub(keep);
    let mut starts_on_line_boundary = false;
    if start > 0 {
        if handle.seek(SeekFrom::Start((start - 1) as u64)).is_err() {
            return (Vec::new(), 0, false, true);
        }
        let mut prev = [0u8; 1];
        if handle.read(&mut prev).is_err() {
            return (Vec::new(), 0, false, true);
        }
        starts_on_line_boundary = prev[0] == b'\n';
    }
    if handle.seek(SeekFrom::Start(start as u64)).is_err() {
        return (Vec::new(), 0, false, true);
    }
    let mut data = vec![0u8; keep];
    let mut total_read = 0;
    while total_read < keep {
        match handle.read(&mut data[total_read..]) {
            Ok(0) => break,
            Ok(n) => total_read += n,
            Err(_) => return (Vec::new(), 0, false, true),
        }
    }
    data.truncate(total_read);
    let used = data.len();
    let slice = if start > 0 && !starts_on_line_boundary {
        match data.iter().position(|&b| b == b'\n') {
            Some(boundary) => &data[boundary + 1..],
            None => &[],
        }
    } else {
        &data[..]
    };
    let decoded = String::from_utf8_lossy(slice);
    let lines: Vec<String> = decoded.lines().map(ToString::to_string).collect();
    (lines, used, size > keep, false)
}

fn selector_match(entry: &Map<String, Value>, selectors: &HashMap<String, String>) -> bool {
    for (key, expected) in selectors {
        if !expected.is_empty() && value_or_empty_str(entry.get(key)) != *expected {
            return false;
        }
    }
    true
}

struct IncidentBucket {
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

/// Preserve a persisted incident identity or derive it from the original text.
pub fn incident_fingerprint(entry: &Map<String, Value>) -> (String, Option<String>) {
    let persisted = value_or_empty_str(entry.get("fingerprint"));
    if !persisted.is_empty() {
        return (persisted, None);
    }
    let level = value_or_empty_str(entry.get("level"));
    let level = if level.is_empty() { "WARNING" } else { &level };
    let logger = value_or_empty_str(entry.get("logger"));
    let logger = if logger.is_empty() { "unknown" } else { &logger };
    let sample = value_or_empty_str(entry.get("sample"));
    let text = if sample.is_empty() {
        value_or_empty_str(entry.get("template"))
    } else {
        sample
    };
    let (fingerprint, template) = fingerprint_text(level, logger, &text, None);
    (fingerprint, Some(template))
}

fn add_entry(buckets: &mut HashMap<String, IncidentBucket>, entry: &Map<String, Value>, ts: f64) {
    let (fp, tmpl_override) = incident_fingerprint(entry);
    let bucket = buckets.entry(fp.clone()).or_insert_with(|| {
        let lvl = value_or_empty_str(entry.get("level"));
        let lgr = value_or_empty_str(entry.get("logger"));
        let tmpl = tmpl_override
            .clone()
            .unwrap_or_else(|| value_or_empty_str(entry.get("template")));
        IncidentBucket {
            fingerprint: truncate_chars(&fp, 64),
            level: truncate_chars(if lvl.is_empty() { "WARNING" } else { &lvl }, 16),
            logger: truncate_chars(if lgr.is_empty() { "unknown" } else { &lgr }, 256),
            template: bound_text(&tmpl, 300),
            exception: bound_text(&value_or_empty_str(entry.get("exception")), 160),
            source: truncate_chars(&value_or_empty_str(entry.get("source")), 200),
            event: truncate_chars(&value_or_empty_str(entry.get("event")), 128),
            count: 0,
            checkpoints: 0,
            first_seen_epoch: ts,
            last_seen_epoch: ts,
            sample: bound_text(&value_or_empty_str(entry.get("sample")), 700),
            correlations: [
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
            ],
        }
    });

    let delta = bounded_int_val(entry.get("occurrence_delta"), 1, 1, 1_000_000_000) as i64;
    bucket.count += delta;
    bucket.checkpoints += 1;
    if ts < bucket.first_seen_epoch {
        bucket.first_seen_epoch = ts;
    }
    if ts >= bucket.last_seen_epoch {
        bucket.last_seen_epoch = ts;
        bucket.sample = bound_text(&value_or_empty_str(entry.get("sample")), 700);
        let src = value_or_empty_str(entry.get("source"));
        if !src.is_empty() {
            bucket.source = truncate_chars(&src, 200);
        }
        let exc = value_or_empty_str(entry.get("exception"));
        if !exc.is_empty() {
            bucket.exception = truncate_chars(&exc, 200);
        }
        let evt = value_or_empty_str(entry.get("event"));
        if !evt.is_empty() {
            bucket.event = truncate_chars(&evt, 200);
        }
    }
    let entry_lvl = value_or_empty_str(entry.get("level"));
    if level_number(&entry_lvl) > level_number(&bucket.level) {
        bucket.level = entry_lvl;
    }
    for (idx, key) in SELECTOR_KEYS.iter().enumerate() {
        let val = truncate_chars(&value_or_empty_str(entry.get(*key)), 128);
        if !val.is_empty() && bucket.correlations[idx].len() < 8 {
            bucket.correlations[idx].insert(val);
        }
    }
}

fn public_bucket(bucket: &IncidentBucket, now: f64) -> Value {
    let mut out = Map::new();
    if !bucket.fingerprint.is_empty() {
        out.insert("fingerprint".to_string(), json!(bucket.fingerprint));
    }
    if !bucket.level.is_empty() {
        out.insert("level".to_string(), json!(bucket.level));
    }
    if !bucket.logger.is_empty() {
        out.insert("logger".to_string(), json!(bucket.logger));
    }
    if !bucket.template.is_empty() {
        out.insert("template".to_string(), json!(bucket.template));
    }
    if !bucket.exception.is_empty() {
        out.insert("exception".to_string(), json!(bucket.exception));
    }
    if !bucket.source.is_empty() {
        out.insert("source".to_string(), json!(bucket.source));
    }
    if !bucket.event.is_empty() {
        out.insert("event".to_string(), json!(bucket.event));
    }
    out.insert("count".to_string(), json!(bucket.count));
    out.insert("checkpoints".to_string(), json!(bucket.checkpoints));
    if !bucket.sample.is_empty() {
        out.insert("sample".to_string(), json!(bucket.sample));
    }
    out.insert(
        "first_seen".to_string(),
        json!(format_python_utc_iso(bucket.first_seen_epoch)),
    );
    out.insert(
        "last_seen".to_string(),
        json!(format_python_utc_iso(bucket.last_seen_epoch)),
    );
    out.insert(
        "age_seconds".to_string(),
        json!(((now - bucket.last_seen_epoch) as i64).max(0)),
    );
    let mut corr_map = Map::new();
    for (idx, key) in SELECTOR_KEYS.iter().enumerate() {
        if !bucket.correlations[idx].is_empty() {
            let vals: Vec<Value> = bucket.correlations[idx]
                .iter()
                .map(|s| Value::String(s.clone()))
                .collect();
            corr_map.insert((*key).to_string(), Value::Array(vals));
        }
    }
    if !corr_map.is_empty() {
        out.insert("correlations".to_string(), Value::Object(corr_map));
    }
    Value::Object(out)
}

struct ScanMeta {
    source: &'static str,
    paths: Vec<String>,
    bytes_scanned: usize,
    records: i64,
    invalid_lines: i64,
    scan_truncated: bool,
    scan_read_errors: i64,
    correlation_occurrences: Option<Map<String, Value>>,
    timeline: Vec<Value>,
}

struct TimelineItem {
    ts: OrdF64,
    seq: i64,
    checkpoint: Value,
}

impl PartialEq for TimelineItem {
    fn eq(&self, other: &Self) -> bool {
        self.ts == other.ts && self.seq == other.seq
    }
}
impl Eq for TimelineItem {}
impl PartialOrd for TimelineItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TimelineItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.ts
            .cmp(&other.ts)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

fn scan_incidents(
    log_dir: &Path,
    cutoff: f64,
    scan_bytes: usize,
    selectors: &HashMap<String, String>,
    requesting_user_id: &str,
    include_all_users: bool,
    simulated_errors: &HashSet<String>,
) -> (Vec<IncidentBucket>, ScanMeta) {
    let mut buckets: HashMap<String, IncidentBucket> = HashMap::new();
    let mut heap: BinaryHeap<Reverse<TimelineItem>> = BinaryHeap::new();
    let mut scanned = 0usize;
    let mut invalid = 0i64;
    let mut records = 0i64;
    let mut paths = Vec::new();
    let mut truncated = false;
    let mut read_errors = 0i64;
    let mut corr_counts = [0i64; 4];
    let mut remaining = scan_bytes;

    for path in rotation_family(&log_dir.join("incident.jsonl")) {
        if remaining == 0 {
            truncated = true;
            break;
        }
        let (lines, used, omitted, failed) = tail_lines(&path, remaining, simulated_errors);
        truncated = truncated || omitted;
        if failed {
            read_errors += 1;
        }
        remaining = remaining.saturating_sub(used);
        scanned += used;
        paths.push(path.to_string_lossy().into_owned());
        for line in lines {
            let Some(Value::Object(entry)) = parse_json_line(&line) else {
                invalid += 1;
                continue;
            };
            let ts = parse_timestamp(entry.get("timestamp"));
            if ts < cutoff || !selector_match(&entry, selectors) {
                continue;
            }
            let entry_user = value_or_empty_str(entry.get("user_id"));
            if !include_all_users
                && !requesting_user_id.is_empty()
                && entry_user != requesting_user_id
            {
                continue;
            }
            add_entry(&mut buckets, &entry, ts);
            records += 1;
            let delta = bounded_int_val(entry.get("occurrence_delta"), 1, 1, 1_000_000_000) as i64;
            for (idx, key) in SELECTOR_KEYS.iter().enumerate() {
                if is_truthy(entry.get(*key)) {
                    corr_counts[idx] += delta;
                }
            }
            let checkpoint = json!({
                "timestamp": entry.get("timestamp").cloned().unwrap_or(Value::Null),
                "level": entry.get("level").cloned().unwrap_or(Value::Null),
                "fingerprint": entry.get("fingerprint").cloned().unwrap_or(Value::Null),
                "event": entry.get("event").filter(|v| is_truthy(Some(v))).cloned().unwrap_or(json!("")),
                "request_id": entry.get("request_id").filter(|v| is_truthy(Some(v))).cloned().unwrap_or(json!("")),
                "sample": bound_text(&value_or_empty_str(entry.get("sample")), 240),
            });
            let item = Reverse(TimelineItem {
                ts: OrdF64(ts),
                seq: records,
                checkpoint,
            });
            if heap.len() < 200 {
                heap.push(item);
            } else if let Some(mut top) = heap.peek_mut() {
                if item.0 > top.0 {
                    *top = item;
                }
            }
        }
    }

    let mut timeline_items: Vec<TimelineItem> = heap.into_iter().map(|r| r.0).collect();
    timeline_items.sort_by(|a, b| b.cmp(a));
    let timeline: Vec<Value> = timeline_items.into_iter().map(|t| t.checkpoint).collect();

    let mut corr_map = Map::new();
    for (idx, key) in SELECTOR_KEYS.iter().enumerate() {
        corr_map.insert((*key).to_string(), json!(corr_counts[idx]));
    }

    (
        buckets.into_values().collect(),
        ScanMeta {
            source: "incident_journal",
            paths,
            bytes_scanned: scanned,
            records,
            invalid_lines: invalid,
            scan_truncated: truncated,
            scan_read_errors: read_errors,
            correlation_occurrences: Some(corr_map),
            timeline,
        },
    )
}

fn scan_error_fallback(
    log_dir: &Path,
    cutoff: f64,
    scan_bytes: usize,
    simulated_errors: &HashSet<String>,
) -> (Vec<IncidentBucket>, ScanMeta) {
    let mut buckets: HashMap<String, IncidentBucket> = HashMap::new();
    let mut scanned = 0usize;
    let mut paths = Vec::new();
    let mut remaining = scan_bytes;
    let mut records = 0i64;
    let mut truncated = false;
    let mut read_errors = 0i64;

    for path in rotation_family(&log_dir.join("error.log")) {
        if remaining == 0 {
            truncated = true;
            break;
        }
        let (lines, used, omitted, failed) = tail_lines(&path, remaining, simulated_errors);
        truncated = truncated || omitted;
        if failed {
            read_errors += 1;
        }
        remaining = remaining.saturating_sub(used);
        scanned += used;
        paths.push(path.to_string_lossy().into_owned());
        for (level, logger_name, text, ts_ms) in replay_log_lines_slice(&lines) {
            let ts = if ts_ms != 0 {
                ts_ms as f64 / 1000.0
            } else {
                0.0
            };
            if ts < cutoff {
                continue;
            }
            let safe_text = bound_text(&text, 2_000);
            let (fp, template) = fingerprint_text(&level, &logger_name, &safe_text, None);
            let mut entry = Map::new();
            entry.insert("fingerprint".to_string(), json!(fp));
            entry.insert("template".to_string(), json!(template));
            entry.insert("level".to_string(), json!(level));
            entry.insert("logger".to_string(), json!(logger_name));
            entry.insert("sample".to_string(), json!(safe_text));
            entry.insert("occurrence_delta".to_string(), json!(1));
            add_entry(&mut buckets, &entry, ts);
            records += 1;
        }
    }

    (
        buckets.into_values().collect(),
        ScanMeta {
            source: "error_log_fallback",
            paths,
            bytes_scanned: scanned,
            records,
            invalid_lines: 0,
            scan_truncated: truncated,
            scan_read_errors: read_errors,
            correlation_occurrences: None,
            timeline: Vec::new(),
        },
    )
}

fn load_maintenance_report(data_dir: Option<&Path>) -> Value {
    let Some(dir) = data_dir else {
        return json!({});
    };
    let path = dir.join("log-maintenance-last.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return json!({});
    };
    let Ok(Value::Object(value)) = serde_json::from_str::<Value>(&raw) else {
        return json!({});
    };
    let arr_len = |k: &str| {
        value
            .get(k)
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0)
    };
    let errors: Vec<Value> = value
        .get("errors")
        .and_then(Value::as_array)
        .map(|a| a.iter().take(10).cloned().collect())
        .unwrap_or_default();
    let compact = json!({
        "timestamp": value.get("timestamp").cloned().unwrap_or(Value::Null),
        "dry_run": is_truthy(value.get("dry_run")),
        "skipped": is_truthy(value.get("skipped")),
        "before_bytes": value.get("before_bytes").cloned().unwrap_or(json!(0)),
        "after_bytes_estimate": value.get("after_bytes_estimate").cloned().unwrap_or(json!(0)),
        "reclaimed_bytes_estimate": value.get("reclaimed_bytes_estimate").cloned().unwrap_or(json!(0)),
        "budget_bytes": value.get("budget_bytes").cloned().unwrap_or(json!(0)),
        "over_budget_bytes": value.get("over_budget_bytes").cloned().unwrap_or(json!(0)),
        "rotated_count": arr_len("rotated"),
        "compacted_count": arr_len("compacted"),
        "removed_count": arr_len("removed"),
        "permissions_hardened_count": arr_len("permissions_hardened"),
        "unmanaged_count": arr_len("unmanaged"),
        "errors": errors,
    });
    sanitize_json_value(&compact, 0, 5, 30, 300)
}

fn log_inventory(log_dir: &Path, total_budget_bytes: u64) -> Value {
    let mut files: Vec<(u64, String, Value)> = Vec::new();
    let mut total: u64 = 0;
    let mut unmanaged: Vec<Value> = Vec::new();
    let mut insecure_managed: Vec<Value> = Vec::new();
    let fault_re = fault_process_re();

    if let Ok(entries) = fs::read_dir(log_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(info) = fs::symlink_metadata(&path) else {
                continue;
            };
            if info.file_type().is_symlink() || !info.file_type().is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let size = info.len();
            total += size;
            let mut family = "";
            if let Some(policy) = find_policy_by_filename(name) {
                family = policy.name;
            } else {
                for policy in POLICIES {
                    if !policy.filename.contains('*')
                        && name.starts_with(&format!("{}.", policy.filename))
                    {
                        family = policy.name;
                        break;
                    }
                }
            }
            if family.is_empty() && fault_re.is_match(name) {
                family = "faulthandler_process";
            }
            let row = json!({
                "name": name,
                "bytes": size,
                "modified": format_python_utc_iso(mtime_f64(&info)),
                "family": if family.is_empty() { "unmanaged" } else { family },
            });
            files.push((size, name.to_string(), row.clone()));
            if family.is_empty() {
                unmanaged.push(row);
            } else if (info.mode() & 0o7777) != LOG_FILE_MODE {
                insecure_managed.push(json!({
                    "name": name,
                    "mode": format!("{:04o}", info.mode() & 0o7777),
                    "expected_mode": format!("{LOG_FILE_MODE:04o}"),
                }));
            }
        }
    }

    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let file_count = files.len();
    let largest_files: Vec<Value> = files.into_iter().take(16).map(|r| r.2).collect();
    unmanaged.truncate(24);
    let insecure_count = insecure_managed.len();
    insecure_managed.truncate(24);

    json!({
        "total_bytes": total,
        "budget_bytes": total_budget_bytes,
        "over_budget_bytes": total.saturating_sub(total_budget_bytes),
        "file_count": file_count,
        "largest_files": largest_files,
        "unmanaged_files": unmanaged,
        "insecure_managed_count": insecure_count,
        "insecure_managed_files": insecure_managed,
    })
}

fn action_hints(incidents: &[Value], inventory: &Value) -> Vec<String> {
    let mut hints = Vec::new();
    let joined = incidents
        .iter()
        .take(10)
        .map(|item| {
            format!(
                "{} {} {}",
                item.get("logger").and_then(Value::as_str).unwrap_or(""),
                item.get("template").and_then(Value::as_str).unwrap_or(""),
                item.get("exception").and_then(Value::as_str).unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();

    if inventory
        .get("over_budget_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        > 0
    {
        hints.push("Run log maintenance; the direct log directory is over budget.".to_string());
    }
    if inventory
        .get("insecure_managed_count")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        > 0
    {
        hints.push("Run log maintenance; managed evidence has non-private file modes.".to_string());
    }
    if ["storage", "postgres", "database", "sqlite"]
        .iter()
        .any(|tok| joined.contains(tok))
    {
        hints.push(
            "Check storage-sidecar/PG health first; this report does not depend on either."
                .to_string(),
        );
    }
    if ["queue recovered", "shed", "logbudget"]
        .iter()
        .any(|tok| joined.contains(tok))
    {
        hints.push(
            "A flood-control signal fired; fix the leading fingerprint, not the shed notices."
                .to_string(),
        );
    }
    if ["oom", "cgroup", "sigkill", "memory"]
        .iter()
        .any(|tok| joined.contains(tok))
    {
        hints.push(
            "Correlate the timestamp with cgroup_pressure.log and worker restart state."
                .to_string(),
        );
    }
    if hints.is_empty() && !incidents.is_empty() {
        hints.push(
            "Start with the highest-count/highest-level fingerprint and use its correlation ids for a narrow evidence lookup."
                .to_string(),
        );
    }
    hints.truncate(4);
    hints
}

fn encoded_bytes(value: &Value) -> usize {
    serde_json::to_string(value).map(|s| s.len()).unwrap_or(0)
}

fn fit_report(mut report: Value, max_bytes: usize) -> Value {
    if let Some(obj) = report.as_object_mut() {
        obj.insert("truncated".to_string(), Value::Bool(false));
        if let Some(Value::Array(incidents)) = obj.get_mut("incidents") {
            for item in incidents.iter_mut() {
                if let Some(map) = item.as_object_mut() {
                    let s = map
                        .get("sample")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    map.insert("sample".to_string(), Value::String(bound_text(&s, 500)));
                }
            }
        }
    }
    let target_bytes = max_bytes.saturating_sub(64).max(1024);
    while encoded_bytes(&report) > target_bytes {
        if let Some(obj) = report.as_object_mut() {
            obj.insert("truncated".to_string(), Value::Bool(true));
            if let Some(Value::Array(tl)) = obj.get_mut("timeline") {
                if !tl.is_empty() {
                    tl.pop();
                    continue;
                }
            }
            if let Some(Value::Object(inv)) = obj.get_mut("inventory") {
                if let Some(Value::Array(unmanaged)) = inv.get_mut("unmanaged_files") {
                    if !unmanaged.is_empty() {
                        unmanaged.pop();
                        continue;
                    }
                }
                if let Some(Value::Array(insecure)) = inv.get_mut("insecure_managed_files") {
                    if !insecure.is_empty() {
                        insecure.pop();
                        continue;
                    }
                }
                if let Some(Value::Array(largest)) = inv.get_mut("largest_files") {
                    if largest.len() > 5 {
                        largest.pop();
                        continue;
                    }
                }
            }
            if let Some(Value::Object(maint)) = obj.get("maintenance") {
                if maint.len() > 2 {
                    let over = maint.get("over_budget_bytes").cloned().unwrap_or(json!(0));
                    obj.insert(
                        "maintenance".to_string(),
                        json!({ "available": true, "over_budget_bytes": over }),
                    );
                    continue;
                }
            }
            if let Some(Value::Array(incidents)) = obj.get_mut("incidents") {
                let any_long = incidents.iter().any(|item| {
                    item.get("sample")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.chars().count() > 240)
                });
                if any_long {
                    for item in incidents.iter_mut() {
                        if let Some(map) = item.as_object_mut() {
                            let s = map
                                .get("sample")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            map.insert("sample".to_string(), Value::String(bound_text(&s, 240)));
                        }
                    }
                    continue;
                }
                if incidents.len() > 3 {
                    incidents.pop();
                    continue;
                }
            }
            if let Some(Value::Array(hints)) = obj.get_mut("action_hints") {
                if hints.len() > 2 {
                    hints.pop();
                    continue;
                }
            }
            if let Some(Value::Array(incidents)) = obj.get_mut("incidents") {
                if incidents.len() > 1 {
                    incidents.pop();
                    continue;
                }
            }
            let generated_at = obj.get("generated_at").cloned().unwrap_or(Value::Null);
            let summary = obj.get("summary").cloned().unwrap_or_else(|| json!({}));
            let first_inc: Vec<Value> = obj
                .get("incidents")
                .and_then(Value::as_array)
                .map(|a| a.iter().take(1).cloned().collect())
                .unwrap_or_default();
            report = json!({
                "schema_version": SCHEMA_VERSION,
                "generated_at": generated_at,
                "summary": summary,
                "incidents": first_inc,
                "truncated": true,
            });
            break;
        } else {
            break;
        }
    }

    if let Some(obj) = report.as_object_mut() {
        let returned_len = obj
            .get("incidents")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if let Some(Value::Object(summary)) = obj.get_mut("summary") {
            summary.insert("returned_fingerprints".to_string(), json!(returned_len));
        }
    }
    let sz1 = encoded_bytes(&report);
    if let Some(obj) = report.as_object_mut() {
        obj.insert("output_bytes".to_string(), json!(sz1));
    }
    let sz2 = encoded_bytes(&report);
    if let Some(obj) = report.as_object_mut() {
        obj.insert("output_bytes".to_string(), json!(sz2));
    }
    report
}

fn diagnose_logs(payload: &Value) -> RpcResult<Value> {
    let log_dir_str = payload
        .get("log_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("missing log_dir"))?;
    let data_dir_str = payload.get("data_dir").and_then(Value::as_str);
    let current = payload
        .get("now")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (0.0..=MAX_SAFE_EPOCH).contains(v))
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0)
        });
    let requested_hours = match payload.get("window_hours") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(24.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(24.0),
        _ => 24.0,
    };
    let hours = if requested_hours.is_finite() {
        requested_hours.clamp(0.05, 24.0 * 30.0)
    } else {
        24.0
    };
    let item_limit = bounded_int_val(payload.get("max_items"), 20, 1, 100) as usize;
    let output_limit = bounded_int_val(
        payload.get("max_output_bytes"),
        32 * 1024,
        4 * 1024,
        256 * 1024,
    ) as usize;
    let scan_limit = bounded_int_val(
        payload.get("scan_bytes"),
        DEFAULT_SCAN_BYTES,
        64 * 1024,
        MAX_SCAN_BYTES,
    ) as usize;

    let mut selectors: HashMap<String, String> = HashMap::new();
    for key in SELECTOR_KEYS {
        let raw = value_or_empty_str(payload.get(key));
        if !raw.is_empty() {
            selectors.insert(key.to_string(), truncate_chars(raw.trim(), 128));
        }
    }
    let requesting_user_id = value_or_empty_str(payload.get("requesting_user_id"));
    let include_all_users = is_truthy(payload.get("include_all_users"));
    let total_budget_bytes = payload
        .get("total_budget_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(1024 * 1024 * 1024);
    let stream_count = payload
        .get("stream_count")
        .and_then(Value::as_u64)
        .unwrap_or(POLICIES.len() as u64);
    let simulated_errors: HashSet<String> = payload
        .get("simulated_read_error_paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();

    let root = Path::new(log_dir_str);
    let data_root = data_dir_str.map(Path::new);
    let cutoff = current - hours * 3600.0;

    let (mut buckets, mut scan) = scan_incidents(
        root,
        cutoff,
        scan_limit,
        &selectors,
        &requesting_user_id,
        include_all_users,
        &simulated_errors,
    );
    let fallback_allowed =
        selectors.is_empty() && (requesting_user_id.is_empty() || include_all_users);
    let remaining_scan_bytes = scan_limit.saturating_sub(scan.bytes_scanned);
    if buckets.is_empty() && fallback_allowed && remaining_scan_bytes > 0 {
        let journal_scan = scan;
        let (fb_buckets, mut fb_scan) =
            scan_error_fallback(root, cutoff, remaining_scan_bytes, &simulated_errors);
        fb_scan.bytes_scanned += journal_scan.bytes_scanned;
        fb_scan.scan_truncated = fb_scan.scan_truncated || journal_scan.scan_truncated;
        fb_scan.scan_read_errors += journal_scan.scan_read_errors;
        let mut combined_paths = journal_scan.paths;
        combined_paths.extend(fb_scan.paths);
        fb_scan.paths = combined_paths;
        buckets = fb_buckets;
        scan = fb_scan;
    }

    buckets.sort_by(|a, b| {
        level_number(&b.level)
            .cmp(&level_number(&a.level))
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| b.last_seen_epoch.total_cmp(&a.last_seen_epoch))
            .then_with(|| a.fingerprint.cmp(&b.fingerprint))
    });

    let total_occurrences: i64 = buckets.iter().map(|b| b.count).sum();
    let unique_fingerprints = buckets.len();
    let incidents: Vec<Value> = buckets
        .iter()
        .take(item_limit)
        .map(|b| public_bucket(b, current))
        .collect();
    let inventory = log_inventory(root, total_budget_bytes);
    let hints = action_hints(&incidents, &inventory);
    let timeline_limit = item_limit.min(20);
    let timeline: Vec<Value> = scan.timeline.into_iter().take(timeline_limit).collect();

    let mut selectors_json = Map::new();
    for key in SELECTOR_KEYS {
        if let Some(v) = selectors.get(key) {
            selectors_json.insert(key.to_string(), Value::String(v.clone()));
        }
    }

    let report = json!({
        "schema_version": SCHEMA_VERSION,
        "generated_at": format_python_utc_iso(current),
        "scope": {
            "window_hours": hours,
            "selectors": Value::Object(selectors_json),
            "requesting_user_id": truncate_chars(&requesting_user_id, 128),
            "include_all_users": include_all_users,
            "max_output_bytes": output_limit,
        },
        "summary": {
            "source": scan.source,
            "storage_independent": true,
            "bytes_scanned": scan.bytes_scanned,
            "physical_checkpoints": scan.records,
            "occurrences": total_occurrences,
            "unique_fingerprints": unique_fingerprints,
            "returned_fingerprints": incidents.len(),
            "invalid_lines": scan.invalid_lines,
            "scan_truncated": scan.scan_truncated,
            "scan_read_errors": scan.scan_read_errors,
            "correlation_occurrences": scan.correlation_occurrences.map(Value::Object).unwrap_or(Value::Null),
        },
        "incidents": incidents,
        "timeline": timeline,
        "inventory": inventory,
        "maintenance": load_maintenance_report(data_root),
        "policy": {
            "schema_version": 1,
            "stream_count": stream_count,
            "total_budget_bytes": total_budget_bytes,
        },
        "action_hints": hints,
        "evidence_paths": scan.paths,
    });
    Ok(fit_report(report, output_limit))
}

fn cli_render(payload: &Value) -> RpcResult<Value> {
    let report = payload.get("report").unwrap_or(&Value::Null);
    let maintenance = payload.get("maintenance").and_then(Value::as_object);
    let mode = payload
        .get("maintenance_mode")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(32 * 1024)
        .clamp(4 * 1024, 256 * 1024) as usize;
    let pretty = payload
        .get("pretty")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut stderr_lines = Vec::new();
    let mut exit_code = 0i64;
    if let Some(m) = maintenance {
        let arr_len = |k: &str| {
            m.get(k)
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0)
        };
        let errors = m.get("errors").cloned().unwrap_or_else(|| json!([]));
        if errors.as_array().is_some_and(|a| !a.is_empty()) {
            exit_code = 2;
        }
        let summary = json!({
            "mode": mode,
            "before_bytes": m.get("before_bytes").cloned().unwrap_or(json!(0)),
            "after_bytes_estimate": m.get("after_bytes_estimate").cloned().unwrap_or(json!(0)),
            "reclaimed_bytes_estimate": m.get("reclaimed_bytes_estimate").cloned().unwrap_or(json!(0)),
            "rotated_count": arr_len("rotated"),
            "compacted_count": arr_len("compacted"),
            "removed_count": arr_len("removed"),
            "permissions_hardened_count": arr_len("permissions_hardened"),
            "over_budget_bytes": m.get("over_budget_bytes").cloned().unwrap_or(json!(0)),
            "errors": errors,
        });
        let encoded = serde_json::to_string(&summary).unwrap_or_default();
        stderr_lines.push(format!("maintenance={encoded}\n"));
    }

    let compact = serde_json::to_string(report).unwrap_or_default();
    let mut rendered = if pretty {
        serde_json::to_string_pretty(report).unwrap_or_else(|_| compact.clone())
    } else {
        compact.clone()
    };
    if rendered.len() + 1 > max_bytes {
        rendered = compact;
        if pretty {
            stderr_lines
                .push("pretty output exceeded --max-bytes; emitted compact JSON\n".to_string());
        }
    }
    rendered.push('\n');

    Ok(json!({
        "stdout": rendered,
        "stderr": stderr_lines,
        "exit_code": exit_code,
    }))
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "logging_pkg.diagnostics_diagnose" => diagnose_logs(payload),
        "logging_pkg.diagnostics_cli_render" => cli_render(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown diagnostics op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nonstandard_nan_json_lines() {
        let line = r#"{"timestamp": NaN, "level": "ERROR"}"#;
        let parsed = parse_json_line(line).expect("parsed");
        assert!(parsed["timestamp"].is_null());
        assert_eq!(parse_timestamp(parsed.get("timestamp")), 0.0);
    }
}
