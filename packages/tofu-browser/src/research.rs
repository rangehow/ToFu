//! Generic authenticated-site reconnaissance, WAF/anti-bot detection, strategy classification,
//! and research report rendering (`lib/browser/research.py`).

use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use crate::network_evidence::{redact_url_str, render_shape};
use crate::url_util::{char_slice, val_to_str};

pub const MAX_CONTEXT_CHARS: i64 = 80_000;

const WAF_COOKIES: &[(&str, &[&str])] = &[
    ("aliyun_waf", &["acw_sc__v2", "acw_tc", "ssxmod_itna"]),
    ("cloudflare", &["__cf_bm", "cf_clearance", "__cfduid"]),
    ("akamai", &["_abck", "bm_sz", "bm_sv"]),
];

static WAF_BODY_PATTERNS: LazyLock<Vec<(&'static str, Vec<Regex>)>> = LazyLock::new(|| {
    vec![
        (
            "aliyun_waf",
            vec![
                Regex::new(r#"(?i)arg1\s*=\s*['"][0-9A-F]{30,}"#).unwrap(),
                Regex::new(r"(?i)/ntc_captcha/").unwrap(),
            ],
        ),
        (
            "cloudflare",
            vec![
                Regex::new(r"(?i)Cloudflare Ray ID").unwrap(),
                Regex::new(r"(?i)Checking your browser").unwrap(),
                Regex::new(r"(?i)cf-chl-").unwrap(),
            ],
        ),
        ("akamai", vec![Regex::new(r"(?i)akamai").unwrap()]),
        (
            "geetest",
            vec![
                Regex::new(r"(?i)geetest").unwrap(),
                Regex::new(r"(?i)gt_captcha").unwrap(),
            ],
        ),
    ]
});

pub fn bounded_int(val: Option<&Value>, default: i64, minimum: i64, maximum: i64) -> i64 {
    let parsed = match val {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => default,
    };
    parsed.clamp(minimum, maximum)
}

pub fn anti_bot_report(payload: &Value, allowed_map: &HashMap<String, bool>) -> Value {
    let names: HashSet<String> = payload
        .as_object()
        .and_then(|m| m.get("cookieNames"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .take(80)
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    for (vendor, signals) in WAF_COOKIES {
        let mut matches: Vec<&str> = signals
            .iter()
            .copied()
            .filter(|s| names.contains(*s))
            .collect();
        if !matches.is_empty() {
            matches.sort_unstable();
            let ev: Vec<String> = matches.into_iter().map(|m| format!("cookie:{m}")).collect();
            return json!({
                "detected": true,
                "vendor": vendor,
                "evidence": ev,
            });
        }
    }

    let mut previews: Vec<String> = Vec::new();
    if let Some(rows) = payload
        .as_object()
        .and_then(|m| m.get("network"))
        .and_then(Value::as_object)
        .and_then(|n| n.get("responses"))
        .and_then(Value::as_array)
    {
        for row in rows.iter().take(80) {
            let Some(rm) = row.as_object() else { continue };
            let url = val_to_str(rm.get("url"));
            if !allowed_map.get(&url).copied().unwrap_or(false) {
                continue;
            }
            if let Some(Value::String(p)) = rm.get("responsePreview") {
                previews.push(char_slice(p, 8_000).to_owned());
            }
        }
    }
    let body_sample = previews.join("\n");
    for (vendor, patterns) in WAF_BODY_PATTERNS.iter() {
        if patterns.iter().any(|re| re.is_match(&body_sample)) {
            return json!({
                "detected": true,
                "vendor": vendor,
                "evidence": ["captured response marker"],
            });
        }
    }
    json!({"detected": false, "vendor": null, "evidence": []})
}

pub fn build_research_analysis(
    payload: &Value,
    content_receipt: &Value,
    network: &Value,
    anti_bot: Value,
) -> Value {
    let strategies: HashSet<&str> = content_receipt
        .get("evidence")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|e| e.get("strategy").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let present_state: Vec<String> = payload
        .as_object()
        .and_then(|m| m.get("initialState"))
        .and_then(Value::as_object)
        .map(|m| {
            let mut set = BTreeSet::new();
            for (k, v) in m {
                let truthy = match v {
                    Value::Null => false,
                    Value::Bool(b) => *b,
                    Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                    Value::String(s) => !s.is_empty(),
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(o) => !o.is_empty(),
                };
                if truthy {
                    set.insert(k.clone());
                }
            }
            set.into_iter().collect()
        })
        .unwrap_or_default();
    let candidates = network
        .get("candidates")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let useful_count = candidates
        .iter()
        .filter(|row| {
            matches!(
                row.get("verdict").and_then(Value::as_str),
                Some("likely_data" | "maybe_data")
            )
        })
        .count();
    let status = content_receipt
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stop_reason = content_receipt
        .get("coverage")
        .and_then(|c| c.get("stop_reason"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let (strategy, reason, next_step) = if status == "blocked"
        && stop_reason == "authentication_required"
    {
        (
            "token_gated_api",
            "Target content requires authentication in this browser profile".to_owned(),
            "Finish sign-in in this browser profile, then retry the same URL.",
        )
    } else if strategies.contains("hydrated_state") {
        (
            "hydrated_state",
            "Hydrated state supplied accepted target records".to_owned(),
            "Use the projected records, not raw framework state.",
        )
    } else if useful_count > 0 {
        (
            "captured_api",
            format!("{useful_count} API endpoint(s) supplied accepted target records"),
            "Use the projected records; observed endpoint shapes are listed below.",
        )
    } else {
        (
                "rendered_dom",
                "No validated structured endpoint or hydration state was observed".to_owned(),
                "Use the accumulated rendered text and stable DOM snapshot tools for targeted interaction.",
            )
    };
    json!({
        "strategy": strategy,
        "reason": reason,
        "recommended_next_step": next_step,
        "initial_state": present_state,
        "anti_bot": anti_bot,
        "network": network,
    })
}

pub fn render_analysis(analysis: &Value, payload: &Value) -> String {
    let req_url = redact_url_str(&val_to_str(payload.get("requestedUrl")));
    let final_url = redact_url_str(&val_to_str(payload.get("url")));
    let title = val_to_str(payload.get("title"));
    let strategy = val_to_str(analysis.get("strategy"));
    let reason = val_to_str(analysis.get("reason"));
    let next_step = val_to_str(analysis.get("recommended_next_step"));
    let mut lines = vec![
        "Browser research report".to_owned(),
        format!("Requested URL: {req_url}"),
        format!("Final URL: {final_url}"),
        format!("Title: {title}"),
        format!("Strategy: {strategy} — {reason}"),
        format!("Next step: {next_step}"),
    ];
    let stats = payload.get("research").and_then(Value::as_object);
    let pages_visited = stats
        .and_then(|s| s.get("pagesVisited"))
        .and_then(Value::as_i64)
        .filter(|&n| n != 0)
        .unwrap_or(1);
    let scrolls = stats
        .and_then(|s| s.get("scrollsCompleted"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let stop_raw = stats
        .and_then(|s| s.get("stopReason"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("complete");
    lines.push(format!(
        "Traversal: {pages_visited} page(s), {scrolls} scroll(s), stop={stop_raw}"
    ));
    let anti_bot = analysis.get("anti_bot").and_then(Value::as_object);
    if anti_bot
        .and_then(|a| a.get("detected"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let vendor = val_to_str(anti_bot.and_then(|a| a.get("vendor")));
        lines.push(format!("Anti-bot: {vendor}"));
    } else {
        lines.push("Anti-bot: no known signature observed".to_owned());
    }
    let capture = analysis
        .get("network")
        .and_then(|n| n.get("capture"))
        .and_then(Value::as_object);
    let get_c = |k: &str| {
        capture
            .and_then(|c| c.get(k))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    lines.push(format!(
        "Network capture: {} response(s), {} WebSocket frame(s), {} dropped metadata row(s), {} dropped body/bodies",
        get_c("response_count"),
        get_c("websocket_frames"),
        get_c("dropped_entries"),
        get_c("dropped_bodies"),
    ));
    let candidates = analysis
        .get("network")
        .and_then(|n| n.get("candidates"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if !candidates.is_empty() {
        lines.push("API candidates:".to_owned());
        for row in candidates {
            let verdict = val_to_str(row.get("verdict"));
            let key = val_to_str(row.get("key"));
            let status = val_to_str(row.get("status"));
            let ct = val_to_str(row.get("content_type"));
            let score = row
                .get("real_data_score")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let obs = row.get("observations").and_then(Value::as_i64).unwrap_or(1);
            lines.push(format!(
                "- {verdict} {key} [{status} {ct}] score={score:.2} observations={obs}"
            ));
            lines.push(format!("  shape: {}", render_shape(row.get("shape"))));
        }
    }
    lines.join("\n")
}

pub fn content_observation_outcome(
    content: &Value,
    analysis: &Value,
    has_prior: bool,
) -> &'static str {
    let status = content.get("status").and_then(Value::as_str).unwrap_or("");
    let coverage = content.get("coverage");
    let stop_reason = coverage
        .and_then(|c| c.get("stop_reason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if status == "blocked" {
        return if stop_reason.contains("policy") {
            "policy_denied"
        } else {
            "auth_challenge"
        };
    }
    if status == "empty" {
        return "not_found";
    }
    let has_content = content
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_records = content
        .get("records")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let has_missing = coverage
        .and_then(|c| c.get("missing_fields"))
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let truncated = coverage
        .and_then(|c| c.get("truncated"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !matches!(status, "ok" | "partial")
        || !(has_content || has_records)
        || has_missing
        || truncated
    {
        return "not_observed";
    }
    let capture = analysis.get("network").and_then(|n| n.get("capture"));
    let hint_count = capture
        .and_then(|c| c.get("priority_hint_count"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let hint_matches = capture
        .and_then(|c| c.get("priority_body_matches"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if has_prior && hint_count > 0 && hint_matches == 0 {
        return "structure_mismatch";
    }
    "success"
}

pub fn build_research_command_params(
    url: &str,
    max_scrolls: Option<&Value>,
    max_pages: Option<&Value>,
    pagination: &str,
    prior_observation: Option<&Value>,
    available_capabilities: &[String],
) -> Value {
    let mut params = json!({
        "url": url,
        "maxChars": MAX_CONTEXT_CHARS,
        "maxScrolls": bounded_int(max_scrolls, 4, 0, 8),
        "maxPages": bounded_int(max_pages, 3, 1, 5),
        "pagination": pagination,
        "timeoutMs": 65_000,
    });
    let has_hints_cap = available_capabilities.iter().any(|c| c == "research_hints");
    if let Some(obs) = prior_observation.and_then(Value::as_object) {
        if obs.get("status").and_then(Value::as_str) == Some("active")
            && obs
                .get("confidence_milli")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                >= 700
            && has_hints_cap
        {
            let mut wire_hints = Vec::new();
            if let Some(hints) = obs.get("api_hints").and_then(Value::as_array) {
                for hint in hints.iter().take(5) {
                    if let Some(hm) = hint.as_object() {
                        if hm.get("passive_only").and_then(Value::as_bool) == Some(true) {
                            wire_hints.push(json!({
                                "method": hm.get("method").cloned().unwrap_or(Value::Null),
                                "origin": hm.get("origin").cloned().unwrap_or(Value::Null),
                                "pathTemplate": hm.get("path_template").cloned().unwrap_or(Value::Null),
                            }));
                        }
                    }
                }
            }
            if !wire_hints.is_empty() {
                params["captureHints"] = Value::Array(wire_hints);
            }
        }
    }
    params
}

pub fn prepare_research_inputs(fn_args: &Value, target_kind: &str) -> Value {
    let operation = if target_kind == "auto" {
        "research".to_owned()
    } else {
        format!("research_{target_kind}")
    };
    let url = val_to_str(fn_args.get("url")).trim().to_owned();
    if url.is_empty() {
        return json!({"ok": false, "error": "Error: url is required."});
    }
    let raw_mode = val_to_str(fn_args.get("mode")).trim().to_ascii_lowercase();
    let mode = if raw_mode.is_empty() {
        "both".to_owned()
    } else {
        raw_mode
    };
    if !matches!(mode.as_str(), "both" | "analysis" | "content") {
        return json!({"ok": false, "error": "Error: mode must be both, analysis, or content."});
    }
    let raw_pag = val_to_str(fn_args.get("pagination"))
        .trim()
        .to_ascii_lowercase();
    let pagination = if raw_pag.is_empty() {
        "auto".to_owned()
    } else {
        raw_pag
    };
    if !matches!(pagination.as_str(), "auto" | "links" | "none") {
        return json!({"ok": false, "error": "Error: pagination must be auto, links, or none."});
    }
    json!({
        "ok": true,
        "url": url,
        "mode": mode,
        "pagination": pagination,
        "operation": operation,
    })
}

pub fn finalize_research_evidence(
    analysis: &Value,
    content_receipt: &Value,
    has_prior: bool,
    elapsed_raw: Option<&Value>,
) -> Value {
    let mut updated = analysis.clone();
    let evidence = content_receipt
        .get("evidence")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let accepted_urls: std::collections::HashSet<String> = evidence
        .iter()
        .map(|row| val_to_str(row.get("url")))
        .collect();
    if let Some(net) = updated.get_mut("network").and_then(Value::as_object_mut) {
        if let Some(cands) = net.get("candidates").and_then(Value::as_array) {
            let filtered: Vec<Value> = cands
                .iter()
                .filter(|row| accepted_urls.contains(&val_to_str(row.get("url"))))
                .cloned()
                .collect();
            net.insert("candidates".into(), Value::Array(filtered));
        }
    }
    if let Some(first_strat) = evidence.first().and_then(|e| e.get("strategy")) {
        if let Some(obj) = updated.as_object_mut() {
            obj.insert("strategy".into(), first_strat.clone());
        }
    }
    let outcome = content_observation_outcome(content_receipt, &updated, has_prior);
    let elapsed_ms = bounded_int(elapsed_raw, 0, 0, 120_000);
    json!({
        "analysis": updated,
        "outcome": outcome,
        "elapsed_ms": elapsed_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prepare_and_finalize_research() {
        let p = prepare_research_inputs(
            &json!({"url": "https://a.test", "mode": "analysis"}),
            "list",
        );
        assert_eq!(p["ok"], true);
        assert_eq!(p["operation"], "research_list");
        assert_eq!(
            prepare_research_inputs(&json!({"url": ""}), "auto")["ok"],
            false
        );
        let fin = finalize_research_evidence(
            &json!({"strategy": "rendered_dom", "network": {"candidates": [{"url": "https://a.test/api"}, {"url": "https://b.test/x"}]}}),
            &json!({"status": "ok", "content": "hi", "records": [], "evidence": [{"url": "https://a.test/api", "strategy": "captured_api"}], "coverage": {"missing_fields": [], "truncated": false}}),
            false,
            Some(&json!(500)),
        );
        assert_eq!(fin["analysis"]["strategy"], "captured_api");
        assert_eq!(
            fin["analysis"]["network"]["candidates"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(fin["outcome"], "success");
        assert_eq!(fin["elapsed_ms"], 500);
    }
}
