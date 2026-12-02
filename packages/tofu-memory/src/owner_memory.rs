//! Read-only owner-memory lookup: record shaping, supersession chains,
//! Turn provenance matching, and model-facing redacted formatting.
//!
//! Pure-Rust owner replacing `lib/memory/owner_memory.py` logic.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde_json::{json, Map, Value};

use crate::contracts::{context_item_source_class, memory_trust_class};
use crate::frontmatter::value_to_py_str;
use crate::redact::redact_secret_shapes;
use crate::score::score_texts_for_query_tokens;
use crate::tokenize::tokenize;

pub const TRUST_LEGEND: &str =
    "Trust: owner-stated = the owner said it; verified = the owner confirmed or edited it, or \
an audit tied it to an owner Turn; inferred = an agent report or unrecorded source, a \
hypothesis to check before relying on it; disproved = no longer believed, kept to say why.";

fn round4(score: f64) -> f64 {
    (score * 10_000.0).round_ties_even() / 10_000.0
}

fn trust_for(status: &str, source_class: &str, provenance: &Map<String, Value>) -> &'static str {
    let edited = provenance
        .get("edited_source_class")
        .and_then(Value::as_str);
    let verified = provenance.get("verified_by").and_then(Value::as_str);
    memory_trust_class(Some(status), Some(source_class), edited, verified)
}

pub fn context_record(item: &Map<String, Value>, score: f64) -> Map<String, Value> {
    let provenance = item
        .get("provenance")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let status = item
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("active")
        .to_string();
    let source_class = context_item_source_class(item);
    let trust = trust_for(&status, &source_class, &provenance);
    let item_type = item
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut rec = Map::new();
    rec.insert("kind".into(), json!("context"));
    rec.insert(
        "id".into(),
        item.get("id").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert("type".into(), Value::String(item_type.clone()));
    rec.insert("status".into(), Value::String(status));
    rec.insert(
        "status_reason".into(),
        item.get("status_reason")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "superseded_by".into(),
        Value::Object(
            item.get("superseded_by")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    rec.insert("source_class".into(), Value::String(source_class));
    rec.insert("trust".into(), Value::String(trust.to_string()));
    rec.insert("provenance".into(), Value::Object(provenance));
    rec.insert(
        "created_at".into(),
        item.get("created_at").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "updated_at".into(),
        item.get("updated_at").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert("score".into(), json!(round4(score)));
    if item_type == "work_rule" {
        rec.insert(
            "condition".into(),
            item.get("condition").cloned().unwrap_or_else(|| json!("")),
        );
        rec.insert(
            "action".into(),
            item.get("action").cloned().unwrap_or_else(|| json!("")),
        );
    } else {
        rec.insert(
            "text".into(),
            item.get("text").cloned().unwrap_or_else(|| json!("")),
        );
    }
    rec
}

pub fn lesson_record(
    memory: &Map<String, Value>,
    score: f64,
    include_body: bool,
) -> Map<String, Value> {
    let provenance = memory
        .get("provenance")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let status = memory
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("active")
        .to_string();
    let source_class = provenance
        .get("source_class")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unrecorded")
        .to_string();
    let trust = trust_for(&status, &source_class, &provenance);
    let supersedes = provenance
        .get("supersedes")
        .filter(|v| !v.is_null())
        .map(value_to_py_str)
        .unwrap_or_default();

    let mut rec_rows: Vec<(String, String)> = memory
        .get("recurrences")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), value_to_py_str(v)))
                .collect()
        })
        .unwrap_or_default();
    rec_rows.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    let recurrences: Vec<Value> = rec_rows
        .into_iter()
        .map(|(turn, at)| json!({"turn": turn, "at": at}))
        .collect();

    let sensitive = match memory.get("sensitive") {
        Some(Value::Bool(b)) => *b,
        _ => false,
    };

    let mut rec = Map::new();
    rec.insert("kind".into(), json!("lesson"));
    rec.insert(
        "id".into(),
        memory.get("id").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "name".into(),
        memory.get("name").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "description".into(),
        memory
            .get("description")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "scope".into(),
        memory.get("scope").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "tags".into(),
        Value::Array(
            memory
                .get("tags")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    rec.insert("status".into(), Value::String(status));
    rec.insert(
        "status_reason".into(),
        memory
            .get("status_reason")
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "superseded_by".into(),
        Value::Object(
            memory
                .get("superseded_by")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    rec.insert("source_class".into(), Value::String(source_class));
    rec.insert("trust".into(), Value::String(trust.to_string()));
    rec.insert("sensitive".into(), Value::Bool(sensitive));
    rec.insert("provenance".into(), Value::Object(provenance));
    rec.insert("supersedes".into(), Value::String(supersedes));
    rec.insert("recurrences".into(), Value::Array(recurrences));
    rec.insert(
        "created".into(),
        memory.get("created").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert(
        "updated".into(),
        memory.get("updated").cloned().unwrap_or_else(|| json!("")),
    );
    rec.insert("score".into(), json!(round4(score)));
    if include_body {
        rec.insert(
            "body".into(),
            memory.get("body").cloned().unwrap_or_else(|| json!("")),
        );
    }
    rec
}

pub fn context_text(item: &Map<String, Value>) -> String {
    if item.get("type").and_then(Value::as_str) == Some("work_rule") {
        let cond = item.get("condition").and_then(Value::as_str).unwrap_or("");
        let act = item.get("action").and_then(Value::as_str).unwrap_or("");
        format!("{cond} {act}")
    } else {
        item.get("text")
            .filter(|v| !v.is_null())
            .map(value_to_py_str)
            .unwrap_or_default()
    }
}

pub fn event_text(item: &Map<String, Value>) -> String {
    if item.get("type").and_then(Value::as_str) == Some("work_rule") {
        let cond = item.get("condition").and_then(Value::as_str).unwrap_or("");
        let act = item.get("action").and_then(Value::as_str).unwrap_or("");
        format!("When {cond} → {act}")
    } else {
        item.get("text")
            .filter(|v| !v.is_null())
            .map(value_to_py_str)
            .unwrap_or_default()
    }
}

pub fn record_summary(record: &Map<String, Value>) -> String {
    if record.get("kind").and_then(Value::as_str) == Some("lesson") {
        return record
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
    }
    if record.contains_key("condition") {
        let cond = record
            .get("condition")
            .and_then(Value::as_str)
            .unwrap_or("");
        let act = record.get("action").and_then(Value::as_str).unwrap_or("");
        return format!("When {cond} → {act}");
    }
    record
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Rank and group all active/inactive My Context items for owner-memory search.
pub fn rank_owner_context(
    query: &str,
    document: Option<&Map<String, Value>>,
    identity: bool,
    context_reason: &str,
) -> Value {
    let default_reason = if context_reason.is_empty() {
        "profile_scope_missing"
    } else {
        context_reason
    };
    let Some(doc) = document else {
        return json!({
            "available": false,
            "reason": default_reason,
            "items": [],
            "inactive_items": [],
            "withheld_identity": 0,
        });
    };

    let mut entries: Vec<Map<String, Value>> = Vec::new();
    for key in ["items", "inactive_items"] {
        if let Some(Value::Array(arr)) = doc.get(key) {
            for item in arr {
                if let Some(obj) = item.as_object() {
                    entries.push(obj.clone());
                }
            }
        }
    }
    let mut withheld_identity = 0usize;
    if !identity {
        withheld_identity = entries
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("identity"))
            .count();
        entries.retain(|i| i.get("type").and_then(Value::as_str) != Some("identity"));
    }

    let mut scores = vec![0.0_f64; entries.len()];
    if !query.trim().is_empty() {
        let q_tokens = tokenize(query);
        if !q_tokens.is_empty() {
            let texts: Vec<String> = entries.iter().map(context_text).collect();
            for (idx, sc) in score_texts_for_query_tokens(&q_tokens, texts.into_iter(), 1.5, 0.75) {
                scores[idx] = sc;
            }
        }
    }

    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then_with(|| a.cmp(&b)));

    let mut active_items = Vec::new();
    let mut inactive_items = Vec::new();
    for idx in order {
        let rec = context_record(&entries[idx], scores[idx]);
        let is_active = rec.get("status").and_then(Value::as_str) == Some("active");
        if is_active {
            active_items.push(Value::Object(rec));
        } else {
            inactive_items.push(Value::Object(rec));
        }
    }
    json!({
        "available": true,
        "reason": "",
        "items": active_items,
        "inactive_items": inactive_items,
        "withheld_identity": withheld_identity,
    })
}

pub fn parse_epoch(value: Option<&Value>) -> Option<f64> {
    let val = value?;
    if val.is_boolean() || val.is_null() {
        return None;
    }
    if let Some(num) = val.as_f64() {
        if num > 0.0 {
            return Some(if num > 1e11 { num / 1000.0 } else { num });
        }
        return None;
    }
    if let Some(s) = val.as_str() {
        if s.is_empty() {
            return None;
        }
        let normalized = if let Some(stripped) = s.strip_suffix('Z') {
            format!("{stripped}+00:00")
        } else {
            s.to_string()
        };
        if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
            return Some(dt.timestamp() as f64 + dt.timestamp_subsec_nanos() as f64 / 1e9);
        }
        for fmt in [
            "%Y-%m-%dT%H:%M:%S%.f",
            "%Y-%m-%dT%H:%M:%S",
            "%Y-%m-%d %H:%M:%S%.f",
            "%Y-%m-%d %H:%M:%S",
        ] {
            if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
                let dt = ndt.and_utc();
                return Some(dt.timestamp() as f64 + dt.timestamp_subsec_nanos() as f64 / 1e9);
            }
        }
        if let Ok(nd) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
                return Some(ndt.and_utc().timestamp() as f64);
            }
        }
    }
    None
}

fn format_epoch_iso(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    DateTime::<Utc>::from_timestamp(secs, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

pub fn turns_using(
    record: &Map<String, Value>,
    turns: &[Map<String, Value>],
    limit: usize,
    legacy_text: &str,
) -> Value {
    let item_id = record.get("id").and_then(Value::as_str).unwrap_or("");
    let created = parse_epoch(
        record
            .get("created_at")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .or_else(|| record.get("created")),
    );
    let field = if record.get("kind").and_then(Value::as_str) == Some("context") {
        "preferencesApplied"
    } else {
        "memoryPrefetch"
    };
    let mut found = Vec::new();
    let mut complete = true;

    for turn in turns {
        let at = parse_epoch(turn.get("createdAt"));
        if let (Some(c), Some(a)) = (created, at) {
            if a < c {
                continue;
            }
        }
        let Some(projection) = turn.get("projection").and_then(Value::as_object) else {
            continue;
        };
        let Some(value) = projection.get(field).and_then(Value::as_object) else {
            continue;
        };
        let hit = if field == "preferencesApplied" {
            if let Some(ids) = value.get("ids").and_then(Value::as_array) {
                ids.iter().any(|x| x.as_str() == Some(item_id))
            } else {
                !legacy_text.is_empty()
                    && value
                        .get("items")
                        .and_then(Value::as_array)
                        .is_some_and(|items| items.iter().any(|x| x.as_str() == Some(legacy_text)))
            }
        } else {
            value
                .get("memories")
                .and_then(Value::as_array)
                .is_some_and(|rows| {
                    rows.iter().any(|row| {
                        let Some(obj) = row.as_object() else {
                            return false;
                        };
                        let row_id = obj.get("id").and_then(Value::as_str).unwrap_or("");
                        if !row_id.is_empty() {
                            row_id == item_id
                        } else {
                            !legacy_text.is_empty()
                                && obj.get("name").and_then(Value::as_str) == Some(legacy_text)
                        }
                    })
                })
        };
        if hit {
            if found.len() >= limit {
                complete = false;
                break;
            }
            found.push(json!({
                "conversation_id": turn.get("conversationId").cloned().unwrap_or_else(|| json!("")),
                "turn_id": turn.get("turnId").cloned().unwrap_or_else(|| json!("")),
                "at": at.map(format_epoch_iso).unwrap_or_default(),
                "field": field,
            }));
        }
    }
    json!({"turns": found, "complete": complete})
}

/// Build supersession chain and backward `supersedes` list from pre-resolved records.
pub fn build_explanation_chains(
    record: &Map<String, Value>,
    resolved_by_id: &HashMap<String, Map<String, Value>>,
    inactive_context_items: &[Map<String, Value>],
    identity: bool,
) -> (Vec<Value>, Vec<Value>) {
    let item_id = record.get("id").and_then(Value::as_str).unwrap_or("");
    let mut chain = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(item_id.to_string());

    let mut current: Option<&Map<String, Value>> = Some(record);
    while let Some(curr) = current {
        let Some(pointer) = curr
            .get("superseded_by")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
        else {
            break;
        };
        let mut successor: Option<&Map<String, Value>> = None;
        if let Some(target_id) = pointer
            .get("item_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if seen.insert(target_id.to_string()) {
                successor = resolved_by_id.get(target_id);
            }
        }
        let visible = successor.is_some_and(|s| s.get("withheld") != Some(&Value::Bool(true)));
        let succ_json = if visible {
            let s = successor.expect("visible");
            json!({
                "kind": s.get("kind").cloned().unwrap_or(Value::Null),
                "id": s.get("id").cloned().unwrap_or(Value::Null),
                "status": s.get("status").cloned().unwrap_or(Value::Null),
                "trust": s.get("trust").cloned().unwrap_or(Value::Null),
                "summary": record_summary(s),
            })
        } else {
            Value::Null
        };
        chain.push(json!({
            "from": curr.get("id").cloned().unwrap_or_else(|| json!("")),
            "status": curr.get("status").cloned().unwrap_or_else(|| json!("")),
            "status_reason": curr.get("status_reason").cloned().unwrap_or_else(|| json!("")),
            "pointer": Value::Object(pointer.clone()),
            "successor": succ_json,
        }));
        current = if visible { successor } else { None };
    }

    let mut supersedes = Vec::new();
    for item in inactive_context_items {
        let sup_id = item
            .get("superseded_by")
            .and_then(Value::as_object)
            .and_then(|m| m.get("item_id"))
            .and_then(Value::as_str);
        if sup_id == Some(item_id)
            && (identity || item.get("type").and_then(Value::as_str) != Some("identity"))
        {
            let rec = context_record(item, 0.0);
            supersedes.push(json!({
                "kind": "context",
                "id": item.get("id").cloned().unwrap_or_else(|| json!("")),
                "status": item.get("status").cloned().unwrap_or_else(|| json!("")),
                "status_reason": item.get("status_reason").cloned().unwrap_or_else(|| json!("")),
                "summary": record_summary(&rec),
            }));
        }
    }

    if record.get("kind").and_then(Value::as_str) == Some("lesson") {
        let mut pred = record
            .get("supersedes")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut seen_back: HashSet<String> = HashSet::new();
        seen_back.insert(item_id.to_string());
        while !pred.is_empty() && seen_back.insert(pred.clone()) {
            let Some(earlier) = resolved_by_id.get(&pred) else {
                break;
            };
            if earlier.get("withheld") == Some(&Value::Bool(true)) {
                break;
            }
            supersedes.push(json!({
                "kind": "lesson",
                "id": earlier.get("id").cloned().unwrap_or_else(|| json!("")),
                "status": earlier.get("status").cloned().unwrap_or_else(|| json!("")),
                "status_reason": earlier.get("status_reason").cloned().unwrap_or_else(|| json!("")),
                "summary": record_summary(earlier),
            }));
            pred = earlier
                .get("supersedes")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
    }

    (chain, supersedes)
}

// ── Model-facing rendering ────────────────────────────────────────────

fn pointer_text(pointer: &Map<String, Value>) -> String {
    if let Some(id) = pointer
        .get("item_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return format!("item {id}");
    }
    if let Some(turn_id) = pointer
        .get("turn_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let conv = pointer
            .get("conversation_id")
            .and_then(Value::as_str)
            .unwrap_or("?");
        let at = pointer.get("at").and_then(Value::as_str).unwrap_or("");
        return format!("owner Turn {turn_id} of {conv} ({at})");
    }
    if let Some(ev) = pointer
        .get("evidence")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return format!("evidence: {ev}");
    }
    "unrecorded".to_string()
}

fn origin_text(record: &Map<String, Value>) -> String {
    let prov = record.get("provenance").and_then(Value::as_object);
    let source = record
        .get("source_class")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unrecorded");
    let mut parts = vec![source.to_string()];
    let at = prov
        .and_then(|p| p.get("at"))
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .or_else(|| {
            record
                .get("created_at")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        })
        .or_else(|| {
            record
                .get("created")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        })
        .map(value_to_py_str)
        .unwrap_or_default();
    if !at.is_empty() {
        parts.push(at.chars().take(10).collect());
    }
    if let Some(turn_id) = prov
        .and_then(|p| p.get("turn_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let conv = prov
            .and_then(|p| p.get("conversation_id"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        parts.push(format!("Turn {turn_id} of {conv}"));
    }
    if let Some(edited) = prov
        .and_then(|p| p.get("edited_source_class"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let edited_at = prov
            .and_then(|p| p.get("edited_at"))
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
            .map(value_to_py_str)
            .unwrap_or_default();
        if edited_at.is_empty() {
            parts.push(format!("last edited by {edited}"));
        } else {
            let d: String = edited_at.chars().take(10).collect();
            parts.push(format!("last edited by {edited} {d}"));
        }
    }
    parts.join(", ")
}

fn status_text(record: &Map<String, Value>) -> String {
    let status = record.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "active" {
        return "active".to_string();
    }
    let reason = record
        .get("status_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|r| format!(" ({r})"))
        .unwrap_or_default();
    let pointer = record
        .get("superseded_by")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
        .map(|p| format!("; superseded by {}", pointer_text(p)))
        .unwrap_or_default();
    format!("{status}{reason}{pointer}")
}

fn context_line(record: &Map<String, Value>) -> String {
    let id = record.get("id").and_then(Value::as_str).unwrap_or("");
    let trust = record
        .get("trust")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase();
    let rtype = record.get("type").and_then(Value::as_str).unwrap_or("");
    let matched = if record.get("score").and_then(Value::as_f64).unwrap_or(0.0) != 0.0 {
        " ← matches"
    } else {
        ""
    };
    format!(
        "- [{id}] {trust} ({rtype}) {} — {}; {}{matched}",
        record_summary(record),
        status_text(record),
        origin_text(record),
    )
}

fn lesson_line(record: &Map<String, Value>) -> String {
    let id = record.get("id").and_then(Value::as_str).unwrap_or("");
    let trust = record
        .get("trust")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_uppercase();
    let name = record.get("name").and_then(Value::as_str).unwrap_or("");
    let desc = record
        .get("description")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|d| format!(" — {d}"))
        .unwrap_or_default();
    let scope = record.get("scope").and_then(Value::as_str).unwrap_or("");
    let repeats = record
        .get("recurrences")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|a| format!("; mistake repeated {}x", a.len()))
        .unwrap_or_default();
    format!(
        "- [{id}] {trust}: {name}{desc} ({scope}; {}; {}{repeats})",
        status_text(record),
        origin_text(record),
    )
}

pub fn format_owner_search(result: &Map<String, Value>) -> String {
    let query = result.get("query").and_then(Value::as_str).unwrap_or("");
    let context = result
        .get("context")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let lessons = result
        .get("lessons")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut lines = vec![
        format!("Owner memory for \"{query}\" (read-only). Cite the item ids you rely on."),
        TRUST_LEGEND.to_string(),
        String::new(),
    ];

    let ctx_avail = context
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ctx_items = context
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let ctx_inactive = context
        .get("inactive_items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if !ctx_avail {
        let reason = context.get("reason").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("My Context: unavailable to this task ({reason})."));
    } else if ctx_items.is_empty() && ctx_inactive.is_empty() {
        lines.push("My Context: no items.".to_string());
    } else {
        lines.push(
            "My Context — the owner\u{2019}s own store; only active items are applied to turns:"
                .to_string(),
        );
        for rec in &ctx_items {
            if let Some(obj) = rec.as_object() {
                lines.push(context_line(obj));
            }
        }
        if !ctx_inactive.is_empty() {
            lines.push("Not applied (needs confirmation or superseded):".to_string());
            for rec in &ctx_inactive {
                if let Some(obj) = rec.as_object() {
                    lines.push(context_line(obj));
                }
            }
        }
    }
    let withheld_id = context
        .get("withheld_identity")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if withheld_id > 0 {
        lines.push(format!(
            "{withheld_id} identity item(s) are not shown to delegated roles."
        ));
    }
    lines.push(String::new());

    let total_matches = lessons
        .get("total_matches")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let lesson_items = lessons
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let lesson_inactive = lessons
        .get("inactive_items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if total_matches == 0 {
        lines.push(format!("Lessons: none match \"{query}\"."));
    } else {
        let shown = lesson_items.len() + lesson_inactive.len();
        lines.push(format!(
            "Lessons (project/global; only active lessons are injected) — \
             {total_matches} match, {shown} shown:"
        ));
        for rec in &lesson_items {
            if let Some(obj) = rec.as_object() {
                lines.push(lesson_line(obj));
            }
        }
        for rec in &lesson_inactive {
            if let Some(obj) = rec.as_object() {
                lines.push(lesson_line(obj));
            }
        }
    }
    let sensitive_withheld = lessons
        .get("sensitive_withheld")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if sensitive_withheld > 0 {
        lines.push(format!(
            "{sensitive_withheld} sensitive lesson(s) are withheld: only the owner \
             sees them, in the Memory settings."
        ));
    }
    lines.push(String::new());
    lines.push(
        "Open one item with its full text, why it is believed and the Turns that used \
         it: search_memories(memory_id=\"<id>\")."
            .to_string(),
    );
    redact_secret_shapes(&lines.join("\n"))
}

pub fn format_explanation(result: Option<&Map<String, Value>>, item_id: &str) -> String {
    let Some(res) = result else {
        return format!(
            "No owner-memory item has id \"{item_id}\". Use search_memories(mode=\"owner\", \
             query=...) to find ids."
        );
    };
    let Some(record) = res.get("item").and_then(Value::as_object) else {
        return format!(
            "No owner-memory item has id \"{item_id}\". Use search_memories(mode=\"owner\", \
             query=...) to find ids."
        );
    };
    if record.get("withheld") == Some(&Value::Bool(true)) {
        return format!(
            "Lesson {item_id} is marked sensitive: its content is withheld from every role. \
             Only the owner sees it, in the Memory settings."
        );
    }

    let id = record.get("id").and_then(Value::as_str).unwrap_or("");
    let trust = record.get("trust").and_then(Value::as_str).unwrap_or("");
    let kind = record.get("kind").and_then(Value::as_str).unwrap_or("");
    let mut lines = if kind == "context" {
        let rtype = record.get("type").and_then(Value::as_str).unwrap_or("");
        vec![
            format!(
                "[{id}] My Context item ({rtype}) — trust: {trust}; status: {}",
                status_text(record)
            ),
            format!("Text: {}", record_summary(record)),
        ]
    } else {
        let scope = record.get("scope").and_then(Value::as_str).unwrap_or("");
        let name = record.get("name").and_then(Value::as_str).unwrap_or("");
        let desc = record
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        vec![
            format!(
                "[{id}] Lesson ({scope}) — trust: {trust}; status: {}",
                status_text(record)
            ),
            format!("Name: {name}"),
            format!("Description: {desc}"),
        ]
    };
    lines.push(format!("Provenance: {}", origin_text(record)));

    if let Some(prov) = record.get("provenance").and_then(Value::as_object) {
        let extras: Vec<String> = prov
            .iter()
            .filter(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "source_class" | "at" | "turn_id" | "conversation_id" | "supersedes"
                ) && !k.starts_with("edited_")
            })
            .map(|(k, v)| format!("{k}={}", value_to_py_str(v)))
            .collect();
        if !extras.is_empty() {
            lines.push(format!("Provenance details: {}", extras.join(", ")));
        }
    }

    if let Some(chain) = res.get("chain").and_then(Value::as_array) {
        for link in chain {
            let Some(obj) = link.as_object() else {
                continue;
            };
            let from = obj.get("from").and_then(Value::as_str).unwrap_or("");
            let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
            let reason = obj
                .get("status_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            let ptr = obj
                .get("pointer")
                .and_then(Value::as_object)
                .map(pointer_text)
                .unwrap_or_else(|| "unrecorded".into());
            let succ = obj
                .get("successor")
                .and_then(Value::as_object)
                .map(|s| {
                    format!(
                        " → {} ({}): {}",
                        s.get("id").and_then(Value::as_str).unwrap_or(""),
                        s.get("trust").and_then(Value::as_str).unwrap_or(""),
                        s.get("summary").and_then(Value::as_str).unwrap_or(""),
                    )
                })
                .unwrap_or_default();
            lines.push(format!(
                "Chain: {from} is {status}{reason}, superseded by {ptr}{succ}"
            ));
        }
    }

    if let Some(supersedes) = res.get("supersedes").and_then(Value::as_array) {
        for row in supersedes {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let rid = obj.get("id").and_then(Value::as_str).unwrap_or("");
            let st = obj.get("status").and_then(Value::as_str).unwrap_or("");
            let reason = obj
                .get("status_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|r| format!(", {r}"))
                .unwrap_or_default();
            let summary = obj.get("summary").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("Supersedes: {rid} ({st}{reason}): {summary}"));
        }
    }

    if let Some(recs) = record
        .get("recurrences")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let items: Vec<String> = recs
            .iter()
            .filter_map(Value::as_object)
            .map(|r| {
                let turn = r.get("turn").and_then(Value::as_str).unwrap_or("");
                let at: String = r
                    .get("at")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(10)
                    .collect();
                format!("{turn} ({at})")
            })
            .collect();
        lines.push(format!(
            "Mistake repeated {} time(s) after it was recorded: {}",
            recs.len(),
            items.join(", ")
        ));
    }

    if let Some(used) = res.get("used_in").and_then(Value::as_object) {
        let turns = used
            .get("turns")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !turns.is_empty() {
            let items: Vec<String> = turns
                .iter()
                .filter_map(Value::as_object)
                .map(|r| {
                    format!(
                        "Turn {} ({})",
                        r.get("turn_id").and_then(Value::as_str).unwrap_or(""),
                        r.get("at").and_then(Value::as_str).unwrap_or(""),
                    )
                })
                .collect();
            let suffix = if used
                .get("complete")
                .and_then(Value::as_bool)
                .unwrap_or(true)
            {
                ""
            } else {
                " (newest only)"
            };
            lines.push(format!(
                "Used in this conversation: {}{suffix}",
                items.join(", ")
            ));
        } else {
            lines.push("Not used in any Turn of this conversation.".to_string());
        }
    }

    lines.push(TRUST_LEGEND.to_string());
    if kind == "lesson" {
        lines.push(String::new());
        lines.push(
            record
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        );
    }
    redact_secret_shapes(&lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_epoch_ms_seconds_and_iso() {
        assert_eq!(
            parse_epoch(Some(&json!(1_700_000_000_000_i64))),
            Some(1_700_000_000.0)
        );
        assert_eq!(
            parse_epoch(Some(&json!(1_700_000_000))),
            Some(1_700_000_000.0)
        );
        assert_eq!(
            parse_epoch(Some(&json!("2026-11-09T10:00:00Z"))),
            Some(1_794_218_400.0)
        );
        assert_eq!(parse_epoch(Some(&json!(true))), None);
    }
}
