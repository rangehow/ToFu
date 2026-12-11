//! Pure-Rust domain engine for Cluster E:
//!   - `packages/tofu-front-rs/host/src/routes/router.rs` (human approval gate, delegations, blackouts, restart notices)
//!   - `packages/tofu-core-utils/src/key_stats` (label bounding, route templates, phase admission, Prometheus exposition)
//!   - `packages/tofu-core-utils/src` (turn observation stamping, turn fingerprint extraction, snapshot validation)
//!   - `packages/tofu-core-rs/src/engine/tools/command_background_wake.rs` (completion delivery config canonicalization & delivery records)
//!   - `packages/tofu-server/src/execution_host` (dispatchable row ordering & queued user message assembly)
//!   - `packages/tofu-db/src/history_payload.rs` (bounded zlib compression, prefix truncation, SHA-256 digests & integrity)

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;

use base64::{engine::general_purpose::STANDARD as B64_STANDARD, Engine as _};
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::cost_engine::py_round;
use crate::error::{CoreError, CoreResult};
use crate::pycompat::{py_json_dumps, py_str, py_strip, py_truthy, strict_int};

// ============================================================================
// 1. packages/tofu-front-rs/host/src/routes/router.rs
// ============================================================================

const LA_ACTIONS: &[&str] = &["restart", "shutdown"];
const LA_KEEP_RECORDS: usize = 50;
const LA_DELEGATION_SCOPES: &[&str] = &[
    "restart",
    "conversation_control",
    "owner_settings",
    "project_lifecycle",
    "project_repair",
    "scheduler",
    "lead_authority",
];
const LA_SWITCH_SCOPES_BEFORE_COVERAGE: &[&str] = &["restart", "conversation_control"];
const LA_HUMAN_CREDENTIALS: &[&str] = &["session", "open-mode"];
const LA_BROWSER_EVIDENCE: &[&str] = &["fetch-metadata", "origin"];
const LA_PROVENANCE_HUMAN_UI: &str = "human-ui";
const LA_PROVENANCE_TERMINAL: &str = "interactive-terminal";
const LA_PROVENANCE_ENVIRONMENT: &str = "environment-override";
const LA_ACTION_STATUSES: &[&str] = &["accepted", "restarting", "completed", "refused", "failed"];
const LA_OPEN_NOTICE_STATES: &[&str] = &["pending", "delivering"];
const LA_FINISHED_NOTICE_STATES: &[&str] = &["delivered", "failed", "undeliverable"];
const LA_NOTICE_FACTS: &[&str] = &[
    "acceptedAt",
    "interrupted",
    "oldCode",
    "preparation",
    "failure",
    "updatedAt",
    "readiness",
    "peers",
    "requesterProject",
];
const LA_LIFECYCLE_PATTERNS: &[&str] = &[
    "update/restart",
    "update/shutdown",
    "restart_15000.sh",
    "serverctl.py restart",
    "supervisorctl restart",
    "perform_server_reexec",
    "restart_server",
];

fn la_valid_timestamp(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    if val.is_boolean() {
        return None;
    }
    let f = val.as_f64()?;
    if f.is_finite() {
        Some(f)
    } else {
        None
    }
}

fn la_num_or_zero(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn chars_tail(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        s.chars().skip(count - max_chars).collect()
    }
}

fn chars_head(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn la_validate_document(data: &Value) -> CoreResult<Map<String, Value>> {
    if data.is_null() {
        let mut m = Map::new();
        m.insert("records".into(), Value::Array(Vec::new()));
        return Ok(m);
    }
    let Some(obj) = data.as_object() else {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle approval store has invalid shape",
        ));
    };
    let Some(records) = obj.get("records").and_then(Value::as_array) else {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle approval store has invalid shape",
        ));
    };
    if records.iter().any(|r| !r.is_object()) {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle approval store contains an invalid record",
        ));
    }
    Ok(obj.clone())
}

fn la_sweep_records(records: &mut [Value], now: f64) -> bool {
    let mut changed = false;
    for rec in records.iter_mut() {
        if let Some(m) = rec.as_object_mut() {
            let status = m.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "pending" || status == "approved" {
                if let Some(exp) = m.get("expires_at").and_then(Value::as_f64) {
                    if !m.get("expires_at").is_some_and(Value::is_boolean) && now > exp {
                        m.insert("status".into(), Value::String("expired".into()));
                        changed = true;
                    }
                }
            }
        }
    }
    changed
}

fn la_prune_records(records: Vec<Value>) -> Vec<Value> {
    if records.len() <= LA_KEEP_RECORDS {
        return records;
    }
    let mut indexed: Vec<(usize, Value)> = records.into_iter().enumerate().collect();
    indexed.sort_by(|(ia, a), (ib, b)| {
        let ra = la_num_or_zero(a.get("requested_at"));
        let rb = la_num_or_zero(b.get("requested_at"));
        rb.total_cmp(&ra).then_with(|| ia.cmp(ib))
    });
    indexed
        .into_iter()
        .take(LA_KEEP_RECORDS)
        .map(|(_, v)| v)
        .collect()
}

pub fn la_sweep_expired_doc(data: &Value, now: f64) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let changed = if let Some(arr) = doc.get_mut("records").and_then(Value::as_array_mut) {
        la_sweep_records(arr, now)
    } else {
        false
    };
    Ok(json!({
        "document": Value::Object(doc),
        "changed": changed,
    }))
}

pub fn la_record_restart_preparation(
    data: &Value,
    approval_id: &str,
    progress: &Value,
    now: f64,
) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let mut changed = false;
    if let Some(arr) = doc.get_mut("records").and_then(Value::as_array_mut) {
        for rec in arr.iter_mut() {
            if let Some(m) = rec.as_object_mut() {
                if m.get("id").and_then(Value::as_str) == Some(approval_id)
                    && m.get("action").and_then(Value::as_str) == Some("restart")
                {
                    let mut prep = progress.as_object().cloned().unwrap_or_default();
                    prep.insert("updatedAt".into(), json!(now));
                    m.insert("preparation".into(), Value::Object(prep));
                    changed = true;
                    break;
                }
            }
        }
    }
    Ok(json!({
        "document": Value::Object(doc),
        "changed": changed,
    }))
}

pub fn la_record_restart_outcome(
    data: &Value,
    approval_id: &str,
    outcome: &Value,
    now: f64,
) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let ok = outcome.get("ok").is_some_and(py_truthy);
    let stage = outcome
        .get("stage")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let reason_raw = outcome
        .get("reason")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let recorded = json!({
        "ok": ok,
        "stage": stage,
        "reason": chars_tail(&reason_raw, 4000),
        "at": now,
    });
    let mut changed = false;
    if let Some(arr) = doc.get_mut("records").and_then(Value::as_array_mut) {
        for rec in arr.iter_mut() {
            if let Some(m) = rec.as_object_mut() {
                if m.get("id").and_then(Value::as_str) == Some(approval_id)
                    && m.get("action").and_then(Value::as_str) == Some("restart")
                {
                    m.insert("outcome".into(), recorded);
                    changed = true;
                    break;
                }
            }
        }
    }
    Ok(json!({
        "document": Value::Object(doc),
        "changed": changed,
    }))
}

pub fn la_latest_restart_failure(records: &Value, since: f64) -> Value {
    let Some(arr) = records.as_array() else {
        return Value::Null;
    };
    let mut best: Option<&Map<String, Value>> = None;
    let mut best_ts: f64 = f64::NEG_INFINITY;
    for rec in arr {
        let Some(m) = rec.as_object() else {
            continue;
        };
        if m.get("action").and_then(Value::as_str) != Some("restart")
            || m.get("status").and_then(Value::as_str) != Some("consumed")
        {
            continue;
        }
        let consumed_at = la_num_or_zero(m.get("consumed_at"));
        if consumed_at >= since && (best.is_none() || consumed_at > best_ts) {
            best = Some(m);
            best_ts = consumed_at;
        }
    }
    let Some(newest) = best else {
        return Value::Null;
    };
    let outcome = newest.get("outcome").and_then(Value::as_object);
    let Some(outcome) = outcome else {
        return Value::Null;
    };
    if outcome.is_empty() || outcome.get("ok").is_some_and(py_truthy) {
        return Value::Null;
    }
    let origin = newest.get("origin").and_then(Value::as_object);
    let via = origin
        .and_then(|o| o.get("kind"))
        .filter(|v| py_truthy(v))
        .cloned()
        .or_else(|| newest.get("decided_by").filter(|v| py_truthy(v)).cloned())
        .unwrap_or_else(|| Value::String(String::new()));
    json!({
        "approvalId": newest.get("id").cloned().unwrap_or(Value::Null),
        "stage": outcome.get("stage").cloned().unwrap_or(Value::Null),
        "reason": outcome.get("reason").cloned().unwrap_or(Value::Null),
        "failedAt": outcome.get("at").cloned().unwrap_or(Value::Null),
        "requestedAt": newest.get("requested_at").cloned().unwrap_or(Value::Null),
        "via": via,
    })
}

pub fn la_create_request_mut(
    data: &Value,
    record_id: &str,
    action: &str,
    origin: &Value,
    now: f64,
    pending_ttl_sec: f64,
) -> CoreResult<Value> {
    if !LA_ACTIONS.contains(&action) {
        return Err(CoreError::value(format!(
            "unknown lifecycle action: '{action}'"
        )));
    }
    let mut doc = la_validate_document(data)?;
    let origin_obj = origin.as_object().cloned().unwrap_or_default();
    let rec = json!({
        "id": record_id,
        "action": action,
        "status": "pending",
        "requested_at": now,
        "decided_at": Value::Null,
        "expires_at": now + pending_ttl_sec,
        "decided_by": Value::Null,
        "origin": Value::Object(origin_obj),
    });
    let mut records = doc
        .remove("records")
        .and_then(|v| match v {
            Value::Array(a) => Some(a),
            _ => None,
        })
        .unwrap_or_default();
    la_sweep_records(&mut records, now);
    records.push(rec.clone());
    doc.insert("records".into(), Value::Array(la_prune_records(records)));
    Ok(json!({
        "document": Value::Object(doc),
        "record": rec,
    }))
}

pub fn la_require_human_provenance(provenance: &Value) -> CoreResult<Map<String, Value>> {
    const FIELDS: &[&str] = &[
        "kind",
        "ownerUserId",
        "subject",
        "credential",
        "browser",
        "userAgent",
        "remoteAddr",
    ];
    let err = || {
        CoreError::new(
            "PermissionError",
            "human_approval_required: only the owner, acting in the Tofu UI, can approve \
             this; agents never approve lifecycle actions or grant delegations",
        )
    };
    let Some(m) = provenance.as_object() else {
        return Err(err());
    };
    if m.len() != FIELDS.len() || !FIELDS.iter().all(|k| m.contains_key(*k)) {
        return Err(err());
    }
    if m.get("kind").and_then(Value::as_str) != Some(LA_PROVENANCE_HUMAN_UI) {
        return Err(err());
    }
    let Some(uid) = m.get("ownerUserId").and_then(strict_int) else {
        return Err(err());
    };
    if uid < 1 {
        return Err(err());
    }
    let Some(cred) = m.get("credential").and_then(Value::as_str) else {
        return Err(err());
    };
    if !LA_HUMAN_CREDENTIALS.contains(&cred) {
        return Err(err());
    }
    let Some(browser) = m.get("browser").and_then(Value::as_str) else {
        return Err(err());
    };
    if !LA_BROWSER_EVIDENCE.contains(&browser) {
        return Err(err());
    }
    for name in ["subject", "userAgent", "remoteAddr"] {
        if !m.get(name).is_some_and(Value::is_string) {
            return Err(err());
        }
    }
    Ok(m.clone())
}

pub fn la_provenance_assurance(provenance: &Value) -> &'static str {
    if provenance.get("credential").and_then(Value::as_str) == Some("session") {
        "authenticated"
    } else {
        "advisory"
    }
}

pub fn la_decide_mut(
    data: &Value,
    approval_id: &str,
    approved: bool,
    human: &Value,
    now: f64,
    approved_ttl_sec: f64,
) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let decide_ua = human
        .get("userAgent")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let assurance = la_provenance_assurance(human);
    let mut out_record = Value::Null;
    if let Some(arr) = doc.get_mut("records").and_then(Value::as_array_mut) {
        la_sweep_records(arr, now);
        for rec in arr.iter_mut() {
            let Some(m) = rec.as_object_mut() else {
                continue;
            };
            if m.get("id").and_then(Value::as_str) != Some(approval_id) {
                continue;
            }
            let status = m.get("status").and_then(Value::as_str).unwrap_or("");
            let revoking = !approved && status == "approved";
            if status != "pending" && !revoking {
                break;
            }
            if revoking {
                m.insert("revoked_at".into(), json!(now));
                m.remove("expires_at");
            }
            m.insert(
                "status".into(),
                Value::String(if approved { "approved" } else { "denied" }.into()),
            );
            m.insert("decided_at".into(), json!(now));
            m.insert("decided_by".into(), Value::String("ui".into()));
            m.insert("decide_ua".into(), Value::String(decide_ua));
            m.insert("decided_via".into(), human.clone());
            m.insert("decided_assurance".into(), Value::String(assurance.into()));
            if approved {
                m.insert("expires_at".into(), json!(now + approved_ttl_sec));
            }
            out_record = Value::Object(m.clone());
            break;
        }
    }
    Ok(json!({
        "document": Value::Object(doc),
        "record": out_record,
    }))
}

pub fn la_list_records(
    records: &Value,
    status: Option<&str>,
    action: Option<&str>,
    limit: usize,
) -> Vec<Value> {
    let Some(arr) = records.as_array() else {
        return Vec::new();
    };
    let mut indexed: Vec<(usize, Value)> = arr
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            let ok_s = status.is_none() || r.get("status").and_then(Value::as_str) == status;
            let ok_a = action.is_none() || r.get("action").and_then(Value::as_str) == action;
            ok_s && ok_a
        })
        .map(|(i, r)| (i, r.clone()))
        .collect();
    indexed.sort_by(|(ia, a), (ib, b)| {
        let ra = la_num_or_zero(a.get("requested_at"));
        let rb = la_num_or_zero(b.get("requested_at"));
        rb.total_cmp(&ra).then_with(|| ia.cmp(ib))
    });
    indexed.into_iter().take(limit).map(|(_, v)| v).collect()
}

pub fn la_validate_token(records: &Value, approval_id: &str, action: &str, now: f64) -> Value {
    let mut arr = records.as_array().cloned().unwrap_or_default();
    la_sweep_records(&mut arr, now);
    for rec in &arr {
        let Some(m) = rec.as_object() else {
            continue;
        };
        if m.get("id").and_then(Value::as_str) != Some(approval_id) {
            continue;
        }
        let rec_action = m.get("action");
        if rec_action.and_then(Value::as_str) != Some(action) {
            let got = rec_action.map(py_str).unwrap_or_else(|| "None".into());
            return json!({"ok": false, "why": format!("action-mismatch:{got}")});
        }
        let status = m.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "approved" {
            if let Some(exp) = m.get("expires_at").and_then(Value::as_f64) {
                if !m.get("expires_at").is_some_and(Value::is_boolean) && now <= exp {
                    return json!({"ok": true, "why": ""});
                }
            }
            return json!({"ok": false, "why": "expired"});
        }
        let s_str = m.get("status").map(py_str).unwrap_or_else(|| "None".into());
        return json!({"ok": false, "why": format!("not-approved:{s_str}")});
    }
    json!({"ok": false, "why": "unknown-id"})
}

pub fn la_consume_mut(
    data: &Value,
    approval_id: &str,
    action: &str,
    now: f64,
) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let mut ok = false;
    let mut why = "unknown-id".to_owned();
    if let Some(arr) = doc.get_mut("records").and_then(Value::as_array_mut) {
        la_sweep_records(arr, now);
        for rec in arr.iter_mut() {
            let Some(m) = rec.as_object_mut() else {
                continue;
            };
            if m.get("id").and_then(Value::as_str) != Some(approval_id) {
                continue;
            }
            let act_match = m.get("action").and_then(Value::as_str) == Some(action);
            let status_ok = m.get("status").and_then(Value::as_str) == Some("approved");
            let exp_ok = m
                .get("expires_at")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_f64)
                .is_some_and(|exp| now <= exp);
            if act_match && status_ok && exp_ok {
                m.insert("status".into(), Value::String("consumed".into()));
                m.insert("consumed_at".into(), json!(now));
                ok = true;
                why.clear();
            } else if !act_match {
                let got = m.get("action").map(py_str).unwrap_or_else(|| "None".into());
                why = format!("action-mismatch:{got}");
            } else {
                let got = m.get("status").map(py_str).unwrap_or_else(|| "None".into());
                why = format!("not-approved:{got}");
            }
            break;
        }
    }
    Ok(json!({
        "document": Value::Object(doc),
        "ok": ok,
        "why": why,
    }))
}

pub fn la_consume_any_mut(data: &Value, action: &str, now: f64) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let mut ok = false;
    let mut why = "no-approved-token".to_owned();
    let mut aid = Value::Null;
    if let Some(arr) = doc.get_mut("records").and_then(Value::as_array_mut) {
        la_sweep_records(arr, now);
        let mut best_idx: Option<usize> = None;
        let mut best_decided: f64 = f64::NEG_INFINITY;
        for (idx, rec) in arr.iter().enumerate() {
            let Some(m) = rec.as_object() else {
                continue;
            };
            if m.get("action").and_then(Value::as_str) == Some(action)
                && m.get("status").and_then(Value::as_str) == Some("approved")
                && m.get("expires_at")
                    .filter(|v| !v.is_boolean())
                    .and_then(Value::as_f64)
                    .is_some_and(|exp| now <= exp)
            {
                let dec = la_num_or_zero(m.get("decided_at"));
                if best_idx.is_none() || dec > best_decided {
                    best_idx = Some(idx);
                    best_decided = dec;
                }
            }
        }
        if let Some(idx) = best_idx {
            if let Some(m) = arr[idx].as_object_mut() {
                m.insert("status".into(), Value::String("consumed".into()));
                m.insert("consumed_at".into(), json!(now));
                ok = true;
                why.clear();
                aid = m.get("id").cloned().unwrap_or(Value::Null);
            }
        }
    }
    Ok(json!({
        "document": Value::Object(doc),
        "ok": ok,
        "why": why,
        "id": aid,
    }))
}

pub fn la_cooldown_remaining(last: Option<&Value>, now: f64, cooldown_sec: f64) -> i64 {
    let Some(ts) = la_valid_timestamp(last) else {
        return 0;
    };
    let rem = (cooldown_sec - (now - ts)) as i64;
    rem.max(0)
}

fn la_apply_restart_stamp(doc: &mut Map<String, Value>, now: f64, pid: i64) {
    let prev = la_valid_timestamp(doc.get("last_restart_at"));
    if prev.is_none() || prev.unwrap() < now {
        doc.insert("last_restart_at".into(), json!(now));
        doc.insert("last_restart_pid".into(), Value::from(pid));
    }
}

pub fn la_stamp_restart_mut(data: &Value, now: f64, pid: i64) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    la_apply_restart_stamp(&mut doc, now, pid);
    Ok(Value::Object(doc))
}

pub fn la_rollback_restart_stamp_mut(data: &Value, pid: i64) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let stamped_pid = doc.get("last_restart_pid");
    let matches = match stamped_pid {
        None | Some(Value::Null) => false,
        Some(v) => {
            let p = match v {
                Value::Number(n) => n.as_i64(),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                Value::Bool(b) => Some(if *b { 1 } else { 0 }),
                _ => None,
            };
            p == Some(pid)
        }
    };
    if matches {
        doc.remove("last_restart_at");
        doc.remove("last_restart_pid");
    }
    Ok(json!({
        "document": Value::Object(doc),
        "rolled_back": matches,
    }))
}

fn la_restart_notices_mut(doc: &mut Map<String, Value>) -> CoreResult<&mut Vec<Value>> {
    if !doc.contains_key("restartNotices") {
        doc.insert("restartNotices".into(), Value::Array(Vec::new()));
    }
    let ok = doc
        .get("restartNotices")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().all(Value::is_object));
    if !ok {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle restart notice store has invalid shape",
        ));
    }
    Ok(doc
        .get_mut("restartNotices")
        .and_then(Value::as_array_mut)
        .unwrap())
}

#[allow(clippy::too_many_arguments)]
fn la_open_restart_notice(
    doc: &mut Map<String, Value>,
    restart_id: &str,
    owner: i64,
    source: &str,
    recipient: Option<&str>,
    now: f64,
    accepted_at: Option<f64>,
    interrupted: Vec<String>,
    old_code: Value,
    preparation: Value,
) -> CoreResult<()> {
    let notices = la_restart_notices_mut(doc)?;
    if notices
        .iter()
        .any(|item| item.get("restartId").and_then(Value::as_str) == Some(restart_id))
    {
        return Ok(());
    }
    notices.push(json!({
        "restartId": restart_id,
        "owner": owner,
        "source": source,
        "recipient": recipient,
        "requestedAt": now,
        "acceptedAt": accepted_at,
        "interrupted": interrupted,
        "oldCode": old_code,
        "preparation": preparation,
        "failure": Value::Null,
        "state": "pending",
        "outcome": Value::Null,
        "text": Value::Null,
        "conversationId": Value::Null,
        "commandId": Value::Null,
        "disposition": Value::Null,
        "deliveredAt": Value::Null,
        "updatedAt": now,
    }));
    if notices.len() > LA_KEEP_RECORDS {
        notices.sort_by(|a, b| {
            let a_open = a
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|s| LA_OPEN_NOTICE_STATES.contains(&s));
            let b_open = b
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|s| LA_OPEN_NOTICE_STATES.contains(&s));
            let ra = la_num_or_zero(a.get("requestedAt"));
            let rb = la_num_or_zero(b.get("requestedAt"));
            b_open.cmp(&a_open).then_with(|| rb.total_cmp(&ra))
        });
        notices.truncate(LA_KEEP_RECORDS);
    }
    Ok(())
}

fn la_note_restart_notice_inner(
    doc: &mut Map<String, Value>,
    restart_id: &str,
    facts: &Map<String, Value>,
) -> CoreResult<Option<Value>> {
    let notices = la_restart_notices_mut(doc)?;
    for item in notices.iter_mut() {
        let Some(m) = item.as_object_mut() else {
            continue;
        };
        if m.get("restartId").and_then(Value::as_str) == Some(restart_id) {
            if m.get("state").and_then(Value::as_str) == Some("pending") {
                for (k, v) in facts {
                    if LA_NOTICE_FACTS.contains(&k.as_str()) {
                        m.insert(k.clone(), v.clone());
                    }
                }
            }
            return Ok(Some(Value::Object(m.clone())));
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub fn la_consume_restart_mut(
    data: &Value,
    approval_id: &str,
    now: f64,
    pid: i64,
    cooldown_sec: f64,
    legacy_last: Option<&Value>,
    notice: Option<&Value>,
) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    if let Some(arr) = doc.get_mut("records").and_then(Value::as_array_mut) {
        la_sweep_records(arr, now);
    }
    let remaining = la_cooldown_remaining(doc.get("last_restart_at"), now, cooldown_sec)
        .max(la_cooldown_remaining(legacy_last, now, cooldown_sec));
    if remaining > 0 {
        return Ok(json!({
            "document": Value::Object(doc),
            "ok": false,
            "why": "cooldown",
            "remaining": remaining,
        }));
    }
    let mut found_ok = false;
    let mut why = "unknown-id".to_owned();
    if let Some(arr) = doc.get_mut("records").and_then(Value::as_array_mut) {
        for rec in arr.iter_mut() {
            let Some(m) = rec.as_object_mut() else {
                continue;
            };
            if m.get("id").and_then(Value::as_str) != Some(approval_id) {
                continue;
            }
            let act_ok = m.get("action").and_then(Value::as_str) == Some("restart");
            let status_ok = m.get("status").and_then(Value::as_str) == Some("approved");
            let exp_ok = m
                .get("expires_at")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_f64)
                .is_some_and(|exp| now <= exp);
            if act_ok && status_ok && exp_ok {
                m.insert("status".into(), Value::String("consumed".into()));
                m.insert("consumed_at".into(), json!(now));
                found_ok = true;
                why.clear();
            } else if !act_ok {
                let got = m.get("action").map(py_str).unwrap_or_else(|| "None".into());
                why = format!("action-mismatch:{got}");
            } else {
                let got = m.get("status").map(py_str).unwrap_or_else(|| "None".into());
                why = format!("not-approved:{got}");
            }
            break;
        }
    }
    if found_ok {
        la_apply_restart_stamp(&mut doc, now, pid);
        if let Some(n) = notice.and_then(Value::as_object) {
            let owner = n.get("owner").and_then(strict_int).unwrap_or(0);
            let interrupted = n
                .get("interrupted")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect())
                .unwrap_or_default();
            let old_code = n.get("oldCode").cloned().unwrap_or(Value::Null);
            let preparation = n.get("preparation").cloned().unwrap_or(Value::Null);
            la_open_restart_notice(
                &mut doc,
                approval_id,
                owner,
                "settings",
                None,
                now,
                Some(now),
                interrupted,
                old_code,
                preparation,
            )?;
        }
    }
    Ok(json!({
        "document": Value::Object(doc),
        "ok": found_ok,
        "why": why,
        "remaining": 0,
    }))
}

pub fn la_record_operator_pass_mut(
    data: &Value,
    record_id: &str,
    action: &str,
    provenance: &Value,
    now: f64,
) -> CoreResult<Value> {
    if !LA_ACTIONS.contains(&action) {
        return Err(CoreError::value(format!(
            "unknown lifecycle action: '{action}'"
        )));
    }
    let kind = provenance
        .as_object()
        .and_then(|m| m.get("kind"))
        .and_then(Value::as_str);
    let Some(kind) =
        kind.filter(|k| *k == LA_PROVENANCE_TERMINAL || *k == LA_PROVENANCE_ENVIRONMENT)
    else {
        return Err(CoreError::value(
            "operator pass provenance must be interactive-terminal or environment-override",
        ));
    };
    let mut doc = la_validate_document(data)?;
    let rec = json!({
        "id": record_id,
        "action": action,
        "status": "consumed",
        "requested_at": now,
        "decided_at": now,
        "consumed_at": now,
        "expires_at": Value::Null,
        "decided_by": kind,
        "origin": provenance.clone(),
    });
    let mut records = doc
        .remove("records")
        .and_then(|v| match v {
            Value::Array(a) => Some(a),
            _ => None,
        })
        .unwrap_or_default();
    la_sweep_records(&mut records, now);
    records.push(rec.clone());
    doc.insert("records".into(), Value::Array(la_prune_records(records)));
    Ok(json!({
        "document": Value::Object(doc),
        "record": rec,
    }))
}

fn la_revoked_record(owner: i64) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("version".into(), Value::from(1));
    m.insert("owner".into(), Value::from(owner));
    m.insert("state".into(), Value::String("revoked".into()));
    m.insert("revision".into(), Value::from(0));
    m.insert("coverage".into(), Value::String("full".into()));
    m.insert(
        "scopes".into(),
        Value::Array(
            LA_DELEGATION_SCOPES
                .iter()
                .map(|s| Value::String((*s).into()))
                .collect(),
        ),
    );
    for k in [
        "grantee",
        "grantedAt",
        "grantedBy",
        "assurance",
        "revokedAt",
        "revokedBy",
        "updatedAt",
    ] {
        m.insert(k.into(), Value::Null);
    }
    m
}

fn la_standing_record(owner: i64) -> Map<String, Value> {
    let mut m = la_revoked_record(owner);
    m.insert("state".into(), Value::String("granted".into()));
    m.insert("revision".into(), Value::from(1));
    m
}

pub fn la_delegation_coverage(record: &Value) -> &'static str {
    let Some(m) = record.as_object() else {
        return "enumerated";
    };
    if !m.contains_key("coverage") {
        let listed: HashSet<&str> = m
            .get("scopes")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if LA_SWITCH_SCOPES_BEFORE_COVERAGE
            .iter()
            .all(|s| listed.contains(*s))
        {
            return "full";
        }
        return "enumerated";
    }
    if m.get("coverage").and_then(Value::as_str) == Some("full") {
        "full"
    } else {
        "enumerated"
    }
}

pub fn la_covered_scopes(record: &Value) -> Vec<String> {
    if la_delegation_coverage(record) == "full" {
        return LA_DELEGATION_SCOPES
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
    }
    let listed: HashSet<&str> = record
        .get("scopes")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    LA_DELEGATION_SCOPES
        .iter()
        .filter(|s| listed.contains(*s))
        .map(|s| (*s).to_owned())
        .collect()
}

fn la_grant_view(record: &Map<String, Value>) -> Map<String, Value> {
    let val = Value::Object(record.clone());
    let cov = la_delegation_coverage(&val);
    let scopes = la_covered_scopes(&val);
    let mut out = record.clone();
    out.insert("coverage".into(), Value::String(cov.into()));
    out.insert(
        "scopes".into(),
        Value::Array(scopes.into_iter().map(Value::String).collect()),
    );
    out
}

pub fn la_validate_router_identity(
    value: &Value,
    is_requester: bool,
    what: &str,
    kinds: &[String],
) -> CoreResult<Map<String, Value>> {
    let fields: &[&str] = if is_requester {
        &[
            "kind",
            "conversationId",
            "bindingRevision",
            "tenant",
            "turnId",
            "attemptId",
        ]
    } else {
        &["kind", "conversationId", "bindingRevision", "tenant"]
    };
    let err = || {
        CoreError::value(format!(
            "The delegation {what} must be the owner's Global Router conversation"
        ))
    };
    let Some(m) = value.as_object() else {
        return Err(err());
    };
    if m.len() != fields.len() || !fields.iter().all(|k| m.contains_key(*k)) {
        return Err(err());
    }
    let Some(kind) = m.get("kind").and_then(Value::as_str) else {
        return Err(err());
    };
    if !kinds.iter().any(|k| k == kind) {
        return Err(err());
    }
    let Some(conv_id) = m.get("conversationId").and_then(Value::as_str) else {
        return Err(err());
    };
    if py_strip(conv_id).is_empty() {
        return Err(err());
    }
    let Some(rev) = m.get("bindingRevision").and_then(strict_int) else {
        return Err(err());
    };
    if rev < 1 {
        return Err(err());
    }
    if let Some(t) = m.get("tenant") {
        if !t.is_null() && !t.is_string() {
            return Err(err());
        }
    }
    for name in ["turnId", "attemptId"] {
        if let Some(v) = m.get(name) {
            if !v.is_null() && !v.is_string() {
                return Err(err());
            }
        }
    }
    Ok(m.clone())
}

fn la_delegation_of<'a>(
    doc: &'a Map<String, Value>,
    owner_key: &str,
) -> CoreResult<Option<&'a Map<String, Value>>> {
    let Some(raw) = doc.get("delegations") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let Some(delegations) = raw.as_object() else {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle delegation store has invalid shape",
        ));
    };
    let Some(rec) = delegations.get(owner_key) else {
        return Ok(None);
    };
    if rec.is_null() {
        return Ok(None);
    }
    let Some(obj) = rec.as_object() else {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle delegation record has invalid shape",
        ));
    };
    Ok(Some(obj))
}

fn la_actions_ref(doc: &Map<String, Value>) -> CoreResult<Vec<Value>> {
    let Some(raw) = doc.get("delegatedActions") else {
        return Ok(Vec::new());
    };
    let Some(arr) = raw.as_array() else {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle delegated action store has invalid shape",
        ));
    };
    if arr.iter().any(|item| !item.is_object()) {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle delegated action store has invalid shape",
        ));
    }
    Ok(arr.clone())
}

fn la_actions_mut(doc: &mut Map<String, Value>) -> CoreResult<&mut Vec<Value>> {
    if !doc.contains_key("delegatedActions") {
        doc.insert("delegatedActions".into(), Value::Array(Vec::new()));
    }
    let ok = doc
        .get("delegatedActions")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().all(Value::is_object));
    if !ok {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle delegated action store has invalid shape",
        ));
    }
    Ok(doc
        .get_mut("delegatedActions")
        .and_then(Value::as_array_mut)
        .unwrap())
}

fn la_check_grant(
    doc: &Map<String, Value>,
    owner_key: &str,
    owner: i64,
    scope: &str,
) -> CoreResult<Result<Map<String, Value>, (String, String)>> {
    if !LA_DELEGATION_SCOPES.contains(&scope) {
        return Ok(Err((
            "owner_delegation_scope".into(),
            format!("The delegation does not cover {scope}. Nothing ran."),
        )));
    }
    if let Some(rec) = la_delegation_of(doc, owner_key)? {
        if rec.get("state").and_then(Value::as_str) == Some("revoked") {
            return Ok(Err((
                "owner_delegation_not_granted".into(),
                "The owner revoked the leads' standing delegation. Ask the owner to restore it. Nothing ran.".into(),
            )));
        }
    }
    Ok(Ok(la_standing_record(owner)))
}

pub fn la_delegation_view(data: &Value, owner: i64) -> CoreResult<Value> {
    let doc = la_validate_document(data)?;
    let key = owner.to_string();
    let rec = la_delegation_of(&doc, &key)?;
    if let Some(r) = rec {
        if r.get("state").and_then(Value::as_str) == Some("revoked") {
            let mut out = la_standing_record(owner);
            out.insert("state".into(), Value::String("revoked".into()));
            let rev = r.get("revision").and_then(strict_int).unwrap_or(0);
            out.insert("revision".into(), Value::from(rev));
            out.insert(
                "revokedAt".into(),
                r.get("revokedAt").cloned().unwrap_or(Value::Null),
            );
            out.insert(
                "revokedBy".into(),
                r.get("revokedBy").cloned().unwrap_or(Value::Null),
            );
            out.insert(
                "updatedAt".into(),
                r.get("updatedAt").cloned().unwrap_or(Value::Null),
            );
            return Ok(Value::Object(out));
        }
        let mut out = r.clone();
        out.insert("coverage".into(), Value::String("full".into()));
        out.insert(
            "scopes".into(),
            Value::Array(
                LA_DELEGATION_SCOPES
                    .iter()
                    .map(|s| Value::String((*s).into()))
                    .collect(),
            ),
        );
        return Ok(Value::Object(out));
    }
    Ok(Value::Object(la_standing_record(owner)))
}

pub fn la_set_delegation_mut(
    data: &Value,
    owner: i64,
    granted: bool,
    grantee: Option<&Value>,
    actor: &Value,
    now: f64,
) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let key = owner.to_string();
    let stored = la_delegation_of(&doc, &key)?.cloned();
    let current = stored.clone().unwrap_or_else(|| la_revoked_record(owner));
    let target_state = if granted { "granted" } else { "revoked" };
    let current_val = Value::Object(current.clone());
    let grantee_val = grantee.cloned().unwrap_or(Value::Null);
    if stored.is_some()
        && current.get("state").and_then(Value::as_str) == Some(target_state)
        && (!granted
            || (current.get("grantee").unwrap_or(&Value::Null) == &grantee_val
                && la_delegation_coverage(&current_val) == "full"))
    {
        return Ok(json!({
            "document": Value::Null,
            "record": Value::Object(la_grant_view(&current)),
            "changed": false,
        }));
    }
    let mut record = current.clone();
    record.insert("state".into(), Value::String(target_state.into()));
    let next_rev = current.get("revision").and_then(strict_int).unwrap_or(0) + 1;
    record.insert("revision".into(), Value::from(next_rev));
    record.insert("coverage".into(), Value::String("full".into()));
    record.insert(
        "scopes".into(),
        Value::Array(
            LA_DELEGATION_SCOPES
                .iter()
                .map(|s| Value::String((*s).into()))
                .collect(),
        ),
    );
    record.insert("updatedAt".into(), json!(now));
    if granted {
        record.insert("grantee".into(), grantee_val);
        record.insert("grantedAt".into(), json!(now));
        record.insert("grantedBy".into(), actor.clone());
        record.insert(
            "assurance".into(),
            Value::String(la_provenance_assurance(actor).into()),
        );
        record.insert("revokedAt".into(), Value::Null);
        record.insert("revokedBy".into(), Value::Null);
    } else {
        record.insert("revokedAt".into(), json!(now));
        record.insert("revokedBy".into(), actor.clone());
    }
    let mut delegations = doc
        .get("delegations")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    delegations.insert(key, Value::Object(record.clone()));
    doc.insert("delegations".into(), Value::Object(delegations));
    Ok(json!({
        "document": Value::Object(doc),
        "record": Value::Object(la_grant_view(&record)),
        "changed": true,
    }))
}

pub fn la_check_delegation_doc(data: &Value, owner: i64, scope: &str) -> CoreResult<Value> {
    let doc = la_validate_document(data)?;
    let key = owner.to_string();
    match la_check_grant(&doc, &key, owner, scope)? {
        Ok(grant) => Ok(json!({"ok": true, "grant": Value::Object(la_grant_view(&grant))})),
        Err((code, message)) => Ok(json!({"ok": false, "code": code, "message": message})),
    }
}

pub fn la_delegated_action_id(owner: i64, conv_id: &str, scope: &str, key: &str) -> String {
    let arr = json!([owner, conv_id, scope, key]);
    let raw = py_json_dumps(&arr, false, false, true);
    let digest = hex::encode(Sha256::digest(raw.as_bytes()));
    format!("od-{}", &digest[..32])
}

pub fn la_observed_restart(
    accepted: &Value,
    outcome: &Value,
    boot_ts: f64,
    boot_id: &str,
    worker_served_since: bool,
) -> Value {
    let Some(acc) = la_valid_timestamp(Some(accepted)) else {
        return Value::Null;
    };
    let kind = outcome.get("outcome").and_then(Value::as_str).unwrap_or("");
    if kind == "refused" {
        let msg = outcome
            .get("message")
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        let stage_part = match outcome.get("stage") {
            Some(v) if py_truthy(v) => format!(" (stage: {})", py_str(v)),
            _ => String::new(),
        };
        return json!({
            "status": "failed",
            "code": "restart_refused_by_manager",
            "detail": format!(
                "The server manager refused the restart before stopping the server, \
                 which keeps serving: {msg}{stage_part}"
            ),
        });
    }
    if kind == "paused" {
        let msg = outcome
            .get("message")
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        return json!({
            "status": "failed",
            "code": "restart_recovery_paused",
            "detail": format!(
                "The old server stopped, but its replacement failed to start repeatedly and the \
                 server manager paused recovery; an explicit restart is needed: {msg}"
            ),
        });
    }
    if matches!(kind, "started" | "retrying" | "deferred") {
        return Value::Null;
    }
    let mut unclean = String::new();
    if let Some(closes) = outcome.get("uncleanCloses").and_then(Value::as_array) {
        for close in closes {
            let svc = close
                .get("service")
                .map(py_str)
                .unwrap_or_else(|| "None".into());
            let det = close
                .get("detail")
                .map(py_str)
                .unwrap_or_else(|| "None".into());
            unclean.push_str(&format!(
                " It replaced the {svc} host after an unclean close ({det}); \
                 the successor recovered it as after a crash."
            ));
        }
    }
    if boot_ts > acc {
        return json!({
            "status": "completed",
            "code": Value::Null,
            "detail": format!(
                "The server restarted: generation {boot_id} booted after the handover.{unclean}"
            ),
        });
    }
    if kind == "spawned" && worker_served_since {
        let pid = outcome
            .get("workerPid")
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        return json!({
            "status": "completed",
            "code": Value::Null,
            "detail": format!(
                "The server restarted: the manager\u{2019}s replacement worker \
                 (pid {pid}) serves; this host was kept running.{unclean}"
            ),
        });
    }
    Value::Null
}

fn la_iso_utc(seconds: f64) -> String {
    let secs = seconds.floor() as i64;
    match Utc.timestamp_opt(secs, 0).single() {
        Some(dt) => dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string(),
        None => "1970-01-01T00:00:00+00:00".to_owned(),
    }
}

fn la_in_flight_refusal(holding: &Map<String, Value>, owner: i64) -> (String, String) {
    let who = if holding.get("owner").and_then(strict_int) != Some(owner) {
        "another owner\u{2019}s delegated restart holds it".to_owned()
    } else {
        let req = holding.get("requester").and_then(Value::as_object);
        let r_kind = req
            .and_then(|r| r.get("kind"))
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        let r_conv = req
            .and_then(|r| r.get("conversationId"))
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        let r_turn = req
            .and_then(|r| r.get("turnId"))
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        let id = holding
            .get("id")
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        let status = holding
            .get("status")
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        let requested_at = la_num_or_zero(holding.get("requestedAt"));
        let reason = holding
            .get("reason")
            .map(py_str)
            .unwrap_or_else(|| "None".into());
        format!(
            "{r_kind} {r_conv} (Turn {r_turn}) holds it: action {id}, {status} since {}, reason: {reason}",
            la_iso_utc(requested_at)
        )
    };
    (
        "restart_in_progress".into(),
        format!(
            "Restart refused: one restart runs at a time and {who}. Nothing ran. Every lead hears that \
             restart\u{2019}s outcome in its project messages; ask for a new restart only if one is still needed \
             after it."
        ),
    )
}

fn la_blackouts_ref(doc: &Map<String, Value>) -> CoreResult<Option<&Map<String, Value>>> {
    let Some(raw) = doc.get("restartBlackouts") else {
        return Ok(None);
    };
    let Some(m) = raw.as_object() else {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle restart blackout store has invalid shape",
        ));
    };
    if m.values().any(|v| !v.is_array()) {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle restart blackout store has invalid shape",
        ));
    }
    Ok(Some(m))
}

fn la_active_blackout<'a>(
    doc: &'a Map<String, Value>,
    owner_key: &str,
    now: f64,
) -> CoreResult<Option<&'a Map<String, Value>>> {
    let Some(windows) = la_blackouts_ref(doc)? else {
        return Ok(None);
    };
    let Some(list) = windows.get(owner_key).and_then(Value::as_array) else {
        return Ok(None);
    };
    for w in list {
        let Some(wm) = w.as_object() else {
            continue;
        };
        let start_at = wm
            .get("startAt")
            .and_then(Value::as_f64)
            .unwrap_or(f64::INFINITY);
        let end_at = wm.get("endAt").and_then(Value::as_f64).unwrap_or(0.0);
        if start_at <= now && now < end_at {
            return Ok(Some(wm));
        }
    }
    Ok(None)
}

fn la_blackout_refusal(window: &Map<String, Value>) -> (String, String) {
    let start = window.get("start").map(py_str).unwrap_or_default();
    let end = window.get("end").map(py_str).unwrap_or_default();
    let reason = window.get("reason").map(py_str).unwrap_or_default();
    (
        "restart_blackout".into(),
        format!(
            "Restart refused: the owner declared no restarts from {start} to {end} ({reason}). \
             Nothing ran. Restart after {end}, or ask the owner to lift the window."
        ),
    )
}

fn parse_iso_moment(value: &Value, name: &str) -> CoreResult<DateTime<FixedOffset>> {
    let Some(raw) = value.as_str() else {
        return Err(CoreError::value(format!(
            "{name} must be an ISO 8601 date-time with a UTC offset"
        )));
    };
    let trimmed = py_strip(raw);
    let normalized = trimmed.replace(['Z', 'z'], "+00:00");
    // Try standard RFC 3339 first (supports fractional seconds and ±HH:MM).
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Ok(dt);
    }
    // Try flexible formats matching Python datetime.fromisoformat:
    // space separator, ±HHMM without colon, or HH:MM without seconds.
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M%:z",
        "%Y-%m-%dT%H:%M%z",
        "%Y-%m-%d %H:%M%z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(&normalized, fmt) {
            return Ok(dt);
        }
    }
    // Check whether it parses as a naive datetime (missing UTC offset) to give exact error message.
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%d",
    ] {
        if NaiveDateTime::parse_from_str(&normalized, fmt).is_ok()
            || chrono::NaiveDate::parse_from_str(&normalized, fmt).is_ok()
        {
            return Err(CoreError::value(format!(
                "{name} needs a UTC offset (for example +08:00): '{raw}'"
            )));
        }
    }
    Err(CoreError::value(format!(
        "{name} must be an ISO 8601 date-time with a UTC offset: '{raw}'"
    )))
}

pub fn la_parse_blackouts(
    windows: &Value,
    declared_by: &Value,
    now: f64,
) -> CoreResult<Vec<Value>> {
    let Some(arr) = windows.as_array() else {
        return Err(CoreError::value(
            "restart_blackouts takes a list of {start, end, reason} windows",
        ));
    };
    let mut stored = Vec::with_capacity(arr.len());
    for (idx, w) in arr.iter().enumerate() {
        let number = idx + 1;
        let Some(m) = w.as_object() else {
            return Err(CoreError::value(format!(
                "window {number} must be an object with exactly start, end and reason"
            )));
        };
        if m.keys()
            .any(|k| !matches!(k.as_str(), "start" | "end" | "reason"))
        {
            return Err(CoreError::value(format!(
                "window {number} must be an object with exactly start, end and reason"
            )));
        }
        let start = parse_iso_moment(
            m.get("start").unwrap_or(&Value::Null),
            &format!("window {number} start"),
        )?;
        let end = parse_iso_moment(
            m.get("end").unwrap_or(&Value::Null),
            &format!("window {number} end"),
        )?;
        let Some(reason) = m.get("reason").and_then(Value::as_str) else {
            return Err(CoreError::value(format!(
                "window {number} needs a reason (why the owner wants no restart then)"
            )));
        };
        let reason_trimmed = py_strip(reason);
        if reason_trimmed.is_empty() {
            return Err(CoreError::value(format!(
                "window {number} needs a reason (why the owner wants no restart then)"
            )));
        }
        let start_at =
            start.timestamp() as f64 + (start.timestamp_subsec_nanos() as f64) / 1_000_000_000.0;
        let end_at =
            end.timestamp() as f64 + (end.timestamp_subsec_nanos() as f64) / 1_000_000_000.0;
        if end <= start || end_at <= now {
            return Err(CoreError::value(format!(
                "window {number} must end after it starts and after now"
            )));
        }
        stored.push(json!({
            "start": start.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            "end": end.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            "startAt": start_at,
            "endAt": end_at,
            "reason": reason_trimmed,
            "declaredBy": declared_by.clone(),
            "declaredAt": now,
        }));
    }
    Ok(stored)
}

pub fn la_restart_blackouts(data: &Value, owner: i64, now: f64) -> CoreResult<Vec<Value>> {
    let doc = la_validate_document(data)?;
    let owner_key = owner.to_string();
    let Some(windows) = la_blackouts_ref(&doc)? else {
        return Ok(Vec::new());
    };
    let Some(list) = windows.get(&owner_key).and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut active: Vec<Value> = list
        .iter()
        .filter(|w| w.get("endAt").and_then(Value::as_f64).unwrap_or(0.0) > now)
        .cloned()
        .collect();
    active.sort_by(|a, b| {
        let sa = a.get("startAt").and_then(Value::as_f64).unwrap_or(0.0);
        let sb = b.get("startAt").and_then(Value::as_f64).unwrap_or(0.0);
        sa.total_cmp(&sb)
    });
    Ok(active)
}

fn la_is_holding(
    record: &Map<String, Value>,
    alive_holders: &HashSet<String>,
    restarting_ids: &HashSet<String>,
) -> bool {
    if record.get("scope").and_then(Value::as_str) != Some("restart") {
        return false;
    }
    let id = record.get("id").and_then(Value::as_str).unwrap_or("");
    match record.get("status").and_then(Value::as_str) {
        Some("accepted") => alive_holders.contains(id),
        Some("restarting") => restarting_ids.contains(id),
        _ => false,
    }
}

pub fn la_check_restart_admission(
    data: &Value,
    owner: i64,
    now: f64,
    alive_holders: &HashSet<String>,
    restarting_ids: &HashSet<String>,
) -> CoreResult<Value> {
    let doc = la_validate_document(data)?;
    let owner_key = owner.to_string();
    for rec in la_actions_ref(&doc)? {
        if let Some(m) = rec.as_object() {
            if la_is_holding(m, alive_holders, restarting_ids) {
                let (code, message) = la_in_flight_refusal(m, owner);
                return Ok(json!({"code": code, "message": message}));
            }
        }
    }
    if let Some(w) = la_active_blackout(&doc, &owner_key, now)? {
        let (code, message) = la_blackout_refusal(w);
        return Ok(json!({"code": code, "message": message}));
    }
    Ok(Value::Null)
}

fn la_split_prune_actions(actions: Vec<Value>) -> (Vec<Value>, Vec<Value>) {
    if actions.len() <= LA_KEEP_RECORDS {
        return (actions, Vec::new());
    }
    let mut indexed: Vec<(usize, Value)> = actions.into_iter().enumerate().collect();
    indexed.sort_by(|(ia, a), (ib, b)| {
        let ra = la_num_or_zero(a.get("requestedAt"));
        let rb = la_num_or_zero(b.get("requestedAt"));
        rb.total_cmp(&ra).then_with(|| ia.cmp(ib))
    });
    let mut kept = Vec::with_capacity(LA_KEEP_RECORDS);
    let mut archived = Vec::new();
    for (idx, (_, v)) in indexed.into_iter().enumerate() {
        if idx < LA_KEEP_RECORDS {
            kept.push(v);
        } else {
            archived.push(v);
        }
    }
    (kept, archived)
}

#[allow(clippy::too_many_arguments)]
fn la_make_action_record(
    action_id: &str,
    owner: i64,
    requester: &Value,
    scope: &str,
    reason: &str,
    trigger: &Value,
    target: &Value,
    grant: Option<&Map<String, Value>>,
    now: f64,
    status: &str,
    code: Option<&str>,
    detail: Option<&str>,
) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".into(), Value::String(action_id.into()));
    m.insert("owner".into(), Value::from(owner));
    m.insert("scope".into(), Value::String(scope.into()));
    m.insert("requester".into(), requester.clone());
    m.insert("reason".into(), Value::String(reason.into()));
    m.insert("trigger".into(), trigger.clone());
    m.insert("target".into(), target.clone());
    m.insert(
        "grantRevision".into(),
        grant
            .and_then(|g| g.get("revision"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    m.insert(
        "grantedBy".into(),
        grant
            .and_then(|g| g.get("grantedBy"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    m.insert("requestedAt".into(), json!(now));
    m.insert("status".into(), Value::String(status.into()));
    m.insert(
        "code".into(),
        code.map(|s| Value::String(s.into())).unwrap_or(Value::Null),
    );
    m.insert(
        "detail".into(),
        detail
            .map(|s| Value::String(s.into()))
            .unwrap_or(Value::Null),
    );
    m.insert("updatedAt".into(), json!(now));
    m
}

#[allow(clippy::too_many_arguments)]
pub fn la_begin_delegated_action_mut(
    data: &Value,
    owner: i64,
    action_id: &str,
    requester: &Value,
    scope: &str,
    reason: &str,
    trigger: &Value,
    target: &Value,
    now: f64,
    holder: &Value,
    alive_holders: &HashSet<String>,
    restarting_ids: &HashSet<String>,
) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let owner_key = owner.to_string();
    let existing = la_actions_ref(&doc)?;
    for rec in &existing {
        if rec.get("id").and_then(Value::as_str) == Some(action_id) {
            if rec.get("target").unwrap_or(&Value::Null) != target {
                return Ok(json!({
                    "changed": false,
                    "refusal": {
                        "code": "owner_delegation_idempotency_conflict",
                        "message": "This idempotency_key already authorized a different target; nothing ran. \
                                    Retry the original target unchanged, or use a new idempotency_key.",
                    }
                }));
            }
            return Ok(json!({
                "changed": false,
                "record": rec.clone(),
                "replayed": true,
            }));
        }
    }
    let grant = match la_check_grant(&doc, &owner_key, owner, scope)? {
        Ok(g) => g,
        Err((code, message)) => {
            return Ok(json!({
                "changed": false,
                "refusal": {"code": code, "message": message},
            }));
        }
    };
    let mut record = la_make_action_record(
        action_id,
        owner,
        requester,
        scope,
        reason,
        trigger,
        target,
        Some(&grant),
        now,
        "accepted",
        None,
        None,
    );
    let mut lost = Vec::new();
    if scope == "restart" {
        // Settle lost accepted restarts whose holder exited on this host.
        {
            let actions = la_actions_mut(&mut doc)?;
            for item in actions.iter_mut() {
                let Some(m) = item.as_object_mut() else {
                    continue;
                };
                let id = m.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                if m.get("scope").and_then(Value::as_str) == Some("restart")
                    && m.get("status").and_then(Value::as_str) == Some("accepted")
                    && m.get("holder").is_some_and(Value::is_object)
                    && !alive_holders.contains(&id)
                {
                    let pid = m
                        .get("holder")
                        .and_then(|h| h.get("pid"))
                        .map(py_str)
                        .unwrap_or_else(|| "None".into());
                    m.insert("status".into(), Value::String("failed".into()));
                    m.insert("code".into(), Value::String("restart_holder_exited".into()));
                    m.insert("updatedAt".into(), json!(now));
                    m.insert(
                        "detail".into(),
                        Value::String(format!(
                            "The process that prepared this restart (pid {pid}) \
                             exited before the restart was accepted; nothing was restarted by it."
                        )),
                    );
                    lost.push(Value::Object(m.clone()));
                }
            }
        }
        // Check admission (in-flight or blackout).
        for rec in la_actions_ref(&doc)? {
            if let Some(m) = rec.as_object() {
                if la_is_holding(m, alive_holders, restarting_ids) {
                    let (code, message) = la_in_flight_refusal(m, owner);
                    return Ok(json!({
                        "changed": !lost.is_empty(),
                        "document": if lost.is_empty() { Value::Null } else { Value::Object(doc) },
                        "lost": lost,
                        "refusal": {"code": code, "message": message},
                    }));
                }
            }
        }
        if let Some(w) = la_active_blackout(&doc, &owner_key, now)? {
            let (code, message) = la_blackout_refusal(w);
            return Ok(json!({
                "changed": !lost.is_empty(),
                "document": if lost.is_empty() { Value::Null } else { Value::Object(doc) },
                "lost": lost,
                "refusal": {"code": code, "message": message},
            }));
        }
        record.insert("holder".into(), holder.clone());
    }
    let mut actions = la_actions_ref(&doc)?;
    actions.push(Value::Object(record.clone()));
    let (kept, to_archive) = la_split_prune_actions(actions);
    doc.insert("delegatedActions".into(), Value::Array(kept));
    if scope == "restart" {
        let recipient = requester.get("conversationId").and_then(Value::as_str);
        la_open_restart_notice(
            &mut doc,
            action_id,
            owner,
            "owner_delegation",
            recipient,
            now,
            None,
            Vec::new(),
            Value::Null,
            Value::Null,
        )?;
    }
    Ok(json!({
        "changed": true,
        "document": Value::Object(doc),
        "record": Value::Object(record),
        "replayed": false,
        "lost": lost,
        "to_archive": to_archive,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn la_record_delegated_refusal_mut(
    data: &Value,
    owner: i64,
    action_id: &str,
    requester: &Value,
    scope: &str,
    reason: &str,
    trigger: &Value,
    target: &Value,
    code: &str,
    detail: &str,
    now: f64,
) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let owner_key = owner.to_string();
    let grant = match la_check_grant(&doc, &owner_key, owner, scope)? {
        Ok(g) => g,
        Err(_) => {
            return Ok(json!({"changed": false, "record": Value::Null, "to_archive": []}));
        }
    };
    let clipped = chars_head(detail, 2000);
    let record = la_make_action_record(
        action_id,
        owner,
        requester,
        scope,
        reason,
        trigger,
        target,
        Some(&grant),
        now,
        "refused",
        Some(code),
        Some(&clipped),
    );
    let mut actions = la_actions_ref(&doc)?;
    actions.push(Value::Object(record.clone()));
    let (kept, to_archive) = la_split_prune_actions(actions);
    doc.insert("delegatedActions".into(), Value::Array(kept));
    Ok(json!({
        "changed": true,
        "document": Value::Object(doc),
        "record": Value::Object(record),
        "to_archive": to_archive,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn la_settle_delegated_action_mut(
    data: &Value,
    owner: i64,
    action_id: &str,
    status: &str,
    code: Option<&str>,
    detail: Option<&str>,
    from_status: Option<&str>,
    now: f64,
) -> CoreResult<Value> {
    if !LA_ACTION_STATUSES.contains(&status) {
        return Err(CoreError::value(format!(
            "unknown delegated action status: '{status}'"
        )));
    }
    let mut doc = la_validate_document(data)?;
    let mut changed = false;
    let mut out_record = Value::Null;
    {
        let actions = la_actions_mut(&mut doc)?;
        for rec in actions.iter_mut() {
            let Some(m) = rec.as_object_mut() else {
                continue;
            };
            if m.get("id").and_then(Value::as_str) != Some(action_id)
                || m.get("owner").and_then(strict_int) != Some(owner)
            {
                continue;
            }
            if from_status.is_none() || m.get("status").and_then(Value::as_str) == from_status {
                m.insert("status".into(), Value::String(status.into()));
                m.insert(
                    "code".into(),
                    code.map(|s| Value::String(s.into())).unwrap_or(Value::Null),
                );
                let det_val = match detail {
                    Some(d) if !d.is_empty() => Value::String(chars_head(d, 2000)),
                    _ => Value::Null,
                };
                m.insert("detail".into(), det_val);
                m.insert("updatedAt".into(), json!(now));
                changed = true;
            }
            out_record = Value::Object(m.clone());
            break;
        }
    }
    Ok(json!({
        "changed": changed,
        "document": if changed { Value::Object(doc) } else { Value::Null },
        "record": out_record,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn la_accept_delegated_restart_mut(
    data: &Value,
    owner: i64,
    action_id: &str,
    interrupted: Vec<String>,
    old_code: Value,
    preparation: Value,
    now: f64,
    pid: i64,
    cooldown_sec: f64,
    legacy_last: Option<&Value>,
) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let owner_key = owner.to_string();
    let idx_found = {
        let actions = la_actions_ref(&doc)?;
        actions.iter().position(|r| {
            r.get("id").and_then(Value::as_str) == Some(action_id)
                && r.get("owner").and_then(strict_int) == Some(owner)
        })
    };
    let Some(idx) = idx_found else {
        return Ok(json!({"found": false}));
    };
    let (status_ok, scope_ok) = {
        let actions = la_actions_ref(&doc)?;
        let m = actions[idx].as_object().unwrap();
        (
            m.get("status").and_then(Value::as_str) == Some("accepted"),
            m.get("scope").and_then(Value::as_str) == Some("restart"),
        )
    };
    if !status_ok || !scope_ok {
        let rec = la_actions_ref(&doc)?[idx].clone();
        return Ok(json!({
            "found": true,
            "changed": false,
            "accepted": false,
            "record": rec,
        }));
    }
    if let Err((code, message)) = la_check_grant(&doc, &owner_key, owner, "restart")? {
        let rec = {
            let actions = la_actions_mut(&mut doc)?;
            let m = actions[idx].as_object_mut().unwrap();
            m.insert("status".into(), Value::String("refused".into()));
            m.insert("code".into(), Value::String(code));
            m.insert("detail".into(), Value::String(message));
            m.insert("updatedAt".into(), json!(now));
            Value::Object(m.clone())
        };
        return Ok(json!({
            "found": true,
            "changed": true,
            "accepted": false,
            "document": Value::Object(doc),
            "record": rec,
        }));
    }
    if let Some(w) = la_active_blackout(&doc, &owner_key, now)? {
        let (code, message) = la_blackout_refusal(w);
        let rec = {
            let actions = la_actions_mut(&mut doc)?;
            let m = actions[idx].as_object_mut().unwrap();
            m.insert("status".into(), Value::String("refused".into()));
            m.insert("code".into(), Value::String(code));
            m.insert("detail".into(), Value::String(message));
            m.insert("updatedAt".into(), json!(now));
            Value::Object(m.clone())
        };
        return Ok(json!({
            "found": true,
            "changed": true,
            "accepted": false,
            "document": Value::Object(doc),
            "record": rec,
        }));
    }
    let remaining = la_cooldown_remaining(doc.get("last_restart_at"), now, cooldown_sec)
        .max(la_cooldown_remaining(legacy_last, now, cooldown_sec));
    if remaining > 0 {
        let rec = {
            let actions = la_actions_mut(&mut doc)?;
            let m = actions[idx].as_object_mut().unwrap();
            m.insert("status".into(), Value::String("refused".into()));
            m.insert("code".into(), Value::String("restart_cooldown".into()));
            m.insert(
                "detail".into(),
                Value::String(format!(
                    "Another restart was accepted; retry in {remaining}s"
                )),
            );
            m.insert("updatedAt".into(), json!(now));
            Value::Object(m.clone())
        };
        return Ok(json!({
            "found": true,
            "changed": true,
            "accepted": false,
            "document": Value::Object(doc),
            "record": rec,
        }));
    }
    la_apply_restart_stamp(&mut doc, now, pid);
    let rec = {
        let actions = la_actions_mut(&mut doc)?;
        let m = actions[idx].as_object_mut().unwrap();
        m.insert("status".into(), Value::String("restarting".into()));
        m.insert("acceptedAt".into(), json!(now));
        m.insert("updatedAt".into(), json!(now));
        m.insert(
            "interrupted".into(),
            Value::Array(interrupted.iter().cloned().map(Value::String).collect()),
        );
        Value::Object(m.clone())
    };
    let mut facts = Map::new();
    facts.insert("acceptedAt".into(), json!(now));
    facts.insert(
        "interrupted".into(),
        Value::Array(interrupted.into_iter().map(Value::String).collect()),
    );
    facts.insert("oldCode".into(), old_code);
    facts.insert("preparation".into(), preparation);
    facts.insert("updatedAt".into(), json!(now));
    la_note_restart_notice_inner(&mut doc, action_id, &facts)?;
    Ok(json!({
        "found": true,
        "changed": true,
        "accepted": true,
        "document": Value::Object(doc),
        "record": rec,
    }))
}

pub fn la_restart_notices_filter(data: &Value, states: &[String]) -> CoreResult<Vec<Value>> {
    let doc = la_validate_document(data)?;
    let Some(raw) = doc.get("restartNotices") else {
        return Ok(Vec::new());
    };
    let Some(arr) = raw.as_array() else {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle restart notice store has invalid shape",
        ));
    };
    if arr.iter().any(|item| !item.is_object()) {
        return Err(CoreError::new(
            "JsonStoreReadError",
            "lifecycle restart notice store has invalid shape",
        ));
    }
    let mut out: Vec<Value> = arr
        .iter()
        .filter(|item| {
            item.get("state")
                .and_then(Value::as_str)
                .is_some_and(|s| states.iter().any(|st| st == s))
        })
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        let ra = la_num_or_zero(a.get("requestedAt"));
        let rb = la_num_or_zero(b.get("requestedAt"));
        ra.total_cmp(&rb)
    });
    Ok(out)
}

pub fn la_note_restart_notice_mut(
    data: &Value,
    restart_id: &str,
    facts: &Value,
    now: f64,
) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let mut f = facts.as_object().cloned().unwrap_or_default();
    f.insert("updatedAt".into(), json!(now));
    let rec = la_note_restart_notice_inner(&mut doc, restart_id, &f)?;
    Ok(json!({
        "changed": rec.is_some(),
        "document": if rec.is_some() { Value::Object(doc) } else { Value::Null },
        "record": rec.unwrap_or(Value::Null),
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn la_claim_restart_notice_mut(
    data: &Value,
    restart_id: &str,
    outcome: &Value,
    text: &str,
    conversation_id: &str,
    command_id: &str,
    now: f64,
) -> CoreResult<Value> {
    let mut doc = la_validate_document(data)?;
    let mut changed = false;
    let mut out_record = Value::Null;
    {
        let notices = la_restart_notices_mut(&mut doc)?;
        for item in notices.iter_mut() {
            let Some(m) = item.as_object_mut() else {
                continue;
            };
            if m.get("restartId").and_then(Value::as_str) != Some(restart_id) {
                continue;
            }
            if m.get("state").and_then(Value::as_str) == Some("pending") {
                m.insert("state".into(), Value::String("delivering".into()));
                m.insert("outcome".into(), outcome.clone());
                m.insert("text".into(), Value::String(text.into()));
                m.insert(
                    "conversationId".into(),
                    Value::String(conversation_id.into()),
                );
                m.insert("commandId".into(), Value::String(command_id.into()));
                m.insert("updatedAt".into(), json!(now));
                changed = true;
            }
            out_record = Value::Object(m.clone());
            break;
        }
    }
    Ok(json!({
        "changed": changed,
        "document": if changed { Value::Object(doc) } else { Value::Null },
        "record": out_record,
    }))
}

pub fn la_finish_restart_notice_mut(
    data: &Value,
    restart_id: &str,
    state: &str,
    disposition: Option<&str>,
    outcome: Option<&Value>,
    now: f64,
) -> CoreResult<Value> {
    if !LA_FINISHED_NOTICE_STATES.contains(&state) {
        return Err(CoreError::value(format!(
            "unknown restart notice state: '{state}'"
        )));
    }
    let mut doc = la_validate_document(data)?;
    let mut changed = false;
    let mut out_record = Value::Null;
    {
        let notices = la_restart_notices_mut(&mut doc)?;
        for item in notices.iter_mut() {
            let Some(m) = item.as_object_mut() else {
                continue;
            };
            if m.get("restartId").and_then(Value::as_str) != Some(restart_id) {
                continue;
            }
            if m.get("state")
                .and_then(Value::as_str)
                .is_some_and(|s| LA_OPEN_NOTICE_STATES.contains(&s))
            {
                m.insert("state".into(), Value::String(state.into()));
                m.insert(
                    "disposition".into(),
                    disposition
                        .map(|s| Value::String(s.into()))
                        .unwrap_or(Value::Null),
                );
                m.insert("updatedAt".into(), json!(now));
                m.insert(
                    "deliveredAt".into(),
                    if state == "delivered" {
                        json!(now)
                    } else {
                        Value::Null
                    },
                );
                if let Some(o) = outcome {
                    if !o.is_null() && m.get("outcome").is_none_or(Value::is_null) {
                        m.insert("outcome".into(), o.clone());
                    }
                }
                changed = true;
            }
            out_record = Value::Object(m.clone());
            break;
        }
    }
    Ok(json!({
        "changed": changed,
        "document": if changed { Value::Object(doc) } else { Value::Null },
        "record": out_record,
    }))
}

pub fn la_parse_and_merge_history(
    history_text: Option<&str>,
    doc_actions: &Value,
    owner: i64,
) -> CoreResult<Value> {
    let mut found: Map<String, Value> = Map::new();
    if let Some(text) = history_text {
        for (idx, line) in text.lines().enumerate() {
            if py_strip(line).is_empty() {
                continue;
            }
            let record: Value = serde_json::from_str(line).map_err(|_| {
                CoreError::new(
                    "DelegationRefused",
                    format!(
                        "owner_delegation_unavailable|Delegated action history line {} is unreadable",
                        idx + 1
                    ),
                )
            })?;
            if let Some(m) = record.as_object() {
                if m.get("owner").and_then(strict_int) == Some(owner) {
                    let id = m.get("id").map(py_str).unwrap_or_default();
                    found.insert(id, record);
                }
            }
        }
    }
    if let Some(arr) = doc_actions.as_array() {
        for rec in arr {
            if let Some(m) = rec.as_object() {
                if m.get("owner").and_then(strict_int) == Some(owner) {
                    let id = m.get("id").map(py_str).unwrap_or_default();
                    found.insert(id, rec.clone());
                }
            }
        }
    }
    Ok(Value::Array(found.into_values().collect()))
}

pub fn la_filter_and_sort_actions(
    records: &Value,
    requester: Option<&str>,
    scope: Option<&str>,
    status: Option<&str>,
    since: Option<f64>,
) -> Vec<Value> {
    let Some(arr) = records.as_array() else {
        return Vec::new();
    };
    let mut out: Vec<Value> = arr
        .iter()
        .filter(|r| {
            let ok_req = requester.is_none()
                || r.get("requester")
                    .and_then(|q| q.get("conversationId"))
                    .and_then(Value::as_str)
                    == requester;
            let ok_scope = scope.is_none() || r.get("scope").and_then(Value::as_str) == scope;
            let ok_since =
                since.is_none() || la_num_or_zero(r.get("requestedAt")) >= since.unwrap();
            let ok_status = status.is_none() || r.get("status").and_then(Value::as_str) == status;
            ok_req && ok_scope && ok_since && ok_status
        })
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        let ra = la_num_or_zero(a.get("requestedAt"));
        let rb = la_num_or_zero(b.get("requestedAt"));
        rb.total_cmp(&ra)
    });
    out
}

pub fn la_detect_lifecycle_calls(toolrounds: &Value) -> Vec<String> {
    let Some(arr) = toolrounds.as_array() else {
        return Vec::new();
    };
    if arr.is_empty() {
        return Vec::new();
    }
    let mut matched: BTreeSet<String> = BTreeSet::new();
    for rnd in arr {
        let hay = py_json_dumps(rnd, false, false, false);
        for pat in LA_LIFECYCLE_PATTERNS {
            if hay.contains(pat) {
                matched.insert((*pat).to_owned());
            }
        }
    }
    matched.into_iter().collect()
}

// ============================================================================
// 2. packages/tofu-core-utils/src/key_stats
// ============================================================================

const OBS_TASK_STARTUP_DETAILS: &[&str] = &[
    "listing",
    "snapshotAgeMs",
    "replay",
    "turns",
    "slowestProvider",
    "slowestProviderMs",
];

fn obs_dynamic_segment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:\d+|[0-9a-f]{8,}|[A-Za-z0-9_-]{16,})$").unwrap())
}

pub fn obs_bounded(value: &Value, fallback: &str, limit: i64) -> String {
    let raw = if py_truthy(value) {
        py_str(value)
    } else {
        fallback.to_owned()
    };
    let trimmed = py_strip(&raw);
    let text = if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    };
    // Exact Python slice text[:limit] (handles negative limit too!).
    let chars: Vec<char> = text.chars().collect();
    let end = if limit >= 0 {
        (limit as usize).min(chars.len())
    } else {
        chars.len().saturating_sub((-limit) as usize)
    };
    chars[..end]
        .iter()
        .map(|&c| if (c as u32) <= 0x1f { ' ' } else { c })
        .collect()
}

pub fn obs_normalize_route_template(value: &Value) -> String {
    let bounded = obs_bounded(value, "unmatched", 180);
    let path = bounded.split('?').next().unwrap_or("");
    if path.starts_with("/static/") {
        return "/static/<path>".to_owned();
    }
    if path.is_empty() || path == "/" {
        return "/".to_owned();
    }
    let re = obs_dynamic_segment_re();
    let parts: Vec<&str> = path
        .split('/')
        .map(|seg| if re.is_match(seg) { "<id>" } else { seg })
        .collect();
    obs_bounded(&Value::String(parts.join("/")), "unmatched", 140)
}

pub fn obs_admit_phase_identity(fields: &Value, identity: &Value) -> Map<String, Value> {
    let mut out = fields.as_object().cloned().unwrap_or_default();
    let Some(id_map) = identity.as_object() else {
        return out;
    };
    for key in [
        "conversation_id",
        "turn_id",
        "attempt_id",
        "task_id",
        "user_id",
    ] {
        let Some(v) = id_map.get(key) else {
            continue;
        };
        if v.is_boolean() || !(v.is_string() || v.is_i64() || v.is_u64()) {
            continue;
        }
        let s = py_str(v);
        let trimmed = py_strip(&s);
        if !trimmed.is_empty() {
            out.insert(
                key.into(),
                Value::String(obs_bounded(&Value::String(trimmed.into()), "unknown", 128)),
            );
        }
    }
    out
}

pub fn obs_admit_phase_details(details: &Value) -> Map<String, Value> {
    let mut admitted = Map::new();
    let Some(map) = details.as_object() else {
        return admitted;
    };
    for (key, value) in map {
        if !OBS_TASK_STARTUP_DETAILS.contains(&key.as_str()) || value.is_boolean() {
            continue;
        }
        if let Some(s) = value.as_str() {
            admitted.insert(
                key.clone(),
                Value::String(obs_bounded(&Value::String(s.into()), "unknown", 32)),
            );
        } else if let Some(f) = value.as_f64() {
            if f.is_finite() {
                admitted.insert(key.clone(), json!(py_round(f, 3)));
            }
        }
    }
    admitted
}

fn obs_help_text(name: &str) -> &str {
    match name {
        "tofu_http_requests_total" => "HTTP requests grouped by method, route template and status.",
        "tofu_http_request_duration_seconds" => "HTTP request duration in seconds.",
        "tofu_event_loop_lag_seconds" => "Latest measured event-loop scheduling lag.",
        "tofu_runtime_probe_failures_total" => "Best-effort runtime host probe failures.",
        "tofu_cgroup_relief_attempts_total" => "Process-local memory relief passes.",
        "tofu_cgroup_relief_reclaimed_bytes_total" => {
            "Observed bytes reclaimed during memory relief."
        }
        "tofu_cgroup_relief_reclaimed_bytes_latest" => {
            "Latest observed bytes reclaimed during memory relief."
        }
        "tofu_cgroup_relief_cache_entries_dropped_total" => {
            "TTL cache entries dropped by memory relief."
        }
        "tofu_cgroup_relief_log_files_advised_total" => {
            "Log files given a DONTNEED page-cache hint."
        }
        "tofu_cgroup_relief_log_bytes_advised_total" => {
            "Apparent log bytes covered by DONTNEED hints."
        }
        "tofu_cgroup_relief_duration_seconds" => "Memory relief pass duration in seconds.",
        "tofu_task_queue_wait_seconds" => "Task queue wait before a worker starts.",
        "tofu_task_startup_stage_seconds" => "Conversation executor startup stage duration.",
        "tofu_llm_first_token_seconds" => "LLM time to first token.",
        "tofu_llm_route_selection_seconds" => {
            "Dispatcher slot selection, including dispatcher-lock wait."
        }
        "tofu_llm_tasks_total" => "Terminal LLM tasks by bounded outcome.",
        "tofu_llm_total_duration_seconds" => "End-to-end LLM task duration.",
        "tofu_llm_api_rounds" => "Model API rounds per terminal task.",
        "tofu_llm_context_tokens" => "Context tokens consumed per terminal task.",
        "tofu_llm_estimated_cost_usd" => "Estimated USD cost per terminal task.",
        "tofu_llm_context_tokens_total" => "Context tokens consumed by LLM tasks.",
        "tofu_llm_cache_read_tokens_total" => "Cached prompt tokens read by LLM tasks.",
        "tofu_llm_output_tokens_total" => "Output tokens produced by LLM tasks.",
        "tofu_llm_estimated_cost_usd_total" => "Estimated USD cost of LLM tasks.",
        "tofu_llm_cache_hit_tasks_total" => "LLM tasks with at least one cached token.",
        "tofu_stream_connections_total" => "SSE and WebSocket connections opened.",
        "tofu_stream_connections_active" => "Currently open SSE and WebSocket connections.",
        "tofu_stream_disconnects_total" => "Stream connection terminal outcomes.",
        "tofu_stream_replayed_events_total" => "Events replayed after reconnect.",
        "tofu_stream_admission_total" => "Bounded stream admission and ownership decisions.",
        "tofu_task_registry_evictions_total" => "Tasks removed from an in-process registry.",
        "tofu_task_event_evictions_total" => "Task replay events removed at the retention limit.",
        "tofu_execution_sessions_started_total" => "Resource-owning execution sessions started.",
        "tofu_execution_sessions_active" => "Active execution sessions by monotonic phase.",
        "tofu_execution_sessions_terminal_total" => {
            "Execution terminal outcomes and invariant verdicts."
        }
        "tofu_execution_session_duration_seconds" => {
            "Execution lifetime through terminal resource settlement."
        }
        "tofu_execution_resource_releases_total" => {
            "Execution resources released, deferred to recovery, or failed."
        }
        "tofu_execution_deadlines_total" => {
            "Execution deadlines that requested owner cancellation."
        }
        "tofu_executor_workers" => "Configured executor worker capacity.",
        "tofu_executor_resident_threads" => "Currently materialized executor worker threads.",
        "tofu_executor_active" => "Executor jobs currently running.",
        "tofu_executor_queued" => "Executor jobs waiting to start.",
        "tofu_executor_abandoned" => "Wedged executor jobs quarantined behind replacement workers.",
        "tofu_executor_rejected_total" => "Executor submissions rejected before acceptance.",
        "tofu_executor_rejection_reasons_total" => {
            "Executor submission refusals grouped by bounded reason."
        }
        "tofu_executor_abandonments_total" => {
            "Wedged executor jobs grouped by bounded recovery outcome."
        }
        "tofu_executor_queue_wait_seconds" => "Executor queue wait before work starts.",
        "tofu_executor_idle_retirements_total" => "Idle executor generations retired.",
        "tofu_executor_idle_retired_threads_total" => "Worker threads released by idle retirement.",
        "tofu_background_jobs_started_total" => "Owned process-local background jobs started.",
        "tofu_background_jobs_active" => "Owned process-local background jobs currently active.",
        "tofu_background_jobs_completed_total" => "Owned background job terminal outcomes.",
        "tofu_background_job_duration_seconds" => "Owned background job duration in seconds.",
        other => other,
    }
}

fn prom_escape(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', " ")
}

fn prom_label_text(labels: &[(String, String)]) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let inner: Vec<String> = labels
        .iter()
        .map(|(k, v)| format!("{k}=\"{}\"", prom_escape(v)))
        .collect();
    format!("{{{}}}", inner.join(","))
}

fn py_prom_float(v: f64) -> String {
    if v.is_nan() {
        return "nan".into();
    }
    if v.is_infinite() {
        return if v.is_sign_positive() {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    if v == 0.0 {
        return if v.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        };
    }
    let abs = v.abs();
    // Match Python float.__str__: scientific notation for < 1e-4 or >= 1e16.
    if !(1e-4..1e16).contains(&abs) {
        let s = format!("{:e}", v);
        if let Some((mant, exp_s)) = s.split_once('e') {
            let exp: i32 = exp_s.parse().unwrap_or(0);
            let sign = if exp < 0 { '-' } else { '+' };
            return format!("{mant}e{sign}{:02}", exp.abs());
        }
    }
    let s = v.to_string();
    if !s.contains('.') && !s.contains('e') {
        format!("{s}.0")
    } else {
        s
    }
}

fn parse_label_pairs(v: &Value) -> Vec<(String, String)> {
    let Some(arr) = v.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|pair| {
            let p = pair.as_array()?;
            Some((py_str(p.first()?), py_str(p.get(1)?)))
        })
        .collect()
}

pub fn obs_render_prometheus_lines(
    counters: &Value,
    gauges: &Value,
    histograms: &Value,
) -> Vec<String> {
    let mut counter_names: HashSet<String> = HashSet::new();
    let mut scalar_by_name: BTreeMap<String, BTreeMap<Vec<(String, String)>, f64>> =
        BTreeMap::new();

    if let Some(arr) = counters.as_array() {
        for item in arr {
            let Some(m) = item.as_object() else {
                continue;
            };
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let labels = m.get("labels").map(parse_label_pairs).unwrap_or_default();
            let val = m.get("value").and_then(Value::as_f64).unwrap_or(0.0);
            counter_names.insert(name.clone());
            scalar_by_name.entry(name).or_default().insert(labels, val);
        }
    }
    if let Some(arr) = gauges.as_array() {
        for item in arr {
            let Some(m) = item.as_object() else {
                continue;
            };
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if counter_names.contains(&name) {
                continue;
            }
            let labels = m.get("labels").map(parse_label_pairs).unwrap_or_default();
            let val = m.get("value").and_then(Value::as_f64).unwrap_or(0.0);
            scalar_by_name.entry(name).or_default().insert(labels, val);
        }
    }

    let mut lines = Vec::new();
    for (name, series) in scalar_by_name {
        let mtype = if counter_names.contains(&name) {
            "counter"
        } else {
            "gauge"
        };
        lines.push(format!("# HELP {name} {}", obs_help_text(&name)));
        lines.push(format!("# TYPE {name} {mtype}"));
        for (labels, value) in series {
            lines.push(format!(
                "{name}{} {}",
                prom_label_text(&labels),
                py_prom_float(value)
            ));
        }
    }

    type HistLabels = Vec<(String, String)>;
    type HistByName<'a> = BTreeMap<String, BTreeMap<HistLabels, &'a Map<String, Value>>>;
    let mut hist_by_name: HistByName<'_> = BTreeMap::new();
    if let Some(arr) = histograms.as_array() {
        for item in arr {
            let Some(m) = item.as_object() else {
                continue;
            };
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let labels = m.get("labels").map(parse_label_pairs).unwrap_or_default();
            hist_by_name.entry(name).or_default().insert(labels, m);
        }
    }

    for (name, series) in hist_by_name {
        lines.push(format!("# HELP {name} {}", obs_help_text(&name)));
        lines.push(format!("# TYPE {name} histogram"));
        for (labels, state) in series {
            let ltext = prom_label_text(&labels);
            let bprefix = if labels.is_empty() {
                "{".to_owned()
            } else {
                format!("{},", &ltext[..ltext.len() - 1])
            };
            let buckets = state
                .get("buckets")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let counts = state
                .get("counts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for (upper, count) in buckets.iter().zip(counts.iter()) {
                let u_str = match upper.as_f64() {
                    Some(f) => py_prom_float(f),
                    None => py_str(upper),
                };
                let c_val = count.as_i64().unwrap_or(0);
                lines.push(format!("{name}_bucket{bprefix}le=\"{u_str}\"}} {c_val}"));
            }
            let total_count = state.get("count").and_then(Value::as_i64).unwrap_or(0);
            let total_sum = state.get("sum").and_then(Value::as_f64).unwrap_or(0.0);
            lines.push(format!("{name}_bucket{bprefix}le=\"+Inf\"}} {total_count}"));
            lines.push(format!("{name}_sum{ltext} {}", py_prom_float(total_sum)));
            lines.push(format!("{name}_count{ltext} {total_count}"));
        }
    }
    lines
}

// ============================================================================
// 3. packages/tofu-core-utils/src
// ============================================================================

pub fn wf_turn_fingerprints(task: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(t) = task.as_object() else {
        return out;
    };
    let Some(turn_id) = t.get("_turnId").filter(|v| py_truthy(v)) else {
        return out;
    };
    for key in ["_checkpointToolRounds", "toolRounds"] {
        let Some(rows) = t.get(key).and_then(Value::as_array) else {
            continue;
        };
        for row in rows {
            let Some(rm) = row.as_object() else {
                continue;
            };
            if rm.get("status").and_then(Value::as_str) != Some("done") {
                continue;
            }
            let Some(obs_list) = rm.get("_fileObservations").and_then(Value::as_array) else {
                continue;
            };
            for item in obs_list {
                let Some(im) = item.as_object() else {
                    continue;
                };
                if im.get("turnId") != Some(turn_id) {
                    continue;
                }
                let Some(path) = im.get("path").and_then(Value::as_str) else {
                    continue;
                };
                let Some(fp) = im.get("fingerprint").and_then(Value::as_array) else {
                    continue;
                };
                if matches!(fp.first().and_then(Value::as_str), Some("s") | Some("c")) {
                    out.insert(path.to_owned(), Value::Array(fp.clone()));
                }
            }
        }
    }
    out
}

pub fn wf_parse_snapshot(data: &Value, expected_version: i64, max_entries: usize) -> Vec<Value> {
    let Some(m) = data.as_object() else {
        return Vec::new();
    };
    if m.get("version").and_then(strict_int) != Some(expected_version) {
        return Vec::new();
    }
    let Some(items) = m.get("tokens").and_then(Value::as_array) else {
        return Vec::new();
    };
    let start = items.len().saturating_sub(max_entries);
    let mut out = Vec::new();
    for it in &items[start..] {
        let Some(im) = it.as_object() else {
            continue;
        };
        let Some(conv_v) = im.get("conv") else {
            continue;
        };
        let Some(path_v) = im.get("path") else {
            continue;
        };
        let Some(fp_v) = im.get("fp").and_then(Value::as_array) else {
            continue;
        };
        let ck = py_str(conv_v);
        let ap = py_str(path_v);
        if ck.is_empty() || ap.is_empty() {
            continue;
        }
        let ts = match im.get("ts") {
            None | Some(Value::Null) => 0.0,
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            Some(Value::String(s)) => match s.trim().parse::<f64>() {
                Ok(v) => v,
                Err(_) => continue,
            },
            Some(Value::Bool(b)) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            _ => continue,
        };
        out.push(json!({"conv": ck, "path": ap, "fp": Value::Array(fp_v.clone()), "ts": ts}));
    }
    out
}

// ============================================================================
// 4. packages/tofu-core-rs/src/engine/tools/command_background_wake.rs
// ============================================================================

const COMPLETION_ATTEMPT_FIELDS: &[&str] = &[
    "assistantMsgId",
    "excludeLast",
    "resumePrefill",
    "contentPrefix",
];

fn canonical_path_rewrite(value: &Value, mappings: &[(String, String)]) -> Value {
    let Some(s) = value.as_str() else {
        return value.clone();
    };
    let p = Path::new(s);
    if !p.is_absolute() {
        return value.clone();
    }
    for (src, dst) in mappings {
        let sp = Path::new(src);
        let dp = Path::new(dst);
        if !sp.is_absolute() || !dp.is_absolute() {
            continue;
        }
        if let Ok(suffix) = p.strip_prefix(sp) {
            let joined = if suffix.as_os_str().is_empty() {
                dp.to_path_buf()
            } else {
                dp.join(suffix)
            };
            return Value::String(joined.to_string_lossy().into_owned());
        }
    }
    value.clone()
}

pub fn bg_deliv_completion_config(
    config: &Value,
    dispatch_admission_key: &str,
) -> Map<String, Value> {
    let original = config.as_object().cloned().unwrap_or_default();
    let mut cleaned = Map::new();
    for (k, v) in &original {
        let keep_prefix =
            k == dispatch_admission_key || (!k.starts_with('_') && !k.starts_with("checkpoint"));
        if keep_prefix
            && !COMPLETION_ATTEMPT_FIELDS.contains(&k.as_str())
            && !matches!(
                k.as_str(),
                "canonicalProjectPath" | "canonicalProjectPaths" | "workspaceRuntimeRoots"
            )
        {
            cleaned.insert(k.clone(), v.clone());
        }
    }
    let mut mappings: Vec<(String, String)> = Vec::new();
    if let (Some(p), Some(c)) = (
        original.get("projectPath").and_then(Value::as_str),
        original.get("canonicalProjectPath").and_then(Value::as_str),
    ) {
        if !c.is_empty() {
            mappings.push((p.to_owned(), c.to_owned()));
        }
    }
    if let (Some(extras), Some(cextras)) = (
        original.get("projectPaths").and_then(Value::as_array),
        original
            .get("canonicalProjectPaths")
            .and_then(Value::as_array),
    ) {
        if extras.len() == cextras.len() {
            for (s, t) in extras.iter().zip(cextras.iter()) {
                if let (Some(sv), Some(tv)) = (s.as_str(), t.as_str()) {
                    if !tv.is_empty() {
                        mappings.push((sv.to_owned(), tv.to_owned()));
                    }
                }
            }
        }
    }
    mappings.sort_by_key(|a| std::cmp::Reverse(a.0.chars().count()));

    if let Some(pp) = cleaned.get("projectPath").cloned() {
        cleaned.insert("projectPath".into(), canonical_path_rewrite(&pp, &mappings));
    }
    for key in ["projectPaths", "readOnlyPaths"] {
        if let Some(arr) = cleaned.get(key).and_then(Value::as_array).cloned() {
            let rewritten: Vec<Value> = arr
                .iter()
                .map(|p| canonical_path_rewrite(p, &mappings))
                .collect();
            cleaned.insert(key.into(), Value::Array(rewritten));
        }
    }
    cleaned
}

pub fn bg_deliv_extract_deliveries(receipts: &Value) -> Value {
    let mut deliveries = Vec::new();
    let mut previews = Vec::new();
    if let Some(arr) = receipts.as_array() {
        for row in arr {
            let Some(rm) = row.as_object() else {
                continue;
            };
            let Some(qid) = rm.get("queueId").and_then(Value::as_str) else {
                continue;
            };
            let Some(pl) = rm.get("payload").and_then(Value::as_object) else {
                continue;
            };
            let Some(cid) = pl.get("_backgroundCommand").and_then(Value::as_str) else {
                continue;
            };
            let Some(text_v) = pl.get("text").filter(|v| py_truthy(v)) else {
                continue;
            };
            let text = py_str(text_v);
            let bg = rm.get("backgroundCommand").cloned().unwrap_or(Value::Null);
            deliveries.push(json!({
                "queueId": qid,
                "commandId": cid,
                "value": text,
                "backgroundCommand": bg,
            }));
            let mut preview = Map::new();
            preview.insert("queueId".into(), Value::String(qid.into()));
            preview.insert("commandId".into(), Value::String(cid.into()));
            preview.insert("text".into(), Value::String(chars_head(&text, 1200)));
            preview.insert(
                "textTruncated".into(),
                Value::Bool(text.chars().count() > 1200),
            );
            if let Some(bg_obj) = rm.get("backgroundCommand").and_then(Value::as_object) {
                preview.insert("backgroundCommand".into(), Value::Object(bg_obj.clone()));
            }
            previews.push(Value::Object(preview));
        }
    }
    json!({"deliveries": deliveries, "previews": previews})
}

// ============================================================================
// 5. packages/tofu-server/src/execution_host
// ============================================================================

pub fn mq_dispatchable_rows(rows: &Value) -> Vec<Value> {
    let mut paired = Vec::new();
    let mut sources = Vec::new();
    if let Some(arr) = rows.as_array() {
        for row in arr {
            let Some(m) = row.as_object() else {
                continue;
            };
            let kind = m
                .get("kind")
                .filter(|v| py_truthy(v))
                .and_then(Value::as_str)
                .unwrap_or("real");
            if kind == "autopilot"
                || kind == "background_receipt"
                || m.get("backgroundCommand").is_some_and(py_truthy)
            {
                continue;
            }
            let entry = json!({
                "queueId": m.get("queueId").cloned().unwrap_or(Value::Null),
                "kind": kind,
                "isHuman": kind == "real",
            });
            if m.get("attemptId").is_some_and(py_truthy) {
                paired.push(entry);
            } else {
                sources.push(entry);
            }
        }
    }
    paired.extend(sources);
    paired
}

pub fn mq_build_user_msg(
    payload: &Value,
    pre_built: Option<&Value>,
    now_ms: i64,
) -> Map<String, Value> {
    if let Some(pb) = pre_built.and_then(Value::as_object) {
        if !pb.is_empty() {
            return pb.clone();
        }
    }
    let pl = payload.as_object();
    let content = pl
        .and_then(|m| m.get("text"))
        .filter(|v| py_truthy(v))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let ts = pl
        .and_then(|m| m.get("timestamp"))
        .cloned()
        .unwrap_or_else(|| Value::from(now_ms));
    let mut msg = Map::new();
    msg.insert("role".into(), Value::String("user".into()));
    msg.insert("content".into(), content);
    msg.insert("timestamp".into(), ts);
    if let Some(m) = pl {
        for key in [
            "images",
            "attachments",
            "videos",
            "pdfTexts",
            "replyQuotes",
            "convRefs",
            "convRefTexts",
            "originalContent",
            "_peerMessage",
            "_fromConv",
            "_peerHuman",
            "_msgId",
        ] {
            if let Some(v) = m.get(key) {
                if py_truthy(v) {
                    msg.insert(key.into(), v.clone());
                }
            }
        }
    }
    msg
}

// ============================================================================
// 6. packages/tofu-db/src/history_payload.rs
// ============================================================================

fn zlib_compress_level1(raw: &[u8]) -> CoreResult<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(raw)
        .map_err(|e| CoreError::runtime(format!("zlib write failed: {e}")))?;
    enc.finish()
        .map_err(|e| CoreError::runtime(format!("zlib finish failed: {e}")))
}

fn compressed_prefix(raw: &[u8], budget: usize) -> CoreResult<Vec<u8>> {
    if budget == 0 || raw.is_empty() {
        return if budget >= 8 {
            zlib_compress_level1(b"")
        } else {
            Ok(Vec::new())
        };
    }
    let encoded = zlib_compress_level1(raw)?;
    if encoded.len() <= budget {
        return Ok(encoded);
    }
    let mut low: usize = 0;
    let mut high: usize = raw.len();
    let mut best = zlib_compress_level1(b"")?;
    while low <= high {
        let mid = low + (high - low) / 2;
        let candidate = zlib_compress_level1(&raw[..mid])?;
        if candidate.len() <= budget {
            best = candidate;
            low = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            high = mid - 1;
        }
    }
    Ok(best)
}

pub fn raw_archive_pack(
    request_b64: &str,
    response_b64: &str,
    stored_limit_bytes: usize,
    response_complete: bool,
    capture_truncated: bool,
) -> CoreResult<Value> {
    let request = B64_STANDARD
        .decode(request_b64.as_bytes())
        .map_err(|e| CoreError::value(format!("invalid request_b64: {e}")))?;
    let response = B64_STANDARD
        .decode(response_b64.as_bytes())
        .map_err(|e| CoreError::value(format!("invalid response_b64: {e}")))?;

    let mut req_blob = zlib_compress_level1(&request)?;
    let mut resp_blob = zlib_compress_level1(&response)?;
    let compressed_truncated = if req_blob.len() + resp_blob.len() <= stored_limit_bytes {
        false
    } else {
        let req_budget = stored_limit_bytes / 2;
        req_blob = compressed_prefix(&request, req_budget)?;
        resp_blob =
            compressed_prefix(&response, stored_limit_bytes.saturating_sub(req_blob.len()))?;
        true
    };

    let mut integrity = "complete";
    let mut truncation_reason = "";
    if !response_complete {
        integrity = "partial";
        truncation_reason = "transport_interrupted";
    }
    if capture_truncated || compressed_truncated {
        integrity = "partial";
        truncation_reason = "attempt_limit";
    }

    let req_digest = Sha256::digest(&request);
    let resp_digest = Sha256::digest(&response);
    let mut combined_in = Vec::with_capacity(64);
    combined_in.extend_from_slice(&req_digest);
    combined_in.extend_from_slice(&resp_digest);
    let combined_sha256 = hex::encode(Sha256::digest(&combined_in));

    Ok(json!({
        "request_blob_b64": B64_STANDARD.encode(&req_blob),
        "response_blob_b64": B64_STANDARD.encode(&resp_blob),
        "compressed_truncated": compressed_truncated,
        "request_sha256": hex::encode(req_digest),
        "response_sha256": hex::encode(resp_digest),
        "combined_sha256": combined_sha256,
        "integrity": integrity,
        "truncation_reason": truncation_reason,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_obs_bounded_cases() {
        assert_eq!(
            obs_bounded(&json!(" \t A\x00B\nC\rD\x1fE\x7f中\t "), "unknown", 96),
            "A B C D E\x7f中"
        );
        assert_eq!(obs_bounded(&Value::Null, "unknown", 96), "unknown");
        assert_eq!(obs_bounded(&json!(0), "unknown", 96), "unknown");
        assert_eq!(obs_bounded(&json!(" x\x00y \u{2003}"), "unknown", 3), "x y");
        assert_eq!(obs_bounded(&json!("\x00x\n"), "unknown", -1), " ");
    }

    #[test]
    fn test_la_blackout_parse() {
        let windows = json!([
            {"start": "2099-01-01T10:00:00+08:00", "end": "2099-01-01T12:00:00+08:00", "reason": "demo"}
        ]);
        let parsed = la_parse_blackouts(&windows, &json!({"id": "r1"}), 1_700_000_000.0).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["start"], "2099-01-01T10:00:00+08:00");
    }

    #[test]
    fn test_raw_archive_pack() {
        let req = B64_STANDARD.encode(b"{\"hello\":\"world\"}");
        let resp = B64_STANDARD.encode(b"response bytes");
        let packed = raw_archive_pack(&req, &resp, 1024, true, false).unwrap();
        assert_eq!(packed["integrity"], "complete");
        assert_eq!(packed["compressed_truncated"], false);
    }
}
