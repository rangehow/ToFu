//! Extended pure-domain logic for `lib/conversations/` vertical cutover:
//! - `search.py` query validation & page assembly
//! - `coordinator_tools.py` receipts, worker identity, creation payloads, refusal payloads
//! - `coordinator_workers.py` wait instructions, settled failure extraction, poll validation
//! - `repository.py` snapshot/window/activity/search validation & message slicing
//! - `project_messages.py` segment/index/confirm/consider/view pure logic
//! - `project_coordination.py` record validation, binding views, create/bind validation
//! - `coordinator_reports.py` head transitions & read projection formatting
//! - `settings_store.py` CAS command id
//! - `project_brain.py` / `project_brain_startup.py` decision/watch validation & recovery helpers
//! - `session_control.py` / `restart_resume.py` control validation & resume precheck gates
//! - `coordinator_parallel_evidence.py` index page validation & candidate filtering

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::error::RpcError;
use crate::project_domain::valid_messages;
use crate::restart_session::{
    attempt_view, describe_unknown_effects, lane_tail_verdict, restart_result_row, turn_view,
    unknown_effects_to_review, RESUME_OPERATIONS,
};
use crate::text::{is_truthy, py_json_dumps, sha256_hex, strict_i64};

// ── 1. search.py ───────────────────────────────────────────────────────────

pub fn validate_search_page_query(
    query: &Value,
    cursor: &Value,
    user_id: i64,
    max_chars: usize,
    max_terms: usize,
    page_results: usize,
) -> Result<Value, RpcError> {
    let Some(q) = query.as_str() else {
        return Err(RpcError::bad_request(
            "Search query is too long",
            Some("q".to_owned()),
        ));
    };
    if q.chars().count() > max_chars || q.split_whitespace().count() > max_terms {
        return Err(RpcError::bad_request(
            "Search query is too long",
            Some("q".to_owned()),
        ));
    }
    if q.contains('\0') {
        return Err(RpcError::bad_request(
            "Search query contains NUL",
            Some("q".to_owned()),
        ));
    }
    let normalized = q.trim().to_lowercase();
    if normalized.chars().count() > max_chars {
        return Err(RpcError::bad_request(
            "Search query is too long",
            Some("q".to_owned()),
        ));
    }
    let cursor_str = match cursor {
        Value::Null => None,
        Value::String(s) if s.chars().count() <= 8192 => Some(s.as_str()),
        _ => {
            return Err(RpcError::bad_request(
                "Invalid search cursor",
                Some("cursor".to_owned()),
            ));
        }
    };
    if normalized.chars().count() < 2 {
        return Ok(json!({
            "short": true,
            "empty_page": {
                "items": [],
                "nextCursor": null,
                "coverage": "ready",
                "coverageReasons": [],
            }
        }));
    }
    let mut payload = json!({
        "user_id": user_id,
        "query": normalized,
        "limit": page_results,
        "snippet_radius": 40,
        "page": true,
    });
    if let Some(c) = cursor_str {
        if !c.is_empty() {
            payload
                .as_object_mut()
                .unwrap()
                .insert("cursor".to_owned(), Value::String(c.to_owned()));
        }
    }
    Ok(json!({
        "short": false,
        "normalized": normalized,
        "payload": payload,
    }))
}

pub fn extract_search_hit_ids(page: &Value, page_results: usize) -> Result<Value, RpcError> {
    let Some(obj) = page.as_object() else {
        return Err(RpcError::storage_protocol(
            "Invalid conversation search response",
        ));
    };
    let Some(items) = obj.get("items").and_then(Value::as_array) else {
        return Err(RpcError::storage_protocol(
            "Invalid conversation search response",
        ));
    };
    let hits: Vec<Value> = items.iter().take(page_results).cloned().collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut ids: Vec<String> = Vec::new();
    for hit in &hits {
        if let Some(id_val) = hit.as_object().and_then(|h| h.get("id")) {
            if is_truthy(id_val) {
                let s = crate::projection::value_to_py_str(id_val);
                if seen.insert(s.clone()) {
                    ids.push(s);
                }
            }
        }
    }
    Ok(json!({ "hits": hits, "ids": ids }))
}

pub fn assemble_search_page(
    page: &Value,
    hits: &[Value],
    documents: &[Value],
) -> Result<Value, RpcError> {
    let mut metadata: HashMap<String, &Map<String, Value>> = HashMap::new();
    for doc in documents {
        if let Some(meta) = doc.get("metadata").and_then(Value::as_object) {
            if let Some(id_val) = meta.get("id") {
                let id_s = crate::projection::value_to_py_str(id_val);
                metadata.insert(id_s, meta);
            }
        }
    }
    let mut items: Vec<Value> = Vec::new();
    for hit in hits {
        let Some(hobj) = hit.as_object() else {
            continue;
        };
        let hid = hobj
            .get("id")
            .filter(|v| is_truthy(v))
            .map(crate::projection::value_to_py_str)
            .unwrap_or_default();
        let Some(row) = metadata.get(&hid) else {
            continue;
        };
        let field = hobj
            .get("match_field")
            .filter(|v| is_truthy(v))
            .cloned()
            .unwrap_or_else(|| Value::String("content".to_owned()));
        let turn_id = hobj.get("turn_id").cloned().unwrap_or(Value::Null);
        let ordinal = hobj.get("ordinal").cloned().unwrap_or(Value::Null);
        if !turn_id.is_null() {
            let valid_tid = turn_id.as_str().is_some_and(|s| !s.is_empty());
            let valid_ord = strict_i64(&ordinal).is_some();
            if !valid_tid || !valid_ord {
                return Err(RpcError::storage_protocol(
                    "Invalid conversation search hit turn",
                ));
            }
        }
        let row_id = row
            .get("id")
            .map(crate::projection::value_to_py_str)
            .unwrap_or_default();
        let title: String = row
            .get("title")
            .filter(|v| is_truthy(v))
            .map(crate::projection::value_to_py_str)
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        let snippet = hobj
            .get("snippet")
            .filter(|v| is_truthy(v))
            .map(crate::projection::value_to_py_str)
            .unwrap_or_default();
        let match_ord = if turn_id.is_null() {
            Value::Null
        } else {
            ordinal
        };
        items.push(json!({
            "id": row_id,
            "matchField": field,
            "matchSnippet": snippet,
            "matchRole": hobj.get("role").cloned().unwrap_or(Value::Null),
            "matchTurnId": turn_id,
            "matchTurnOrdinal": match_ord,
            "conversation": {
                "id": row_id,
                "title": title,
                "createdAt": row.get("created_at").and_then(strict_i64).unwrap_or(0),
                "updatedAt": row.get("updated_at").and_then(strict_i64).unwrap_or(0),
                "msgCount": row.get("msg_count").and_then(strict_i64).unwrap_or(0),
                "rev": row.get("rev").and_then(strict_i64).unwrap_or(0),
                "settings": {},
            },
        }));
    }
    let next_cursor = page.get("next_cursor").cloned().unwrap_or(Value::Null);
    let coverage = page
        .get("coverage")
        .filter(|v| is_truthy(v))
        .cloned()
        .unwrap_or_else(|| Value::String("indexing".to_owned()));
    let reasons: Vec<Value> = page
        .get("coverage_reasons")
        .and_then(Value::as_array)
        .map(|a| a.iter().take(8).cloned().collect())
        .unwrap_or_default();
    Ok(json!({
        "items": items,
        "nextCursor": next_cursor,
        "coverage": coverage,
        "coverageReasons": reasons,
    }))
}

// ── 2. coordinator_tools.py ────────────────────────────────────────────────

pub fn summary_assignment_view(view: &Value) -> Value {
    let Some(obj) = view.as_object() else {
        return view.clone();
    };
    let mut result = obj.clone();
    if let Some(exec) = result.get("execution").and_then(Value::as_object) {
        let mut exec_copy = exec.clone();
        if let Some(wr) = exec_copy.get("result").and_then(Value::as_object) {
            let mut wr_copy = wr.clone();
            wr_copy.remove("_bgCommandInjects");
            exec_copy.insert("result".to_owned(), Value::Object(wr_copy));
        }
        result.insert("execution".to_owned(), Value::Object(exec_copy));
    }
    Value::Object(result)
}

pub fn worker_identity(scope: &Value, key: &str) -> (String, String) {
    let arr = json!([
        scope.get("user_id").cloned().unwrap_or(Value::Null),
        scope.get("project_path").cloned().unwrap_or(Value::Null),
        scope.get("conversation_id").cloned().unwrap_or(Value::Null),
        scope
            .get("binding_revision")
            .cloned()
            .unwrap_or(Value::Null),
        key,
    ]);
    let raw = py_json_dumps(&arr, false, true, false);
    let digest = sha256_hex(raw.as_bytes());
    (format!("worker-{}", &digest[..24]), digest)
}

pub fn prepare_worker_create(
    scope: &Value,
    arguments: &Value,
    folder: &Value,
) -> Result<Value, RpcError> {
    let Some(title) = arguments
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 160)
    else {
        return Err(RpcError::value("title must contain 1–160 characters"));
    };
    let Some(key) = arguments
        .get("idempotency_key")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 200)
    else {
        return Err(RpcError::value(
            "idempotency_key must contain 1–200 characters",
        ));
    };
    let (conversation_id, digest) = worker_identity(scope, key);
    let trimmed_title = title.trim();
    let req_raw = py_json_dumps(&json!([digest, trimmed_title]), false, true, false);
    let request_digest = sha256_hex(req_raw.as_bytes());
    let project_path = scope
        .get("project_path")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    let coord_id = scope
        .get("conversation_id")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    let settings = json!({
        "projectPath": project_path,
        "_coordinatorSource": coord_id,
        "_coordinatorCreationKey": digest,
        "_coordinatorCreationRequest": request_digest,
    });
    let mut initial_settings = settings.as_object().unwrap().clone();
    if is_truthy(folder) {
        initial_settings.insert("folderId".to_owned(), folder.clone());
    }
    Ok(json!({
        "conversation_id": conversation_id,
        "digest": digest,
        "trimmed_title": trimmed_title,
        "settings": settings,
        "initial_settings": Value::Object(initial_settings),
        "command_id": format!("coordinator-worker-{digest}"),
        "response": {
            "conversation_id": conversation_id,
            "created_only": true,
            "execution_started": false,
            "project_path": scope.get("project_path").cloned().unwrap_or(Value::Null),
            "next_step": "For work within the current authorized request, use delegate_project_work; it creates and starts its own Worker without a separate per-worker authorization step. This empty conversation grants no execution rights. Use dispatch_project_assignment only for an already-authorized assignment.",
        }
    }))
}

pub fn work_receipt(view: &Value, decision: &str, next_step: &str) -> Value {
    let execution = view.get("execution").and_then(Value::as_object);
    let review = view.get("review").and_then(Value::as_object);
    let result_rev = review
        .and_then(|r| r.get("resultRevision"))
        .or_else(|| execution.and_then(|e| e.get("resultRevision")))
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "assignment_id": view.get("assignmentId").cloned().unwrap_or(Value::Null),
        "conversation_id": view.get("request").and_then(|r| r.get("recipientId")).cloned().unwrap_or(Value::Null),
        "decision": decision,
        "grant_revision": view.get("grantRevision").cloned().unwrap_or(Value::Null),
        "revoked": view.get("revoked").cloned().unwrap_or(Value::Null),
        "result_revision": result_rev,
        "execution_status": execution.and_then(|e| e.get("status")).cloned().unwrap_or(Value::Null),
        "checkpoint_sha": view.get("publication").and_then(|p| p.get("checkpointSha")).cloned().unwrap_or(Value::Null),
        "delivery": view.get("delivery").cloned().unwrap_or(Value::Null),
        "canonical_delivery": view.get("canonicalDelivery").cloned().unwrap_or(Value::Null),
        "next_step": next_step,
    })
}

pub fn review_receipt(view: &Value) -> Value {
    let review = view.get("review").and_then(Value::as_object);
    let decision = review
        .and_then(|r| r.get("decision"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let step = if decision != "accept" {
        "Repair with control_conversation follow_up on the Worker session (its successor links to this result) or delegate_project_work with rework_of {assignmentId, grantRevision, resultRevision} copied from this receipt. Only a rework may supersede an undelivered accept or reject; otherwise the review is immutable."
    } else if view.get("canonicalDelivery").is_some_and(is_truthy) {
        "Recorded as Coordinator judgment, not human acceptance. Delivery is canonical; no publication action is needed for this result."
    } else if view.get("publication").is_some_and(is_truthy) {
        "Publication is asynchronous: poll this assignment_id with wait_s, which waits until its delivery is canonical or held, and confirm canonical_delivery before reporting completion."
    } else {
        "Recorded as Coordinator judgment, not human acceptance. No code is published without checkpoint_sha (the exact delivery.checkpointSha). To publish this accept, repeat it with the same note, the current result_revision and checkpoint_sha."
    };
    let mut receipt = work_receipt(view, decision, step);
    if let Some(counts) = review.and_then(|r| r.get("acceptanceCounts")) {
        if !counts.is_null() {
            let obj = receipt.as_object_mut().unwrap();
            obj.insert("acceptance_counts".to_owned(), counts.clone());
            let unknown = counts.get("unknown").and_then(strict_i64).unwrap_or(0);
            if decision == "accept" && unknown != 0 {
                let ns = obj
                    .get("next_step")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                obj.insert(
                    "next_step".to_owned(),
                    Value::String(format!(
                        "{ns} {unknown} acceptance check(s) are unknown: report them to the human as unverified, never as met."
                    )),
                );
            }
        }
    }
    receipt
}

pub fn refusal_payload(
    name: &str,
    error_str: &str,
    error_type: &str,
    code: Option<&str>,
    details: Option<&Value>,
    execution_started: Option<&Value>,
    recovery: Option<&Value>,
) -> Value {
    let mut out = Map::new();
    let msg = if error_str.is_empty() {
        error_type
    } else {
        error_str
    };
    out.insert("error".to_owned(), Value::String(msg.to_owned()));
    if let Some(c) = code {
        out.insert("code".to_owned(), Value::String(c.to_owned()));
        if let Some(d) = details.filter(|v| v.is_object()) {
            out.insert("details".to_owned(), d.clone());
        }
    }
    let exec_started = match execution_started {
        Some(v) => v.clone(),
        None => {
            if matches!(
                name,
                "dispatch_project_assignment"
                    | "delegate_project_work"
                    | "review_project_work"
                    | "route_to_project"
                    | "poll"
            ) {
                Value::Null
            } else {
                Value::Bool(false)
            }
        }
    };
    out.insert("execution_started".to_owned(), exec_started);
    let rec = match recovery.filter(|v| is_truthy(v)) {
        Some(v) => v.clone(),
        None => Value::String(
            match name {
                "dispatch_project_assignment" => {
                    "Read get_project_assignment before retrying an uncertain dispatch."
                }
                "delegate_project_work" => {
                    "Retry delegate_project_work with unchanged arguments and the same idempotency_key; it reuses any accepted worker."
                }
                "route_to_project" => {
                    "Retry route_to_project with unchanged arguments; it never forwards twice."
                }
                _ => "",
            }
            .to_owned(),
        ),
    };
    out.insert("recovery".to_owned(), rec);
    Value::Object(out)
}

// ── 3. coordinator_workers.py ──────────────────────────────────────────────

const HELD_DELIVERY_STATUSES: &[&str] = &["blocked", "failed", "preserved"];
const USER_ACTION_FIELDS: &[&str] = &[
    "scope",
    "tool",
    "errorCode",
    "requiredAction",
    "modelAction",
    "message",
];

pub fn settled_failure_from_turn(turn: &Value) -> Value {
    let error = turn
        .get("settlement")
        .and_then(|s| s.get("error"))
        .filter(|v| is_truthy(v))
        .or_else(|| {
            turn.get("projection")
                .and_then(|p| p.get("error"))
                .filter(|v| is_truthy(v))
        });
    let Some(err_obj) = error.and_then(Value::as_object) else {
        return Value::Null;
    };
    let mut failure = Map::new();
    for key in ["kind", "detail", "hint"] {
        if let Some(v) = err_obj.get(key).filter(|v| is_truthy(v)) {
            let s: String = crate::projection::value_to_py_str(v)
                .chars()
                .take(1000)
                .collect();
            failure.insert(key.to_owned(), Value::String(s));
        }
    }
    let effects = unknown_effects_to_review(turn);
    if !effects.is_empty() {
        failure.insert("unknownEffects".to_owned(), Value::Array(effects));
    }
    if let Some(ua) = err_obj.get("userAction").and_then(Value::as_object) {
        let mut ua_out = Map::new();
        for &key in USER_ACTION_FIELDS {
            if let Some(s) = ua.get(key).and_then(Value::as_str) {
                ua_out.insert(
                    key.to_owned(),
                    Value::String(s.chars().take(1000).collect()),
                );
            }
        }
        failure.insert("userAction".to_owned(), Value::Object(ua_out));
    }
    if failure.is_empty() {
        Value::Null
    } else {
        Value::Object(failure)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn wait_instruction(
    status: &str,
    settled: &[Value],
    running: &[Value],
    delivering: &[Value],
    unchanged: &[Value],
    named: &HashSet<String>,
    yields: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !settled.is_empty() {
        let mut msg = "workers holds the settlements new since your last poll, each reported once with its whole result. Review that evidence and arrange follow-up work now. Failed/cancelled work is not delivery.".to_owned();
        if settled.iter().any(|row| {
            row.get("assignment_id")
                .and_then(Value::as_str)
                .is_none_or(|id| !named.contains(id))
        }) {
            msg.push_str(" Some of them were not in this poll: they are your Workers too.");
        }
        parts.push(msg);
        if settled.iter().any(|row| {
            row.get("status").and_then(Value::as_str) == Some("completed")
                && !row.get("canonical_delivery").is_some_and(is_truthy)
                && row
                    .get("delivery")
                    .and_then(|d| d.get("status"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| HELD_DELIVERY_STATUSES.contains(&s))
        }) {
            parts.push("A worker with phase held has a blocked, failed or preserved delivery, not canonical: act on its delivery.reason (review_project_work with the exact checkpoint_sha if publication was never requested; for a conflict, delegate_project_work with delivery.conflict.rework as the brief, which names the exact files and settles the held delivery once it lands; rework for a failed gate) or report a cause you cannot resolve.".to_owned());
        }
    }
    if status == "pending_input" {
        parts.insert(0, "New input is waiting for you and arrives right after this result: a human message or steer, a project message, or a background completion. The waiting list names its kind, source and preview. Answer or act on that input first; Workers keep running. Ending a wait for input is not failure.".to_owned());
    } else if status == "timeout" && yields {
        parts.push("Nothing new settled; a timeout is not failure. When every call of this round is a wait like this one, your Turn ends here without another model request: the next settlement or delivery change of these Workers, or a message to you, resumes you with their states.".to_owned());
    } else if status == "timeout" {
        parts.push("Nothing new settled; a timeout is not failure.".to_owned());
    } else if settled.is_empty() {
        parts.push("Nothing new: every Worker you named was already reported.".to_owned());
    }
    if settled
        .iter()
        .any(|row| row.get("phase").and_then(Value::as_str) == Some("needs_decision"))
    {
        parts.push("A worker with phase needs_decision had a call of unknown effect cut off by a restart (error.unknownEffects): check what each named call changed, then control_conversation checkpoint_resume, stop or follow_up that Worker. Nothing resumes it until you decide.".to_owned());
    }
    if settled
        .iter()
        .any(|row| row.get("phase").and_then(Value::as_str) == Some("resuming"))
    {
        parts.push("A worker with phase resuming was interrupted by a restart and resumes from its checkpoint by itself. Do not resume it; its next settlement is reported here.".to_owned());
    }
    if !delivering.is_empty() {
        parts.push("pending.delivering are accepted and publishing without you, not yet canonical; each one's canonical or held delivery is reported here once.".to_owned());
    }
    if !unchanged.is_empty() {
        parts.push("unchanged were already reported: leave them out of later polls.".to_owned());
    }
    if (!running.is_empty() || !delivering.is_empty()) && !yields {
        parts.push("Poll pending.running and pending.delivering again with wait_s to wait for the next settlement; a settlement of any Worker of yours ends that wait.".to_owned());
    }
    parts.join(" ")
}

// ── 4. repository.py ───────────────────────────────────────────────────────

pub fn build_get_document_payload(
    conversation_id: &Value,
    user_id: &Value,
    include_messages: bool,
    message_window: &Value,
    before_sequence: &Value,
    anchor_turn_id: &Value,
    max_window: i64,
) -> Result<Value, RpcError> {
    if !message_window.is_null() {
        let Some(mw) = strict_i64(message_window).filter(|&n| (1..=max_window).contains(&n)) else {
            return Err(RpcError::value(format!(
                "message_window must be between 1 and {max_window}"
            )));
        };
        if !include_messages {
            return Err(RpcError::value(
                "message_window requires include_messages=True",
            ));
        }
        let _ = mw;
    }
    if !before_sequence.is_null() {
        let Some(_) = strict_i64(before_sequence).filter(|&n| n >= 0) else {
            return Err(RpcError::value(
                "before_sequence must be a non-negative integer",
            ));
        };
        if message_window.is_null() {
            return Err(RpcError::value("before_sequence requires message_window"));
        }
    }
    let cid = crate::diagnostic::validate_conversation_id(conversation_id)?;
    let owner = crate::diagnostic::validate_owner_id(user_id)?;
    let mut payload = json!({
        "conv_id": cid,
        "user_id": owner,
        "derive_messages": include_messages,
    });
    let obj = payload.as_object_mut().unwrap();
    if !message_window.is_null() {
        obj.insert("message_window".to_owned(), message_window.clone());
    }
    if !before_sequence.is_null() {
        obj.insert("before_sequence".to_owned(), before_sequence.clone());
    }
    if !anchor_turn_id.is_null() {
        if message_window.is_null() || !before_sequence.is_null() {
            return Err(RpcError::value(
                "anchor_turn_id requires message_window without before_sequence",
            ));
        }
        obj.insert("anchor_turn_id".to_owned(), anchor_turn_id.clone());
    }
    Ok(payload)
}

pub fn validate_anchored_window(
    page: &Value,
    messages: &[Value],
    turn_id: &str,
) -> Result<Value, RpcError> {
    let bad = || RpcError::runtime("anchored conversation window is malformed");
    let pobj = page.as_object().ok_or_else(bad)?;
    if !pobj.contains_key("anchor_sequence") {
        return Err(bad());
    }
    let anchor = match pobj.get("anchor_sequence") {
        Some(Value::Null) => None,
        Some(v) => Some(strict_i64(v).ok_or_else(bad)?),
        None => return Err(bad()),
    };
    let (Some(start), Some(end), Some(total)) = (
        pobj.get("start").and_then(strict_i64),
        pobj.get("end").and_then(strict_i64),
        pobj.get("total_count").and_then(strict_i64),
    ) else {
        return Err(bad());
    };
    if !(0 <= start && start <= end && end <= total) || (end - start) as usize != messages.len() {
        return Err(bad());
    }
    match anchor {
        None => {
            if end != 0 {
                return Err(bad());
            }
        }
        Some(a) => {
            if !(start <= a && a < end) {
                return Err(bad());
            }
            let idx = (a - start) as usize;
            if messages[idx].get("_turnId").and_then(Value::as_str) != Some(turn_id) {
                return Err(bad());
            }
        }
    }
    Ok(json!({ "start": start, "total": total, "anchor": anchor }))
}

pub fn validate_activity_counts_args(
    user_id: &Value,
    updated_at_gte: &Value,
    day_boundaries_ms: &Value,
    created_at_lt: &Value,
    limit: &Value,
    max_intervals: usize,
) -> Result<Value, RpcError> {
    let Some(gte) = strict_i64(updated_at_gte) else {
        return Err(RpcError::value("updated_at_gte must be an integer"));
    };
    let lt = if created_at_lt.is_null() {
        None
    } else {
        Some(
            strict_i64(created_at_lt)
                .ok_or_else(|| RpcError::value("created_at_lt must be an integer"))?,
        )
    };
    let Some(lim) = strict_i64(limit).filter(|&n| (1..=10_000).contains(&n)) else {
        return Err(RpcError::value("limit must be between 1 and 10000"));
    };
    let Some(arr) = day_boundaries_ms.as_array() else {
        return Err(RpcError::value(
            "day_boundaries_ms must be strictly increasing",
        ));
    };
    if arr.len() < 2 || arr.len() > max_intervals + 1 {
        return Err(RpcError::value(
            "day_boundaries_ms must be strictly increasing",
        ));
    }
    let mut bounds: Vec<i64> = Vec::with_capacity(arr.len());
    for v in arr {
        let Some(n) = strict_i64(v) else {
            return Err(RpcError::value(
                "day_boundaries_ms must be strictly increasing",
            ));
        };
        if let Some(&prev) = bounds.last() {
            if prev >= n {
                return Err(RpcError::value(
                    "day_boundaries_ms must be strictly increasing",
                ));
            }
        }
        bounds.push(n);
    }
    let owner = crate::diagnostic::validate_owner_id(user_id)?;
    let mut payload = json!({
        "user_id": owner,
        "updated_at_gte": gte,
        "day_boundaries_ms": bounds,
        "limit": lim,
    });
    if let Some(clt) = lt {
        payload
            .as_object_mut()
            .unwrap()
            .insert("created_at_lt".to_owned(), Value::from(clt));
    }
    Ok(payload)
}

pub fn validate_activity_counts_result(
    result: &Value,
    limit: i64,
    interval_count: usize,
) -> Result<Value, RpcError> {
    let bad = || RpcError::runtime("conversation activity projection is malformed");
    let obj = result.as_object().ok_or_else(bad)?;
    let candidate_count = obj
        .get("candidate_count")
        .and_then(strict_i64)
        .filter(|&n| 0 <= n && n <= limit)
        .ok_or_else(bad)?;
    let counts_arr = obj
        .get("counts")
        .and_then(Value::as_array)
        .ok_or_else(bad)?;
    if counts_arr.len() != interval_count {
        return Err(bad());
    }
    let mut counts: Vec<i64> = Vec::with_capacity(counts_arr.len());
    for c in counts_arr {
        let n = strict_i64(c)
            .filter(|&v| 0 <= v && v <= candidate_count)
            .ok_or_else(bad)?;
        counts.push(n);
    }
    Ok(json!({ "candidate_count": candidate_count, "counts": counts }))
}

pub fn validate_search_ids_args(
    query: &Value,
    user_id: &Value,
    limit: &Value,
) -> Result<Value, RpcError> {
    let Some(q) = query.as_str().filter(|s| !s.trim().is_empty()) else {
        return Ok(Value::Null);
    };
    let Some(lim) = strict_i64(limit) else {
        return Err(RpcError::value("limit must be an integer"));
    };
    if !(1..=1000).contains(&lim) {
        return Err(RpcError::value("limit must be between 1 and 1000"));
    }
    let owner = crate::diagnostic::validate_owner_id(user_id)?;
    Ok(json!({
        "query": q.trim(),
        "user_id": owner,
        "limit": lim,
    }))
}

pub fn validate_search_ids_result(hits: &Value) -> Result<Vec<String>, RpcError> {
    let Some(arr) = hits.as_array() else {
        return Err(RpcError::runtime(
            "conversation search projection is malformed",
        ));
    };
    let mut out = Vec::with_capacity(arr.len());
    for hit in arr {
        let Some(obj) = hit.as_object() else {
            return Err(RpcError::runtime("conversation search hit is malformed"));
        };
        let Some(cid) = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(RpcError::runtime("conversation search hit has no id"));
        };
        out.push(cid.to_owned());
    }
    Ok(out)
}

pub fn validate_repo_search_page_result(page: &Value) -> Result<(), RpcError> {
    let bad_page = || RpcError::runtime("conversation search page is malformed");
    let obj = page.as_object().ok_or_else(bad_page)?;
    let items = obj
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(bad_page)?;
    if !obj.contains_key("next_cursor")
        || !obj.get("incomplete").is_some_and(Value::is_boolean)
        || obj
            .get("next_cursor")
            .is_some_and(|v| !v.is_null() && !v.is_string())
    {
        return Err(bad_page());
    }
    for hit in items {
        let Some(hobj) = hit.as_object() else {
            return Err(RpcError::runtime("conversation search hit is malformed"));
        };
        if !hobj
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return Err(RpcError::runtime("conversation search hit is malformed"));
        }
        let tid = hobj.get("turn_id");
        let ord = hobj.get("ordinal");
        let turn_ok = match tid {
            None | Some(Value::Null) => ord.is_none_or(Value::is_null),
            Some(Value::String(s)) if !s.is_empty() => {
                ord.and_then(strict_i64).is_some_and(|n| n >= 0)
            }
            _ => false,
        };
        if !turn_ok {
            return Err(RpcError::runtime(
                "conversation search hit turn is malformed",
            ));
        }
    }
    Ok(())
}

// ── 5. project_messages.py ─────────────────────────────────────────────────

pub fn validate_mailbox_segment(
    value: &Value,
    binding: &Value,
    number: i64,
    size: usize,
    input_states: &[String],
    decisions: &[String],
    message_chars: usize,
) -> Result<(), RpcError> {
    let bad = || RpcError::storage_integrity("Invalid project mailbox segment");
    let obj = value.as_object().ok_or_else(bad)?;
    if obj.get("binding") != Some(binding)
        || obj.get("segment").and_then(strict_i64) != Some(number)
        || obj.get("sourceRevision").and_then(strict_i64).is_none()
    {
        return Err(bad());
    }
    let messages = obj.get("messages").ok_or_else(bad)?;
    if !valid_messages(messages, input_states, decisions, message_chars) {
        return Err(bad());
    }
    let msg_arr = messages.as_array().ok_or_else(bad)?;
    if msg_arr.len() != size {
        return Err(bad());
    }
    let senders = obj
        .get("senders")
        .and_then(Value::as_object)
        .ok_or_else(bad)?;
    let msg_senders: HashSet<&str> = msg_arr
        .iter()
        .filter_map(|m| m.get("sender").and_then(Value::as_str))
        .collect();
    let seg_senders: HashSet<&str> = senders.keys().map(String::as_str).collect();
    if msg_senders != seg_senders {
        return Err(bad());
    }
    for link in senders.values() {
        let lobj = link.as_object().ok_or_else(bad)?;
        if lobj.get("count").and_then(strict_i64).is_none()
            || lobj.get("cumulative").and_then(strict_i64).is_none()
            || lobj.get("previous").and_then(strict_i64).is_none()
        {
            return Err(bad());
        }
    }
    Ok(())
}

pub fn validate_mailbox_pending_index(value: &Value, binding: &Value) -> Result<(), RpcError> {
    let bad = || RpcError::storage_integrity("Invalid project mailbox pending index");
    let obj = value.as_object().ok_or_else(bad)?;
    if obj.get("binding") != Some(binding) {
        return Err(bad());
    }
    let senders = obj
        .get("senders")
        .and_then(Value::as_object)
        .ok_or_else(bad)?;
    for owned in senders.values() {
        let arr = owned.as_array().ok_or_else(bad)?;
        if arr.iter().any(|p| strict_i64(p).is_none()) {
            return Err(bad());
        }
    }
    Ok(())
}

pub fn compute_sync_pending(
    senders: &Map<String, Value>,
    number: i64,
    size: i64,
    messages: &[Value],
) -> Value {
    let start = number * size;
    let end = start + size;
    let mut observed: HashMap<String, Vec<i64>> = HashMap::new();
    for (i, m) in messages.iter().enumerate() {
        let is_pending = m.get("state").and_then(Value::as_str) == Some("submitted")
            && m.get("decision").is_none_or(Value::is_null);
        if is_pending {
            if let Some(sender) = m.get("sender").and_then(Value::as_str) {
                observed
                    .entry(sender.to_owned())
                    .or_default()
                    .push(start + i as i64);
            }
        }
    }
    let mut updated = Map::new();
    for (sender, owned_val) in senders {
        let kept: Vec<Value> = owned_val
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter(|p| strict_i64(p).is_none_or(|n| !(start <= n && n < end)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if !kept.is_empty() {
            updated.insert(sender.clone(), Value::Array(kept));
        }
    }
    for (sender, obs) in observed {
        let mut combined: Vec<i64> = updated
            .get(&sender)
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(strict_i64).collect())
            .unwrap_or_default();
        combined.extend(obs);
        combined.sort_unstable();
        updated.insert(
            sender,
            Value::Array(combined.into_iter().map(Value::from).collect()),
        );
    }
    let changed = Value::Object(updated.clone()) != Value::Object(senders.clone());
    json!({ "changed": changed, "updated": Value::Object(updated) })
}

#[allow(clippy::too_many_arguments)]
pub fn apply_confirm_messages(
    rows: &[Value],
    wanted_ids: &HashSet<String>,
    task_id: &str,
    round_num: i64,
    turn_id: &str,
    attempt_id: &str,
    now_ms: i64,
    auto_accept_note: &str,
) -> Value {
    let mut out = Vec::with_capacity(rows.len());
    let mut any_changed = false;
    for row in rows {
        let mut copy = row.clone();
        if let Some(obj) = copy.as_object_mut() {
            let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
            let state = obj.get("state").and_then(Value::as_str).unwrap_or("");
            if wanted_ids.contains(id) && state == "submitted" {
                any_changed = true;
                let prev_rev = obj.get("revision").and_then(strict_i64).unwrap_or(0);
                let new_rev = prev_rev + 1;
                obj.insert(
                    "state".to_owned(),
                    Value::String("input_confirmed".to_owned()),
                );
                obj.insert("inputTaskId".to_owned(), Value::String(task_id.to_owned()));
                obj.insert("inputRound".to_owned(), Value::from(round_num + 1));
                obj.insert("inputConfirmedAt".to_owned(), Value::from(now_ms));
                obj.insert("revision".to_owned(), Value::from(new_rev));
                obj.insert("inputTurnId".to_owned(), Value::String(turn_id.to_owned()));
                obj.insert(
                    "inputAttemptId".to_owned(),
                    Value::String(attempt_id.to_owned()),
                );
                if obj.get("decision").is_none_or(Value::is_null) {
                    obj.insert("decision".to_owned(), Value::String("accepted".to_owned()));
                    obj.insert(
                        "decisionNote".to_owned(),
                        Value::String(auto_accept_note.to_owned()),
                    );
                    obj.insert(
                        "decisionTaskId".to_owned(),
                        Value::String(task_id.to_owned()),
                    );
                    obj.insert("consideredAt".to_owned(), Value::from(now_ms));
                    obj.insert("decisionAuto".to_owned(), Value::Bool(true));
                    obj.insert("deliveredRevision".to_owned(), Value::from(new_rev - 1));
                }
            }
        }
        out.push(copy);
    }
    json!({ "changed": any_changed, "rows": out })
}

pub fn validate_consider_args(args: &Value, decisions: &[String]) -> Result<Value, RpcError> {
    let decision = args.get("decision").and_then(Value::as_str);
    let note = args.get("note").and_then(Value::as_str);
    let expected = args.get("expected_revision").and_then(strict_i64);
    let ok = decision.is_some_and(|d| decisions.iter().any(|x| x == d))
        && note.is_some_and(|n| n.chars().count() <= 2048)
        && expected.is_some_and(|e| e >= 1);
    if !ok {
        return Err(RpcError::project_message(
            "Invalid consideration decision/revision",
        ));
    }
    Ok(json!({
        "decision": decision.unwrap(),
        "note": note.unwrap(),
        "expected": expected.unwrap(),
        "message_id": args.get("message_id").cloned().unwrap_or(Value::Null),
    }))
}

pub fn apply_consider_message(
    msg: &Value,
    decision: &str,
    note: &str,
    expected: i64,
    task_id: &str,
    now_ms: i64,
) -> Result<Value, RpcError> {
    let mut copy = msg.clone();
    let Some(obj) = copy.as_object_mut() else {
        return Err(RpcError::project_message("Incoming message not found"));
    };
    if obj.get("decision").and_then(Value::as_str) == Some(decision)
        && obj.get("decisionNote").and_then(Value::as_str) == Some(note)
        && obj.get("decisionTaskId").and_then(Value::as_str) == Some(task_id)
    {
        return Ok(json!({ "changed": false, "message": copy }));
    }
    let rev = obj.get("revision").and_then(strict_i64).unwrap_or(0);
    let auto_match = obj.get("decisionAuto").is_some_and(is_truthy)
        && obj.get("deliveredRevision").and_then(strict_i64) == Some(expected);
    if rev != expected && !auto_match {
        return Err(RpcError::project_message(
            "Message revision changed; read before deciding again",
        ));
    }
    obj.remove("decisionAuto");
    obj.insert("decision".to_owned(), Value::String(decision.to_owned()));
    obj.insert("decisionNote".to_owned(), Value::String(note.to_owned()));
    obj.insert(
        "decisionTaskId".to_owned(),
        Value::String(task_id.to_owned()),
    );
    obj.insert("consideredAt".to_owned(), Value::from(now_ms));
    obj.insert("revision".to_owned(), Value::from(rev + 1));
    Ok(json!({ "changed": true, "message": copy }))
}

// ── 6. project_coordination.py ─────────────────────────────────────────────

pub fn validate_coordination_record(row: &Value, user_id: i64, path: &str) -> Result<(), RpcError> {
    let bad = || RpcError::storage_integrity("Invalid coordination binding");
    let value = row
        .get("value")
        .and_then(Value::as_object)
        .ok_or_else(bad)?;
    if value.get("user_id").and_then(strict_i64) != Some(user_id)
        || value.get("projectPath").and_then(Value::as_str) != Some(path)
        || !value.get("conversationId").is_some_and(Value::is_string)
    {
        return Err(bad());
    }
    Ok(())
}

pub fn validate_coordination_create_args(
    expected_revision: &Value,
    command_id: &Value,
    folder_id: &Value,
) -> Result<(), RpcError> {
    if strict_i64(expected_revision).is_none_or(|n| n < 0) {
        return Err(RpcError::value(
            "expectedRevision must be a non-negative integer",
        ));
    }
    if !command_id
        .as_str()
        .is_some_and(|s| (1..=256).contains(&s.chars().count()))
    {
        return Err(RpcError::value("Idempotency-Key is required"));
    }
    if !folder_id
        .as_str()
        .is_some_and(|s| !s.is_empty() && s.chars().count() <= 256)
    {
        return Err(RpcError::value("folderId is required"));
    }
    Ok(())
}

pub fn validate_coordination_bind_args(
    conversation_id: &Value,
    expected_revision: &Value,
    command_id: &Value,
) -> Result<(), RpcError> {
    let cid_ok = conversation_id
        .as_str()
        .is_some_and(|s| s.chars().count() <= 256 && s == s.trim());
    if !cid_ok {
        return Err(RpcError::value("Invalid conversationId"));
    }
    if strict_i64(expected_revision).is_none_or(|n| n < 0) {
        return Err(RpcError::value(
            "expectedRevision must be a non-negative integer",
        ));
    }
    if !command_id
        .as_str()
        .is_some_and(|s| (1..=256).contains(&s.chars().count()))
    {
        return Err(RpcError::value("Idempotency-Key is required"));
    }
    Ok(())
}

pub fn extract_worker_policy_settings(settings: &Value) -> Value {
    let obj = settings.as_object();
    let get = |k: &str| {
        obj.and_then(|m| m.get(k))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    json!({
        "workerModel": get("workerModel"),
        "fastWorkerModel": get("fastWorkerModel"),
        "reviewerModel": get("reviewerModel"),
        "workerThinkingDepth": get("workerThinkingDepth"),
    })
}

// ── 7. coordinator_reports.py ──────────────────────────────────────────────

pub fn compute_report_head_change(
    original: &Value,
    scope: &Value,
    pointer: &Value,
    read_id: Option<&str>,
) -> Result<Value, RpcError> {
    let scope_rev = scope
        .get("bindingRevision")
        .and_then(strict_i64)
        .unwrap_or(0);
    if !original.is_null() {
        let orig_rev = original
            .get("scope")
            .and_then(|s| s.get("bindingRevision"))
            .and_then(strict_i64)
            .unwrap_or(0);
        if orig_rev > scope_rev {
            return Err(RpcError::permission("Coordinator binding changed"));
        }
    }
    let mut current: Option<Value> = if !original.is_null() && original.get("scope") == Some(scope)
    {
        Some(original.clone())
    } else {
        None
    };
    if !pointer.is_null() {
        let p_ord = pointer.get("ordinal").and_then(strict_i64).unwrap_or(-1);
        match current.as_mut() {
            None => {
                current = Some(json!({
                    "scope": scope,
                    "latest": pointer,
                    "readOrdinal": -1,
                }));
            }
            Some(cur) => {
                let latest = cur.get("latest").cloned().unwrap_or(Value::Null);
                let l_ord = latest.get("ordinal").and_then(strict_i64).unwrap_or(-1);
                if p_ord > l_ord {
                    cur.as_object_mut()
                        .unwrap()
                        .insert("latest".to_owned(), pointer.clone());
                } else if p_ord == l_ord && pointer != &latest {
                    return Err(RpcError::storage_integrity(
                        "Report ordinal has conflicting identity",
                    ));
                }
            }
        }
    } else if let (Some(cur), Some(rid)) = (current.as_mut(), read_id) {
        let latest_tid = cur
            .get("latest")
            .and_then(|l| l.get("turnId"))
            .and_then(Value::as_str);
        if latest_tid == Some(rid) {
            let l_ord = cur
                .get("latest")
                .and_then(|l| l.get("ordinal"))
                .and_then(strict_i64)
                .unwrap_or(-1);
            let r_ord = cur.get("readOrdinal").and_then(strict_i64).unwrap_or(-1);
            cur.as_object_mut()
                .unwrap()
                .insert("readOrdinal".to_owned(), Value::from(r_ord.max(l_ord)));
        }
    }
    match current {
        None => Ok(json!({ "changed": false, "current": null })),
        Some(c) if &c == original => Ok(json!({ "changed": false, "current": c })),
        Some(c) => Ok(json!({ "changed": true, "current": c })),
    }
}

pub fn format_report_read_latest(
    scope: &Value,
    head: &Value,
    turn: &Value,
    translated_limit: usize,
) -> Result<Value, RpcError> {
    let pointer = head.get("latest").unwrap_or(&Value::Null);
    let expected_kind = format!(
        "coordinator_report.{}",
        pointer.get("kind").and_then(Value::as_str).unwrap_or("")
    );
    if turn.get("conversationId") != scope.get("coordinatorId")
        || turn.get("actor").and_then(Value::as_str) != Some("assistant")
        || turn.get("ordinal") != pointer.get("ordinal")
        || turn.get("kind").and_then(Value::as_str) != Some(expected_kind.as_str())
    {
        return Err(RpcError::storage_integrity(
            "Coordinator report message is unavailable",
        ));
    }
    let proj = turn.get("projection").and_then(Value::as_object);
    let content = proj
        .and_then(|p| p.get("content"))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let mut latest = pointer.as_object().cloned().unwrap_or_default();
    latest.insert("content".to_owned(), content);
    let raw_trans = proj
        .and_then(|p| p.get("translatedContent"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let first_part = raw_trans.split("\n\n").next().unwrap_or("");
    let translated = first_part.split_whitespace().collect::<Vec<_>>().join(" ");
    if !translated.is_empty() {
        let clipped = if translated.chars().count() <= translated_limit {
            translated
        } else {
            let mut s: String = translated
                .chars()
                .take(translated_limit.saturating_sub(1))
                .collect();
            s.push('\u{2026}');
            s
        };
        latest.insert("translatedTitle".to_owned(), Value::String(clipped));
    }
    let unread = pointer.get("ordinal").and_then(strict_i64).unwrap_or(-1)
        > head.get("readOrdinal").and_then(strict_i64).unwrap_or(-1);
    Ok(json!({ "latest": Value::Object(latest), "unread": unread }))
}

// ── 8. settings_store.py ───────────────────────────────────────────────────

pub fn settings_command_id(
    conversation_id: &str,
    user_id: i64,
    before: &Value,
    after: &Value,
) -> String {
    let material = py_json_dumps(
        &json!({"before": before, "after": after}),
        true,
        true,
        false,
    );
    let digest = sha256_hex(material.as_bytes());
    format!("conversation-settings:{user_id}:{conversation_id}:{digest}")
}

// ── 9. project_brain.py & project_brain_startup.py ─────────────────────────

pub fn validate_promote_decision(
    decision_id: &str,
    text: &str,
    checker_id: &str,
    checker_version: i64,
    source_conversation_id: &str,
    source_turn_id: &str,
) -> Result<Value, RpcError> {
    let did = decision_id.trim();
    let txt = text.trim();
    let scid = source_conversation_id.trim();
    let stid = source_turn_id.trim();
    if txt.is_empty() {
        return Err(RpcError::value("decision text is required"));
    }
    if scid.is_empty() || stid.is_empty() {
        return Err(RpcError::value(
            "decision source conversation and turn are required",
        ));
    }
    if did.chars().count() > 128
        || txt.chars().count() > 4000
        || scid.chars().count() > 256
        || stid.chars().count() > 256
    {
        return Err(RpcError::value("decision fields exceed their size limits"));
    }
    Ok(json!({
        "decisionId": did,
        "text": txt,
        "checkerRef": { "id": checker_id, "version": checker_version },
        "sourceConversationId": scid,
        "sourceTurnId": stid,
        "latestVerification": null,
    }))
}

pub fn validate_watch_add(
    item_id: &str,
    kind: &str,
    text: &str,
    source_conversation_id: &str,
    now_ms: i64,
) -> Result<Value, RpcError> {
    let k: String = if kind.is_empty() { "concern" } else { kind }
        .chars()
        .take(64)
        .collect();
    let t: String = text.trim().chars().take(4000).collect();
    if t.is_empty() {
        return Err(RpcError::value("watch text is required"));
    }
    let scid: String = source_conversation_id.chars().take(256).collect();
    Ok(json!({
        "id": item_id,
        "kind": k,
        "text": t,
        "status": "active",
        "sourceConversationId": scid,
        "createdAt": now_ms,
        "updatedAt": now_ms,
        "latestResult": null,
    }))
}

pub fn validate_watch_update(
    current: &Value,
    text: Option<&str>,
    status: Option<&str>,
    latest_result: Option<&Value>,
    now_ms: i64,
) -> Result<Value, RpcError> {
    let Some(obj) = current.as_object() else {
        return Err(RpcError::value("watch item not found"));
    };
    let mut item = obj.clone();
    if let Some(t) = text {
        item.insert(
            "text".to_owned(),
            Value::String(t.trim().chars().take(4000).collect()),
        );
    }
    if let Some(s) = status {
        if s != "active" && s != "resolved" {
            return Err(RpcError::value("watch status must be active or resolved"));
        }
        item.insert("status".to_owned(), Value::String(s.to_owned()));
    }
    if let Some(lr) = latest_result.filter(|v| v.is_object()) {
        item.insert("latestResult".to_owned(), lr.clone());
    }
    item.insert("updatedAt".to_owned(), Value::from(now_ms));
    Ok(Value::Object(item))
}

pub fn replayed_task_projection(task: &Value) -> Value {
    let mut out = task.as_object().cloned().unwrap_or_default();
    if let Some(meta) = out.get("metadata").and_then(Value::as_object).cloned() {
        for key in ["finishReason", "streamState", "aborted", "_abort_reason"] {
            if !out.contains_key(key) {
                if let Some(v) = meta.get(key) {
                    out.insert(key.to_owned(), v.clone());
                }
            }
        }
    }
    Value::Object(out)
}

pub fn extract_recovery_active_work(snapshot: &Value) -> Result<Vec<Value>, RpcError> {
    let mut seen: HashSet<(i64, String, String)> = HashSet::new();
    let mut out: Vec<Value> = Vec::new();
    let projects = snapshot
        .get("projects")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for project in projects {
        let owner_user_id = project.get("ownerUserId").and_then(strict_i64).unwrap_or(0);
        let project_key = project
            .get("projectKey")
            .and_then(Value::as_str)
            .unwrap_or("");
        if owner_user_id == 0 || project_key.is_empty() {
            return Err(RpcError::runtime("Malformed Project Brain recovery scope"));
        }
        let work_items = project
            .get("workItems")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for work in work_items {
            if work.get("status").and_then(Value::as_str) != Some("active") {
                continue;
            }
            let work_id = work.get("id").and_then(Value::as_str).unwrap_or("");
            let task_id = work.get("taskId").and_then(Value::as_str).unwrap_or("");
            let key = (owner_user_id, project_key.to_owned(), work_id.to_owned());
            if seen.insert(key) {
                out.push(json!({
                    "owner_user_id": owner_user_id,
                    "project_key": project_key,
                    "work_id": work_id,
                    "task_id": task_id,
                }));
            }
        }
    }
    Ok(out)
}

pub fn recovery_finish_summary(status: &str, error_val: &Value) -> String {
    match status {
        "cancelled" => "Execution was cancelled before server restart recovery.".to_owned(),
        "completed" => "Execution completed before server restart recovery.".to_owned(),
        _ => {
            if is_truthy(error_val) {
                crate::projection::value_to_py_str(error_val)
            } else {
                "Execution lacked verified completion before server restart.".to_owned()
            }
        }
    }
}

// ── 10. session_control.py & restart_resume.py ─────────────────────────────

const CONTROL_ACTIONS: &[&str] = &[
    "continue",
    "checkpoint_resume",
    "regenerate",
    "stop",
    "hold",
    "resume",
    "follow_up",
];

pub fn validate_control_session_args(arguments: &Value) -> Result<Value, RpcError> {
    let req_text = |name: &str| -> Result<String, RpcError> {
        arguments
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| RpcError::value(format!("{name} is required")))
    };
    let action = req_text("action")?;
    if !CONTROL_ACTIONS.contains(&action.as_str()) {
        return Err(RpcError::value(
            "action must be continue, checkpoint_resume, regenerate, stop, hold, resume, follow_up or set_model",
        ));
    }
    if arguments.get("attachments").is_some_and(is_truthy) && action != "follow_up" {
        return Err(RpcError::value(
            "attachments go with a follow_up instruction only",
        ));
    }
    let turn_id = req_text("turn_id")?;
    let attempt_id = req_text("attempt_id")?;
    let key = req_text("idempotency_key")?;
    let expected = arguments
        .get("expected_revision")
        .cloned()
        .unwrap_or(Value::Null);
    if !matches!(action.as_str(), "stop" | "hold") && strict_i64(&expected).is_none_or(|n| n < 1) {
        return Err(RpcError::value(
            "expected_revision must be the observed Turn projectionRevision",
        ));
    }
    Ok(json!({
        "action": action,
        "turn_id": turn_id,
        "attempt_id": attempt_id,
        "key": key,
        "expected": expected,
    }))
}

pub fn shape_control_session_receipt(
    conversation_id: &str,
    action: &str,
    command_id: &str,
    result: &Value,
    hold_next_step: &str,
) -> Value {
    let turn = result
        .get("turn")
        .filter(|v| is_truthy(v))
        .map(turn_view)
        .unwrap_or(Value::Null);
    let attempt = result
        .get("attempt")
        .filter(|v| is_truthy(v))
        .map(attempt_view)
        .unwrap_or(Value::Null);
    let mut receipt = Map::new();
    if let Some(obj) = result.as_object() {
        for key in [
            "aborted",
            "attemptId",
            "status",
            "alreadyTerminal",
            "cancelled",
            "dispatchWithdrawal",
            "queueId",
            "deletedTurnIds",
            "conversationRevision",
        ] {
            if let Some(v) = obj.get(key) {
                receipt.insert(key.to_owned(), v.clone());
            }
        }
    }
    let next_step = if action == "hold" {
        hold_next_step
    } else {
        "Read get_conversation_status to observe execution; acceptance is not completion."
    };
    json!({
        "conversation_id": conversation_id,
        "action": action,
        "command_id": command_id,
        "turn": turn,
        "attempt": attempt,
        "idempotent_replay": result.get("idempotentReplay").is_some_and(is_truthy),
        "receipt": Value::Object(receipt),
        "next_step": next_step,
    })
}

pub fn resume_conversation_precheck(
    owner: &Value,
    conversation_id: &str,
    turn: &Value,
    later: &[Value],
    attempt: &Value,
    expected_attempt_id: Option<&str>,
) -> Value {
    let tid = turn.get("turnId").cloned().unwrap_or(Value::Null);
    let aid = turn.get("currentAttemptId").cloned().unwrap_or(Value::Null);
    let lane = turn.get("laneId").and_then(Value::as_str).unwrap_or("main");
    let skip = |reason: String, outcome: &str, disp: Option<&str>, sup: &Value| {
        json!({
            "ok": false,
            "result": restart_result_row(owner, conversation_id, outcome, &reason, disp, &tid, &aid, &Value::Null, sup),
        })
    };
    if !lane.is_empty() && lane != "main" {
        return skip(
            format!("it runs on lane {lane}, not the main lane"),
            "not_resumed",
            None,
            &Value::Null,
        );
    }
    if let Some(exp) = expected_attempt_id {
        if !exp.is_empty() && aid.as_str() != Some(exp) {
            let aid_s = crate::projection::value_to_py_str(&aid);
            return skip(
                format!("already continued in Attempt {aid_s}"),
                "not_resumed",
                Some("already_continued"),
                &Value::Null,
            );
        }
    }
    let status = turn.get("status").and_then(Value::as_str);
    if status != Some("interrupted") {
        let s = turn
            .get("status")
            .map(crate::projection::value_to_py_str)
            .unwrap_or_else(|| "None".to_owned());
        return skip(
            format!("its Turn is {s}, not interrupted"),
            "not_resumed",
            Some("not_interrupted"),
            &Value::Null,
        );
    }
    let settlement = turn.get("settlement").and_then(Value::as_object);
    let cause = settlement
        .and_then(|s| s.get("cause"))
        .and_then(Value::as_str);
    if cause != Some("server_restart") {
        let c = cause
            .filter(|s| !s.is_empty())
            .unwrap_or("an unknown cause");
        return skip(
            format!("interrupted by {c}, not by the restart"),
            "not_resumed",
            Some("not_interrupted"),
            &Value::Null,
        );
    }
    if attempt.is_null() {
        return json!({ "ok": true, "need_attempt": true });
    }
    let settled_at =
        attempt
            .get("settledAt")
            .and_then(|v| if v.is_boolean() { None } else { v.as_f64() });
    let verdict = lane_tail_verdict(later, settled_at);
    if let Some(sup) = verdict.get("supersededBy").filter(|v| !v.is_null()) {
        let how = if verdict.get("queued") == Some(&Value::Bool(true)) {
            "queued"
        } else {
            "newer"
        };
        let sup_s = crate::projection::value_to_py_str(sup);
        return skip(
            format!("superseded by {how} input {sup_s}"),
            "superseded",
            None,
            sup,
        );
    }
    let review = unknown_effects_to_review(turn);
    if !review.is_empty() {
        return skip(
            describe_unknown_effects(&review),
            "not_resumed",
            None,
            &Value::Null,
        );
    }
    let options: Vec<&Value> = settlement
        .and_then(|s| s.get("resumeOptions"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|o| o.is_object()).collect())
        .unwrap_or_default();
    let offered: Vec<String> = options
        .iter()
        .map(|o| {
            o.get("operation")
                .map(crate::projection::value_to_py_str)
                .unwrap_or_else(|| "None".to_owned())
        })
        .collect();
    if offered.iter().any(|op| op == "answer_guidance") {
        return skip(
            "waiting for the owner\u{2019}s answer to its question (answer_guidance)".to_owned(),
            "not_resumed",
            None,
            &Value::Null,
        );
    }
    let chosen = options.into_iter().find(|o| {
        o.get("operation")
            .and_then(Value::as_str)
            .is_some_and(|op| RESUME_OPERATIONS.contains(&op))
    });
    let Some(option) = chosen else {
        let joined = if offered.is_empty() {
            "nothing".to_owned()
        } else {
            offered.join(", ")
        };
        return skip(
            format!("only {joined} is offered; regenerate would redo the work"),
            "not_resumed",
            None,
            &Value::Null,
        );
    };
    let Some(config) = attempt.get("config").and_then(Value::as_object) else {
        return skip(
            "its accepted execution config is unavailable".to_owned(),
            "not_resumed",
            None,
            &Value::Null,
        );
    };
    if config.get("autopilot") == Some(&Value::Bool(true)) {
        return json!({
            "ok": true,
            "need_dispatch_check": true,
            "option": option,
            "post_dispatch_skip": restart_result_row(
                owner, conversation_id, "not_resumed",
                "a Goal run owns it; Goal continuity resumes it",
                Some("handed_off"), &tid, &aid, &Value::Null, &Value::Null
            ),
        });
    }
    if ["activeFlow", "flowDefinition", "flowBuiltin", "flowId"]
        .iter()
        .any(|k| config.get(*k).is_some_and(is_truthy))
    {
        return json!({
            "ok": true,
            "need_dispatch_check": true,
            "option": option,
            "post_dispatch_skip": restart_result_row(
                owner, conversation_id, "not_resumed",
                "a Flow run owns it; Flow runs resume on request (orchestration continuity)",
                None, &tid, &aid, &Value::Null, &Value::Null
            ),
        });
    }
    json!({
        "ok": true,
        "need_dispatch_check": true,
        "option": option,
        "post_dispatch_skip": null,
    })
}

// ── 11. coordinator_parallel_evidence.py ───────────────────────────────────

pub fn validate_parallel_index_page(
    page: &Value,
    repo_key: &str,
    page_rows_limit: usize,
) -> Result<Vec<String>, RpcError> {
    let Some(arr) = page.as_array() else {
        return Err(RpcError::value("Invalid parallel-request page"));
    };
    if arr.len() > page_rows_limit {
        return Err(RpcError::value("Invalid parallel-request page"));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut previous: Option<String> = None;
    let mut ids: Vec<String> = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(item) = entry.get("value").and_then(Value::as_object) else {
            return Err(RpcError::value(
                "Invalid parallel-request index identity/order",
            ));
        };
        let Some(seq) = item
            .get("sequence")
            .and_then(strict_i64)
            .filter(|&n| n >= 1)
        else {
            return Err(RpcError::value(
                "Invalid parallel-request index identity/order",
            ));
        };
        let expected = format!("{repo_key}:indexes:assignments:order:{seq:020}");
        let entry_key = entry.get("key").and_then(Value::as_str).unwrap_or("");
        let Some(ident) = item.get("id").and_then(Value::as_str) else {
            return Err(RpcError::value(
                "Invalid parallel-request index identity/order",
            ));
        };
        if entry_key != expected
            || previous.as_deref().is_some_and(|p| expected.as_str() >= p)
            || !seen.insert(ident.to_owned())
        {
            return Err(RpcError::value(
                "Invalid parallel-request index identity/order",
            ));
        }
        previous = Some(expected);
        ids.push(ident.to_owned());
    }
    Ok(ids)
}

#[allow(clippy::too_many_arguments)]
pub fn filter_parallel_candidates(
    page: &[Value],
    doc_sequences: &Map<String, Value>,
    records: &Map<String, Value>,
    repo_owner: i64,
    repo_project: &str,
    scope: &Value,
    latest_id: &Value,
    tenant_id: &Value,
    board_keys: &HashSet<String>,
) -> Result<Vec<Value>, RpcError> {
    let mut candidates = Vec::new();
    for entry in page {
        let item = entry.get("value").and_then(Value::as_object);
        let ident = item
            .and_then(|v| v.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let entry_seq = item.and_then(|v| v.get("sequence")).and_then(strict_i64);
        let row = records.get(ident).filter(|v| !v.is_null());
        let doc_seq = doc_sequences.get(ident).and_then(strict_i64);
        let Some(row) = row else {
            return Err(RpcError::value(
                "Parallel-request index lost assignment evidence",
            ));
        };
        if doc_seq != entry_seq {
            return Err(RpcError::value(
                "Parallel-request index lost assignment evidence",
            ));
        }
        let req = row.get("request").and_then(Value::as_object);
        let grant = row.get("grant").and_then(Value::as_object);
        let (Some(r), Some(g)) = (req, grant) else {
            continue;
        };
        let delegation = r.get("delegation").and_then(Value::as_object);
        let budget = delegation
            .and_then(|d| d.get("policy"))
            .and_then(|p| p.get("requestBudgetId"))
            .filter(|v| is_truthy(v));
        let Some(budget_val) = budget else {
            continue;
        };
        if budget_val == latest_id
            || g.get("owner").and_then(strict_i64) != Some(repo_owner)
            || g.get("tenant") != Some(tenant_id)
            || r.get("projectPath").and_then(Value::as_str) != Some(repo_project)
            || r.get("coordinatorId") != scope.get("coordinatorId")
            || g.get("bindingRevision") != scope.get("bindingRevision")
            || r.get("profile")
                .and_then(|p| p.get("mode"))
                .and_then(Value::as_str)
                == Some("coordinator")
        {
            continue;
        }
        let has_key = r
            .get("boardTaskKeys")
            .and_then(Value::as_array)
            .is_some_and(|ks| {
                ks.iter()
                    .filter_map(Value::as_str)
                    .any(|k| board_keys.contains(k))
            });
        if !has_key {
            continue;
        }
        let attempt_id = delegation
            .and_then(|d| d.get("attemptId"))
            .cloned()
            .unwrap_or(Value::Null);
        candidates.push(json!([ident, budget_val, attempt_id]));
    }
    Ok(candidates)
}

// ── 12. coordinator_progress.py / progress_evidence.py / coordinator_workers.py ──

pub fn assignment_problem_check(
    assignment: &Value,
    project: &str,
    owner: i64,
    scope: &Value,
    revision: Option<&Value>,
    active_statuses: &HashSet<String>,
) -> Option<String> {
    let request = assignment.get("request").and_then(Value::as_object);
    let grant = assignment.get("grant").and_then(Value::as_object);
    let req_project = request
        .and_then(|r| r.get("projectPath"))
        .and_then(Value::as_str);
    let req_coord = request.and_then(|r| r.get("coordinatorId"));
    let grant_owner = grant.and_then(|g| g.get("owner")).and_then(strict_i64);
    let grant_binding_rev = grant.and_then(|g| g.get("bindingRevision"));
    if req_project != Some(project)
        || req_coord != scope.get("coordinatorId")
        || grant_owner != Some(owner)
        || grant_binding_rev != scope.get("bindingRevision")
    {
        return Some("belongs to another Coordinator, project or binding revision".to_owned());
    }
    if grant.and_then(|g| g.get("revoked")).is_some_and(is_truthy) {
        return Some("is revoked".to_owned());
    }
    if let Some(rev) = revision {
        let actual_rev = grant
            .and_then(|g| g.get("revision"))
            .unwrap_or(&Value::Null);
        if actual_rev != rev {
            return Some(format!(
                "is at revision {}, not the pinned revision {}",
                crate::projection::value_to_py_str(actual_rev),
                crate::projection::value_to_py_str(rev),
            ));
        }
    }
    let status = assignment
        .get("execution")
        .and_then(|e| e.get("status"))
        .unwrap_or(&Value::Null);
    let status_ok = status.as_str().is_some_and(|s| active_statuses.contains(s));
    if !status_ok {
        let label = if is_truthy(status) {
            crate::projection::value_to_py_str(status)
        } else {
            "not started".to_owned()
        };
        return Some(format!("is not running (status {label})"));
    }
    None
}

pub fn delegation_task_candidates(
    tasks: &[Value],
    keys: &[String],
    task_keys: Option<&HashSet<String>>,
    title: &str,
    assignment_id: &str,
) -> Vec<Value> {
    let mut title_counts: HashMap<String, usize> = HashMap::new();
    for row in tasks {
        if let Some(t) = row.get("title").and_then(Value::as_str) {
            *title_counts.entry(t.to_owned()).or_insert(0) += 1;
        }
    }
    let open = |row: &Value| {
        matches!(
            row.get("status").and_then(Value::as_str),
            Some("pending" | "in_progress")
        )
    };
    let candidates: Vec<&Value> = if let Some(wanted) = task_keys.filter(|s| !s.is_empty()) {
        tasks
            .iter()
            .zip(keys.iter())
            .filter(|(row, key)| wanted.contains(key.as_str()) && open(row))
            .map(|(row, _)| row)
            .collect()
    } else {
        let matches: Vec<&Value> = tasks
            .iter()
            .zip(keys.iter())
            .filter(|(row, _)| row.get("title").and_then(Value::as_str) == Some(title) && open(row))
            .map(|(row, _)| row)
            .collect();
        if matches.len() == 1 {
            matches
        } else {
            Vec::new()
        }
    };
    let target_blocker = json!({"kind": "active_dispatch", "assignmentId": assignment_id});
    candidates
        .into_iter()
        .filter(|row| {
            let t = row.get("title").and_then(Value::as_str).unwrap_or("");
            if title_counts.get(t).copied().unwrap_or(0) != 1 {
                return false;
            }
            if row.get("status").and_then(Value::as_str) == Some("in_progress")
                && row.get("blocker") == Some(&target_blocker)
            {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

pub fn extract_last_evidence_ms(row: &Value, attempt: &Value, turn: &Value) -> Option<i64> {
    let execution = row.get("execution").and_then(Value::as_object);
    let attempt_id = execution
        .and_then(|e| e.get("attemptId"))
        .filter(|v| is_truthy(v));
    let recipient = row.get("request").and_then(|r| r.get("recipientId"));
    let mut stamps: Vec<i64> = Vec::new();
    if let Some(aid) = attempt_id {
        let exec_turn_id = execution
            .and_then(|e| e.get("turnId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        let att_obj = attempt.as_object()?;
        if att_obj.get("attemptId") != Some(aid)
            || att_obj.get("turnId").and_then(Value::as_str) != Some(exec_turn_id)
            || att_obj.get("conversationId") != recipient
        {
            return None;
        }
        for field in ["createdAt", "startedAt", "settledAt"] {
            if let Some(v) = att_obj.get(field).and_then(strict_i64) {
                if v > 0 {
                    stamps.push(v);
                }
            }
        }
        if att_obj.get("turnId").is_some_and(is_truthy) {
            let turn_obj = turn.as_object()?;
            if turn_obj.get("turnId").and_then(Value::as_str) != Some(exec_turn_id)
                || turn_obj.get("conversationId") != recipient
                || turn_obj.get("actor").and_then(Value::as_str) != Some("assistant")
            {
                return None;
            }
            for field in ["createdAt", "updatedAt"] {
                if let Some(v) = turn_obj.get(field).and_then(strict_i64) {
                    if v > 0 {
                        stamps.push(v);
                    }
                }
            }
        }
    } else {
        if let Some(exec_val) = row.get("execution") {
            if !exec_val.is_null() {
                return None;
            }
        }
        if stamps.is_empty() {
            if let Some(created) = row.get("grant").and_then(|g| g.get("createdAt")) {
                if !created.is_boolean() {
                    if let Some(n) = created.as_f64() {
                        if n > 0.0 {
                            stamps.push((n * 1000.0) as i64);
                        }
                    }
                }
            }
        }
    }
    stamps.into_iter().max()
}

pub fn plan_progress_links(
    tasks: &[Value],
    keys: &[String],
    records: &[Value],
    work_evidence: &Value,
    hydrate: bool,
) -> Value {
    let mut history: HashMap<String, &Value> = HashMap::new();
    for rec in records {
        if let Some(k) = rec
            .get("key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            history.insert(k.to_owned(), rec);
        }
    }
    let mut work: HashMap<String, &Value> = HashMap::new();
    let mut groups: Vec<&Value> = Vec::new();
    if work_evidence.is_object() {
        groups.push(work_evidence);
        if let Some(extra) = work_evidence
            .get("additionalRequests")
            .and_then(Value::as_array)
        {
            groups.extend(extra.iter());
        }
    }
    for group in groups {
        if let Some(rows) = group.get("rows").and_then(Value::as_array) {
            for row in rows {
                if let Some(tkeys) = row.get("taskKeys").and_then(Value::as_array) {
                    for tk in tkeys {
                        if let Some(s) = tk.as_str() {
                            work.entry(s.to_owned()).or_insert(row);
                        }
                    }
                }
            }
        }
    }
    let mut links: Vec<Value> = Vec::new();
    let mut uses: Map<String, Value> = Map::new();
    let mut open_ids: Vec<Value> = Vec::new();
    let mut open_seen: HashSet<String> = HashSet::new();
    for (task, task_key) in tasks.iter().zip(keys.iter()) {
        let rec = history.get(task_key.as_str()).copied();
        let blocker = task.get("blocker").and_then(Value::as_object);
        let blocker_id = blocker
            .filter(|b| b.get("kind").and_then(Value::as_str) == Some("active_dispatch"))
            .and_then(|b| b.get("assignmentId"))
            .filter(|v| is_truthy(v));
        let work_row = work.get(task_key.as_str()).copied();
        let work_aid = work_row
            .and_then(|w| w.get("assignmentId"))
            .filter(|v| is_truthy(v));
        let hist_aid = rec
            .and_then(|r| r.get("lastAssignmentId"))
            .filter(|v| is_truthy(v));
        let assignment_id = blocker_id.or(work_aid).or(hist_aid);
        let source = if assignment_id == blocker_id && blocker_id.is_some() {
            Value::String("active_dispatch".to_owned())
        } else if assignment_id == work_aid && work_aid.is_some() {
            Value::String("board_key".to_owned())
        } else if assignment_id.is_some() {
            Value::String("history".to_owned())
        } else {
            Value::Null
        };
        let is_open = matches!(
            task.get("status").and_then(Value::as_str),
            Some("pending" | "in_progress")
        );
        if hydrate && is_open {
            if let Some(aid) = assignment_id.and_then(Value::as_str) {
                let prev = uses.get(aid).and_then(Value::as_i64).unwrap_or(0);
                uses.insert(aid.to_owned(), Value::from(prev + 1));
                if open_seen.insert(aid.to_owned()) {
                    open_ids.push(Value::String(aid.to_owned()));
                }
            }
        }
        links.push(json!({
            "task": task,
            "taskKey": task_key,
            "assignmentId": assignment_id.cloned().unwrap_or(Value::Null),
            "source": source,
            "workRow": work_row.cloned().unwrap_or(Value::Null),
        }));
    }
    json!({
        "links": links,
        "uses": Value::Object(uses),
        "openIds": open_ids,
    })
}

pub fn format_worker_snapshot_row(identity: &str, view: &Value) -> Value {
    let execution = view.get("execution").and_then(Value::as_object);
    let result = execution
        .and_then(|e| e.get("result"))
        .and_then(Value::as_object);
    let content = result
        .and_then(|r| r.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let recipient = view
        .get("request")
        .and_then(|r| r.get("recipientId"))
        .cloned()
        .unwrap_or(Value::Null);
    let status = if view.get("revoked").is_some_and(is_truthy) {
        Value::String("cancelled".to_owned())
    } else {
        execution
            .and_then(|e| e.get("status"))
            .cloned()
            .unwrap_or_else(|| Value::String("queued".to_owned()))
    };
    let mut row = json!({
        "assignment_id": identity,
        "conversation_id": recipient,
        "task_id": execution.and_then(|e| e.get("taskId")).cloned().unwrap_or(Value::Null),
        "turn_id": execution.and_then(|e| e.get("turnId")).cloned().unwrap_or(Value::Null),
        "attempt_id": execution.and_then(|e| e.get("attemptId")).cloned().unwrap_or(Value::Null),
        "result_revision": execution.and_then(|e| e.get("resultRevision")).cloned().unwrap_or(Value::Null),
        "delivery": view.get("delivery").cloned().unwrap_or(Value::Null),
        "canonical_delivery": view.get("canonicalDelivery").cloned().unwrap_or(Value::Bool(false)),
        "publication_requested": view.get("publication").is_some_and(is_truthy),
        "review": view.get("review").cloned().unwrap_or(Value::Null),
        "status": status,
        "result": content,
    });
    let phase = crate::restart_session::worker_phase(&row);
    row.as_object_mut()
        .unwrap()
        .insert("phase".to_owned(), Value::String(phase.to_owned()));
    row
}

pub fn format_worker_settlement_row(identity: &str, view: &Value) -> Value {
    let execution = view.get("execution").and_then(Value::as_object);
    let status = if view.get("revoked").is_some_and(is_truthy) {
        Value::String("cancelled".to_owned())
    } else {
        execution
            .and_then(|e| e.get("status"))
            .cloned()
            .unwrap_or_else(|| Value::String("queued".to_owned()))
    };
    json!({
        "assignment_id": identity,
        "task_id": execution.and_then(|e| e.get("taskId")).cloned().unwrap_or(Value::Null),
        "attempt_id": execution.and_then(|e| e.get("attemptId")).cloned().unwrap_or(Value::Null),
        "result_revision": execution.and_then(|e| e.get("resultRevision")).cloned().unwrap_or(Value::Null),
        "status": status,
        "review": view.get("review").cloned().unwrap_or(Value::Null),
        "delivery": view.get("delivery").cloned().unwrap_or(Value::Null),
        "canonical_delivery": view.get("canonicalDelivery").cloned().unwrap_or(Value::Bool(false)),
        "publication_requested": view.get("publication").is_some_and(is_truthy),
    })
}

pub fn finalize_worker_wait_summary(
    rows: &[Value],
    fresh_ids: &HashSet<String>,
    named_ids: &HashSet<String>,
    outcome: &str,
    is_loop: bool,
) -> Value {
    let mut running: Vec<String> = Vec::new();
    let mut delivering: Vec<String> = Vec::new();
    let mut held: Vec<String> = Vec::new();
    let mut unchanged: Vec<String> = Vec::new();
    for row in rows {
        let aid = row
            .get("assignment_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let phase = crate::restart_session::worker_phase(row);
        match phase {
            "running" => running.push(aid),
            "delivering" => delivering.push(aid),
            "on_hold" => held.push(aid),
            _ => {
                if named_ids.contains(&aid) && !fresh_ids.contains(&aid) {
                    unchanged.push(aid);
                }
            }
        }
    }
    let has_pending = !running.is_empty() || !delivering.is_empty();
    let mut status = if outcome == "timeout" && fresh_ids.is_empty() {
        "timeout"
    } else if outcome == "pending_input" && has_pending {
        "pending_input"
    } else if has_pending {
        "progress"
    } else {
        "settled"
    };
    if is_loop && matches!(outcome, "timeout" | "pending_input") {
        status = outcome;
    }
    json!({
        "running": running,
        "delivering": delivering,
        "held": held,
        "unchanged": unchanged,
        "status": status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_query_validation_and_short_return() {
        let short = validate_search_page_query(&json!("a"), &Value::Null, 1, 512, 32, 50).unwrap();
        assert_eq!(short["short"], Value::Bool(true));
        let ok = validate_search_page_query(&json!("  hello world "), &Value::Null, 7, 512, 32, 50)
            .unwrap();
        assert_eq!(ok["short"], Value::Bool(false));
        assert_eq!(ok["normalized"], json!("hello world"));
        assert_eq!(ok["payload"]["user_id"], json!(7));
        assert!(validate_search_page_query(&json!("a\0b"), &Value::Null, 1, 512, 32, 50).is_err());
    }

    #[test]
    fn worker_identity_and_settings_cmd_are_deterministic() {
        let scope = json!({"user_id": 7, "project_path": "/p", "conversation_id": "c1", "binding_revision": 1});
        let (cid, dig) = worker_identity(&scope, "k1");
        assert!(cid.starts_with("worker-"));
        assert_eq!(cid.len(), 7 + 24);
        assert_eq!(dig.len(), 64);
        let cmd = settings_command_id("c1", 7, &json!({"a": 1}), &json!({"a": 2}));
        assert!(cmd.starts_with("conversation-settings:7:c1:"));
    }
}
