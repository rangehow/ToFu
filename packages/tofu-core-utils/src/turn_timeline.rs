//! Activity timeline normalization for turn projections.

#![forbid(unsafe_code)]

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::pycompat::{
    bound_text, chars_prefix, identity_int, nonnegative_int, py_isspace, py_json_dumps, py_str,
    py_strip, py_truthy, COUNT_MAX, JS_MAX_SAFE_INT,
};

const ACTIVITY_TIMELINE_VERSION: i64 = 1;
const ACTIVITY_TIMELINE_MAX_ENTRIES: usize = 128;
const ACTIVITY_TIMELINE_MAX_JSON_BYTES: usize = 96 * 1024;

fn current_max_entries() -> usize {
    ACTIVITY_TIMELINE_MAX_ENTRIES
}

const SUMMARY_MAX_CHARS: usize = 180;
const DETAIL_MAX_CHARS: usize = 400;
const IDENTIFIER_MAX_CHARS: usize = 160;
const ARG_STRING_MAX_CHARS: usize = 160;
const ARG_MAX_ITEMS: usize = 12;

const KINDS: &[&str] = &["model", "tool", "status", "error", "system"];
const STATUSES: &[&str] = &[
    "started",
    "running",
    "waiting",
    "succeeded",
    "failed",
    "skipped",
    "switched",
    "aborted",
    "superseded",
];
const SEVERITIES: &[&str] = &["info", "warning", "error"];

const STRING_LIMITS: &[(&str, usize)] = &[
    ("id", IDENTIFIER_MAX_CHARS),
    ("spanId", IDENTIFIER_MAX_CHARS),
    ("parentSpanId", IDENTIFIER_MAX_CHARS),
    ("kind", 24),
    ("status", 24),
    ("severity", 16),
    ("summary", SUMMARY_MAX_CHARS),
    ("summaryKey", IDENTIFIER_MAX_CHARS),
    ("detail", DETAIL_MAX_CHARS),
    ("detailKey", IDENTIFIER_MAX_CHARS),
    ("model", IDENTIFIER_MAX_CHARS),
    ("providerId", IDENTIFIER_MAX_CHARS),
    ("keyHint", 64),
    ("toolName", IDENTIFIER_MAX_CHARS),
    ("toolCallId", IDENTIFIER_MAX_CHARS),
    ("reasonCode", IDENTIFIER_MAX_CHARS),
    ("action", 48),
    ("fromModel", IDENTIFIER_MAX_CHARS),
    ("toModel", IDENTIFIER_MAX_CHARS),
    ("requestTag", 80),
    ("phase", 80),
    ("archiveId", IDENTIFIER_MAX_CHARS),
    ("trigger", 80),
    ("tokenCountKind", 24),
    ("timingMode", 24),
    ("routeId", IDENTIFIER_MAX_CHARS),
    ("routeMode", 24),
    ("routeDecision", 80),
    ("failureStage", 80),
    ("envelopeKind", IDENTIFIER_MAX_CHARS),
    ("taskId", 256),
    ("attemptId", 256),
    ("anchorBlockId", 320),
    ("anchorPosition", 24),
    ("taskModel", 160),
    ("summaryModel", 160),
    ("summarySelectedModel", 160),
    ("summaryProviderId", 160),
    ("requestLevel", 24),
    ("attemptScope", 24),
];

const INTEGER_FIELDS: &[&str] = &[
    "seq",
    "occurredAt",
    "startedAt",
    "endedAt",
    "roundNum",
    "llmRound",
    "anchorToolRoundNum",
    "count",
    "durationMs",
    "statusCode",
    "tokensBefore",
    "tokensAfter",
    "messagesBefore",
    "messagesAfter",
    "reductionPercent",
    "attempt",
];

fn string_limit(key: &str) -> Option<usize> {
    STRING_LIMITS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| *v)
}

fn compaction_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?ix)(?:authorization(?:\\?["'])?\s*:|bearer\s+|(?:api[_-]?(?:key|secret)|(?:access|refresh)[_-]?token|token|password|secret)(?:\\?["'])?\s*[:=]|https?://[^/\s:@]+:[^/\s@]+@)"#,
        )
        .expect("valid static regex: compaction_secret_re")
    })
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = true;
    for ch in s.chars() {
        if py_isspace(ch) {
            in_ws = true;
        } else {
            if in_ws && !out.is_empty() {
                out.push(' ');
            }
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

fn text(value: Option<&Value>, limit: usize) -> String {
    let Some(v) = value else {
        return String::new();
    };
    if v.is_null() {
        return String::new();
    }
    let rendered = match v {
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            let mut found = None;
            for key in ["message", "detail", "content", "error", "reason"] {
                if let Some(Value::String(cand)) = map.get(key) {
                    if !py_strip(cand).is_empty() {
                        found = Some(cand.clone());
                        break;
                    }
                }
            }
            found.unwrap_or_else(|| py_json_dumps(v, false, false, true))
        }
        Value::Array(_) => py_json_dumps(v, false, false, true),
        other => py_str(other),
    };
    chars_prefix(&collapse_ws(&rendered), limit)
}

fn safe_arg(value: &Value) -> Value {
    match value {
        Value::Null | Value::Bool(_) => value.clone(),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() || n.as_f64().is_some_and(f64::is_finite) {
                value.clone()
            } else {
                Value::String(py_str(value))
            }
        }
        Value::String(s) => Value::String(chars_prefix(
            &bound_text(s, ARG_STRING_MAX_CHARS),
            ARG_STRING_MAX_CHARS,
        )),
        Value::Array(arr) => Value::Array(
            arr.iter()
                .take(8)
                .filter(|item| {
                    matches!(
                        item,
                        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
                    )
                })
                .map(safe_arg)
                .collect(),
        ),
        other => {
            let t = text(Some(other), ARG_STRING_MAX_CHARS);
            Value::String(chars_prefix(
                &bound_text(&t, ARG_STRING_MAX_CHARS),
                ARG_STRING_MAX_CHARS,
            ))
        }
    }
}

fn safe_args(value: Option<&Value>) -> Map<String, Value> {
    let Some(Value::Object(map)) = value else {
        return Map::new();
    };
    let mut out = Map::new();
    for (k, v) in map.iter().take(ARG_MAX_ITEMS) {
        out.insert(chars_prefix(k, 80), safe_arg(v));
    }
    out
}

fn compaction_fact_text(value: Option<&Value>, limit: usize) -> String {
    let Some(Value::String(s)) = value else {
        return String::new();
    };
    if compaction_secret_re().is_match(s) {
        return "<redacted>".to_owned();
    }
    text(Some(&Value::String(s.clone())), limit)
}

fn summary_calls(value: Option<&Value>) -> Vec<Value> {
    let Some(Value::Array(arr)) = value else {
        return Vec::new();
    };
    const ALLOWED: &[&str] = &[
        "model",
        "providerId",
        "status",
        "costUsd",
        "known",
        "reason",
        "costBasis",
        "pricingSource",
        "pricingSnapshot",
        "source",
        "currency",
        "provider",
        "selectedPromptTokens",
        "tierId",
        "maxPromptTokens",
        "usdToCny",
        "rates",
        "input",
        "output",
        "cacheReadMul",
        "cacheWriteMul",
        "cacheWrite1hMul",
        "cacheWrite1hTokens",
    ];
    fn clean(row: &Map<String, Value>, depth: usize) -> Map<String, Value> {
        let mut out = Map::new();
        for (k, v) in row {
            if !ALLOWED.contains(&k.as_str()) {
                continue;
            }
            if matches!(k.as_str(), "model" | "providerId" | "provider") && !v.is_string() {
                continue;
            }
            if let Value::Object(sub) = v {
                if matches!(k.as_str(), "pricingSnapshot" | "rates") && depth < 2 {
                    out.insert(k.clone(), Value::Object(clean(sub, depth + 1)));
                }
            } else if v.is_string() {
                out.insert(k.clone(), Value::String(compaction_fact_text(Some(v), 160)));
            } else if v.is_null() || v.is_boolean() {
                out.insert(k.clone(), v.clone());
            } else if let Value::Number(n) = v {
                if let Some(f) = n.as_f64() {
                    if f.is_finite() && f.abs() <= JS_MAX_SAFE_INT as f64 {
                        out.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        out
    }
    arr.iter()
        .take(16)
        .filter_map(Value::as_object)
        .map(|row| Value::Object(clean(row, 0)))
        .collect()
}

fn normalize_entry(raw: &Value) -> Option<Map<String, Value>> {
    let map = raw.as_object()?;
    for key in ["taskId", "attemptId", "anchorBlockId"] {
        if let Some(v) = map.get(key) {
            if !v.is_null() {
                let s = v.as_str()?;
                let limit = string_limit(key).unwrap_or(256);
                if py_strip(s).is_empty() || s.chars().count() > limit {
                    return None;
                }
            }
        }
    }
    if let Some(v) = map.get("anchorToolRoundNum") {
        if !v.is_null() && identity_int(v).is_none() {
            return None;
        }
    }
    if let Some(pos) = map.get("anchorPosition") {
        if !pos.is_null() {
            let s = pos.as_str()?;
            if !matches!(s, "before" | "after" | "producer-start") {
                return None;
            }
        }
    }

    let mut entry = Map::new();
    for (key, value) in map {
        if value.is_null() {
            continue;
        }
        if let Some(limit) = string_limit(key) {
            if key == "archiveId"
                && tofu_contracts::compaction_archive::is_synthetic_archive_id(&text(
                    Some(value),
                    limit,
                ))
            {
                continue;
            }
            let rendered = if matches!(key.as_str(), "taskId" | "attemptId" | "anchorBlockId") {
                value.as_str().unwrap_or("").to_owned()
            } else if matches!(
                key.as_str(),
                "taskModel" | "summaryModel" | "summarySelectedModel" | "summaryProviderId"
            ) {
                compaction_fact_text(Some(value), limit)
            } else {
                text(Some(value), limit)
            };
            if !rendered.is_empty() {
                entry.insert(key.clone(), Value::String(rendered));
            }
        } else if INTEGER_FIELDS.contains(&key.as_str()) {
            let parsed = if matches!(key.as_str(), "llmRound" | "anchorToolRoundNum") {
                identity_int(value)
            } else {
                let max_val = if key == "reductionPercent" {
                    100
                } else {
                    JS_MAX_SAFE_INT
                };
                nonnegative_int(value, max_val)
            };
            if let Some(n) = parsed {
                entry.insert(key.clone(), Value::from(n));
            }
        } else if key == "summaryCalls" {
            let calls = summary_calls(Some(value));
            if !calls.is_empty() {
                entry.insert(key.clone(), Value::Array(calls));
            }
        } else if matches!(key.as_str(), "summaryArgs" | "detailArgs") {
            let args = safe_args(Some(value));
            if !args.is_empty() {
                entry.insert(key.clone(), Value::Object(args));
            }
        }
    }

    if !entry.get("id").is_some_and(py_truthy) || !entry.get("spanId").is_some_and(py_truthy) {
        return None;
    }
    if !entry
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|s| KINDS.contains(&s))
    {
        return None;
    }
    if !entry
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| STATUSES.contains(&s))
    {
        return None;
    }
    if !entry
        .get("severity")
        .and_then(Value::as_str)
        .is_some_and(|s| SEVERITIES.contains(&s))
    {
        return None;
    }
    if !entry.contains_key("occurredAt") {
        return None;
    }
    let count = entry
        .get("count")
        .and_then(Value::as_i64)
        .unwrap_or(1)
        .clamp(1, COUNT_MAX);
    entry.insert("count".into(), Value::from(count));
    Some(entry)
}

fn eviction_rank(entry: &Map<String, Value>) -> u8 {
    let reason = entry
        .get("reasonCode")
        .and_then(Value::as_str)
        .unwrap_or("");
    if matches!(reason, "context_compaction" | "compacting") {
        return 4;
    }
    let severity = entry.get("severity").and_then(Value::as_str).unwrap_or("");
    let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
    if severity == "error" || matches!(status, "failed" | "switched") {
        return 3;
    }
    if severity != "info" {
        return 2;
    }
    let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
    if matches!(kind, "status" | "model") {
        0
    } else {
        1
    }
}

fn eviction_index(entries: &[Map<String, Value>]) -> usize {
    let mut best_idx = 0usize;
    let mut best_rank: Option<u8> = None;
    for (idx, entry) in entries.iter().enumerate() {
        let rank = eviction_rank(entry);
        if rank == 0 {
            return idx;
        }
        if best_rank.is_none_or(|best| rank < best) {
            best_idx = idx;
            best_rank = Some(rank);
        }
    }
    best_idx
}

fn trim_entries(entries: &mut Vec<Map<String, Value>>, mut dropped_count: i64) -> i64 {
    let max_entries = current_max_entries();
    while entries.len() > max_entries {
        let idx = eviction_index(entries);
        entries.remove(idx);
        dropped_count = (dropped_count + 1).min(COUNT_MAX);
    }
    if entries.is_empty() {
        return dropped_count;
    }
    let mut doc = Map::new();
    doc.insert("blockId".into(), Value::String("activity-timeline".into()));
    doc.insert("version".into(), Value::from(ACTIVITY_TIMELINE_VERSION));
    doc.insert(
        "entries".into(),
        Value::Array(entries.iter().cloned().map(Value::Object).collect()),
    );
    if dropped_count > 0 {
        doc.insert("droppedCount".into(), Value::from(dropped_count));
    }
    let mut size = py_json_dumps(&Value::Object(doc), false, false, true).len();
    while !entries.is_empty() && size > ACTIVITY_TIMELINE_MAX_JSON_BYTES {
        let removable = eviction_index(entries);
        let row_bytes = py_json_dumps(
            &Value::Object(entries[removable].clone()),
            false,
            false,
            true,
        )
        .len();
        entries.remove(removable);
        let previous_dropped = dropped_count;
        dropped_count = (dropped_count + 1).min(COUNT_MAX);
        size = size.saturating_sub(row_bytes + 1);
        if previous_dropped > 0 {
            let delta = dropped_count.to_string().len() as isize
                - previous_dropped.to_string().len() as isize;
            if delta > 0 {
                size += delta as usize;
            }
        } else if dropped_count > 0 {
            size += ",\"droppedCount\":".len() + dropped_count.to_string().len();
        }
    }
    dropped_count
}

pub(crate) fn normalize_activity_timeline(raw: &Value) -> Option<Value> {
    let map = raw.as_object()?;
    let mut entries: Vec<Map<String, Value>> = match map.get("entries") {
        Some(Value::Array(arr)) => arr.iter().filter_map(normalize_entry).collect(),
        _ => Vec::new(),
    };
    if entries.is_empty() {
        return None;
    }
    let mut dropped_count = map
        .get("droppedCount")
        .and_then(|v| nonnegative_int(v, COUNT_MAX))
        .unwrap_or(0);
    dropped_count = trim_entries(&mut entries, dropped_count);
    let mut out = Map::new();
    out.insert("blockId".into(), Value::String("activity-timeline".into()));
    out.insert("version".into(), Value::from(ACTIVITY_TIMELINE_VERSION));
    out.insert(
        "entries".into(),
        Value::Array(entries.into_iter().map(Value::Object).collect()),
    );
    if dropped_count > 0 {
        out.insert("droppedCount".into(), Value::from(dropped_count));
    }
    Some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn valid_entry(id: &str, kind: &str, status: &str, severity: &str) -> Value {
        json!({
            "id": id,
            "spanId": format!("span-{id}"),
            "kind": kind,
            "status": status,
            "severity": severity,
            "occurredAt": 1_700_000_000_000_i64,
            "summary": format!("  event   {id}\n\tline  "),
        })
    }

    #[test]
    fn normalizes_entries_redacts_secrets_and_filters_summary_calls_and_args() {
        let mut entry = valid_entry("e1", "system", "succeeded", "info");
        let obj = entry.as_object_mut().unwrap();
        obj.insert("taskId".into(), json!("task-1"));
        obj.insert("attemptId".into(), json!("att-1"));
        obj.insert("anchorBlockId".into(), json!("tool:call-1"));
        obj.insert("anchorPosition".into(), json!("before"));
        obj.insert("anchorToolRoundNum".into(), json!("3"));
        obj.insert("llmRound".into(), json!(2));
        obj.insert("reductionPercent".into(), json!(150)); // clamped to 100
        obj.insert("count".into(), json!(0)); // clamped to 1
        obj.insert("archiveId".into(), json!("summary-failed:abc")); // failure bridge dropped
        obj.insert(
            "summaryModel".into(),
            json!("Authorization: Bearer sk-secret-123"),
        );
        obj.insert(
            "taskModel".into(),
            json!("https://alice:hunter2@proxy.internal/v1"),
        );
        obj.insert("summaryProviderId".into(), json!("openai"));
        obj.insert(
            "detail".into(),
            json!({"message": "  first\n  second  ", "ignored": "x"}),
        );
        obj.insert(
            "summaryArgs".into(),
            json!({
                "ok": true,
                "n": 42,
                "arr": [1, "a", {"nested": "dropped"}, null],
                "obj": {"reason": "timeout"},
                "long": "x".repeat(300),
            }),
        );
        obj.insert(
            "summaryCalls".into(),
            json!([
                {
                    "model": "gpt-4o",
                    "providerId": "openai",
                    "secretField": "must-not-appear",
                    "reason": "api_key=sk-1234",
                    "costUsd": 0.012,
                    "pricingSnapshot": {
                        "source": "model_table",
                        "rates": {"input": 2.5, "output": 10.0, "deep": {"ignored": 1}},
                        "evil": "dropped"
                    }
                },
                {"model": 123, "known": true}
            ]),
        );

        let doc = normalize_activity_timeline(&json!({
            "entries": [entry],
            "droppedCount": 2,
        }))
        .expect("normalized timeline");
        assert_eq!(doc["blockId"], "activity-timeline");
        assert_eq!(doc["version"], 1);
        assert_eq!(doc["droppedCount"], 2);

        let entries = doc["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        let e = &entries[0];
        assert_eq!(e["summary"], "event e1 line");
        assert_eq!(e["detail"], "first second");
        assert_eq!(e["reductionPercent"], 100);
        assert_eq!(e["count"], 1);
        assert_eq!(e["anchorToolRoundNum"], 3);
        assert_eq!(e["llmRound"], 2);
        assert!(e.get("archiveId").is_none());
        assert_eq!(e["summaryModel"], "<redacted>");
        assert_eq!(e["taskModel"], "<redacted>");
        assert_eq!(e["summaryProviderId"], "openai");

        // summaryArgs strips object items from arrays and caps string length
        assert_eq!(e["summaryArgs"]["arr"], json!([1, "a", null]));
        assert_eq!(e["summaryArgs"]["obj"], json!("timeout"));
        assert_eq!(
            e["summaryArgs"]["long"].as_str().unwrap().chars().count(),
            ARG_STRING_MAX_CHARS
        );

        // summaryCalls whitelists fields, redacts secrets, drops non-string model
        let calls = e["summaryCalls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].get("secretField").is_none());
        assert_eq!(calls[0]["reason"], "<redacted>");
        assert_eq!(calls[0]["pricingSnapshot"]["rates"]["input"], 2.5);
        assert!(calls[0]["pricingSnapshot"].get("evil").is_none());
        assert!(calls[0]["pricingSnapshot"]["rates"].get("deep").is_none());
        assert!(calls[1].get("model").is_none());
        assert_eq!(calls[1]["known"], true);
    }

    #[test]
    fn rejects_malformed_entries_and_returns_none_when_empty() {
        assert_eq!(normalize_activity_timeline(&json!("not-an-object")), None);
        assert_eq!(normalize_activity_timeline(&json!({"entries": []})), None);

        let bad_cases = vec![
            json!("not-obj"),
            json!({"id": "e1", "spanId": "s1", "kind": "unknown", "status": "started", "severity": "info", "occurredAt": 1}),
            json!({"id": "e1", "spanId": "s1", "kind": "tool", "status": "bogus", "severity": "info", "occurredAt": 1}),
            json!({"id": "e1", "spanId": "s1", "kind": "tool", "status": "started", "severity": "fatal", "occurredAt": 1}),
            json!({"id": "e1", "spanId": "s1", "kind": "tool", "status": "started", "severity": "info"}), // missing occurredAt
            json!({"id": "", "spanId": "s1", "kind": "tool", "status": "started", "severity": "info", "occurredAt": 1}),
            json!({"id": "e1", "spanId": "s1", "kind": "tool", "status": "started", "severity": "info", "occurredAt": 1, "taskId": "   "}),
            json!({"id": "e1", "spanId": "s1", "kind": "tool", "status": "started", "severity": "info", "occurredAt": 1, "anchorPosition": "middle"}),
            json!({"id": "e1", "spanId": "s1", "kind": "tool", "status": "started", "severity": "info", "occurredAt": 1, "anchorToolRoundNum": "not-int"}),
        ];
        assert_eq!(
            normalize_activity_timeline(&json!({"entries": bad_cases})),
            None
        );
    }

    #[test]
    fn eviction_preserves_compaction_and_error_entries_over_routine_status_events() {
        let mut entries = Vec::new();
        // Add 120 routine status/info entries (rank 0)
        for i in 0..120 {
            entries.push(valid_entry(
                &format!("status-{i}"),
                "status",
                "running",
                "info",
            ));
        }
        // Add 10 high-value entries: compaction (rank 4) and errors/switches (rank 3)
        for i in 0..5 {
            let mut comp = valid_entry(&format!("comp-{i}"), "system", "succeeded", "info");
            comp["reasonCode"] = json!("context_compaction");
            entries.push(comp);
        }
        for i in 0..5 {
            entries.push(valid_entry(&format!("err-{i}"), "model", "failed", "error"));
        }
        // Total = 130 > ACTIVITY_TIMELINE_MAX_ENTRIES (128), so 2 rank-0 status entries evicted.
        let doc = normalize_activity_timeline(&json!({"entries": entries})).expect("trimmed");
        let kept = doc["entries"].as_array().unwrap();
        assert_eq!(kept.len(), ACTIVITY_TIMELINE_MAX_ENTRIES);
        assert_eq!(doc["droppedCount"], 2);
        let kept_ids: Vec<&str> = kept.iter().filter_map(|e| e["id"].as_str()).collect();
        for i in 0..5 {
            assert!(kept_ids.contains(&format!("comp-{i}").as_str()));
            assert!(kept_ids.contains(&format!("err-{i}").as_str()));
        }
        assert!(!kept_ids.contains(&"status-0"));
        assert!(!kept_ids.contains(&"status-1"));
        assert!(kept_ids.contains(&"status-2"));
    }

    #[test]
    fn byte_budget_eviction_trims_oversized_timeline_and_tracks_dropped_count() {
        // 120 entries each ~1KB exceeds 96 KiB JSON ceiling and triggers byte-budget eviction.
        let mut entries = Vec::new();
        let big_detail = "d".repeat(380);
        let big_summary = "s".repeat(170);
        for i in 0..120 {
            let mut e = valid_entry(
                &format!("big-{i}"),
                if i < 5 { "system" } else { "tool" },
                "succeeded",
                if i < 5 { "warning" } else { "info" },
            );
            e["summary"] = json!(big_summary);
            e["detail"] = json!(big_detail);
            let mut args = Map::new();
            for k in 0..10 {
                args.insert(format!("arg_{k}"), json!("a".repeat(120)));
            }
            e["detailArgs"] = Value::Object(args);
            entries.push(e);
        }
        let doc = normalize_activity_timeline(&json!({"entries": entries})).expect("byte trimmed");
        let encoded = py_json_dumps(&doc, false, false, true);
        assert!(
            encoded.len() <= ACTIVITY_TIMELINE_MAX_JSON_BYTES + 256,
            "encoded len={} should fit near budget",
            encoded.len()
        );
        let dropped = doc["droppedCount"].as_i64().unwrap();
        assert!(dropped > 0);
        assert_eq!(
            doc["entries"].as_array().unwrap().len() as i64 + dropped,
            120
        );
        // Higher-rank warning entries must survive before info tool entries.
        let kept_ids: Vec<&str> = doc["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["id"].as_str())
            .collect();
        for i in 0..5 {
            assert!(kept_ids.contains(&format!("big-{i}").as_str()));
        }
    }

    #[test]
    fn ledger_synthetic_archive_ids_are_stripped_from_activity_entries() {
        for archive_id in [
            "ledger-synthetic:conv:sync:attempt:1",
            "ledger-synthetic:conv:overflow:2:attempt",
            "ledger-sync:conv:attempt:1",
            "ledger-overflow:conv:2:attempt",
            "  ledger-synthetic:conv:sync:attempt:1  ",
        ] {
            let mut entry = valid_entry("compact", "status", "succeeded", "info");
            entry["reasonCode"] = json!("context_compaction");
            entry["archiveId"] = json!(archive_id);
            let doc = normalize_activity_timeline(&json!({"entries": [entry]}))
                .expect("activity timeline remains present");
            let row = &doc["entries"][0];
            assert!(
                row.get("archiveId").is_none(),
                "synthetic ledger archive {archive_id:?} must be stripped: {row}"
            );
        }
        let mut real = valid_entry("compact", "status", "succeeded", "info");
        real["reasonCode"] = json!("context_compaction");
        real["archiveId"] = json!("arch-real");
        let doc = normalize_activity_timeline(&json!({"entries": [real]}))
            .expect("real archive timeline remains present");
        assert_eq!(doc["entries"][0]["archiveId"], json!("arch-real"));
    }
}
