//! Turn perception recording, turn PATCH update, and settled turn append handlers.

use super::*;

// ── 9-11. Turn Perception, Turn Update (PATCH), Append Settled Turn ───

fn is_valid_perception_observation_id(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'~' | b'-'))
}

fn validate_record_perception_request(parsed: &Map<String, Value>) -> Vec<String> {
    const ALLOWED: &[&str] = &[
        "attemptId",
        "clientDroppedBefore",
        "clientId",
        "detailKey",
        "durationMs",
        "generation",
        "healthState",
        "kind",
        "observationId",
        "observedAt",
        "paintedAt",
        "phase",
        "projectionRevision",
        "reason",
        "receivedAt",
        "retryCount",
        "serverEmittedAt",
        "visibility",
    ];
    let mut violations: Vec<String> = Vec::new();
    for req in ["observationId", "attemptId", "kind", "clientId"] {
        if !parsed.contains_key(req) {
            violations.push(format!("$.{req}: required"));
        }
    }
    for key in parsed.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            violations.push(format!("$.{key}: undeclared field"));
        }
    }
    let mut check_str = |field: &str, min_len: Option<usize>, max_len: usize, pattern_obs: bool| {
        let Some(v) = parsed.get(field) else {
            return;
        };
        let Some(s) = v.as_str() else {
            violations.push(format!("$.{field}: expected string"));
            return;
        };
        let len = s.chars().count();
        if let Some(min) = min_len {
            if len < min {
                violations.push(format!("$.{field}: string is too short"));
            }
        }
        if len > max_len {
            violations.push(format!("$.{field}: string is too long"));
        }
        if pattern_obs && !s.is_empty() && !is_valid_perception_observation_id(s) {
            violations.push(format!(
                "$.{field}: string does not match the declared pattern"
            ));
        }
    };
    check_str("observationId", Some(1), 160, true);
    check_str("attemptId", Some(1), 128, false);
    check_str("clientId", Some(1), 64, false);
    check_str("detailKey", None, 160, false);
    check_str("phase", None, 80, false);
    check_str("reason", None, 160, false);

    let mut check_enum = |field: &str, allowed: &[&str]| {
        let Some(v) = parsed.get(field) else {
            return;
        };
        let Some(s) = v.as_str() else {
            violations.push(format!("$.{field}: expected string"));
            return;
        };
        if !allowed.contains(&s) {
            violations.push(format!(
                "$.{field}: value is outside the declared vocabulary"
            ));
        }
    };
    check_enum(
        "kind",
        &[
            "phase_painted",
            "terminal_painted",
            "transport_degraded",
            "transport_recovered",
        ],
    );
    check_enum("visibility", &["visible", "hidden"]);
    check_enum(
        "healthState",
        &[
            "idle",
            "connecting",
            "live",
            "recovering",
            "degraded",
            "offline",
            "closed",
        ],
    );

    let mut check_int = |field: &str, max: i64| {
        let Some(v) = parsed.get(field) else {
            return;
        };
        let Some(n) = crate::routes::is_strict_int(v) else {
            violations.push(format!("$.{field}: expected integer"));
            return;
        };
        if n < 0 {
            violations.push(format!("$.{field}: number is below minimum"));
        } else if n > max {
            violations.push(format!("$.{field}: number is above maximum"));
        }
    };
    for f in ["clientDroppedBefore", "generation", "retryCount"] {
        check_int(f, 2_147_483_647);
    }
    for f in [
        "durationMs",
        "observedAt",
        "paintedAt",
        "projectionRevision",
        "receivedAt",
        "serverEmittedAt",
    ] {
        check_int(f, 9_007_199_254_740_991);
    }
    violations
}

pub(super) async fn handle_record_perception_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        );
    };
    let parsed = match parse_json_body(body, headers, false, true, None) {
        Ok(m) => m,
        Err(detail) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            );
        }
    };
    let violations = validate_record_perception_request(&parsed);
    if !violations.is_empty() {
        let summary = format!(
            "RecordPerceptionRequest contract violation: {}",
            violations
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        );
        let mut err_body = Map::new();
        err_body.insert("error".to_owned(), Value::String(summary));
        err_body.insert("ok".to_owned(), Value::Bool(false));
        if !request_id.is_empty() {
            err_body.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
        }
        err_body.insert(
            "violations".to_owned(),
            Value::Array(violations.into_iter().map(Value::String).collect()),
        );
        let mut bytes =
            serde_json::to_vec(&Value::Object(err_body)).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        return json_bytes_response(method, StatusCode::BAD_REQUEST, bytes, None, &[]);
    }
    let observation_id = parsed
        .get("observationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let attempt_id = parsed
        .get("attemptId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let material = format!("{owner_id}\0{attempt_id}\0{observation_id}");
    let receipt_id = sha256_hex_bytes(material.as_bytes());
    let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
        "turn-perception",
        owner_id,
        format!("turn-perception:{owner_id}:{receipt_id}"),
        &[attempt_id.as_str(), observation_id],
    );

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("attempt_id".to_owned(), Value::String(attempt_id));
    payload.insert("observation".to_owned(), Value::Object(parsed));

    let mut result = match routes
        .command("turn.perception.record", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(err) => {
            return native_turn_command_error(method, &err, "turn.perception.record", request_id);
        }
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    raw_v3_ok(method, &result)
}

pub(super) async fn handle_update_turn_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        ));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&["expectedProjectionRevision", "projection"]),
    ) {
        Ok(m) => m,
        Err(detail) => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            ));
        }
    };
    let Some(expected) = parsed
        .get("expectedProjectionRevision")
        .and_then(crate::routes::is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "expectedProjectionRevision required",
            Some("expectedProjectionRevision"),
            request_id,
        ));
    };
    let Some(raw_proj) = parsed.get("projection").and_then(Value::as_object) else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "projection object required",
            Some("projection"),
            request_id,
        ));
    };

    // Fetch current turn to check steer/browser/plan fields.
    let mut get_payload = Map::new();
    get_payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    get_payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let current = match routes.query("turn.get", get_payload).await {
        Ok(val) => val,
        Err(err) => {
            return Some(native_turn_command_error(
                method,
                &err,
                "turn.patch",
                request_id,
            ));
        }
    };
    let Some(cur_obj) = current.as_object() else {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation Turn not found",
            None,
            request_id,
        ));
    };
    let mut safe_proj = tofu_conversation_sync::command_policy::without_client_plan_authority(
        raw_proj,
        super::helpers::canonical_reserved_execution_fields(),
        false,
    );
    // Preserve server-authored `proposedPlan`, `planExecution`, and `sessionBoundary` across client PATCHes.
    let preserved_plan = tofu_conversation_sync::command_policy::extract_preserved_plan_fields(
        cur_obj.get("projection"),
    );
    for (k, v) in preserved_plan {
        safe_proj.insert(k, v);
    }
    safe_proj.remove("sessionBoundary");
    if let Some(sb) = cur_obj
        .get("projection")
        .and_then(Value::as_object)
        .and_then(|p| p.get("sessionBoundary"))
    {
        if sb.is_object() {
            safe_proj.insert("sessionBoundary".to_owned(), sb.clone());
        }
    }
    // Preserve server-committed `_userSteerInjects[].author` so client PATCHes
    // cannot forge or overwrite steer authorship.
    let (_, safe_proj_val) =
        tofu_turn_lifecycle::projection::projection_with_committed_steer_authors(
            &Value::Object(safe_proj),
            cur_obj.get("projection").unwrap_or(&Value::Null),
        );
    let safe_proj = match safe_proj_val {
        Value::Object(map) => map,
        _ => Map::new(),
    };

    let actor = cur_obj
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("assistant");
    let status = cur_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let mut probe_turn = json!({
        "actor": actor,
        "status": status,
        "projection": Value::Object(safe_proj),
    });
    if !normalize_public_turn(&mut probe_turn) {
        return Some(crate::routes::v4_native_runtime_unavailable(
            method,
            "Turn projection could not be normalized.",
            &format!("/api/v4/conversations/{conv_id}/turns/{turn_id}"),
            request_id,
        ));
    }
    let normalized_proj = probe_turn
        .get("projection")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("projection".to_owned(), normalized_proj);
    payload.insert(
        "expected_projection_revision".to_owned(),
        Value::from(expected),
    );
    payload.insert("preserve_activity".to_owned(), Value::Bool(false));
    let expected_str = expected.to_string();
    let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
        "turn-projection",
        owner_id,
        format!("turn-projection:{turn_id}:{expected}"),
        &[conv_id, turn_id, expected_str.as_str()],
    );

    let mut result = match routes
        .command("turn.projection.update", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(err) => {
            return Some(native_turn_command_error(
                method,
                &err,
                "turn.patch",
                request_id,
            ));
        }
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    Some(raw_v3_ok(method, &result))
}

pub(super) async fn handle_append_settled_turn_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        ));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "commandId",
            "actor",
            "projection",
            "settlement",
            "conversation",
            "kind",
            "status",
            "createdAt",
            "laneId",
            "runId",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            ));
        }
    };
    let Some(command_id) = parsed
        .get("commandId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "commandId required",
            Some("commandId"),
            request_id,
        ));
    };
    let Some(actor) = parsed.get("actor").and_then(Value::as_str).filter(|s| {
        matches!(
            *s,
            "human" | "assistant" | "planner" | "critic" | "virtual_user"
        )
    }) else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "actor required",
            Some("actor"),
            request_id,
        ));
    };
    let Some(raw_proj) = parsed.get("projection").and_then(Value::as_object) else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "projection object required",
            Some("projection"),
            request_id,
        ));
    };
    let status = parsed
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("completed");
    if !matches!(status, "completed" | "interrupted" | "truncated" | "failed") {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid turn status",
            Some("status"),
            request_id,
        ));
    }
    let kind = parsed
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("ingested");
    if kind == session_clear::SESSION_BOUNDARY_KIND {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "session_boundary turns are server-authored via /clear-session",
            Some("kind"),
            request_id,
        ));
    }
    let lane_id = parsed
        .get("laneId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    let run_id = parsed.get("runId").and_then(Value::as_str).unwrap_or("");
    let settlement = match parsed.get("settlement") {
        None | Some(Value::Null) => json!({
            "outcome": status,
            "cause": "ingested",
            "resumeOptions": [],
        }),
        Some(Value::Object(m)) => Value::Object(m.clone()),
        Some(_) => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "settlement object required",
                Some("settlement"),
                request_id,
            ));
        }
    };
    let conv_defaults = match parsed.get("conversation") {
        None | Some(Value::Null) => json!({}),
        Some(Value::Object(m)) => {
            let mut copy = m.clone();
            if let Some(s) = copy.get("settings") {
                copy.insert("settings".to_owned(), public_settings(Some(s), false));
            }
            Value::Object(copy)
        }
        Some(_) => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "conversation object required",
                Some("conversation"),
                request_id,
            ));
        }
    };
    let mut safe_proj = tofu_conversation_sync::command_policy::without_client_plan_authority(
        raw_proj,
        super::helpers::canonical_reserved_execution_fields(),
        matches!(actor, "assistant" | "planner"),
    );
    safe_proj.remove("sessionBoundary");
    let mut probe_turn = json!({
        "actor": actor,
        "status": status,
        "projection": Value::Object(safe_proj),
    });
    if !normalize_public_turn(&mut probe_turn) {
        return Some(crate::routes::v4_native_runtime_unavailable(
            method,
            "Turn projection could not be normalized.",
            &format!("/api/v4/conversations/{conv_id}/turns/settled"),
            request_id,
        ));
    }
    let normalized_proj = probe_turn
        .get("projection")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "command_id".to_owned(),
        Value::String(command_id.to_owned()),
    );
    payload.insert("actor".to_owned(), Value::String(actor.to_owned()));
    payload.insert("projection".to_owned(), normalized_proj);
    payload.insert("kind".to_owned(), Value::String(kind.to_owned()));
    payload.insert("status".to_owned(), Value::String(status.to_owned()));
    payload.insert("lane_id".to_owned(), Value::String(lane_id.to_owned()));
    payload.insert("run_id".to_owned(), Value::String(run_id.to_owned()));
    payload.insert("conversation_defaults".to_owned(), conv_defaults);
    payload.insert("settlement".to_owned(), settlement);
    if let Some(ca) = parsed
        .get("createdAt")
        .and_then(crate::routes::is_strict_int)
    {
        payload.insert("created_at".to_owned(), Value::from(ca));
    }

    let mut result = match routes
        .command("turn.append_settled", payload, Some(command_id.to_owned()))
        .await
    {
        Ok(val) => val,
        Err(err) => {
            return Some(native_turn_command_error(
                method,
                &err,
                "turn.append_settled",
                request_id,
            ));
        }
    };
    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "conversationId".to_owned(),
            Value::String(conv_id.to_owned()),
        );
    }
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    Some(raw_v3_ok(method, &result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::sync::{Arc, Mutex};

    struct TurnMutationStore {
        commands: Mutex<Vec<(String, String)>>,
    }

    impl ApiStoragePort for TurnMutationStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(operation, "turn.get");
            Ok(json!({"actor": "assistant", "status": "completed"}))
        }

        fn command(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.commands.lock().unwrap().push((
                operation.to_owned(),
                command_id.expect("command_id present").to_owned(),
            ));
            Ok(json!({"ok": true}))
        }
    }

    #[tokio::test]
    async fn turn_projection_and_perception_command_ids_are_bounded() {
        let store = Arc::new(TurnMutationStore {
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let principal = AuthContext {
            key_id: "test".into(),
            name: "test".into(),
            scopes: ["chat", "conversations"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "7".into(),
            tenant_id: Some("default".into()),
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );

        let perc_resp = handle_record_perception_v3(
            &routes,
            "conv-1",
            "t-1",
            &Method::POST,
            &headers,
            br#"{"observationId":"obs1","attemptId":"att1","kind":"phase_painted","clientId":"cli1"}"#,
            Some(&principal),
            "req",
        )
        .await;
        assert_eq!(perc_resp.status(), StatusCode::OK);

        let long_turn = "t".repeat(220);
        let ctrl_turn = "t\r\n1";
        let patch_body = br#"{"expectedProjectionRevision":2,"projection":{"content":"hi"}}"#;
        for turn_id in ["t-1", long_turn.as_str(), ctrl_turn] {
            let resp = handle_update_turn_v3(
                &routes,
                "conv-1",
                turn_id,
                &Method::PATCH,
                &headers,
                patch_body,
                Some(&principal),
                "req",
            )
            .await
            .expect("handled");
            assert_eq!(resp.status(), StatusCode::OK);
        }

        let cmds = store.commands.lock().unwrap();
        assert_eq!(cmds.len(), 4);
        assert_eq!(cmds[0].0, "turn.perception.record");
        assert!(cmds[0].1.starts_with("turn-perception:7:"));
        assert!(cmds[0].1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert_eq!(cmds[1].1, "turn-projection:t-1:2");
        for (_, cmd) in &cmds[2..] {
            assert!(cmd.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{cmd:?}");
            assert!(!cmd.bytes().any(|b| b.is_ascii_control()), "{cmd:?}");
            assert!(cmd.starts_with("turn-projection:7:"), "{cmd:?}");
        }
    }
}
