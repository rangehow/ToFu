//! Pure-Rust URL domain extraction, daily-report snippet reader, and
//! per-domain IRRELEVANT drop counter.

use crate::error::StudioResult;
use crate::optimizer::common::{
    is_py_falsy, opt_string_list, parse_app_log_ts, py_str, py_to_i64, req_naive_dt,
};
use crate::optimizer::logs::{safe_tail_lines, DEFAULT_TAIL_MAX_BYTES};
use crate::util::{char_prefix, opt_str};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

fn url_domain_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^https?://([^/\s]+)").expect("valid regex"))
}

pub fn domain_of(url: &str) -> String {
    if url.is_empty() {
        return String::new();
    }
    let Some(caps) = url_domain_re().captures(url) else {
        return String::new();
    };
    let Some(m) = caps.get(1) else {
        return String::new();
    };
    let lower = m.as_str().to_lowercase();
    let without_www = lower.strip_prefix("www.").unwrap_or(&lower);
    let host = without_www.split(':').next().unwrap_or(without_www);
    host.to_string()
}

pub fn op_domain_of(payload: &Value) -> StudioResult<Value> {
    let url = opt_str(payload, "url").unwrap_or("");
    Ok(Value::String(domain_of(url)))
}

pub fn op_collect_daily_report_snippets(payload: &Value) -> StudioResult<Value> {
    let reports_dir = opt_str(payload, "reports_dir").unwrap_or("");
    let days = payload.get("days").and_then(py_to_i64).unwrap_or(7).max(0) as usize;
    let dir = Path::new(reports_dir);
    if reports_dir.is_empty() || !dir.is_dir() || days == 0 {
        return Ok(Value::Array(Vec::new()));
    }

    let Ok(read_dir) = fs::read_dir(dir) else {
        return Ok(Value::Array(Vec::new()));
    };

    let mut files: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') || !name_str.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        files.push((path.to_string_lossy().into_owned(), path));
    }
    files.sort_by(|(a, _), (b, _)| b.cmp(a));

    let mut out = Vec::new();
    for (_, path) in files.into_iter().take(days) {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(data) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let fname = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let date_str = fname
            .rsplit_once('.')
            .map_or(fname.as_str(), |(stem, _)| stem)
            .to_string();

        let mut summary = String::new();
        if let Some(obj) = data.as_object() {
            if !is_py_falsy(obj.get("summary")) {
                summary = py_str(obj.get("summary").unwrap_or(&Value::Null));
            } else if !is_py_falsy(obj.get("overview")) {
                summary = py_str(obj.get("overview").unwrap_or(&Value::Null));
            }
            if summary.is_empty() {
                for key in ["narrative", "report", "analysis"] {
                    if let Some(Value::String(v)) = obj.get(key) {
                        if !v.trim().is_empty() {
                            summary = v.clone();
                            break;
                        }
                    }
                }
            }
        }
        out.push(json!({
            "date": date_str,
            "summary": char_prefix(&summary, 500),
        }));
    }
    Ok(Value::Array(out))
}

pub fn op_count_irrelevant_dropped_for_domain(payload: &Value) -> StudioResult<Value> {
    let domain = opt_str(payload, "domain").unwrap_or("");
    if domain.is_empty() {
        return Ok(json!({ "count": 0, "parsed_indices": [] }));
    }
    let cutoff_local = req_naive_dt(payload, "cutoff_local")?;
    let track_indices = payload
        .get("track_indices")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (lines, warning) = if let Some(explicit) = opt_string_list(payload, "lines") {
        (explicit, None)
    } else {
        let path = opt_str(payload, "path").unwrap_or("");
        safe_tail_lines(path, DEFAULT_TAIL_MAX_BYTES)
    };

    let pattern = Regex::new(&format!(
        r"(?i)\[Search\].*?IRRELEVANT.*?{}",
        regex::escape(domain)
    ))
    .expect("escaped regex is valid");

    let mut count: i64 = 0;
    let mut parsed_indices = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if track_indices {
            parsed_indices.push(idx);
        }
        let Some(ts) = parse_app_log_ts(line) else {
            continue;
        };
        if ts < cutoff_local {
            continue;
        }
        if pattern.is_match(line) {
            count += 1;
        }
    }

    let mut out = Map::new();
    out.insert("count".into(), Value::from(count));
    if track_indices {
        out.insert("parsed_indices".into(), json!(parsed_indices));
    }
    if let Some(w) = warning {
        out.insert("warning".into(), Value::String(w));
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_domain_of() {
        assert_eq!(domain_of("https://www.Example.com:443/x"), "example.com");
        assert_eq!(domain_of("http://Sub.Host.org/p"), "sub.host.org");
        assert_eq!(domain_of("ftp://nope"), "");
        assert_eq!(domain_of(""), "");
    }

    #[test]
    fn test_daily_report_snippets_fallback_fields() {
        let dir = std::env::temp_dir().join(format!("tofu_opt_dr_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("2026-06-27.json"), r#"{"narrative": "narr text"}"#).unwrap();
        fs::write(dir.join("2026-06-28.json"), r#"{"summary": "sum text"}"#).unwrap();
        fs::write(dir.join("2026-06-26.json"), r#"not json"#).unwrap();
        let res = op_collect_daily_report_snippets(&json!({
            "reports_dir": dir.to_string_lossy(),
            "days": 2,
        }))
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            res,
            json!([
                {"date": "2026-06-28", "summary": "sum text"},
                {"date": "2026-06-27", "summary": "narr text"},
            ])
        );
    }
}
