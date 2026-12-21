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

pub(crate) const QUESTIONS_NAMESPACE: &str = "router.proactive.questions.v1";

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

    if let Some(reason) = question_confirm_refusal(&row_val, guidance_id) {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "owner_question_not_confirmable",
            &reason,
            path,
            request_id,
        );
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
                    question_record_cas(routes, owner_id, &key, row_val.clone(), row_ver, |val| {
                        if json_truthy(val.get("answeredAt")) {
                            return None;
                        }
                        let mut next = val.clone();
                        next.insert("answeredAt".to_owned(), Value::from(now_ans));
                        if let Some(ord) = ans_ordinal {
                            next.insert("answeredOrdinal".to_owned(), Value::from(ord));
                        }
                        Some(next)
                    })
                    .await;
                return v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "owner_question_not_confirmable",
                    &format!("{guidance_id} is already answered on its card (response or supersession); inspect the card for decision evidence"),
                    path,
                    request_id,
                );
            }
        }
    }

    let at = now_millis();
    let stored = match question_record_cas(routes, owner_id, &key, row_val, row_ver, |val| {
        if json_truthy(val.get("answeredAt")) || json_truthy(val.get("withdrawnAt")) {
            return None;
        }
        let mut next = val.clone();
        next.insert("answeredAt".to_owned(), Value::from(at));
        next.insert("defaultAcceptedAt".to_owned(), Value::from(at));
        next.insert("defaultAcceptedBy".to_owned(), Value::from(owner_id));
        Some(next)
    })
    .await
    {
        Ok(Some((v, _))) => v,
        Ok(None) => {
            return v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "owner_question_not_confirmable",
                &format!("{guidance_id} is not an owner question of {coordinator_id}"),
                path,
                request_id,
            );
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    if let Some(reason) = question_confirm_refusal(&stored, guidance_id) {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "owner_question_not_confirmable",
            &reason,
            path,
            request_id,
        );
    }
    let Some(accepted_at) = stored.get("defaultAcceptedAt").and_then(is_strict_int) else {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "owner_question_not_confirmable",
            &format!("{guidance_id} is already answered; that answer stands"),
            path,
            request_id,
        );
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

    routes.notify_attention_changed(owner_id, "owner_question");
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "coordinatorId": coordinator_id,
            "guidanceId": guidance_id,
            "defaultAcceptedAt": accepted_at,
            "defaultAcceptedBy": accepted_by,
            "card": card_status,
        }),
        request_id,
    )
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
}
