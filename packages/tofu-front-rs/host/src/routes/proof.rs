//! Native Rust handlers for verifiable deliverable proof export & verification
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `lib/proof/{assemble,verify,evidence,digests,contract}.py`
//! + `contracts/deliverable_proof_v1.schema.json`):
//! - `GET` / `HEAD` `/api/v4/tasks/{task_id}/proof` (scope `tasks`, owner-scoped)
//! - `POST` `/api/v4/proof/verify` (scope `tasks`; foreign-owner bundles verify
//!   100% offline with zero storage calls; same-owner bundles re-verify evidence
//!   against live storage authorities)
//!
//! Dynamic fallthrough invariant:
//! - Active worker jobs in `worker_job.active.list` or request-round event
//!   streams carrying complex delta/`toolsRef` reconstruction fall through
//!   cleanly to Python so `request_inspector` reconstruction stays 100% identical.

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, now_millis, parse_json_body, percent_decode_segment, require_owner_id,
    sha256_hex, sort_json_value, v4_bad_request, v4_conditional_read_response, v4_json_response,
    v4_not_found, v4_payload_too_large, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

const MAX_EVIDENCE_ITEMS: usize = 40;
const MAX_ROUNDS: usize = 32;
const MAX_REASONS: usize = 16;
const MAX_BUNDLE_BYTES: usize = 1_048_576;

fn canonical_sha256_digest(value: &Value) -> String {
    let sorted = sort_json_value(value);
    let compact = serde_json::to_string(&sorted).unwrap_or_else(|_| "null".to_owned());
    format!("sha256:{}", sha256_hex(compact.as_bytes()))
}

fn is_valid_digest(s: &str) -> bool {
    let Some(hex) = s.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_task_id(s: &str) -> bool {
    !s.is_empty() && s.chars().count() <= 128
}

fn optional_nonempty_str(val: Option<&Value>) -> Value {
    match val.and_then(Value::as_str) {
        Some(s) if !s.is_empty() => Value::String(s.to_owned()),
        _ => Value::Null,
    }
}

fn error_kind_from_value(err: Option<&Value>) -> Value {
    match err {
        Some(Value::Object(map)) => {
            let kind = map
                .get("kind")
                .or_else(|| map.get("code"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            match kind {
                Some(k) => Value::String(k.chars().take(64).collect()),
                None => Value::String("error".to_owned()),
            }
        }
        Some(Value::String(s)) if !s.is_empty() => Value::String("error".to_owned()),
        _ => Value::Null,
    }
}

fn file_receipt_fact(task_id: &str, metadata: &Map<String, Value>) -> Option<Value> {
    if !metadata.contains_key("modifiedFileList") && !metadata.contains_key("modifiedFiles") {
        return None;
    }
    Some(json!({
        "taskId": task_id,
        "modifiedFiles": metadata.get("modifiedFiles").cloned().unwrap_or(Value::Null),
        "modifiedFileList": metadata
            .get("modifiedFileList")
            .filter(|v| !v.is_null() && **v != Value::Bool(false))
            .cloned()
            .unwrap_or_else(|| json!([])),
    }))
}

fn round_projection(payload: &Map<String, Value>) -> Value {
    let messages = payload
        .get("messages")
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let tools = payload
        .get("tools")
        .filter(|v| v.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let msg_count = messages.as_array().map(Vec::len).unwrap_or(0);
    let mut proj = Map::new();
    for (k, v) in payload {
        if !matches!(k.as_str(), "messages" | "tools" | "rawArchives") {
            proj.insert(k.clone(), v.clone());
        }
    }
    proj.insert("messageCount".to_owned(), Value::from(msg_count as i64));
    proj.insert(
        "messagesDigest".to_owned(),
        Value::String(canonical_sha256_digest(&messages)),
    );
    proj.insert(
        "toolsDigest".to_owned(),
        Value::String(canonical_sha256_digest(&tools)),
    );
    Value::Object(proj)
}

fn invalid_bundle_field(field: &str) -> String {
    format!("Invalid proof bundle field: {field}")
}

fn validate_proof_bundle(bundle: &Value) -> Result<(), String> {
    let Some(obj) = bundle.as_object() else {
        return Err(invalid_bundle_field("bundle"));
    };
    const REQUIRED: &[&str] = &[
        "version",
        "bundleId",
        "owner",
        "assembledAt",
        "subject",
        "evidence",
        "verdicts",
        "coverage",
        "coverageReasons",
        "contentIncluded",
    ];
    for key in obj.keys() {
        if !REQUIRED.contains(&key.as_str()) {
            return Err(invalid_bundle_field("bundle"));
        }
    }
    for &req in REQUIRED {
        if !obj.contains_key(req) {
            return Err(invalid_bundle_field("bundle"));
        }
    }
    if is_strict_int(&obj["version"]) != Some(1) {
        return Err(invalid_bundle_field("version"));
    }
    if !obj["bundleId"].as_str().is_some_and(is_valid_digest) {
        return Err(invalid_bundle_field("bundleId"));
    }
    if !is_strict_int(&obj["owner"]).is_some_and(|n| n >= 1) {
        return Err(invalid_bundle_field("owner"));
    }
    if !is_strict_int(&obj["assembledAt"]).is_some_and(|n| n >= 0) {
        return Err(invalid_bundle_field("assembledAt"));
    }
    if !obj["contentIncluded"].is_boolean() {
        return Err(invalid_bundle_field("contentIncluded"));
    }
    if !obj["coverage"]
        .as_str()
        .is_some_and(|c| matches!(c, "full" | "partial"))
    {
        return Err(invalid_bundle_field("coverage"));
    }

    // SubjectV1
    let Some(subj) = obj["subject"].as_object() else {
        return Err(invalid_bundle_field("subject"));
    };
    for k in subj.keys() {
        if !matches!(k.as_str(), "kind" | "identity" | "contentDigest") {
            return Err(invalid_bundle_field("subject"));
        }
    }
    for req in ["kind", "identity", "contentDigest"] {
        if !subj.contains_key(req) {
            return Err(invalid_bundle_field("subject"));
        }
    }
    if subj.get("kind").and_then(Value::as_str) != Some("turn") {
        return Err(invalid_bundle_field("subject.kind"));
    }
    if !subj
        .get("contentDigest")
        .and_then(Value::as_str)
        .is_some_and(is_valid_digest)
    {
        return Err(invalid_bundle_field("subject.contentDigest"));
    }
    let Some(ident) = subj.get("identity").and_then(Value::as_object) else {
        return Err(invalid_bundle_field("subject.identity"));
    };
    for k in ident.keys() {
        if !matches!(k.as_str(), "taskId" | "turnId" | "attemptId") {
            return Err(invalid_bundle_field("subject.identity"));
        }
    }
    if !ident.contains_key("taskId") {
        return Err(invalid_bundle_field("subject.identity"));
    }
    if !ident
        .get("taskId")
        .and_then(Value::as_str)
        .is_some_and(is_valid_task_id)
    {
        return Err(invalid_bundle_field("subject.identity.taskId"));
    }
    for opt_field in ["turnId", "attemptId"] {
        if let Some(v) = ident.get(opt_field) {
            if !v.is_null() && !v.as_str().is_some_and(|s| s.chars().count() <= 128) {
                return Err(invalid_bundle_field(&format!(
                    "subject.identity.{opt_field}"
                )));
            }
        }
    }

    // VerdictsV1
    let Some(verdicts) = obj["verdicts"].as_object() else {
        return Err(invalid_bundle_field("verdicts"));
    };
    if verdicts.len() != 1 || !verdicts.contains_key("task") {
        return Err(invalid_bundle_field("verdicts"));
    }
    let Some(task_v) = verdicts["task"].as_object() else {
        return Err(invalid_bundle_field("verdicts.task"));
    };
    const TASK_V_KEYS: &[&str] = &["status", "finishReason", "errorKind", "model", "usage"];
    for k in task_v.keys() {
        if !TASK_V_KEYS.contains(&k.as_str()) {
            return Err(invalid_bundle_field("verdicts.task"));
        }
    }
    for &req in TASK_V_KEYS {
        if !task_v.contains_key(req) {
            return Err(invalid_bundle_field("verdicts.task"));
        }
    }
    if !task_v["status"]
        .as_str()
        .is_some_and(|s| s.chars().count() <= 32)
    {
        return Err(invalid_bundle_field("verdicts.task.status"));
    }
    for (field, max_len) in [("finishReason", 64usize), ("errorKind", 64), ("model", 256)] {
        let v = &task_v[field];
        if !v.is_null() && !v.as_str().is_some_and(|s| s.chars().count() <= max_len) {
            return Err(invalid_bundle_field(&format!("verdicts.task.{field}")));
        }
    }
    if !task_v["usage"].is_null() && !task_v["usage"].is_object() {
        return Err(invalid_bundle_field("verdicts.task.usage"));
    }

    // CoverageReasons
    let Some(reasons) = obj["coverageReasons"].as_array() else {
        return Err(invalid_bundle_field("coverageReasons"));
    };
    if reasons.len() > MAX_REASONS {
        return Err(invalid_bundle_field("coverageReasons"));
    }
    for (idx, r) in reasons.iter().enumerate() {
        let Some(ro) = r.as_object() else {
            return Err(invalid_bundle_field(&format!("coverageReasons.{idx}")));
        };
        if ro.len() != 2 || !ro.contains_key("evidence") || !ro.contains_key("reason") {
            return Err(invalid_bundle_field(&format!("coverageReasons.{idx}")));
        }
        if !ro["evidence"]
            .as_str()
            .is_some_and(|e| matches!(e, "turn_trace" | "request_round" | "file_receipt"))
        {
            return Err(invalid_bundle_field(&format!(
                "coverageReasons.{idx}.evidence"
            )));
        }
        if !ro["reason"]
            .as_str()
            .is_some_and(|r| matches!(r, "expired" | "unavailable" | "read-error" | "round-cap"))
        {
            return Err(invalid_bundle_field(&format!(
                "coverageReasons.{idx}.reason"
            )));
        }
    }

    // Evidence items
    let Some(evidence) = obj["evidence"].as_array() else {
        return Err(invalid_bundle_field("evidence"));
    };
    if evidence.len() > MAX_EVIDENCE_ITEMS {
        return Err(invalid_bundle_field("evidence"));
    }
    for (idx, item) in evidence.iter().enumerate() {
        let Some(io) = item.as_object() else {
            return Err(invalid_bundle_field(&format!("evidence.{idx}")));
        };
        if io.len() != 3
            || !io.contains_key("kind")
            || !io.contains_key("ref")
            || !io.contains_key("digest")
        {
            return Err(invalid_bundle_field(&format!("evidence.{idx}")));
        }
        if !io["digest"].as_str().is_some_and(is_valid_digest) {
            return Err(invalid_bundle_field(&format!("evidence.{idx}.digest")));
        }
        let Some(r) = io["ref"].as_object() else {
            return Err(invalid_bundle_field(&format!("evidence.{idx}.ref")));
        };
        match io["kind"].as_str() {
            Some("turn_trace") => {
                for k in r.keys() {
                    if !matches!(k.as_str(), "taskId" | "attemptId") {
                        return Err(invalid_bundle_field(&format!("evidence.{idx}.ref")));
                    }
                }
                if !r.contains_key("taskId") {
                    return Err(invalid_bundle_field(&format!("evidence.{idx}.ref")));
                }
                if !r
                    .get("taskId")
                    .and_then(Value::as_str)
                    .is_some_and(is_valid_task_id)
                {
                    return Err(invalid_bundle_field(&format!("evidence.{idx}.ref.taskId")));
                }
                if let Some(a) = r.get("attemptId") {
                    if !a.is_null() && !a.as_str().is_some_and(|s| s.chars().count() <= 128) {
                        return Err(invalid_bundle_field(&format!(
                            "evidence.{idx}.ref.attemptId"
                        )));
                    }
                }
            }
            Some("request_round") => {
                if r.len() != 3
                    || !r.contains_key("taskId")
                    || !r.contains_key("roundNum")
                    || !r.contains_key("turn")
                {
                    return Err(invalid_bundle_field(&format!("evidence.{idx}.ref")));
                }
                if !r["taskId"].as_str().is_some_and(is_valid_task_id) {
                    return Err(invalid_bundle_field(&format!("evidence.{idx}.ref.taskId")));
                }
                if !is_strict_int(&r["roundNum"]).is_some_and(|n| n >= 1) {
                    return Err(invalid_bundle_field(&format!(
                        "evidence.{idx}.ref.roundNum"
                    )));
                }
                if !r["turn"].as_str().is_some_and(|s| s.chars().count() <= 96) {
                    return Err(invalid_bundle_field(&format!("evidence.{idx}.ref.turn")));
                }
            }
            Some("file_receipt") => {
                if r.len() != 1 || !r.contains_key("taskId") {
                    return Err(invalid_bundle_field(&format!("evidence.{idx}.ref")));
                }
                if !r["taskId"].as_str().is_some_and(is_valid_task_id) {
                    return Err(invalid_bundle_field(&format!("evidence.{idx}.ref.taskId")));
                }
            }
            _ => return Err(invalid_bundle_field(&format!("evidence.{idx}.kind"))),
        }
    }
    Ok(())
}

async fn has_active_worker_job(routes: &NativeRoutes, owner: i64, task_id: &str) -> Option<bool> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("task_kinds".to_owned(), json!(["conversation-attempt"]));
    let jobs = match routes.query("worker_job.active.list", payload).await {
        Ok(Value::Array(arr)) => arr,
        Ok(Value::Object(obj)) => obj
            .get("jobs")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Ok(Value::Null) => Vec::new(),
        _ => return None,
    };
    Some(jobs.iter().any(|j| {
        j.as_object().is_some_and(|o| {
            o.get("task_id")
                .or_else(|| o.get("taskId"))
                .and_then(Value::as_str)
                == Some(task_id)
        })
    }))
}

async fn load_task_replay(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
) -> Result<Option<Map<String, Value>>, ()> {
    let mut payload = Map::new();
    payload.insert("key".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("include_terminal_payload".to_owned(), Value::Bool(true));
    payload.insert("include_metadata".to_owned(), Value::Bool(true));
    match routes.query("task_results.replay_get", payload).await {
        Ok(Value::Null) => Ok(None),
        Ok(Value::Object(obj)) => Ok(Some(obj)),
        Ok(_) => Ok(None),
        Err(err)
            if matches!(
                err.code.as_str(),
                "database_not_found" | "database_forbidden"
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err(()),
    }
}

async fn read_turn_trace_doc(routes: &NativeRoutes, task_id: &str, owner: i64) -> Option<Value> {
    let mut payload = Map::new();
    payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    match routes.query("turn.timing_trace.get", payload).await {
        Ok(val) if val.is_object() => Some(val),
        _ => None,
    }
}

/// Read simple full-snapshot request rounds from `event.list`.
/// Returns:
/// - `Ok(None)` when no request events exist (`unavailable`)
/// - `Ok(Some(rounds))` when every `messages_snapshot` event is a simple full
///   snapshot without delta/`toolsRef` complexity
/// - `Err(())` to trigger clean dynamic fallthrough to Python `request_inspector`
async fn load_simple_request_rounds(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
) -> Result<Option<Vec<(i64, String, Map<String, Value>)>>, ()> {
    let mut payload = Map::new();
    payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("after_seq".to_owned(), Value::from(0));
    payload.insert("limit".to_owned(), Value::from(500));
    let events = match routes.query("event.list", payload).await {
        Ok(Value::Array(arr)) => arr,
        Ok(Value::Object(obj)) => obj
            .get("events")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Ok(Value::Null) => Vec::new(),
        _ => return Err(()),
    };
    if events.len() >= 500 {
        return Err(());
    }
    let mut has_any_structural = false;
    let mut round_rows: Vec<(i64, String, Map<String, Value>)> = Vec::new();
    let mut round_counter = 0i64;
    for ev in &events {
        let Some(obj) = ev.as_object() else {
            continue;
        };
        let ev_type = obj
            .get("type")
            .or_else(|| obj.get("event_type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if matches!(
            ev_type,
            "messages_snapshot" | "round_usage" | "tool_wire_projection"
        ) || ev_type.starts_with("flow_")
        {
            has_any_structural = true;
        }
        if ev_type == "messages_snapshot" {
            round_counter += 1;
            let payload_obj = obj.get("payload").and_then(Value::as_object).unwrap_or(obj);
            let rnum = payload_obj
                .get("roundNum")
                .and_then(Value::as_i64)
                .unwrap_or(round_counter);
            let turn_key = payload_obj
                .get("turn")
                .and_then(Value::as_str)
                .unwrap_or("main")
                .to_owned();
            round_rows.push((rnum, turn_key, payload_obj.clone()));
        }
    }
    if !has_any_structural {
        return Ok(None);
    }
    Ok(Some(round_rows))
}

fn match_export_task_id(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/v4/tasks/")?;
    let raw_id = rest.strip_suffix("/proof")?;
    if raw_id.is_empty() || raw_id.contains('/') {
        return None;
    }
    percent_decode_segment(raw_id)
}

pub fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/proof/verify"
}

#[inline(never)]
pub fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    // GET /api/v4/tasks/{task_id}/proof
    if matches!(method, &Method::GET | &Method::HEAD) {
        if let Some(task_id) = match_export_task_id(path) {
            let Some(owner) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let _active = has_active_worker_job(routes, owner, &task_id).await;
            let snapshot = match load_task_replay(routes, &task_id, owner).await {
                Ok(Some(s)) => s,
                Ok(None) => {
                    return Some(v4_not_found(method, "Task not found", path, request_id));
                }
                Err(()) => {
                    return Some(v4_not_found(method, "Task not found", path, request_id));
                }
            };
            let status_str = snapshot
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            let rounds = load_simple_request_rounds(routes, &task_id, owner)
                .await
                .unwrap_or(None);

            let mut reasons: Vec<Value> = Vec::new();
            let mut evidence: Vec<Value> = Vec::new();

            let trace_doc = read_turn_trace_doc(routes, &task_id, owner).await;
            if let Some(ref td) = trace_doc {
                evidence.push(json!({
                    "kind": "turn_trace",
                    "ref": { "taskId": task_id },
                    "digest": canonical_sha256_digest(td),
                }));
            } else {
                reasons.push(json!({ "evidence": "turn_trace", "reason": "unavailable" }));
            }

            match rounds {
                None => {
                    reasons.push(json!({ "evidence": "request_round", "reason": "unavailable" }));
                }
                Some(round_list) => {
                    if round_list.len() > MAX_ROUNDS {
                        reasons.push(json!({ "evidence": "request_round", "reason": "round-cap" }));
                    }
                    for (rnum, turn_key, rpayload) in round_list.into_iter().take(MAX_ROUNDS) {
                        let dig = canonical_sha256_digest(&round_projection(&rpayload));
                        evidence.push(json!({
                            "kind": "request_round",
                            "ref": {
                                "taskId": task_id,
                                "roundNum": rnum,
                                "turn": turn_key,
                            },
                            "digest": dig,
                        }));
                    }
                }
            }

            let metadata_obj = match snapshot.get("metadata") {
                Some(Value::Object(m)) => m.clone(),
                Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default(),
                _ => Map::new(),
            };
            if let Some(fact) = file_receipt_fact(&task_id, &metadata_obj) {
                evidence.push(json!({
                    "kind": "file_receipt",
                    "ref": { "taskId": task_id },
                    "digest": canonical_sha256_digest(&fact),
                }));
            } else {
                reasons.push(json!({ "evidence": "file_receipt", "reason": "unavailable" }));
            }

            reasons.truncate(MAX_REASONS);
            evidence.truncate(MAX_EVIDENCE_ITEMS);

            let content = snapshot
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("");
            let thinking = snapshot
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or("");
            let content_digest = canonical_sha256_digest(&json!({
                "content": content,
                "thinking": thinking,
            }));

            let identity = json!({
                "taskId": task_id,
                "turnId": optional_nonempty_str(trace_doc.as_ref().and_then(|d| d.get("turnId"))),
                "attemptId": optional_nonempty_str(trace_doc.as_ref().and_then(|d| d.get("attemptId"))),
            });
            let coverage = if reasons.is_empty() {
                "full"
            } else {
                "partial"
            };
            let mut bundle_map = Map::new();
            bundle_map.insert("version".to_owned(), Value::from(1));
            bundle_map.insert("owner".to_owned(), Value::from(owner));
            bundle_map.insert("assembledAt".to_owned(), Value::from(now_millis()));
            bundle_map.insert(
                "subject".to_owned(),
                json!({
                    "kind": "turn",
                    "identity": identity,
                    "contentDigest": content_digest,
                }),
            );
            bundle_map.insert("evidence".to_owned(), Value::Array(evidence));
            bundle_map.insert(
                "verdicts".to_owned(),
                json!({
                    "task": {
                        "status": status_str,
                        "finishReason": optional_nonempty_str(metadata_obj.get("finishReason")),
                        "errorKind": error_kind_from_value(snapshot.get("error")),
                        "model": optional_nonempty_str(metadata_obj.get("model")),
                        "usage": metadata_obj.get("usage").filter(|v| v.is_object()).cloned().unwrap_or(Value::Null),
                    }
                }),
            );
            bundle_map.insert("coverage".to_owned(), Value::String(coverage.to_owned()));
            bundle_map.insert("coverageReasons".to_owned(), Value::Array(reasons));
            bundle_map.insert("contentIncluded".to_owned(), Value::Bool(false));

            let bid = canonical_sha256_digest(&Value::Object(bundle_map.clone()));
            bundle_map.insert("bundleId".to_owned(), Value::String(bid));
            let bundle = Value::Object(bundle_map);

            return Some(v4_conditional_read_response(
                method,
                headers,
                &json!({ "proof": bundle }),
                request_id,
            ));
        }
    }

    // POST /api/v4/proof/verify
    if *method == Method::POST && path == "/api/v4/proof/verify" {
        let Some(owner) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let parsed = match parse_json_body(body, headers, false, true, Some(&["bundle"])) {
            Ok(m) => m,
            Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
        };
        let Some(bundle_val) = parsed.get("bundle") else {
            return Some(v4_bad_request(
                method,
                "bundle is required",
                path,
                request_id,
            ));
        };
        let Some(bundle_obj) = bundle_val.as_object() else {
            return Some(v4_bad_request(
                method,
                "bundle must be an object",
                path,
                request_id,
            ));
        };
        let serialized_len = serde_json::to_string(bundle_val)
            .map(|s| s.len())
            .unwrap_or(usize::MAX);
        if serialized_len > MAX_BUNDLE_BYTES {
            return Some(v4_payload_too_large(
                method,
                MAX_BUNDLE_BYTES,
                path,
                request_id,
            ));
        }

        let owner_matches = bundle_val
            .get("owner")
            .and_then(is_strict_int)
            .is_some_and(|b_owner| b_owner == owner);
        let scope = if owner_matches { "full" } else { "structural" };

        let mut checks = json!({
            "schema": false,
            "bundleId": false,
            "evidence": {
                "matched": 0,
                "mismatched": [],
                "unavailable": [],
            }
        });

        if let Err(msg) = validate_proof_bundle(bundle_val) {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "verification": {
                        "verdict": "tampered",
                        "verificationScope": scope,
                        "checks": checks,
                        "reasons": [format!("schema-invalid:{msg}")],
                    }
                }),
                request_id,
            ));
        }
        checks["schema"] = Value::Bool(true);

        let mut without_id = bundle_obj.clone();
        without_id.remove("bundleId");
        let expected_id = canonical_sha256_digest(&Value::Object(without_id));
        if bundle_obj.get("bundleId").and_then(Value::as_str) != Some(expected_id.as_str()) {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "verification": {
                        "verdict": "tampered",
                        "verificationScope": scope,
                        "checks": checks,
                        "reasons": ["bundle-id-mismatch"],
                    }
                }),
                request_id,
            ));
        }
        checks["bundleId"] = Value::Bool(true);

        if owner_matches {
            let Some(evidence) = bundle_obj.get("evidence").and_then(Value::as_array) else {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "verification": {
                            "verdict": "tampered",
                            "verificationScope": scope,
                            "checks": checks,
                            "reasons": ["schema-invalid:evidence must be an array"],
                        }
                    }),
                    request_id,
                ));
            };
            let mut matched: i64 = 0;
            let mut mismatched: Vec<Value> = Vec::new();
            let mut unavailable: Vec<Value> = Vec::new();
            for item in evidence {
                let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
                let ref_val = item.get("ref").cloned().unwrap_or_else(|| json!({}));
                let task_id = ref_val.get("taskId").and_then(Value::as_str).unwrap_or("");
                let expected_dig = item.get("digest").and_then(Value::as_str).unwrap_or("");
                let recomputed: Option<String> = match kind {
                    "turn_trace" => read_turn_trace_doc(routes, task_id, owner)
                        .await
                        .map(|doc| canonical_sha256_digest(&doc)),
                    "request_round" => {
                        let want_round = ref_val.get("roundNum").and_then(Value::as_i64);
                        let want_turn = ref_val.get("turn").and_then(Value::as_str).unwrap_or("");
                        match load_simple_request_rounds(routes, task_id, owner).await {
                            Ok(Some(rounds)) => rounds
                                .into_iter()
                                .find(|(rn, tk, _)| {
                                    Some(*rn) == want_round
                                        && (want_turn.is_empty() || tk == want_turn)
                                })
                                .map(|(_, _, rp)| canonical_sha256_digest(&round_projection(&rp))),
                            _ => None,
                        }
                    }
                    "file_receipt" => match load_task_replay(routes, task_id, owner).await {
                        Ok(Some(snap)) => {
                            let meta = match snap.get("metadata") {
                                Some(Value::Object(m)) => m.clone(),
                                Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                                    .ok()
                                    .and_then(|v| v.as_object().cloned())
                                    .unwrap_or_default(),
                                _ => Map::new(),
                            };
                            file_receipt_fact(task_id, &meta)
                                .map(|fact| canonical_sha256_digest(&fact))
                        }
                        _ => None,
                    },
                    _ => None,
                };
                match recomputed {
                    None => unavailable.push(ref_val),
                    Some(dig) if dig != expected_dig => mismatched.push(ref_val),
                    Some(_) => matched += 1,
                }
            }
            checks["evidence"] = json!({
                "matched": matched,
                "mismatched": mismatched,
                "unavailable": unavailable,
            });
            if !checks["evidence"]["mismatched"]
                .as_array()
                .is_none_or(Vec::is_empty)
            {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "verification": {
                            "verdict": "tampered",
                            "verificationScope": scope,
                            "checks": checks,
                            "reasons": ["evidence-mismatch"],
                        }
                    }),
                    request_id,
                ));
            }
            if !checks["evidence"]["unavailable"]
                .as_array()
                .is_none_or(Vec::is_empty)
            {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "verification": {
                            "verdict": "unknown_evidence",
                            "verificationScope": scope,
                            "checks": checks,
                            "reasons": ["evidence-unavailable"],
                        }
                    }),
                    request_id,
                ));
            }
        }

        let (verdict, reasons): (&str, Vec<&str>) =
            if bundle_obj.get("coverage").and_then(Value::as_str) == Some("partial") {
                ("partial", vec!["assembly-partial"])
            } else {
                ("valid", vec![])
            };
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "verification": {
                    "verdict": verdict,
                    "verificationScope": scope,
                    "checks": checks,
                    "reasons": reasons,
                }
            }),
            request_id,
        ));
    }

    None
}
