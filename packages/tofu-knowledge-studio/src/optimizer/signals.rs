//! Pure-Rust signal analyzers: scheduler failing/idle filters, cost-outlier
//! scorer, conversation `toolRounds` aggregator, and app-log tool-error counter.

use crate::error::StudioResult;
use crate::optimizer::common::{
    is_py_falsy, opt_string_list, parse_app_log_ts, py_str, py_to_f64, py_to_i64, req_naive_dt,
};
use crate::optimizer::domains::domain_of;
use crate::optimizer::logs::{safe_tail_lines, DEFAULT_TAIL_MAX_BYTES};
use crate::util::{char_prefix, opt_str, py_round};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::sync::OnceLock;

fn tool_fail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[Tool:[^\]]+\] failed").expect("valid regex"))
}

pub fn op_analyze_scheduler_signals(payload: &Value) -> StudioResult<Value> {
    let rows = payload
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut failing: Vec<Value> = Vec::new();
    let mut idle_proactive: Vec<Value> = Vec::new();

    for item in rows {
        let Value::Object(row) = item else {
            continue;
        };
        let run_count = row
            .get("run_count")
            .filter(|v| !is_py_falsy(Some(v)))
            .and_then(py_to_i64)
            .unwrap_or(0);
        let fail_count = row
            .get("fail_count")
            .filter(|v| !is_py_falsy(Some(v)))
            .and_then(py_to_i64)
            .unwrap_or(0);
        if run_count >= 5 && fail_count >= 3.max(run_count / 2) && failing.len() < 10 {
            let ratio = py_round((fail_count as f64) / (run_count.max(1) as f64), 2);
            failing.push(json!({
                "id": row.get("id").cloned().unwrap_or(Value::Null),
                "name": row.get("name").cloned().unwrap_or_else(|| json!("")),
                "task_type": row.get("task_type").cloned().unwrap_or_else(|| json!("")),
                "run_count": run_count,
                "fail_count": fail_count,
                "fail_ratio": ratio,
            }));
        }
        if matches!(row.get("task_type"), Some(Value::String(s)) if s == "agent") {
            let poll = row
                .get("poll_count")
                .filter(|v| !is_py_falsy(Some(v)))
                .and_then(py_to_i64)
                .unwrap_or(0);
            let execs = row
                .get("execution_count")
                .filter(|v| !is_py_falsy(Some(v)))
                .and_then(py_to_i64)
                .unwrap_or(0);
            if poll >= 20 && execs == 0 && idle_proactive.len() < 10 {
                idle_proactive.push(json!({
                    "id": row.get("id").cloned().unwrap_or(Value::Null),
                    "name": row.get("name").cloned().unwrap_or_else(|| json!("")),
                    "poll_count": poll,
                    "execution_count": execs,
                    "schedule": row.get("schedule").cloned().unwrap_or_else(|| json!("")),
                }));
            }
        }
    }

    Ok(json!({
        "failing_scheduled_tasks": failing,
        "idle_proactive_tasks": idle_proactive,
    }))
}

fn cost_of(v: &Value) -> f64 {
    match v {
        Value::Number(_) | Value::Bool(_) => py_to_f64(v).unwrap_or(0.0),
        Value::Object(obj) => {
            for key in ["cost", "total", "usd", "total_cost"] {
                if let Some(val) = obj.get(key) {
                    if is_py_falsy(Some(val)) {
                        return 0.0;
                    }
                    return py_to_f64(val).unwrap_or(0.0);
                }
            }
            0.0
        }
        _ => 0.0,
    }
}

pub fn op_analyze_cost_outliers(payload: &Value) -> StudioResult<Value> {
    let Some(row) = payload.get("row").and_then(Value::as_object) else {
        return Ok(json!({ "top_cost_conversations": [] }));
    };
    let Some(convs) = row.get("conversations").and_then(Value::as_object) else {
        return Ok(json!({ "top_cost_conversations": [] }));
    };

    let mut pairs: Vec<(&String, f64)> = convs.iter().map(|(cid, v)| (cid, cost_of(v))).collect();
    pairs.sort_by(|(_, a), (_, b)| b.partial_cmp(a).unwrap_or(Ordering::Equal));

    let top: Vec<Value> = pairs
        .into_iter()
        .take(10)
        .filter(|(_, cost)| *cost > 0.0)
        .map(|(cid, cost)| {
            json!({
                "conv_id": char_prefix(cid, 16),
                "cost_usd": py_round(cost, 4),
            })
        })
        .collect();

    Ok(json!({ "top_cost_conversations": top }))
}

fn top_n_domains(counts: IndexMap<String, i64>, limit: usize) -> Vec<Value> {
    let mut vec: Vec<(String, i64)> = counts.into_iter().collect();
    vec.sort_by(|(_, a), (_, b)| b.cmp(a));
    vec.into_iter()
        .take(limit)
        .map(|(domain, count)| json!({ "domain": domain, "count": count }))
        .collect()
}

pub fn op_aggregate_conversation_tools(payload: &Value) -> StudioResult<Value> {
    let message_lists = payload
        .get("message_lists")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut tool_counts: IndexMap<String, i64> = IndexMap::new();
    let mut search_urls: IndexMap<String, i64> = IndexMap::new();
    let mut fetch_urls: IndexMap<String, i64> = IndexMap::new();

    for messages_val in message_lists {
        let Some(messages) = messages_val.as_array() else {
            continue;
        };
        for m in messages {
            let Some(m_obj) = m.as_object() else {
                continue;
            };
            let Some(rounds) = m_obj.get("toolRounds").and_then(Value::as_array) else {
                continue;
            };
            for r in rounds {
                let Some(r_obj) = r.as_object() else {
                    continue;
                };
                let name = if is_py_falsy(r_obj.get("toolName")) {
                    String::new()
                } else {
                    py_str(r_obj.get("toolName").unwrap_or(&Value::Null))
                };
                if !name.is_empty() {
                    *tool_counts.entry(name.clone()).or_insert(0) += 1;
                }
                if name == "web_search" {
                    if let Some(results) = r_obj.get("results").and_then(Value::as_array) {
                        for res in results.iter().take(10) {
                            let url = res
                                .as_object()
                                .and_then(|o| o.get("url"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !url.is_empty() {
                                let dom = domain_of(url);
                                if !dom.is_empty() {
                                    *search_urls.entry(dom).or_insert(0) += 1;
                                }
                            }
                        }
                    }
                } else if name == "fetch_url" {
                    let url = r_obj
                        .get("args")
                        .and_then(Value::as_object)
                        .and_then(|a| a.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !url.is_empty() {
                        let dom = domain_of(url);
                        if !dom.is_empty() {
                            *fetch_urls.entry(dom).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
    }

    let tool_counts_map: Map<String, Value> = tool_counts
        .into_iter()
        .map(|(k, v)| (k, Value::from(v)))
        .collect();
    Ok(json!({
        "tool_counts": Value::Object(tool_counts_map),
        "search_urls": top_n_domains(search_urls, 10),
        "fetch_urls": top_n_domains(fetch_urls, 10),
    }))
}

pub fn op_count_tool_errors(payload: &Value) -> StudioResult<Value> {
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

    let rx = tool_fail_re();
    let mut total: i64 = 0;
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
        if rx.is_match(line) {
            total += 1;
        }
    }

    let mut out = Map::new();
    out.insert("total".into(), Value::from(total));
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
    fn test_cost_outliers_handles_legacy_and_dict() {
        let res = op_analyze_cost_outliers(&json!({
            "row": {
                "conversations": {
                    "conv-low": {"cost": 0.5},
                    "conv-high": {"cost": 8.25},
                    "conv-legacy": 3.12345,
                    "conv-zero": {"usd": 0},
                }
            }
        }))
        .unwrap();
        assert_eq!(
            res,
            json!({
                "top_cost_conversations": [
                    {"conv_id": "conv-high", "cost_usd": 8.25},
                    {"conv_id": "conv-legacy", "cost_usd": 3.1234},
                    {"conv_id": "conv-low", "cost_usd": 0.5},
                ]
            })
        );
    }

    #[test]
    fn test_aggregate_conversation_tools() {
        let res = op_aggregate_conversation_tools(&json!({
            "message_lists": [[{
                "toolRounds": [
                    {
                        "toolName": "web_search",
                        "results": [
                            {"url": "https://www.Example.com/a"},
                            {"url": "https://example.com/b"},
                        ]
                    },
                    {
                        "toolName": "fetch_url",
                        "args": {"url": "https://Docs.Example.org/page"}
                    }
                ]
            }]]
        }))
        .unwrap();
        assert_eq!(
            res,
            json!({
                "tool_counts": {"web_search": 1, "fetch_url": 1},
                "search_urls": [{"domain": "example.com", "count": 2}],
                "fetch_urls": [{"domain": "docs.example.org", "count": 1}],
            })
        );
    }
}
