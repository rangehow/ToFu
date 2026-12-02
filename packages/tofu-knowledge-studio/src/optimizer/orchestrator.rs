//! Pure-Rust orchestrator run summary projection, outcome bucketing,
//! and audit payload builder.

use crate::error::StudioResult;
use crate::optimizer::common::{parse_iso_datetime, py_to_i64};
use crate::util::opt_str;
use serde_json::{json, Map, Value};

fn map_len(obj: &Map<String, Value>, key: &str) -> usize {
    obj.get(key).and_then(Value::as_object).map_or(0, Map::len)
}

fn arr_len(obj: &Map<String, Value>, key: &str) -> usize {
    obj.get(key).and_then(Value::as_array).map_or(0, Vec::len)
}

pub fn op_finalize_run_summary(payload: &Value) -> StudioResult<Value> {
    let started_at = opt_str(payload, "started_at").unwrap_or("");
    let finished_at = opt_str(payload, "finished_at").unwrap_or("");
    let dry_run = payload
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reverts = payload
        .get("reverts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let empty_obj = Map::new();
    let evidence = payload
        .get("evidence")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let proposals = payload
        .get("proposals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let outcomes = payload
        .get("outcomes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut applied = Vec::new();
    let mut pending = Vec::new();
    let mut rejected = Vec::new();

    for outcome in outcomes {
        let Some(obj) = outcome.as_object() else {
            pending.push(outcome);
            continue;
        };
        if obj
            .get("_crashed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            rejected.push(json!({
                "title": obj.get("title").cloned().unwrap_or_else(|| json!("")),
                "error": obj.get("error").cloned().unwrap_or_else(|| json!("")),
            }));
            continue;
        }
        match obj.get("status").and_then(Value::as_str) {
            Some("applied") => applied.push(outcome),
            Some("rejected") => rejected.push(outcome),
            _ => pending.push(outcome),
        }
    }

    let duration_s = match (
        parse_iso_datetime(started_at),
        parse_iso_datetime(finished_at),
    ) {
        (Some(s), Some(f)) => f.seconds_since(s).unwrap_or(0.0),
        _ => 0.0,
    };

    let window_hours = evidence
        .get("window_hours")
        .and_then(py_to_i64)
        .unwrap_or(24);
    let audit_event_counts = evidence
        .get("audit_event_counts")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let cache_read_share_divergence = evidence
        .get("cache_read_share_divergence")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let prior_actions = evidence
        .get("prior_actions")
        .cloned()
        .unwrap_or_else(|| json!([]));

    let audit_kwargs = json!({
        "dry_run": dry_run,
        "duration_s": duration_s,
        "reverts": reverts.len(),
        "proposals_produced": proposals.len(),
        "applied": applied.len(),
        "pending_review": pending.len(),
        "rejected": rejected.len(),
    });

    let summary = json!({
        "started_at": started_at,
        "finished_at": finished_at,
        "dry_run": dry_run,
        "reverts": reverts,
        "evidence_summary": {
            "window_hours": window_hours,
            "tool_call_counts_size": map_len(evidence, "tool_call_counts"),
            "tool_error_counts_size": map_len(evidence, "tool_error_counts"),
            "top_search_domains": arr_len(evidence, "top_search_domains"),
            "irrelevant_dropped_domains": arr_len(evidence, "irrelevant_dropped_domains"),
            "audit_event_counts": audit_event_counts,
            "prior_actions_count": arr_len(evidence, "prior_actions"),
            "daily_report_snippets": arr_len(evidence, "daily_report_snippets"),
            "cache_read_share_divergence": cache_read_share_divergence,
        },
        "prior_actions": prior_actions,
        "proposals": proposals,
        "applied": applied,
        "pending_review": pending,
        "rejected": rejected,
    });

    Ok(json!({
        "summary": summary,
        "audit_kwargs": audit_kwargs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_finalize_run_summary_buckets_and_duration() {
        let res = op_finalize_run_summary(&json!({
            "started_at": "2026-06-28T00:00:00",
            "finished_at": "2026-06-28T00:00:02.500000",
            "dry_run": true,
            "reverts": [],
            "evidence": {
                "window_hours": 12,
                "tool_call_counts": {"web_search": 3},
                "cache_read_share_divergence": [{"dimension": "lane", "model": "m"}],
            },
            "proposals": [{"title": "p1"}, {"title": "p2"}],
            "outcomes": [
                {"status": "pending_review", "proposal_id": "1"},
                {"_crashed": true, "title": "p2", "error": "boom"},
            ],
        }))
        .unwrap();
        assert_eq!(res["audit_kwargs"]["duration_s"], 2.5);
        assert_eq!(res["audit_kwargs"]["pending_review"], 1);
        assert_eq!(res["audit_kwargs"]["rejected"], 1);
        assert_eq!(res["summary"]["evidence_summary"]["window_hours"], 12);
        assert_eq!(
            res["summary"]["evidence_summary"]["tool_call_counts_size"],
            1
        );
        assert_eq!(
            res["summary"]["evidence_summary"]["cache_read_share_divergence"],
            json!([{"dimension": "lane", "model": "m"}])
        );
    }
}
