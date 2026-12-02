//! Pure-Rust error-log signature classifier, single-pass error scanner,
//! and recurring-issue cluster merger.

use crate::error::StudioResult;
use crate::optimizer::common::{
    format_naive_iso, opt_string_list, parse_app_log_ts, py_str, py_to_i64, req_naive_dt,
};
use crate::optimizer::logs::safe_tail_lines;
use crate::util::{char_prefix, opt_str};
use chrono::NaiveDateTime;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::sync::OnceLock;

const ERROR_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

fn error_signatures() -> &'static [(&'static str, Regex)] {
    static SIGS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    SIGS.get_or_init(|| {
        vec![
            (
                "PREMATURE STREAM CLOSE",
                Regex::new(r"(?i)PREMATURE STREAM CLOSE").expect("valid regex"),
            ),
            (
                "PREFIX MUTATION",
                Regex::new(r"(?i)PREFIX MUTATION").expect("valid regex"),
            ),
            (
                "run_command timed out",
                Regex::new(r"(?i)run_command timed out").expect("valid regex"),
            ),
            (
                "429 rate-limited",
                Regex::new(r"(?i)\b429\b.*rate.?limit").expect("valid regex"),
            ),
            (
                "DISCONNECTED PREMATURELY",
                Regex::new(r"(?i)DISCONNECTED PREMATURELY").expect("valid regex"),
            ),
            (
                "tool handler raised",
                Regex::new(r"(?i)Tool handler \S+ raised").expect("valid regex"),
            ),
            (
                "AttributeError",
                Regex::new(r"AttributeError").expect("valid regex"),
            ),
            ("KeyError", Regex::new(r"KeyError").expect("valid regex")),
            (
                "ConnectionError",
                Regex::new(r"ConnectionError|ConnectionResetError").expect("valid regex"),
            ),
            (
                "Timeout",
                Regex::new(r"\bTimeout(Error)?\b").expect("valid regex"),
            ),
            (
                "Traceback",
                Regex::new(r"Traceback \(most recent call last\)").expect("valid regex"),
            ),
        ]
    })
}

pub fn classify_error_signature(line: &str) -> &'static str {
    for (label, rx) in error_signatures() {
        if rx.is_match(line) {
            return label;
        }
    }
    ""
}

pub fn op_classify_error_signature(payload: &Value) -> StudioResult<Value> {
    let line = opt_str(payload, "line").unwrap_or("");
    Ok(Value::String(classify_error_signature(line).to_string()))
}

struct ErrorCluster {
    fingerprint: String,
    count: i64,
    first_seen: Option<NaiveDateTime>,
    last_seen: Option<NaiveDateTime>,
    example: String,
}

pub fn op_scan_error_log(payload: &Value) -> StudioResult<Value> {
    let cutoff_local = req_naive_dt(payload, "cutoff_local")?;
    let collect_excerpts = payload
        .get("collect_excerpts")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let collect_clusters = payload
        .get("collect_clusters")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_excerpt_lines = payload
        .get("max_excerpt_lines")
        .and_then(py_to_i64)
        .unwrap_or(40)
        .max(1) as usize;
    let track_indices = payload
        .get("track_indices")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (lines, warning) = if let Some(explicit) = opt_string_list(payload, "lines") {
        (explicit, None)
    } else {
        let path = opt_str(payload, "path").unwrap_or("");
        safe_tail_lines(path, ERROR_LOG_MAX_BYTES)
    };

    let mut excerpts: VecDeque<String> = VecDeque::with_capacity(max_excerpt_lines);
    let mut clusters: IndexMap<String, ErrorCluster> = IndexMap::new();
    let mut parsed_indices: Vec<usize> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        if track_indices {
            parsed_indices.push(idx);
        }
        let timestamp = parse_app_log_ts(line);
        let is_recent = timestamp.is_some_and(|ts| ts >= cutoff_local);

        if collect_excerpts && is_recent {
            if excerpts.len() == max_excerpt_lines {
                excerpts.pop_front();
            }
            excerpts.push_back(char_prefix(line, 300).to_string());
        }
        if !collect_clusters || (timestamp.is_some() && !is_recent) {
            continue;
        }
        let label = classify_error_signature(line);
        if label.is_empty() {
            continue;
        }
        let key = format!("errorlog::{label}");
        let cluster = clusters.entry(key.clone()).or_insert_with(|| ErrorCluster {
            fingerprint: key,
            count: 0,
            first_seen: timestamp,
            last_seen: timestamp,
            example: char_prefix(line, 240).to_string(),
        });
        cluster.count += 1;
        if let Some(ts) = timestamp {
            if cluster.first_seen.is_none_or(|cur| ts < cur) {
                cluster.first_seen = Some(ts);
            }
            if cluster.last_seen.is_none_or(|cur| ts > cur) {
                cluster.last_seen = Some(ts);
            }
        }
    }

    let mut cluster_map = Map::new();
    for (k, c) in clusters {
        cluster_map.insert(
            k,
            json!({
                "fingerprint": c.fingerprint,
                "source": "error_log",
                "count": c.count,
                "first_seen": c.first_seen.map(format_naive_iso),
                "last_seen": c.last_seen.map(format_naive_iso),
                "example": c.example,
            }),
        );
    }

    let mut out = Map::new();
    out.insert(
        "excerpts".into(),
        json!(excerpts.into_iter().collect::<Vec<_>>()),
    );
    out.insert("clusters".into(), Value::Object(cluster_map));
    if track_indices {
        out.insert("parsed_indices".into(), json!(parsed_indices));
    }
    if let Some(w) = warning {
        out.insert("warning".into(), Value::String(w));
    }
    Ok(Value::Object(out))
}

pub fn op_merge_recurring_issues(payload: &Value) -> StudioResult<Value> {
    let min_count = payload.get("min_count").and_then(py_to_i64).unwrap_or(2);
    let allow_unowned = payload
        .get("allow_unowned")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut merged: IndexMap<String, Map<String, Value>> = IndexMap::new();
    if let Some(audit_map) = payload.get("audit_clusters").and_then(Value::as_object) {
        for (k, v) in audit_map {
            if let Some(obj) = v.as_object() {
                merged.insert(k.clone(), obj.clone());
            }
        }
    }
    if allow_unowned {
        if let Some(err_map) = payload.get("error_clusters").and_then(Value::as_object) {
            for (k, v) in err_map {
                if let Some(obj) = v.as_object() {
                    merged.insert(k.clone(), obj.clone());
                }
            }
        }
    }

    let mut recurring: Vec<Map<String, Value>> = merged
        .into_values()
        .filter(|c| c.get("count").and_then(py_to_i64).unwrap_or(0) >= min_count)
        .collect();
    recurring.sort_by(|a, b| {
        let ca = a.get("count").and_then(py_to_i64).unwrap_or(0);
        let cb = b.get("count").and_then(py_to_i64).unwrap_or(0);
        cb.cmp(&ca)
    });

    let out: Vec<Value> = recurring
        .into_iter()
        .take(15)
        .map(|c| {
            let fp = c.get("fingerprint").map(py_str).unwrap_or_default();
            let first_seen = match c.get("first_seen") {
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let last_seen = match c.get("last_seen") {
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            json!({
                "fingerprint": char_prefix(&fp, 200),
                "source": c.get("source").cloned().unwrap_or_else(|| json!("")),
                "count": c.get("count").cloned().unwrap_or_else(|| json!(0)),
                "tool": c.get("tool").cloned().unwrap_or_else(|| json!("")),
                "exc_type": c.get("exc_type").cloned().unwrap_or_else(|| json!("")),
                "first_seen": first_seen,
                "last_seen": last_seen,
                "example": c.get("example").cloned().unwrap_or_else(|| json!("")),
            })
        })
        .collect();

    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_error_signature() {
        assert_eq!(classify_error_signature("xx KeyError yy"), "KeyError");
        assert_eq!(
            classify_error_signature("PREMATURE STREAM CLOSE now"),
            "PREMATURE STREAM CLOSE"
        );
        assert_eq!(classify_error_signature("a normal info line"), "");
    }

    #[test]
    fn test_scan_error_log_timestamp_split_semantics() {
        let recent = "2026-06-28 12:00:00";
        let old = "2026-06-26 12:00:00";
        let r1 = format!("{recent} [ERROR] KeyError first");
        let r2 = format!("{recent} [ERROR] KeyError second");
        let res = op_scan_error_log(&json!({
            "cutoff_local": "2026-06-28T11:00:00",
            "lines": [
                format!("{recent} [INFO] ordinary line"),
                "[ERROR] KeyError without timestamp",
                r1,
                format!("{old} [ERROR] KeyError old"),
                r2,
            ],
            "collect_excerpts": true,
            "collect_clusters": true,
            "max_excerpt_lines": 2,
        }))
        .unwrap();
        assert_eq!(res["excerpts"], json!([r1, r2]));
        assert_eq!(res["clusters"]["errorlog::KeyError"]["count"], json!(3));

        let merged = op_merge_recurring_issues(&json!({
            "audit_clusters": {},
            "error_clusters": res["clusters"],
            "allow_unowned": true,
            "min_count": 2,
        }))
        .unwrap();
        let arr = merged.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["fingerprint"], "errorlog::KeyError");
        assert_eq!(arr[0]["count"], 3);
    }
}
