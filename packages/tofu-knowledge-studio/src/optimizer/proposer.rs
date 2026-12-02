//! Pure-Rust proposer prompt builder, API-key redactor, prior-action serializer,
//! and strict LLM proposal validator.

use crate::error::StudioResult;
use crate::optimizer::common::{
    is_py_falsy, opt_string_list, py_display_opt, py_json_dumps, py_str, py_str_or_empty,
    py_to_f64, py_to_i64,
};
use crate::util::char_prefix;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

fn api_key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(sk-[A-Za-z0-9_-]{10,}|[A-Za-z0-9_-]{32,})").expect("valid regex")
    })
}

pub fn redact(text: &str, limit: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let truncated = char_prefix(text, limit);
    api_key_re()
        .replace_all(truncated, "[REDACTED]")
        .into_owned()
}

pub fn op_redact(payload: &Value) -> StudioResult<Value> {
    let text = if is_py_falsy(payload.get("text")) {
        String::new()
    } else {
        py_str(payload.get("text").unwrap_or(&Value::Null))
    };
    let limit = payload
        .get("limit")
        .and_then(py_to_i64)
        .unwrap_or(500)
        .max(0) as usize;
    Ok(Value::String(redact(&text, limit)))
}

pub fn serialise_prior_actions(prior: &[Value]) -> String {
    if prior.is_empty() {
        return "(none)".to_string();
    }
    let mut lines = Vec::with_capacity(prior.len().min(15));
    for item in prior.iter().take(15) {
        let Some(p) = item.as_object() else {
            continue;
        };
        let args = p
            .get("args")
            .filter(|v| !is_py_falsy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let outcome = p
            .get("outcome_metric")
            .filter(|v| !is_py_falsy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let args_s = py_json_dumps(&args);
        let outcome_s = py_json_dumps(&outcome);
        let reverted = if is_py_falsy(p.get("reverted_at")) {
            "no".to_string()
        } else {
            py_str(p.get("reverted_at").unwrap_or(&Value::Null))
        };
        lines.push(format!(
            "- id={} action={} args={} status={} applied={} expires={} reverted={} outcome={}",
            py_display_opt(p.get("id")),
            py_display_opt(p.get("action_type")),
            char_prefix(&args_s, 200),
            py_display_opt(p.get("proposal_status")),
            py_display_opt(p.get("applied_at")),
            py_display_opt(p.get("expires_at")),
            reverted,
            char_prefix(&outcome_s, 240),
        ));
    }
    lines.join("\n")
}

pub fn op_serialise_prior_actions(payload: &Value) -> StudioResult<Value> {
    let prior = payload
        .get("prior")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(Value::String(serialise_prior_actions(&prior)))
}

fn json_slice_array(
    obj: &Map<String, Value>,
    key: &str,
    max_items: usize,
    max_chars: usize,
) -> String {
    let slice: Vec<Value> = obj
        .get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().take(max_items).cloned().collect())
        .unwrap_or_default();
    let dumped = py_json_dumps(&Value::Array(slice));
    char_prefix(&dumped, max_chars).to_string()
}

fn json_slice_map(
    obj: &Map<String, Value>,
    key: &str,
    max_items: Option<usize>,
    max_chars: usize,
) -> String {
    let map = match obj.get(key).and_then(Value::as_object) {
        Some(m) => {
            let mut sub = Map::new();
            let iter = m.iter();
            if let Some(lim) = max_items {
                for (k, v) in iter.take(lim) {
                    sub.insert(k.clone(), v.clone());
                }
            } else {
                for (k, v) in iter {
                    sub.insert(k.clone(), v.clone());
                }
            }
            sub
        }
        None => Map::new(),
    };
    let dumped = py_json_dumps(&Value::Object(map));
    char_prefix(&dumped, max_chars).to_string()
}

pub fn op_build_user_prompt(payload: &Value) -> StudioResult<Value> {
    let empty_obj = Map::new();
    let evidence = payload
        .get("evidence")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let allowed = opt_string_list(payload, "allowed_action_types").unwrap_or_default();
    let registry_meta = payload
        .get("registry_meta")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);

    let mut whitelist_lines = Vec::with_capacity(allowed.len());
    for name in &allowed {
        let entry = registry_meta.get(name).and_then(Value::as_object);
        let auto = entry
            .and_then(|e| e.get("auto_apply"))
            .is_some_and(|v| !is_py_falsy(Some(v)));
        let desc = entry
            .and_then(|e| e.get("description"))
            .filter(|v| !is_py_falsy(Some(v)))
            .map(py_str)
            .unwrap_or_else(|| "(pending_review only)".to_string());
        let auto_py = if auto { "True" } else { "False" };
        whitelist_lines.push(format!("- {name} [auto_apply={auto_py}]: {desc}"));
    }
    let whitelist = whitelist_lines.join("\n");

    let prior_arr = evidence
        .get("prior_actions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let prior = serialise_prior_actions(&prior_arr);

    let search_domains = json_slice_array(evidence, "top_search_domains", 10, 1200);
    let dropped = json_slice_array(evidence, "irrelevant_dropped_domains", 10, 1200);
    let tool_calls = json_slice_map(evidence, "tool_call_counts", Some(20), 1200);
    let tool_errors = json_slice_map(evidence, "tool_error_counts", Some(20), 1200);
    let audit_events = json_slice_map(evidence, "audit_event_counts", None, 600);

    let warn_lines_raw: Vec<String> = evidence
        .get("warn_log_excerpts")
        .and_then(Value::as_array)
        .map(|a| a.iter().take(30).map(|v| redact(&py_str(v), 500)).collect())
        .unwrap_or_default();
    let warn_lines = if warn_lines_raw.is_empty() {
        "(none)".to_string()
    } else {
        warn_lines_raw.join("\n")
    };

    let error_lines_raw: Vec<String> = evidence
        .get("error_log_excerpts")
        .and_then(Value::as_array)
        .map(|a| a.iter().take(30).map(|v| redact(&py_str(v), 500)).collect())
        .unwrap_or_default();
    let error_lines = if error_lines_raw.is_empty() {
        "(none)".to_string()
    } else {
        error_lines_raw.join("\n")
    };

    let mut report_snips = Vec::new();
    if let Some(snips) = evidence
        .get("daily_report_snippets")
        .and_then(Value::as_array)
    {
        for r in snips.iter().take(5) {
            let Some(ro) = r.as_object() else {
                continue;
            };
            let date = py_display_opt(ro.get("date"));
            let sum = py_str_or_empty(ro.get("summary"));
            report_snips.push(format!("- {date}: {}", redact(&sum, 400)));
        }
    }
    let reports_block = if report_snips.is_empty() {
        "(none)".to_string()
    } else {
        report_snips.join("\n")
    };

    let model_switches = json_slice_array(evidence, "model_switch_events", 8, 1200);
    let failing_tasks = json_slice_array(evidence, "failing_scheduled_tasks", 8, 1000);
    let idle_agents = json_slice_array(evidence, "idle_proactive_tasks", 8, 1000);
    let cost_outliers = json_slice_array(evidence, "top_cost_conversations", 8, 800);
    let recurring = json_slice_array(evidence, "recurring_issues", 12, 2000);
    let cache_splits = json_slice_array(evidence, "cache_read_share_divergence", 8, 1600);

    let unavailable_list: Vec<String> = evidence
        .get("unavailable_signals")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    let unavailable = if unavailable_list.is_empty() {
        "(none)".to_string()
    } else {
        unavailable_list.join(", ")
    };

    let window_hours = evidence
        .get("window_hours")
        .and_then(py_to_i64)
        .unwrap_or(24);
    let generated_at = py_str_or_empty(evidence.get("generated_at"));
    let fetch_timeout = evidence
        .get("fetch_timeout_count")
        .and_then(py_to_i64)
        .unwrap_or(0);
    let fetch_failure = evidence
        .get("fetch_failure_count")
        .and_then(py_to_i64)
        .unwrap_or(0);
    let rate_limit_429 = evidence
        .get("rate_limit_429_count")
        .and_then(py_to_i64)
        .unwrap_or(0);
    let prompt_too_long = evidence
        .get("prompt_too_long_count")
        .and_then(py_to_i64)
        .unwrap_or(0);
    let context_near_full = evidence
        .get("context_near_full_count")
        .and_then(py_to_i64)
        .unwrap_or(0);
    let compaction_triggers = evidence
        .get("compaction_trigger_count")
        .and_then(py_to_i64)
        .unwrap_or(0);

    let prompt = format!(
        r#"## Evidence window
{window_hours}h ending {generated_at}

## Prompt-cache read-share splits (same model, last {window_hours}h)
## One request group reads back far less of its prompt than another group on
## the same model and route. The cause is a property of what the cold group
## sends (tool names, tool count, system carriers), not TTL or the gateway.
{cache_splits}

## Tool call counts (top 20)
{tool_calls}

## Tool error counts
{tool_errors}

## Top search-result domains (last 24h)
{search_domains}

## IRRELEVANT-dropped domains (content_filter)
{dropped}

## Reliability / performance counters
fetch_timeout={fetch_timeout} fetch_failure={fetch_failure} rate_limit_429={rate_limit_429} prompt_too_long={prompt_too_long} context_near_full={context_near_full} compaction_triggers={compaction_triggers}

## Recent model-switch audit events
{model_switches}

## Failing scheduled tasks (run_count≥5, fail_ratio≥0.5)
{failing_tasks}

## Idle proactive agents (poll_count≥20, execution_count=0)
{idle_agents}

## Top-cost conversations (latest cached day)
{cost_outliers}

## Recurring issues (fingerprint-clustered failures, count>=2 in window)
## These are the SAME failure recurring across tasks — the highest-signal
## evidence. A high count with a recent last_seen = an UNRESOLVED problem.
{recurring}

## Unavailable evidence (collection failed)
## These sources could not be collected, so their sections above are MISSING
## data — unknown, never a zero count.
{unavailable}

## Audit event counts
{audit_events}

## Recent daily report summaries (last 7 days)
{reports_block}

## Recent WARNING excerpts (redacted, truncated)
{warn_lines}

## Recent ERROR excerpts (redacted, truncated)
{error_lines}

## Prior actions & their effect (learn from these)
{prior}

## Whitelisted action types
{whitelist}

## Task
Return STRICT JSON with this schema — no prose, no code fences:
{{
  "proposals": [
    {{
      "title": "short imperative",
      "rationale": "cite evidence numerically; why this helps",
      "action_type": "one of the whitelist",
      "action_args": {{ "...": "..." }},
      "severity": "low|med|high",
      "confidence": 0.0-1.0,
      "evidence_ids": ["short_ref_a", "short_ref_b"],
      "ttl_days": 7
    }}
  ]
}}

Rules:
* Only propose actions whose action_type is in the whitelist. Use
  "other" for anything that does not fit.
* For block_search_domain, action_args = {{"domain": "<lower-case host>", "ttl_days": <int 1..30>}}.
* If a prior action's outcome_metric shows the underlying problem has
  vanished (e.g. zero IRRELEVANT drops), DO NOT re-propose the same
  action; optionally propose revert by returning action_type="other"
  with rationale explaining "revert <id>".
* Be conservative. 0-3 proposals is normal. Empty list is fine.
* If the prompt-cache read-share splits section is not empty, include one
  proposal per affected model: action_type "other", severity "high", title
  "Investigate prompt-cache split on <model>", rationale citing the cold and
  warm groups' shares and round counts. Never answer a split with
  extend_cache_ttl: TTL does not explain one group reading while another
  does not.
"#
    );

    Ok(Value::String(prompt))
}

fn validate_one(raw: &Value, allowed: &[String]) -> (Option<Value>, Option<String>) {
    let Some(obj) = raw.as_object() else {
        return (None, None);
    };
    let title = py_str_or_empty(obj.get("title")).trim().to_string();
    let rationale = py_str_or_empty(obj.get("rationale")).trim().to_string();
    let mut action_type = py_str_or_empty(obj.get("action_type")).trim().to_string();
    if title.is_empty() || rationale.is_empty() || action_type.is_empty() {
        return (None, None);
    }

    let mut coerced_from = None;
    if !allowed.iter().any(|a| a == &action_type) {
        coerced_from = Some(action_type);
        action_type = "other".to_string();
    }

    let mut args = match obj.get("action_args") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };

    let sev_raw = if is_py_falsy(obj.get("severity")) {
        "low".to_string()
    } else {
        py_str(obj.get("severity").unwrap_or(&Value::Null)).to_lowercase()
    };
    let severity = match sev_raw.as_str() {
        "low" | "med" | "high" => sev_raw,
        _ => "low".to_string(),
    };

    // Python: `float(raw.get('confidence') or 0.5)` then clamp [0.0, 1.0].
    let raw_conf = obj.get("confidence");
    let confidence = if is_py_falsy(raw_conf) {
        0.5
    } else {
        raw_conf.and_then(py_to_f64).unwrap_or(0.5)
    }
    .clamp(0.0, 1.0);

    // Python: `int(raw.get('ttl_days') or args.get('ttl_days') or 7)` then clamp [1, 30].
    let ttl_src = if !is_py_falsy(obj.get("ttl_days")) {
        obj.get("ttl_days")
    } else if !is_py_falsy(args.get("ttl_days")) {
        args.get("ttl_days")
    } else {
        None
    };
    let ttl_days = ttl_src.and_then(py_to_i64).unwrap_or(7).clamp(1, 30);
    args.entry("ttl_days".to_string())
        .or_insert_with(|| Value::from(ttl_days));

    let evidence_ids: Vec<Value> = match obj.get("evidence_ids") {
        Some(Value::Array(arr)) => arr
            .iter()
            .take(20)
            .map(|x| Value::String(char_prefix(&py_str(x), 80).to_string()))
            .collect(),
        _ => Vec::new(),
    };

    let validated = json!({
        "title": char_prefix(&title, 500),
        "rationale": char_prefix(&rationale, 4000),
        "action_type": action_type,
        "action_args": Value::Object(args),
        "severity": severity,
        "confidence": confidence,
        "ttl_days": ttl_days,
        "evidence_ids": Value::Array(evidence_ids),
    });
    (Some(validated), coerced_from)
}

pub fn op_validate_proposal(payload: &Value) -> StudioResult<Value> {
    let allowed = opt_string_list(payload, "allowed_action_types").unwrap_or_default();
    let raw = payload.get("raw").unwrap_or(&Value::Null);
    let (proposal, coerced_from) = validate_one(raw, &allowed);
    Ok(json!({
        "proposal": proposal,
        "coerced_from": coerced_from,
    }))
}

pub fn op_validate_proposals_batch(payload: &Value) -> StudioResult<Value> {
    let allowed = opt_string_list(payload, "allowed_action_types").unwrap_or_default();
    let raw_list = payload
        .get("raw_list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut proposals = Vec::new();
    let mut coerced = Vec::new();
    let mut rejected_previews = Vec::new();

    for item in raw_list.iter().take(20) {
        let (validated, coerced_from) = validate_one(item, &allowed);
        if let Some(c) = coerced_from {
            coerced.push(c);
        }
        if let Some(p) = validated {
            proposals.push(p);
        } else {
            let dumped = py_json_dumps(item);
            rejected_previews.push(char_prefix(&dumped, 200).to_string());
        }
    }

    Ok(json!({
        "proposals": proposals,
        "coerced": coerced,
        "rejected_previews": rejected_previews,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_proposal_clamping_and_coercion() {
        let allowed = vec!["block_search_domain".to_string(), "other".to_string()];
        let base = json!({
            "title": "Block spammy.example",
            "rationale": "12 drops",
            "action_type": "rm_rf_root",
            "action_args": "not-a-dict",
            "severity": "catastrophic",
            "confidence": -5,
            "ttl_days": 0,
        });
        let (Some(p), coerced) = validate_one(&base, &allowed) else {
            panic!("expected valid");
        };
        assert_eq!(coerced.as_deref(), Some("rm_rf_root"));
        assert_eq!(p["action_type"], "other");
        assert_eq!(p["severity"], "low");
        assert_eq!(p["confidence"], 0.0);
        assert_eq!(p["ttl_days"], 7);
        assert_eq!(p["action_args"], json!({"ttl_days": 7}));

        let neg_ttl = json!({
            "title": "t", "rationale": "r", "action_type": "other", "ttl_days": -3
        });
        assert_eq!(validate_one(&neg_ttl, &allowed).0.unwrap()["ttl_days"], 1);
    }

    #[test]
    fn test_prompt_leads_with_cache_split() {
        let prompt = op_build_user_prompt(&json!({
            "evidence": {
                "window_hours": 24,
                "generated_at": "2026-10-29T03:30:00",
                "cache_read_share_divergence": [{
                    "dimension": "lane",
                    "model": "claude-opus-5.5",
                    "cold_group": "conversation",
                    "cold_share": 0.03,
                    "cold_rounds": 25,
                    "warm_group": "isolated",
                    "warm_share": 0.95,
                    "warm_rounds": 25,
                }],
            },
            "allowed_action_types": ["other"],
            "registry_meta": {"other": {"auto_apply": false, "description": "desc"}},
        }))
        .unwrap();
        let s = prompt.as_str().unwrap();
        let split_pos = s.find("## Prompt-cache read-share splits").unwrap();
        let tool_pos = s.find("## Tool call counts").unwrap();
        assert!(split_pos < tool_pos);
        assert!(s.contains(r#""cold_group": "conversation""#));
        assert!(s.contains("- other [auto_apply=False]: desc"));
    }
}
