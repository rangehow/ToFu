use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, normalize_project_path, now_millis, parse_json_body, require_owner_id,
    sha256_hex, sort_json_value, v4_bad_request, v4_json_response, v4_problem_with_code,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

use super::bindings::*;
use super::delegation_history::*;
use super::office_facts_support::list_namespace_records;
use std::collections::HashSet;

pub(crate) const QUESTIONS_NAMESPACE: &str = "router.proactive.questions.v1";

#[derive(Debug)]
pub(in crate::routes) enum QuestionTriageError {
    NotFound(String),
    Conflict(String),
    Storage(RouteStorageError),
}

pub(crate) fn is_proactive_question_open(val: &Map<String, Value>) -> bool {
    !json_truthy(val.get("answeredAt"))
        && !json_truthy(val.get("withdrawnAt"))
        && !json_truthy(val.get("defaultAcceptedAt"))
        && val.get("status").and_then(Value::as_str).is_none_or(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "" | "open" | "pending"
            )
        })
}

fn question_is_open(val: &Map<String, Value>) -> bool {
    is_proactive_question_open(val)
}

fn question_record_coord_id(val: &Map<String, Value>) -> &str {
    val.get("coordinatorId")
        .or_else(|| val.get("conversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn question_record_guidance_id(val: &Map<String, Value>) -> &str {
    val.get("guidanceId")
        .or_else(|| val.get("questionId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn question_has_default_or_recommendation(val: &Map<String, Value>) -> bool {
    for key in ["defaultText", "default", "recommendation"] {
        if val
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
    }
    false
}

fn record_owned_by(val: &Map<String, Value>, owner_id: i64) -> bool {
    val.get("owner")
        .or_else(|| val.get("user_id"))
        .or_else(|| val.get("userId"))
        .and_then(is_strict_int)
        .is_none_or(|o| o == owner_id)
}

async fn find_question_record(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id_opt: Option<&str>,
    question_id: &str,
) -> Result<Option<(String, Map<String, Value>, i64)>, RouteStorageError> {
    let qid = question_id.trim();
    if qid.is_empty() {
        return Ok(None);
    }
    let mut candidate_keys: Vec<String> = Vec::with_capacity(2);
    if let Some(cid) = conv_id_opt.map(str::trim).filter(|s| !s.is_empty()) {
        candidate_keys.push(format!("{owner_id}:{cid}:{qid}"));
    }
    candidate_keys.push(format!("{owner_id}:{qid}"));

    for key in candidate_keys {
        let mut get_payload = Map::new();
        get_payload.insert(
            "namespace".to_owned(),
            Value::String(QUESTIONS_NAMESPACE.to_owned()),
        );
        get_payload.insert("key".to_owned(), Value::String(key.clone()));
        get_payload.insert("user_id".to_owned(), Value::from(owner_id));
        if let Value::Object(row_obj) = routes.query("record.get", get_payload).await? {
            if let (Some(val), Some(ver)) = (
                row_obj.get("value").and_then(Value::as_object).cloned(),
                row_obj.get("version").and_then(is_strict_int),
            ) {
                if record_owned_by(&val, owner_id) {
                    let coord_matches = conv_id_opt
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_none_or(|cid| {
                            let rec_cid = question_record_coord_id(&val);
                            rec_cid.is_empty() || rec_cid == cid
                        });
                    if coord_matches {
                        return Ok(Some((key, val, ver)));
                    }
                }
            }
        }
    }

    let prefix = format!("{owner_id}:");
    let rows = list_namespace_records(routes, owner_id, QUESTIONS_NAMESPACE, &prefix).await?;
    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            continue;
        };
        let (Some(val), Some(ver)) = (
            row.get("value").and_then(Value::as_object),
            row.get("version").and_then(is_strict_int),
        ) else {
            continue;
        };
        if !record_owned_by(val, owner_id) {
            continue;
        }
        if question_record_guidance_id(val) != qid {
            continue;
        }
        if let Some(cid) = conv_id_opt.map(str::trim).filter(|s| !s.is_empty()) {
            let rec_cid = question_record_coord_id(val);
            if !rec_cid.is_empty() && rec_cid != cid {
                continue;
            }
        }
        return Ok(Some((key.to_owned(), val.clone(), ver)));
    }
    Ok(None)
}

pub(super) fn question_confirm_refusal(
    value: &Map<String, Value>,
    guidance_id: &str,
) -> Option<String> {
    if json_truthy(value.get("defaultAcceptedAt")) {
        return None;
    }
    if json_truthy(value.get("blocking")) {
        return Some(format!(
            "{guidance_id} is blocking: the lead waits for an answer, not a default"
        ));
    }
    if json_truthy(value.get("answeredAt")) {
        return Some(format!(
            "{guidance_id} is already answered in the question index; index status alone is not evidence of an explicit owner choice or approval"
        ));
    }
    if json_truthy(value.get("withdrawnAt")) {
        let reason = value
            .get("withdrawnReason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("settled");
        return Some(format!("{guidance_id} was withdrawn by its lead: {reason}"));
    }
    None
}

fn owner_question_command_id(owner_id: i64, key: &str, version: i64, digest: &str) -> String {
    let version_str = version.to_string();
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "owner-question",
        owner_id,
        format!("owner-question:{key}:{version}:{digest}"),
        &[key, version_str.as_str(), digest],
    )
}

fn turn_projection_command_id(
    owner_id: i64,
    conversation_id: &str,
    turn_id: &str,
    expected_rev: i64,
) -> String {
    let expected_str = expected_rev.to_string();
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "turn-projection",
        owner_id,
        format!("turn-projection:{turn_id}:{expected_rev}"),
        &[conversation_id, turn_id, expected_str.as_str()],
    )
}

pub(super) async fn question_record_cas(
    routes: &NativeRoutes,
    owner_id: i64,
    key: &str,
    mut value: Map<String, Value>,
    mut version: i64,
    mut transform: impl FnMut(&Map<String, Value>) -> Option<Map<String, Value>>,
) -> Result<Option<(Map<String, Value>, i64)>, RouteStorageError> {
    loop {
        let Some(updated) = transform(&value) else {
            return Ok(Some((value, version)));
        };
        let canonical = serde_json::to_string(&sort_json_value(&Value::Object(updated.clone())))
            .unwrap_or_default();
        let digest = &sha256_hex(canonical.as_bytes())[..16];
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(QUESTIONS_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.to_owned()));
        put_payload.insert("user_id".to_owned(), Value::from(owner_id));
        put_payload.insert("value".to_owned(), Value::Object(updated.clone()));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        let cmd_id = owner_question_command_id(owner_id, key, version, digest);
        match routes
            .command("record.put", put_payload, Some(cmd_id))
            .await
        {
            Ok(stored) => {
                if let Some(new_ver) = stored.get("version").and_then(is_strict_int) {
                    return Ok(Some((updated, new_ver)));
                }
            }
            Err(err) if err.code == "database_conflict" => {}
            Err(err) => return Err(err),
        }
        let mut get_payload = Map::new();
        get_payload.insert(
            "namespace".to_owned(),
            Value::String(QUESTIONS_NAMESPACE.to_owned()),
        );
        get_payload.insert("key".to_owned(), Value::String(key.to_owned()));
        get_payload.insert("user_id".to_owned(), Value::from(owner_id));
        let current = routes.query("record.get", get_payload).await?;
        let Some(obj) = current.as_object() else {
            return Ok(None);
        };
        let (Some(v), Some(ver)) = (
            obj.get("value").and_then(Value::as_object).cloned(),
            obj.get("version").and_then(is_strict_int),
        ) else {
            return Ok(None);
        };
        value = v;
        version = ver;
    }
}
async fn confirm_default_single_record(
    routes: &NativeRoutes,
    owner_id: i64,
    key: &str,
    coordinator_id: &str,
    guidance_id: &str,
    row_val: Map<String, Value>,
    row_ver: i64,
    emit_attention_push: bool,
) -> Result<Value, QuestionTriageError> {
    if let Some(reason) = question_confirm_refusal(&row_val, guidance_id) {
        return Err(QuestionTriageError::Conflict(reason));
    }

    let turn_id = row_val
        .get("turnId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !json_truthy(row_val.get("defaultAcceptedAt")) && !turn_id.is_empty() {
        let mut t_payload = Map::new();
        t_payload.insert(
            "conversation_id".to_owned(),
            Value::String(coordinator_id.to_owned()),
        );
        t_payload.insert("turn_id".to_owned(), Value::String(turn_id.clone()));
        t_payload.insert("user_id".to_owned(), Value::from(owner_id));
        if let Ok(Value::Object(turn_obj)) = routes.query("turn.get", t_payload).await {
            let card_answered = turn_obj
                .get("projection")
                .and_then(Value::as_object)
                .and_then(|p| p.get("toolRounds"))
                .and_then(Value::as_array)
                .is_some_and(|rounds| {
                    rounds.iter().any(|r| {
                        r.as_object().is_some_and(|ro| {
                            ro.get("guidanceId").and_then(Value::as_str) == Some(guidance_id)
                                && (json_truthy(ro.get("guidanceResponse"))
                                    || json_truthy(ro.get("guidanceSuperseded")))
                        })
                    })
                });
            if card_answered {
                let ans_ordinal = turn_obj.get("ordinal").and_then(is_strict_int);
                let now_ans = now_millis();
                let _ =
                    question_record_cas(routes, owner_id, key, row_val.clone(), row_ver, |val| {
                        if json_truthy(val.get("answeredAt")) {
                            return None;
                        }
                        let mut next = val.clone();
                        next.insert("status".to_owned(), Value::String("answered".to_owned()));
                        next.insert("answeredAt".to_owned(), Value::from(now_ans));
                        if let Some(ord) = ans_ordinal {
                            next.insert("answeredOrdinal".to_owned(), Value::from(ord));
                        }
                        Some(next)
                    })
                    .await;
                return Err(QuestionTriageError::Conflict(format!(
                    "{guidance_id} is already answered on its card (response or supersession); inspect the card for decision evidence"
                )));
            }
        }
    }

    let at = now_millis();
    let stored = match question_record_cas(routes, owner_id, key, row_val, row_ver, |val| {
        if json_truthy(val.get("answeredAt")) || json_truthy(val.get("withdrawnAt")) {
            return None;
        }
        let mut next = val.clone();
        next.insert(
            "status".to_owned(),
            Value::String("default_accepted".to_owned()),
        );
        next.insert("answeredAt".to_owned(), Value::from(at));
        next.insert("defaultAcceptedAt".to_owned(), Value::from(at));
        next.insert("defaultAcceptedBy".to_owned(), Value::from(owner_id));
        Some(next)
    })
    .await
    {
        Ok(Some((v, _))) => v,
        Ok(None) => {
            return Err(QuestionTriageError::Conflict(format!(
                "{guidance_id} is not an owner question of {coordinator_id}"
            )));
        }
        Err(err) => return Err(QuestionTriageError::Storage(err)),
    };

    if let Some(reason) = question_confirm_refusal(&stored, guidance_id) {
        return Err(QuestionTriageError::Conflict(reason));
    }
    let Some(accepted_at) = stored.get("defaultAcceptedAt").and_then(is_strict_int) else {
        return Err(QuestionTriageError::Conflict(format!(
            "{guidance_id} is already answered; that answer stands"
        )));
    };
    let accepted_by = stored
        .get("defaultAcceptedBy")
        .and_then(is_strict_int)
        .unwrap_or(owner_id);

    // Stamp `guidanceDefaultAccepted` on the question's card if the turn is settled.
    let mark = json!({"at": accepted_at, "by": accepted_by});
    let mut card_status = "unmarked";
    let stored_turn_id = stored
        .get("turnId")
        .and_then(Value::as_str)
        .unwrap_or(&turn_id);
    if !stored_turn_id.is_empty() {
        for _ in 0..8 {
            let mut t_payload = Map::new();
            t_payload.insert(
                "conversation_id".to_owned(),
                Value::String(coordinator_id.to_owned()),
            );
            t_payload.insert(
                "turn_id".to_owned(),
                Value::String(stored_turn_id.to_owned()),
            );
            t_payload.insert("user_id".to_owned(), Value::from(owner_id));
            let Ok(Value::Object(turn_obj)) = routes.query("turn.get", t_payload).await else {
                break;
            };
            let st = turn_obj.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(st, "pending" | "running" | "queued" | "streaming") {
                break;
            }
            let mut proj = turn_obj
                .get("projection")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut rounds = proj
                .get("toolRounds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut found_idx = None;
            let mut already_marked = false;
            let mut answered = false;
            for (idx, r) in rounds.iter().enumerate() {
                if let Some(ro) = r.as_object() {
                    if ro.get("guidanceId").and_then(Value::as_str) == Some(guidance_id) {
                        found_idx = Some(idx);
                        if json_truthy(ro.get("guidanceResponse"))
                            || json_truthy(ro.get("guidanceSuperseded"))
                        {
                            answered = true;
                        }
                        if json_truthy(ro.get("guidanceDefaultAccepted")) {
                            already_marked = true;
                        }
                        break;
                    }
                }
            }
            let Some(idx) = found_idx else {
                break;
            };
            if answered {
                break;
            }
            if already_marked {
                card_status = "card";
                break;
            }
            if let Some(ro) = rounds[idx].as_object_mut() {
                ro.insert("guidanceDefaultAccepted".to_owned(), mark.clone());
            }
            proj.insert("toolRounds".to_owned(), Value::Array(rounds));
            let expected_rev = turn_obj
                .get("projectionRevision")
                .and_then(is_strict_int)
                .unwrap_or(0);
            let mut upd_payload = Map::new();
            upd_payload.insert(
                "conversation_id".to_owned(),
                Value::String(coordinator_id.to_owned()),
            );
            upd_payload.insert("user_id".to_owned(), Value::from(owner_id));
            upd_payload.insert(
                "turn_id".to_owned(),
                Value::String(stored_turn_id.to_owned()),
            );
            upd_payload.insert("projection".to_owned(), Value::Object(proj));
            upd_payload.insert(
                "expected_projection_revision".to_owned(),
                Value::from(expected_rev),
            );
            upd_payload.insert("preserve_activity".to_owned(), Value::Bool(false));
            let cmd_id =
                turn_projection_command_id(owner_id, coordinator_id, stored_turn_id, expected_rev);
            match routes
                .command("turn.projection.update", upd_payload, Some(cmd_id))
                .await
            {
                Ok(_) => {
                    card_status = "card";
                    break;
                }
                Err(err) if err.code == "turn_in_progress" => break,
                Err(err)
                    if err.code == "turn_projection_stale" || err.code == "database_conflict" =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
    }

    if let Some(project_path) = stored.get("projectPath").and_then(Value::as_str) {
        routes.notify_project_push(
            owner_id,
            project_path,
            &json!({
                "type": "project_brain_changed",
                "projectSequence": now_millis(),
                "projectKey": normalize_project_path(project_path),
                "kind": "owner_question",
                "conversationId": coordinator_id,
            }),
        );
    }

    if emit_attention_push {
        routes.notify_attention_changed(owner_id, "owner_question");
    }

    Ok(json!({
        "coordinatorId": coordinator_id,
        "guidanceId": guidance_id,
        "defaultAcceptedAt": accepted_at,
        "defaultAcceptedBy": accepted_by,
        "card": card_status,
    }))
}

/// Atomically mark a matching `router.proactive.questions.v1` record in
/// `(owner_id, conversation_id)` as `status: "answered"` when the authenticated
/// human owner submits a reply referencing `answersQuestionId` / `guidanceId`.
pub(in crate::routes) async fn mark_proactive_question_answered(
    routes: &NativeRoutes,
    owner_id: i64,
    conversation_id: &str,
    question_id: &str,
    answered_by_turn_id: Option<&str>,
) -> Result<bool, RouteStorageError> {
    let Some((key, row_val, row_ver)) =
        find_question_record(routes, owner_id, Some(conversation_id), question_id).await?
    else {
        return Ok(false);
    };
    if !question_is_open(&row_val) {
        return Ok(false);
    }
    let at = now_millis();
    let turn_id_clean = answered_by_turn_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut updated_flag = false;
    let stored = question_record_cas(routes, owner_id, &key, row_val, row_ver, |val| {
        if !question_is_open(val) {
            return None;
        }
        updated_flag = true;
        let mut next = val.clone();
        next.insert("status".to_owned(), Value::String("answered".to_owned()));
        next.insert("answeredAt".to_owned(), Value::from(at));
        next.insert("answeredAtMs".to_owned(), Value::from(at));
        if let Some(ref tid) = turn_id_clean {
            next.insert("answeredByTurnId".to_owned(), Value::String(tid.clone()));
        }
        Some(next)
    })
    .await?;
    if !updated_flag {
        return Ok(false);
    }
    if let Some((saved, _)) = stored {
        if let Some(project_path) = saved.get("projectPath").and_then(Value::as_str) {
            routes.notify_project_push(
                owner_id,
                project_path,
                &json!({
                    "type": "project_brain_changed",
                    "projectSequence": at,
                    "projectKey": normalize_project_path(project_path),
                    "kind": "owner_question",
                    "conversationId": conversation_id,
                }),
            );
        }
    }
    routes.notify_attention_changed(owner_id, "owner_question_answered");
    Ok(true)
}

async fn dismiss_single_record(
    routes: &NativeRoutes,
    owner_id: i64,
    key: &str,
    row_val: Map<String, Value>,
    row_ver: i64,
    reason: Option<&str>,
    emit_attention_push: bool,
) -> Result<Value, QuestionTriageError> {
    let gid = question_record_guidance_id(&row_val).to_owned();
    let cid = question_record_coord_id(&row_val).to_owned();
    if json_truthy(row_val.get("blocking")) {
        return Err(QuestionTriageError::Conflict(format!(
            "{gid} is blocking and cannot be dismissed; answer it explicitly"
        )));
    }
    if row_val.get("status").and_then(Value::as_str) == Some("dismissed") {
        return Ok(json!({
            "ok": true,
            "questionId": gid,
            "conversationId": cid,
            "status": "dismissed",
            "withdrawnAt": row_val.get("withdrawnAt").cloned().unwrap_or(Value::Null),
            "dismissReason": row_val.get("dismissReason").cloned().unwrap_or(Value::String(String::new())),
            "alreadyDismissed": true,
        }));
    }
    if !question_is_open(&row_val) {
        return Err(QuestionTriageError::Conflict(format!(
            "{gid} is already resolved or withdrawn"
        )));
    }
    let effective_reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("dismissed_by_owner")
        .to_owned();
    let at = now_millis();
    let mut mutated = false;
    let stored = match question_record_cas(routes, owner_id, key, row_val, row_ver, |val| {
        if json_truthy(val.get("blocking")) || !question_is_open(val) {
            return None;
        }
        mutated = true;
        let mut next = val.clone();
        next.insert("status".to_owned(), Value::String("dismissed".to_owned()));
        next.insert("withdrawnAt".to_owned(), Value::from(at));
        next.insert(
            "withdrawnReason".to_owned(),
            Value::String(effective_reason.clone()),
        );
        next.insert(
            "dismissReason".to_owned(),
            Value::String(effective_reason.clone()),
        );
        next.insert("dismissedBy".to_owned(), Value::from(owner_id));
        Some(next)
    })
    .await
    {
        Ok(Some((v, _))) => v,
        Ok(None) => return Err(QuestionTriageError::NotFound(format!("{gid} not found"))),
        Err(err) => return Err(QuestionTriageError::Storage(err)),
    };
    if !mutated && stored.get("status").and_then(Value::as_str) != Some("dismissed") {
        return Err(QuestionTriageError::Conflict(format!(
            "{gid} could not be dismissed because it changed concurrently"
        )));
    }
    if let Some(project_path) = stored.get("projectPath").and_then(Value::as_str) {
        routes.notify_project_push(
            owner_id,
            project_path,
            &json!({
                "type": "project_brain_changed",
                "projectSequence": at,
                "projectKey": normalize_project_path(project_path),
                "kind": "owner_question",
                "conversationId": cid,
            }),
        );
    }
    if emit_attention_push {
        routes.notify_attention_changed(owner_id, "owner_question_dismissed");
    }
    Ok(json!({
        "ok": true,
        "questionId": gid,
        "conversationId": cid,
        "status": "dismissed",
        "withdrawnAt": stored.get("withdrawnAt").cloned().unwrap_or_else(|| json!(at)),
        "dismissReason": effective_reason,
    }))
}

/// Dismiss one owner-scoped open non-blocking proactive question by ID.
#[allow(dead_code)]
pub(in crate::routes) async fn dismiss_proactive_question(
    routes: &NativeRoutes,
    owner: i64,
    question_id: &str,
    reason: Option<&str>,
) -> Result<Value, QuestionTriageError> {
    dismiss_proactive_question_in_conv(routes, owner, question_id, None, reason).await
}

/// Dismiss one owner-scoped open non-blocking proactive question, optionally narrowed to `conv_id_opt`.
pub(in crate::routes) async fn dismiss_proactive_question_in_conv(
    routes: &NativeRoutes,
    owner: i64,
    question_id: &str,
    conv_id_opt: Option<&str>,
    reason: Option<&str>,
) -> Result<Value, QuestionTriageError> {
    let found = find_question_record(routes, owner, conv_id_opt, question_id)
        .await
        .map_err(QuestionTriageError::Storage)?;
    let Some((key, row_val, row_ver)) = found else {
        return Err(QuestionTriageError::NotFound(format!(
            "Question '{question_id}' not found"
        )));
    };
    dismiss_single_record(routes, owner, &key, row_val, row_ver, reason, true).await
}

/// Bulk-confirm defaults for matching open non-blocking questions owned by `owner`.
pub(in crate::routes) async fn bulk_confirm_default_questions(
    routes: &NativeRoutes,
    owner: i64,
    question_ids_opt: Option<&[String]>,
    conv_id_opt: Option<&str>,
) -> Result<Value, RouteStorageError> {
    let prefix = format!("{owner}:");
    let rows = list_namespace_records(routes, owner, QUESTIONS_NAMESPACE, &prefix).await?;
    let conv_filter = conv_id_opt.map(str::trim).filter(|s| !s.is_empty());

    let mut matching_rows: Vec<(String, Map<String, Value>, i64)> = Vec::new();
    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            continue;
        };
        let (Some(val), Some(ver)) = (
            row.get("value").and_then(Value::as_object),
            row.get("version").and_then(is_strict_int),
        ) else {
            continue;
        };
        if !record_owned_by(val, owner) {
            continue;
        }
        if let Some(cid) = conv_filter {
            if question_record_coord_id(val) != cid {
                continue;
            }
        }
        matching_rows.push((key.to_owned(), val.clone(), ver));
    }

    let mut confirmed_count = 0usize;
    let mut skipped_count = 0usize;
    let mut failed_ids: Vec<String> = Vec::new();

    if let Some(requested_ids) = question_ids_opt {
        let mut seen = HashSet::new();
        for raw_id in requested_ids {
            let qid = raw_id.trim();
            if qid.is_empty() || !seen.insert(qid.to_owned()) {
                continue;
            }
            let Some((key, val, ver)) = matching_rows
                .iter()
                .find(|(_, v, _)| question_record_guidance_id(v) == qid)
                .cloned()
            else {
                skipped_count += 1;
                continue;
            };
            if !question_is_open(&val) || json_truthy(val.get("blocking")) {
                skipped_count += 1;
                continue;
            }
            let cid = question_record_coord_id(&val).to_owned();
            match confirm_default_single_record(routes, owner, &key, &cid, qid, val, ver, false)
                .await
            {
                Ok(_) => confirmed_count += 1,
                Err(QuestionTriageError::Conflict(_) | QuestionTriageError::NotFound(_)) => {
                    skipped_count += 1;
                }
                Err(QuestionTriageError::Storage(_)) => {
                    failed_ids.push(qid.to_owned());
                }
            }
        }
    } else {
        for (key, val, ver) in matching_rows {
            if !question_is_open(&val) {
                continue;
            }
            let gid = question_record_guidance_id(&val).to_owned();
            let cid = question_record_coord_id(&val).to_owned();
            if gid.is_empty() || cid.is_empty() {
                continue;
            }
            if json_truthy(val.get("blocking")) || !question_has_default_or_recommendation(&val) {
                skipped_count += 1;
                continue;
            }
            match confirm_default_single_record(routes, owner, &key, &cid, &gid, val, ver, false)
                .await
            {
                Ok(_) => confirmed_count += 1,
                Err(QuestionTriageError::Conflict(_) | QuestionTriageError::NotFound(_)) => {
                    skipped_count += 1;
                }
                Err(QuestionTriageError::Storage(_)) => {
                    failed_ids.push(gid);
                }
            }
        }
    }

    routes.notify_attention_changed(owner, "owner_question_bulk_confirm");
    Ok(json!({
        "ok": true,
        "confirmedCount": confirmed_count,
        "skippedCount": skipped_count,
        "failedIds": failed_ids,
    }))
}

/// Bulk-dismiss matching open non-blocking questions owned by `owner`.
pub(in crate::routes) async fn bulk_dismiss_questions(
    routes: &NativeRoutes,
    owner: i64,
    question_ids_opt: Option<&[String]>,
    conv_id_opt: Option<&str>,
    reason: Option<&str>,
) -> Result<Value, RouteStorageError> {
    let prefix = format!("{owner}:");
    let rows = list_namespace_records(routes, owner, QUESTIONS_NAMESPACE, &prefix).await?;
    let conv_filter = conv_id_opt.map(str::trim).filter(|s| !s.is_empty());

    let mut matching_rows: Vec<(String, Map<String, Value>, i64)> = Vec::new();
    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            continue;
        };
        let (Some(val), Some(ver)) = (
            row.get("value").and_then(Value::as_object),
            row.get("version").and_then(is_strict_int),
        ) else {
            continue;
        };
        if !record_owned_by(val, owner) {
            continue;
        }
        if let Some(cid) = conv_filter {
            if question_record_coord_id(val) != cid {
                continue;
            }
        }
        matching_rows.push((key.to_owned(), val.clone(), ver));
    }

    let mut dismissed_count = 0usize;
    let mut skipped_count = 0usize;

    if let Some(requested_ids) = question_ids_opt {
        let mut seen = HashSet::new();
        for raw_id in requested_ids {
            let qid = raw_id.trim();
            if qid.is_empty() || !seen.insert(qid.to_owned()) {
                continue;
            }
            let Some((key, val, ver)) = matching_rows
                .iter()
                .find(|(_, v, _)| question_record_guidance_id(v) == qid)
                .cloned()
            else {
                skipped_count += 1;
                continue;
            };
            if !question_is_open(&val) || json_truthy(val.get("blocking")) {
                skipped_count += 1;
                continue;
            }
            match dismiss_single_record(routes, owner, &key, val, ver, reason, false).await {
                Ok(_) => dismissed_count += 1,
                Err(QuestionTriageError::Conflict(_) | QuestionTriageError::NotFound(_)) => {
                    skipped_count += 1;
                }
                Err(QuestionTriageError::Storage(err)) => return Err(err),
            }
        }
    } else {
        for (key, val, ver) in matching_rows {
            if !question_is_open(&val) {
                continue;
            }
            if json_truthy(val.get("blocking")) {
                skipped_count += 1;
                continue;
            }
            match dismiss_single_record(routes, owner, &key, val, ver, reason, false).await {
                Ok(_) => dismissed_count += 1,
                Err(QuestionTriageError::Conflict(_) | QuestionTriageError::NotFound(_)) => {
                    skipped_count += 1;
                }
                Err(QuestionTriageError::Storage(err)) => return Err(err),
            }
        }
    }

    routes.notify_attention_changed(owner, "owner_question_bulk_dismiss");
    Ok(json!({
        "ok": true,
        "dismissedCount": dismissed_count,
        "skippedCount": skipped_count,
    }))
}

pub(super) async fn handle_confirm_default(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if let Err(msg) = require_idempotency_key_256(headers) {
        return v4_bad_request(method, msg, path, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["coordinatorId", "guidanceId"]),
    ) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let (Some(coordinator_id), Some(guidance_id)) = (
        parsed
            .get("coordinatorId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 256),
        parsed
            .get("guidanceId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.chars().count() <= 256),
    ) else {
        return v4_bad_request(
            method,
            "Invalid router ownerQuestionConfirmRequest",
            path,
            request_id,
        );
    };

    let key = format!("{owner_id}:{coordinator_id}:{guidance_id}");
    let mut get_payload = Map::new();
    get_payload.insert(
        "namespace".to_owned(),
        Value::String(QUESTIONS_NAMESPACE.to_owned()),
    );
    get_payload.insert("key".to_owned(), Value::String(key.clone()));
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let current = match routes.query("record.get", get_payload).await {
        Ok(v) => v,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(row_obj) = current.as_object() else {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "owner_question_not_confirmable",
            &format!("{guidance_id} is not an owner question of {coordinator_id}"),
            path,
            request_id,
        );
    };
    let (Some(row_val), Some(row_ver)) = (
        row_obj.get("value").and_then(Value::as_object).cloned(),
        row_obj.get("version").and_then(is_strict_int),
    ) else {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "owner_question_not_confirmable",
            &format!("{guidance_id} is not an owner question of {coordinator_id}"),
            path,
            request_id,
        );
    };

    match confirm_default_single_record(
        routes,
        owner_id,
        &key,
        coordinator_id,
        guidance_id,
        row_val,
        row_ver,
        true,
    )
    .await
    {
        Ok(payload) => v4_json_response(method, StatusCode::OK, &payload, request_id),
        Err(QuestionTriageError::Conflict(reason) | QuestionTriageError::NotFound(reason)) => {
            v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "owner_question_not_confirmable",
                &reason,
                path,
                request_id,
            )
        }
        Err(QuestionTriageError::Storage(err)) => {
            v4_storage_problem(method, &err, path, request_id, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES;
    use crate::routes::ApiStoragePort;
    use std::sync::{Arc, Mutex};

    #[test]
    fn proactive_question_command_ids_preserve_short_and_bound_overflow_or_control() {
        assert_eq!(
            owner_question_command_id(7, "7:c1:g1", 3, "0123456789abcdef"),
            "owner-question:7:c1:g1:3:0123456789abcdef"
        );
        assert_eq!(
            turn_projection_command_id(7, "c1", "t1", 2),
            "turn-projection:t1:2"
        );

        let long_ascii = "q".repeat(220);
        let long_utf8 = "问".repeat(80);
        for val in [long_ascii.as_str(), long_utf8.as_str()] {
            let q7 = owner_question_command_id(7, val, 1, "0123456789abcdef");
            let q8 = owner_question_command_id(8, val, 1, "0123456789abcdef");
            let q_ver = owner_question_command_id(7, val, 2, "0123456789abcdef");
            let t7 = turn_projection_command_id(7, "c1", val, 1);
            let t8 = turn_projection_command_id(8, "c1", val, 1);
            let t_rev = turn_projection_command_id(7, "c1", val, 2);
            let t_conv = turn_projection_command_id(7, "c2", val, 1);
            assert_eq!(q7, owner_question_command_id(7, val, 1, "0123456789abcdef"));
            assert_eq!(t7, turn_projection_command_id(7, "c1", val, 1));
            assert_ne!(q7, q8);
            assert_ne!(q7, q_ver);
            assert_ne!(t7, t8);
            assert_ne!(t7, t_rev);
            assert_ne!(t7, t_conv);
            assert_ne!(q7, t7);
            for id in [&q7, &q8, &t7, &t8] {
                assert!(id.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{id:?}");
                assert!(!id.bytes().any(|b| b.is_ascii_control()), "{id:?}");
            }
        }

        for bad in ["k\r1", "k\n1", "k\x001"] {
            let q = owner_question_command_id(7, bad, 1, "0123456789abcdef");
            let t = turn_projection_command_id(7, "c1", bad, 1);
            for id in [&q, &t] {
                assert!(id.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{id:?}");
                assert!(!id.bytes().any(|b| b.is_ascii_control()), "{id:?}");
            }
            assert_ne!(q, t);
        }
    }

    #[tokio::test]
    async fn question_record_cas_passes_owner_scoped_bounded_command_id() {
        struct CasStore {
            command_ids: Mutex<Vec<Option<String>>>,
        }
        impl ApiStoragePort for CasStore {
            fn query(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                self.command_ids
                    .lock()
                    .unwrap()
                    .push(command_id.map(str::to_owned));
                Ok(json!({"version": 2}))
            }
        }

        let store = Arc::new(CasStore {
            command_ids: Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let long_key = "k".repeat(220);
        let initial = Map::new();
        let _ = question_record_cas(&routes, 7, &long_key, initial.clone(), 1, |_| {
            let mut next = Map::new();
            next.insert("answeredAt".into(), json!(1));
            Some(next)
        })
        .await
        .unwrap();
        let _ = question_record_cas(&routes, 8, &long_key, initial, 1, |_| {
            let mut next = Map::new();
            next.insert("answeredAt".into(), json!(1));
            Some(next)
        })
        .await
        .unwrap();

        let ids = store.command_ids.lock().unwrap();
        let id7 = ids[0].as_deref().expect("owner 7 command_id");
        let id8 = ids[1].as_deref().expect("owner 8 command_id");
        assert!(id7.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{id7:?}");
        assert!(id8.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{id8:?}");
        assert_ne!(id7, id8);
    }

    struct QuestionMapStore {
        records: Mutex<std::collections::HashMap<String, (Value, i64)>>,
    }

    impl QuestionMapStore {
        fn new() -> Self {
            Self {
                records: Mutex::new(std::collections::HashMap::new()),
            }
        }
        fn insert(&self, key: &str, value: Value) {
            self.records
                .lock()
                .unwrap()
                .insert(key.to_owned(), (value, 1));
        }
        fn get(&self, key: &str) -> Option<Value> {
            self.records
                .lock()
                .unwrap()
                .get(key)
                .map(|(v, _)| v.clone())
        }
    }

    impl ApiStoragePort for QuestionMapStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.get" => {
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    Ok(self
                        .records
                        .lock()
                        .unwrap()
                        .get(key)
                        .map(|(v, ver)| json!({"key": key, "value": v, "version": ver}))
                        .unwrap_or(Value::Null))
                }
                "record.list" => {
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let after = payload
                        .get("after_key")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let mut rows: Vec<(String, Value, i64)> = self
                        .records
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(k, _)| {
                            k.starts_with(prefix) && (after.is_empty() || k.as_str() > after)
                        })
                        .map(|(k, (v, ver))| (k.clone(), v.clone(), *ver))
                        .collect();
                    rows.sort_by(|a, b| a.0.cmp(&b.0));
                    Ok(Value::Array(
                        rows.into_iter()
                            .map(|(k, v, ver)| json!({"key": k, "value": v, "version": ver}))
                            .collect(),
                    ))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "record.put" {
                let key = payload
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                let mut guard = self.records.lock().unwrap();
                let next_ver = guard.get(&key).map(|(_, v)| v + 1).unwrap_or(1);
                guard.insert(key, (val, next_ver));
                return Ok(json!({"version": next_ver}));
            }
            Ok(json!({"ok": true}))
        }
    }

    #[tokio::test]
    async fn dismiss_and_bulk_triage_respect_blocking_owner_scope_and_defaults() {
        let store = Arc::new(QuestionMapStore::new());
        store.insert(
            "1:coord-a:q-def-1",
            json!({
                "owner": 1,
                "coordinatorId": "coord-a",
                "guidanceId": "q-def-1",
                "blocking": false,
                "status": "open",
                "question": "Use SQLite WAL?",
                "recommendation": "Yes"
            }),
        );
        store.insert(
            "1:coord-a:q-nodef",
            json!({
                "owner": 1,
                "coordinatorId": "coord-a",
                "guidanceId": "q-nodef",
                "blocking": false,
                "status": "open",
                "question": "Pick custom name?"
            }),
        );
        store.insert(
            "1:coord-a:q-block",
            json!({
                "owner": 1,
                "coordinatorId": "coord-a",
                "guidanceId": "q-block",
                "blocking": true,
                "status": "open",
                "question": "Approve production deploy?",
                "recommendation": "Yes"
            }),
        );
        store.insert(
            "1:coord-b:q-dismiss-me",
            json!({
                "owner": 1,
                "coordinatorId": "coord-b",
                "guidanceId": "q-dismiss-me",
                "blocking": false,
                "status": "open",
                "question": "Optional cleanup?"
            }),
        );
        store.insert(
            "2:coord-other:q-owner2",
            json!({
                "owner": 2,
                "coordinatorId": "coord-other",
                "guidanceId": "q-owner2",
                "blocking": false,
                "status": "open",
                "recommendation": "Keep"
            }),
        );

        let routes = NativeRoutes::with_store(store.clone());

        // Single dismiss rejects blocking questions and other owners.
        assert!(matches!(
            dismiss_proactive_question(&routes, 1, "q-block", Some("skip")).await,
            Err(QuestionTriageError::Conflict(_))
        ));
        assert!(matches!(
            dismiss_proactive_question(&routes, 1, "q-owner2", Some("skip")).await,
            Err(QuestionTriageError::NotFound(_))
        ));

        // Single dismiss closes open non-blocking question cleanly.
        let dismissed = dismiss_proactive_question(&routes, 1, "q-dismiss-me", Some("not_needed"))
            .await
            .expect("dismiss ok");
        assert_eq!(dismissed["status"], json!("dismissed"));
        assert_eq!(dismissed["dismissReason"], json!("not_needed"));
        let stored_d = store.get("1:coord-b:q-dismiss-me").unwrap();
        assert_eq!(stored_d["status"], json!("dismissed"));
        assert!(stored_d["withdrawnAt"].as_i64().unwrap_or(0) > 0);
        assert_eq!(stored_d["dismissReason"], json!("not_needed"));

        // Bulk confirm default confirms q-def-1, skips q-nodef (no default) and q-block (blocking).
        let bulk_c = bulk_confirm_default_questions(&routes, 1, None, Some("coord-a"))
            .await
            .expect("bulk confirm ok");
        assert_eq!(bulk_c["confirmedCount"], json!(1));
        assert_eq!(bulk_c["skippedCount"], json!(2));
        assert_eq!(bulk_c["failedIds"], json!([]));
        assert!(store.get("1:coord-a:q-def-1").unwrap()["defaultAcceptedAt"]
            .as_i64()
            .is_some());

        // Bulk dismiss dismisses q-nodef, skips q-block (blocking), and never touches owner 2.
        let bulk_d = bulk_dismiss_questions(&routes, 1, None, None, Some("bulk_clear"))
            .await
            .expect("bulk dismiss ok");
        assert_eq!(bulk_d["dismissedCount"], json!(1));
        assert_eq!(bulk_d["skippedCount"], json!(1));
        assert_eq!(
            store.get("1:coord-a:q-nodef").unwrap()["status"],
            json!("dismissed")
        );
        assert_eq!(
            store.get("1:coord-a:q-block").unwrap()["status"],
            json!("open")
        );
        assert_eq!(
            store.get("2:coord-other:q-owner2").unwrap()["status"],
            json!("open")
        );

        // Human answer auto-closes blocking question atomically.
        let closed =
            mark_proactive_question_answered(&routes, 1, "coord-a", "q-block", Some("turn-99"))
                .await
                .expect("auto-close ok");
        assert!(closed);
        let stored_b = store.get("1:coord-a:q-block").unwrap();
        assert_eq!(stored_b["status"], json!("answered"));
        assert!(stored_b["answeredAt"].as_i64().unwrap_or(0) > 0);
        assert_eq!(stored_b["answeredByTurnId"], json!("turn-99"));
    }
}
