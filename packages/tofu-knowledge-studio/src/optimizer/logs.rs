//! Pure-Rust `app.log` / `error.log` bounded tail reader and app-log signal miner.

use crate::error::StudioResult;
use crate::optimizer::common::{
    format_naive_iso, opt_string_list, parse_app_log_ts, py_splitlines, req_naive_dt,
};
use crate::util::{char_prefix, opt_str};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::OnceLock;

pub const DEFAULT_TAIL_MAX_BYTES: u64 = 4 * 1024 * 1024;
pub const APP_LOG_FAST_MARKER_CHARACTER_LIMIT: usize = 8 * 1024;

struct SignalRegexes {
    tool_call: Regex,
    tool_fail: Regex,
    dropped: Regex,
    fetch_timeout: Regex,
    fetch_fail: Regex,
    rl: Regex,
    prompt_too_long: Regex,
    ctx_full: Regex,
    compaction: Regex,
    candidate_marker: Regex,
    search_marker: Regex,
    fetch_marker: Regex,
    rate_marker: Regex,
    prompt_marker: Regex,
    context_marker: Regex,
    compaction_marker: Regex,
}

fn signal_regexes() -> &'static SignalRegexes {
    static RE: OnceLock<SignalRegexes> = OnceLock::new();
    RE.get_or_init(|| SignalRegexes {
        tool_call: Regex::new(r"\[Tool:([a-zA-Z0-9_]+)\] called").expect("valid regex"),
        tool_fail: Regex::new(r"\[Tool:([a-zA-Z0-9_]+)\] failed").expect("valid regex"),
        dropped: Regex::new(
            r"(?i)\[Search\].*?IRRELEVANT.*?(?:dropped|filtered).*?([\w.-]+\.[a-zA-Z]{2,})",
        )
        .expect("valid regex"),
        fetch_timeout: Regex::new(r"(?i)\[Fetch\].*Timeout").expect("valid regex"),
        fetch_fail: Regex::new(r"(?i)\[Fetch\].*(Request failed|failed for)").expect("valid regex"),
        rl: Regex::new(r"(?i)\b(429|rate.?limit|RateLimitError)\b").expect("valid regex"),
        prompt_too_long: Regex::new(r"(?i)PromptTooLong|context.{0,4}length.{0,4}exceeded")
            .expect("valid regex"),
        ctx_full: Regex::new(r"(?i)context.{0,4}(window|near|almost).{0,4}(full|limit)")
            .expect("valid regex"),
        compaction: Regex::new(r"(?i)\[Compaction\]|compaction_trigger|compact(ed|ing)")
            .expect("valid regex"),
        candidate_marker: Regex::new(
            r"(?i)\[Search\]|\[Fetch\]|429|rate|PromptTooLong|context|compact",
        )
        .expect("valid regex"),
        search_marker: Regex::new(r"(?i)\[Search\]").expect("valid regex"),
        fetch_marker: Regex::new(r"(?i)\[Fetch\]").expect("valid regex"),
        rate_marker: Regex::new(r"(?i)429|rate").expect("valid regex"),
        prompt_marker: Regex::new(r"(?i)PromptTooLong").expect("valid regex"),
        context_marker: Regex::new(r"(?i)context").expect("valid regex"),
        compaction_marker: Regex::new(r"(?i)compact").expect("valid regex"),
    })
}

/// Read the last `max_bytes` from `path`, skipping a partial first line when seeking,
/// decoding UTF-8 lossily. Missing files return empty without warning.
pub fn safe_tail_lines(path: &str, max_bytes: u64) -> (Vec<String>, Option<String>) {
    let p = Path::new(path);
    if !p.is_file() {
        return (Vec::new(), None);
    }
    let read_inner = || -> std::io::Result<Vec<String>> {
        let meta = std::fs::metadata(p)?;
        let size = meta.len();
        let mut file = File::open(p)?;
        let mut buf = Vec::new();
        if size > max_bytes {
            file.seek(SeekFrom::Start(size - max_bytes))?;
            let mut reader = BufReader::new(file);
            let mut skip = Vec::new();
            let _ = reader.read_until(b'\n', &mut skip)?;
            reader.read_to_end(&mut buf)?;
        } else {
            file.read_to_end(&mut buf)?;
        }
        let raw = String::from_utf8_lossy(&buf);
        Ok(py_splitlines(&raw))
    };
    match read_inner() {
        Ok(lines) => (lines, None),
        Err(err) => (Vec::new(), Some(err.to_string())),
    }
}

pub fn op_tail_lines(payload: &Value) -> StudioResult<Value> {
    let path = opt_str(payload, "path").unwrap_or("");
    let max_bytes = payload
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TAIL_MAX_BYTES);
    let (lines, warning) = safe_tail_lines(path, max_bytes);
    Ok(json!({
        "lines": lines,
        "warning": warning,
    }))
}

pub fn op_parse_app_log_ts(payload: &Value) -> StudioResult<Value> {
    let line = opt_str(payload, "line").unwrap_or("");
    Ok(json!({
        "ts": parse_app_log_ts(line).map(format_naive_iso),
    }))
}

pub fn op_collect_app_log_signals(payload: &Value) -> StudioResult<Value> {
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

    let rx = signal_regexes();
    let mut tool_calls: IndexMap<String, i64> = IndexMap::new();
    let mut tool_errors: IndexMap<String, i64> = IndexMap::new();
    let mut irrelevant_dropped: IndexMap<String, i64> = IndexMap::new();
    let mut warn_excerpts: Vec<String> = Vec::new();
    let mut parsed_indices: Vec<usize> = Vec::new();

    let mut fetch_timeout: i64 = 0;
    let mut fetch_failure: i64 = 0;
    let mut rate_limit_429: i64 = 0;
    let mut prompt_too_long: i64 = 0;
    let mut context_near_full: i64 = 0;
    let mut compaction_trigger: i64 = 0;

    const WARN_TAGS: [&str; 6] = [
        "[Search]",
        "[Fetch]",
        "[Tool:",
        "[LLM]",
        "[Compaction]",
        "[Dispatch]",
    ];

    for (idx, line) in lines.iter().enumerate() {
        let has_tool_marker = line.contains("[Tool:");
        let may_add_warning =
            line.contains(" WARNING ") && WARN_TAGS.iter().any(|tag| line.contains(tag));

        let (
            has_search_marker,
            has_fetch_marker,
            has_rate_marker,
            has_prompt_marker,
            has_context_marker,
            has_compaction_marker,
        );

        if line.chars().count() <= APP_LOG_FAST_MARKER_CHARACTER_LIMIT {
            let lower_line = line.to_lowercase();
            has_search_marker = lower_line.contains("[search]");
            has_fetch_marker = lower_line.contains("[fetch]");
            has_rate_marker = line.contains("429") || lower_line.contains("rate");
            has_prompt_marker = lower_line.contains("prompttoolong");
            has_context_marker = lower_line.contains("context");
            has_compaction_marker = lower_line.contains("compact");
            if !(has_tool_marker
                || has_search_marker
                || has_fetch_marker
                || has_rate_marker
                || has_prompt_marker
                || has_context_marker
                || has_compaction_marker
                || may_add_warning)
            {
                continue;
            }
        } else {
            if !has_tool_marker && !rx.candidate_marker.is_match(line) && !may_add_warning {
                continue;
            }
            has_search_marker = rx.search_marker.is_match(line);
            has_fetch_marker = rx.fetch_marker.is_match(line);
            has_rate_marker = rx.rate_marker.is_match(line);
            has_prompt_marker = rx.prompt_marker.is_match(line);
            has_context_marker = rx.context_marker.is_match(line);
            has_compaction_marker = rx.compaction_marker.is_match(line);
        }

        if track_indices {
            parsed_indices.push(idx);
        }
        let Some(ts) = parse_app_log_ts(line) else {
            continue;
        };
        if ts < cutoff_local {
            continue;
        }

        if has_tool_marker {
            if let Some(cap) = rx.tool_call.captures(line) {
                if let Some(m) = cap.get(1) {
                    *tool_calls.entry(m.as_str().to_string()).or_insert(0) += 1;
                }
            }
            if let Some(cap) = rx.tool_fail.captures(line) {
                if let Some(m) = cap.get(1) {
                    *tool_errors.entry(m.as_str().to_string()).or_insert(0) += 1;
                }
            }
        }
        if has_search_marker {
            if let Some(cap) = rx.dropped.captures(line) {
                if let Some(m) = cap.get(1) {
                    *irrelevant_dropped
                        .entry(m.as_str().to_lowercase())
                        .or_insert(0) += 1;
                }
            }
        }
        if has_fetch_marker && rx.fetch_timeout.is_match(line) {
            fetch_timeout += 1;
        }
        if has_fetch_marker && rx.fetch_fail.is_match(line) {
            fetch_failure += 1;
        }
        if has_rate_marker && rx.rl.is_match(line) {
            rate_limit_429 += 1;
        }
        if (has_prompt_marker || has_context_marker) && rx.prompt_too_long.is_match(line) {
            prompt_too_long += 1;
        }
        if has_context_marker && rx.ctx_full.is_match(line) {
            context_near_full += 1;
        }
        if has_compaction_marker && rx.compaction.is_match(line) {
            compaction_trigger += 1;
        }
        if may_add_warning && warn_excerpts.len() < 30 {
            warn_excerpts.push(char_prefix(line, 300).to_string());
        }
    }

    let mut dropped_vec: Vec<(String, i64)> = irrelevant_dropped.into_iter().collect();
    dropped_vec.sort_by(|(_, a), (_, b)| b.cmp(a));
    let top_dropped: Vec<Value> = dropped_vec
        .into_iter()
        .take(10)
        .map(|(domain, count)| json!({ "domain": domain, "count": count }))
        .collect();

    let tool_call_map: Map<String, Value> = tool_calls
        .into_iter()
        .map(|(k, v)| (k, Value::from(v)))
        .collect();
    let tool_error_map: Map<String, Value> = tool_errors
        .into_iter()
        .map(|(k, v)| (k, Value::from(v)))
        .collect();

    let mut out = Map::new();
    out.insert("tool_call_counts".into(), Value::Object(tool_call_map));
    out.insert("tool_error_counts".into(), Value::Object(tool_error_map));
    out.insert(
        "irrelevant_dropped_domains".into(),
        Value::Array(top_dropped),
    );
    out.insert("warn_excerpts".into(), json!(warn_excerpts));
    out.insert("fetch_timeout_count".into(), Value::from(fetch_timeout));
    out.insert("fetch_failure_count".into(), Value::from(fetch_failure));
    out.insert("rate_limit_429_count".into(), Value::from(rate_limit_429));
    out.insert("prompt_too_long_count".into(), Value::from(prompt_too_long));
    out.insert(
        "context_near_full_count".into(),
        Value::from(context_near_full),
    );
    out.insert(
        "compaction_trigger_count".into(),
        Value::from(compaction_trigger),
    );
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
    fn test_collect_app_log_signals_counts_and_skips_non_candidates() {
        let ts = "2026-06-28 12:00:00";
        let pad = "x".repeat(APP_LOG_FAST_MARKER_CHARACTER_LIMIT + 1);
        let payload = json!({
            "cutoff_local": "2026-06-28T11:00:00",
            "track_indices": true,
            "lines": [
                format!("{ts} [INFO] ordinary request completed"),
                "not even a timestamp and no optimizer marker",
                format!("{ts} [INFO] [Tool:web_search] called"),
                format!("{ts} [INFO] [Tool:fetch_url] failed"),
                format!("{ts} [WARNING] [Fetch] Request failed for x"),
                format!("{ts} [INFO] [Fetch] Timeout after 30s"),
                format!("{ts} [INFO] got a 429 rate-limit"),
                format!("{ts} {pad} [sEaRcH] IRRELEVANT dropped Long.Example"),
                format!("{ts} [ERROR] PromptTooLong"),
                format!("{ts} [WARNING] context near full"),
                format!("{ts} [INFO] [Compaction] compacting history"),
                format!("{ts} WARNING [LLM] candidate excerpt"),
                "2026-06-26 12:00:00 [INFO] [Tool:web_search] called",
            ]
        });
        let res = op_collect_app_log_signals(&payload).unwrap();
        assert_eq!(res["tool_call_counts"], json!({"web_search": 1}));
        assert_eq!(res["tool_error_counts"], json!({"fetch_url": 1}));
        assert_eq!(res["fetch_failure_count"], 1);
        assert_eq!(res["fetch_timeout_count"], 1);
        assert_eq!(res["rate_limit_429_count"], 1);
        assert_eq!(
            res["irrelevant_dropped_domains"],
            json!([{"domain": "long.example", "count": 1}])
        );
        assert_eq!(res["prompt_too_long_count"], 1);
        assert_eq!(res["context_near_full_count"], 1);
        assert_eq!(res["compaction_trigger_count"], 1);
        assert_eq!(
            res["warn_excerpts"],
            json!([format!("{ts} WARNING [LLM] candidate excerpt")])
        );
        // Indices 0 and 1 were skipped before timestamp parsing.
        assert_eq!(
            res["parsed_indices"],
            json!([2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])
        );
    }
}
