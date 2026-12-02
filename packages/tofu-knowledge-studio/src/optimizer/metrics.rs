//! Pure-Rust post-apply metric log scanner and action metric builder.

use crate::error::StudioResult;
use crate::optimizer::common::{
    is_py_falsy, opt_string_list, parse_app_log_ts, py_str_or_empty, req_naive_dt,
};
use crate::optimizer::logs::{safe_tail_lines, DEFAULT_TAIL_MAX_BYTES};
use crate::util::opt_str;
use chrono::NaiveDateTime;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

const BLOCK_INTERPRETATION: &str =
    "near-zero drops → block working; high drops → may no longer be needed or need broader match";

fn tool_failure_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[Tool:[^\]]+\] failed").expect("valid regex"))
}

fn summarize_block_search_lines(
    domains: &[String],
    cutoff_local: NaiveDateTime,
    lines: &[String],
    track_indices: bool,
) -> (IndexMap<String, i64>, i64, Vec<usize>) {
    let mut unique_domains: IndexMap<String, Regex> = IndexMap::new();
    let mut domain_counts: IndexMap<String, i64> = IndexMap::new();
    for d in domains {
        if d.is_empty() || unique_domains.contains_key(d) {
            continue;
        }
        let rx = Regex::new(&format!(
            r"(?i)\[Search\].*?IRRELEVANT.*?{}",
            regex::escape(d)
        ))
        .expect("escaped regex is valid");
        unique_domains.insert(d.clone(), rx);
        domain_counts.insert(d.clone(), 0);
    }

    let fail_rx = tool_failure_re();
    let mut tool_failure_count: i64 = 0;
    let mut parsed_indices: Vec<usize> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let has_tool_failure = fail_rx.is_match(line);
        let lower_line = line.to_lowercase();
        let may_match_domain = lower_line.contains("[search]") && lower_line.contains("irrelevant");
        if !has_tool_failure && !may_match_domain {
            continue;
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
        if has_tool_failure {
            tool_failure_count += 1;
        }
        if may_match_domain {
            for (domain, rx) in &unique_domains {
                if rx.is_match(line) {
                    if let Some(cnt) = domain_counts.get_mut(domain) {
                        *cnt += 1;
                    }
                }
            }
        }
    }
    (domain_counts, tool_failure_count, parsed_indices)
}

pub fn op_summarize_block_search_log_metrics(payload: &Value) -> StudioResult<Value> {
    let cutoff_local = req_naive_dt(payload, "cutoff_local")?;
    let domains = opt_string_list(payload, "domains").unwrap_or_default();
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

    let (domain_counts, tool_failure_count, parsed_indices) =
        summarize_block_search_lines(&domains, cutoff_local, &lines, track_indices);

    let counts_map: Map<String, Value> = domain_counts
        .into_iter()
        .map(|(k, v)| (k, Value::from(v)))
        .collect();
    let mut out = Map::new();
    out.insert("domain_counts".into(), Value::Object(counts_map));
    out.insert("tool_failure_count".into(), Value::from(tool_failure_count));
    if track_indices {
        out.insert("parsed_indices".into(), json!(parsed_indices));
    }
    if let Some(w) = warning {
        out.insert("warning".into(), Value::String(w));
    }
    Ok(Value::Object(out))
}

pub fn op_compute_post_apply_metrics(payload: &Value) -> StudioResult<Value> {
    let cutoff_local = req_naive_dt(payload, "cutoff_local")?;
    let allow_unowned = payload
        .get("allow_unowned_observability")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let track_indices = payload
        .get("track_indices")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let actions = payload
        .get("actions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    struct PreparedAction {
        row: Map<String, Value>,
        args: Value,
        has_outcome: bool,
    }

    let mut prepared: Vec<PreparedAction> = Vec::with_capacity(actions.len());
    let mut block_search_domains: Vec<String> = Vec::new();
    for item in actions {
        let Value::Object(row) = item else {
            continue;
        };
        let action_type = py_str_or_empty(row.get("p_action_type"));
        let args = match row.get("p_action_args") {
            Some(Value::String(raw)) => {
                let s = if raw.is_empty() { "{}" } else { raw.as_str() };
                serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
            }
            Some(v) if !is_py_falsy(Some(v)) => v.clone(),
            _ => json!({}),
        };

        let outcome_raw = row.get("outcome_metric");
        let has_outcome = !is_py_falsy(outcome_raw)
            && !matches!(outcome_raw, Some(Value::String(s)) if s == "{}" || s == "null");

        if action_type == "block_search_domain" {
            let dom = args
                .as_object()
                .map(|m| py_str_or_empty(m.get("domain")).to_lowercase())
                .unwrap_or_default();
            block_search_domains.push(dom);
        }
        prepared.push(PreparedAction {
            row,
            args,
            has_outcome,
        });
    }

    let mut dropped_by_domain: IndexMap<String, i64> = IndexMap::new();
    let mut tool_error_count: i64 = 0;
    let mut parsed_indices: Vec<usize> = Vec::new();
    let mut warning: Option<String> = None;

    if allow_unowned && !block_search_domains.is_empty() {
        let (lines, w) = if let Some(explicit) = opt_string_list(payload, "lines") {
            (explicit, None)
        } else {
            let path = opt_str(payload, "path").unwrap_or("");
            safe_tail_lines(path, DEFAULT_TAIL_MAX_BYTES)
        };
        warning = w;
        let (counts, errs, idxs) = summarize_block_search_lines(
            &block_search_domains,
            cutoff_local,
            &lines,
            track_indices,
        );
        dropped_by_domain = counts;
        tool_error_count = errs;
        parsed_indices = idxs;
    }

    let mut summaries = Vec::with_capacity(prepared.len());
    let mut pending_writes = Vec::new();
    for item in prepared {
        let action_type = py_str_or_empty(item.row.get("p_action_type"));
        let log_id = item.row.get("id").cloned().unwrap_or(Value::Null);
        let metric = if action_type == "block_search_domain" {
            let domain = item
                .args
                .as_object()
                .map(|m| py_str_or_empty(m.get("domain")).to_lowercase())
                .unwrap_or_default();
            let (dropped, tool_errs) = if allow_unowned {
                (
                    *dropped_by_domain.get(&domain).unwrap_or(&0),
                    tool_error_count,
                )
            } else {
                (0, 0)
            };
            json!({
                "domain": domain,
                "irrelevant_dropped_24h": dropped,
                "total_tool_errors_24h": tool_errs,
                "unscoped_observability_available": allow_unowned,
                "interpretation": BLOCK_INTERPRETATION,
            })
        } else {
            json!({ "note": "no auto-metric for this action_type" })
        };

        if !item.has_outcome {
            pending_writes.push(json!([log_id, metric]));
        }

        let reverted_at = if is_py_falsy(item.row.get("reverted_at")) {
            json!("")
        } else {
            item.row
                .get("reverted_at")
                .cloned()
                .unwrap_or_else(|| json!(""))
        };

        summaries.push(json!({
            "id": log_id,
            "proposal_id": item.row.get("proposal_id").cloned().unwrap_or(Value::Null),
            "action_type": action_type,
            "args": item.args,
            "applied_at": item.row.get("applied_at").cloned().unwrap_or(Value::Null),
            "expires_at": item.row.get("expires_at").cloned().unwrap_or(Value::Null),
            "reverted_at": reverted_at,
            "proposal_status": item.row.get("p_status").cloned().unwrap_or(Value::Null),
            "outcome_metric": metric,
        }));
    }

    let mut out = Map::new();
    out.insert("summaries".into(), Value::Array(summaries));
    out.insert("pending_writes".into(), Value::Array(pending_writes));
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
    fn test_compute_post_apply_metrics_single_pass() {
        let recent = "2026-06-28 12:00:00";
        let old = "2026-06-26 12:00:00";
        let res = op_compute_post_apply_metrics(&json!({
            "cutoff_local": "2026-06-28T11:00:00",
            "allow_unowned_observability": true,
            "track_indices": true,
            "lines": [
                format!("{recent} [INFO] [Search] IRRELEVANT dropped a.example"),
                format!("{recent} [INFO] [Search] IRRELEVANT dropped b.example"),
                format!("{recent} [ERROR] [Tool:fetch_url] failed"),
                format!("{old} [INFO] [Search] IRRELEVANT dropped a.example"),
            ],
            "actions": [
                {"id": 1, "p_action_type": "block_search_domain", "p_action_args": "{\"domain\":\"a.example\"}", "outcome_metric": ""},
                {"id": 2, "p_action_type": "block_search_domain", "p_action_args": "{\"domain\":\"b.example\"}", "outcome_metric": ""},
                {"id": 3, "p_action_type": "block_search_domain", "p_action_args": "{\"domain\":\"a.example\"}", "outcome_metric": "{}"},
            ],
        }))
        .unwrap();
        assert_eq!(res["parsed_indices"], json!([0, 1, 2, 3]));
        assert_eq!(res["pending_writes"].as_array().unwrap().len(), 3);
        let summaries = res["summaries"].as_array().unwrap();
        assert_eq!(summaries[0]["outcome_metric"]["irrelevant_dropped_24h"], 1);
        assert_eq!(summaries[1]["outcome_metric"]["irrelevant_dropped_24h"], 1);
        assert_eq!(summaries[2]["outcome_metric"]["total_tool_errors_24h"], 1);
    }
}
