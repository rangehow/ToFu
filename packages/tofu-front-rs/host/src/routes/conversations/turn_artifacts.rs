//! Turn tool-result, turn image, and turn tool-effect read handlers.

use super::*;

// ── 6-8. Turn Tool Results, Turn Images, Turn Tool Effects ────────────

fn parse_turn_projection_fence(
    conv_id: &str,
    turn_id: &str,
    params: &BTreeMap<String, Vec<String>>,
    label: &str,
) -> Result<(i64, String), (String, Option<&'static str>)> {
    if conv_id.is_empty()
        || conv_id.chars().count() > 256
        || turn_id.is_empty()
        || turn_id.chars().count() > 128
    {
        return Err((format!("Invalid {label} identity"), None));
    }
    let rev_vals = params.get("projectionRevision");
    let Some([rev_raw]) = rev_vals.map(Vec::as_slice) else {
        return Err((
            format!("A {label} projectionRevision is required"),
            Some("projectionRevision"),
        ));
    };
    let Ok(rev) = rev_raw.parse::<i64>() else {
        return Err((
            format!("Invalid {label} projectionRevision"),
            Some("projectionRevision"),
        ));
    };
    if rev < 1 {
        return Err((
            format!("Invalid {label} projectionRevision"),
            Some("projectionRevision"),
        ));
    }
    let scope_vals = params.get("ownerScope");
    let Some([scope_raw]) = scope_vals.map(Vec::as_slice) else {
        return Err((
            format!("A valid {label} ownerScope is required"),
            Some("ownerScope"),
        ));
    };
    if !is_lower_hex_of_len(scope_raw, 24) {
        return Err((
            format!("A valid {label} ownerScope is required"),
            Some("ownerScope"),
        ));
    }
    Ok((rev, scope_raw.clone()))
}

fn zero_exit_code(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Number(n)) => n.as_i64() == Some(0) && !n.is_f64(),
        Some(Value::String(s)) => s == "0",
        _ => false,
    }
}

fn is_safe_command_round(round_record: &Map<String, Value>) -> bool {
    let Some(results) = round_record.get("results").and_then(Value::as_array) else {
        return false;
    };
    if results.is_empty() {
        return false;
    }
    if let Some(args) = round_record.get("toolArgs").and_then(Value::as_object) {
        if json_val_truthy(args.get("background")) {
            return false;
        }
    }
    if let Some(content) = round_record.get("toolContent").and_then(Value::as_str) {
        let total = content.chars().count();
        let tail: String = if total > 2048 {
            content.chars().skip(total - 2048).collect()
        } else {
            content.to_owned()
        };
        if tail.contains("[Command timed out]") || tail.contains("[Command interrupted by") {
            return false;
        }
    }
    let check_obj = |obj: &Map<String, Value>| -> bool {
        if UNSAFE_TOOL_FLAGS
            .iter()
            .any(|k| json_val_truthy(obj.get(*k)))
        {
            return false;
        }
        if let Some(st) = obj.get("status").and_then(Value::as_str) {
            if UNSAFE_TOOL_STATUSES.contains(&st) {
                return false;
            }
        }
        true
    };
    if !check_obj(round_record) {
        return false;
    }
    for item in results {
        let Some(obj) = item.as_object() else {
            return false;
        };
        if let Some(output) = obj.get("output") {
            if !output.is_string() {
                return false;
            }
        }
        if !check_obj(obj) || !zero_exit_code(obj.get("exitCode")) {
            return false;
        }
    }
    true
}

fn is_supported_lazy_tool(round_record: &Map<String, Value>) -> bool {
    let name = round_record
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("");
    LAZY_READ_TOOLS.contains(&name)
        || (COMMAND_TOOLS.contains(&name) && is_safe_command_round(round_record))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_turn_tool_result(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    round_index: i64,
    method: &Method,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            None,
            request_id,
        );
    };
    if !(0..=i32::MAX as i64).contains(&round_index) {
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid tool result round index",
            Some("roundIndex"),
            request_id,
        );
    }
    let params = parse_query_multi(query);
    let (revision, supplied_scope) =
        match parse_turn_projection_fence(conv_id, turn_id, &params, "tool result") {
            Ok(v) => v,
            Err((msg, field)) => {
                return native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    &msg,
                    field,
                    request_id,
                );
            }
        };
    let expected_scope = turn_image_owner_scope(user_id, conv_id);
    if !const_time_eq(supplied_scope.as_bytes(), expected_scope.as_bytes()) {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation tool result not found",
            None,
            request_id,
        );
    }
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(user_id));
    let stored = match routes.query("turn.get", payload).await {
        Ok(val) => val,
        Err(err) => {
            return native_storage_error_response(
                method,
                &err,
                "conversation.sync.tool_result",
                request_id,
            );
        }
    };
    let Some(turn_obj) = stored.as_object() else {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation tool result not found",
            None,
            request_id,
        );
    };
    let current_revision = turn_obj
        .get("projectionRevision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if current_revision != revision {
        let mut body = Map::new();
        body.insert("ok".to_owned(), Value::Bool(false));
        body.insert(
            "error".to_owned(),
            Value::String("tool_result_stale".to_owned()),
        );
        body.insert(
            "currentProjectionRevision".to_owned(),
            Value::from(current_revision),
        );
        if !request_id.is_empty() {
            body.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
        }
        let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        return json_bytes_response(method, StatusCode::CONFLICT, bytes, None, &[]);
    }
    let rounds = turn_obj
        .get("projection")
        .and_then(Value::as_object)
        .and_then(|p| p.get("toolRounds"))
        .and_then(Value::as_array);
    let valid_turn = turn_obj.get("conversationId").and_then(Value::as_str) == Some(conv_id)
        && turn_obj.get("turnId").and_then(Value::as_str) == Some(turn_id)
        && turn_obj.get("status").and_then(Value::as_str) == Some("completed");
    let Some(round_record) = rounds
        .filter(|_| valid_turn)
        .and_then(|arr| arr.get(round_index as usize))
        .and_then(Value::as_object)
    else {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation tool result not found",
            None,
            request_id,
        );
    };
    let call_id = round_record
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let content = round_record.get("toolContent").and_then(Value::as_str);
    if round_record.get("status").and_then(Value::as_str) != Some("done")
        || !is_supported_lazy_tool(round_record)
        || content.is_none()
        || call_id.is_empty()
    {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation tool result not found",
            None,
            request_id,
        );
    }
    let mut out = Map::new();
    out.insert("ok".to_owned(), Value::Bool(true));
    out.insert(
        "contract".to_owned(),
        Value::String("tofu.conversation-sync.tool-result/v1".to_owned()),
    );
    out.insert(
        "conversationId".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    out.insert("turnId".to_owned(), Value::String(turn_id.to_owned()));
    out.insert("toolCallId".to_owned(), Value::String(call_id.to_owned()));
    out.insert("roundIndex".to_owned(), Value::from(round_index));
    out.insert(
        "projectionRevision".to_owned(),
        Value::from(current_revision),
    );
    out.insert(
        "toolContent".to_owned(),
        Value::String(content.unwrap_or("").to_owned()),
    );
    let tool_name = round_record
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("");
    if COMMAND_TOOLS.contains(&tool_name) {
        if let Some(results) = round_record.get("results") {
            out.insert("results".to_owned(), results.clone());
        }
    }
    let bytes = serde_json::to_vec(&Value::Object(out)).unwrap_or_else(|_| b"{}".to_vec());
    json_bytes_response(
        method,
        StatusCode::OK,
        bytes,
        Some("private, no-store"),
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_turn_image(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    image_index: i64,
    method: &Method,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            None,
            request_id,
        );
    };
    if !(0..MAX_TURN_IMAGES).contains(&image_index) {
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid conversation Turn image identity",
            Some("imageIndex"),
            request_id,
        );
    }
    let params = parse_query_multi(query);
    let (revision, supplied_scope) =
        match parse_turn_projection_fence(conv_id, turn_id, &params, "Turn image") {
            Ok(v) => v,
            Err((msg, field)) => {
                return native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    &msg,
                    field,
                    request_id,
                );
            }
        };
    let expected_scope = turn_image_owner_scope(user_id, conv_id);
    if !const_time_eq(supplied_scope.as_bytes(), expected_scope.as_bytes()) {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation Turn image not found",
            None,
            request_id,
        );
    }
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(user_id));
    payload.insert("projection_revision".to_owned(), Value::from(revision));
    payload.insert("image_index".to_owned(), Value::from(image_index));

    let stored = match routes.query("turn.image.get", payload).await {
        Ok(val) => val,
        Err(err) => {
            return native_storage_error_response(
                method,
                &err,
                "conversation.sync.turn_image",
                request_id,
            );
        }
    };
    let Some(obj) = stored.as_object() else {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation Turn image not found",
            None,
            request_id,
        );
    };
    if obj.get("stale") == Some(&Value::Bool(true)) {
        let cur_rev = obj
            .get("projectionRevision")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut body = Map::new();
        body.insert("ok".to_owned(), Value::Bool(false));
        body.insert(
            "error".to_owned(),
            Value::String("turn_image_stale".to_owned()),
        );
        body.insert("currentProjectionRevision".to_owned(), Value::from(cur_rev));
        if !request_id.is_empty() {
            body.insert(
                "request_id".to_owned(),
                Value::String(request_id.to_owned()),
            );
        }
        let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
        bytes.push(b'\n');
        return json_bytes_response(method, StatusCode::CONFLICT, bytes, None, &[]);
    }
    let Some(b64) = obj.get("base64").and_then(Value::as_str) else {
        return native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation Turn image not found",
            None,
            request_id,
        );
    };
    if b64.is_empty() || b64.chars().count() > MAX_TURN_IMAGE_ENCODED_CHARS {
        return native_error_response(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored Turn image exceeds its byte budget",
            None,
            request_id,
        );
    }
    let Some(raw) = decode_standard_base64(b64) else {
        return native_error_response(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored Turn image base64 is corrupt",
            None,
            request_id,
        );
    };
    if raw.is_empty() || raw.len() > MAX_TURN_IMAGE_BYTES {
        return native_error_response(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored Turn image exceeds its byte budget",
            None,
            request_id,
        );
    }
    let Some(media_type) = sniff_image_mime(&raw) else {
        return native_error_response(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "Stored Turn image has an unsupported binary format",
            None,
            request_id,
        );
    };
    let digest = hex::encode(Sha256::digest(&raw));
    let mut resp = if if_none_match_matches(headers, &digest, false) {
        let mut r = Response::new(full_body(Bytes::new()));
        *r.status_mut() = StatusCode::NOT_MODIFIED;
        r
    } else {
        let len = raw.len();
        let body = if *method == Method::HEAD {
            full_body(Bytes::new())
        } else {
            full_body(Bytes::from(raw))
        };
        let mut r = Response::new(body);
        *r.status_mut() = StatusCode::OK;
        r.headers_mut().insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static(media_type),
        );
        if let Ok(cl) = HeaderValue::from_str(&len.to_string()) {
            r.headers_mut().insert(http::header::CONTENT_LENGTH, cl);
        }
        r
    };
    if let Ok(ev) = HeaderValue::from_str(&format!("\"{digest}\"")) {
        resp.headers_mut().insert(ETAG, ev);
    }
    resp.headers_mut().insert(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    resp.headers_mut().insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    resp
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_turn_tool_effect(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    operation_id: &str,
    method: &Method,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(user_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "Authentication required",
            None,
            request_id,
        ));
    };
    if conv_id.is_empty()
        || conv_id.chars().count() > 256
        || turn_id.is_empty()
        || turn_id.chars().count() > 128
        || !is_lower_hex_of_len(operation_id, 32)
    {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid tool occurrence identity",
            None,
            request_id,
        ));
    }
    let params = parse_query_multi(query);
    let Some([scope_raw]) = params.get("ownerScope").map(Vec::as_slice) else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "A valid tool effect ownerScope is required",
            None,
            request_id,
        ));
    };
    if !is_lower_hex_of_len(scope_raw, 24) {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "A valid tool effect ownerScope is required",
            None,
            request_id,
        ));
    }
    let expected_scope = turn_image_owner_scope(user_id, conv_id);
    if !const_time_eq(scope_raw.as_bytes(), expected_scope.as_bytes()) {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Tool occurrence not found",
            None,
            request_id,
        ));
    }
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(user_id));
    let stored = match routes.query("turn.get", payload).await {
        Ok(val) => val,
        Err(err) => {
            return Some(native_storage_error_response(
                method,
                &err,
                "conversation.sync.tool_effect",
                request_id,
            ));
        }
    };
    let Some(turn_obj) = stored.as_object() else {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Tool occurrence not found",
            None,
            request_id,
        ));
    };
    let empty_vec = Vec::new();
    let rows = turn_obj
        .get("projection")
        .and_then(Value::as_object)
        .and_then(|p| p.get("toolRounds"))
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let matches: Vec<&Map<String, Value>> = rows
        .iter()
        .filter_map(Value::as_object)
        .filter(|row| {
            row.get("executionEffect")
                .and_then(Value::as_object)
                .and_then(|e| e.get("operationId"))
                .and_then(Value::as_str)
                == Some(operation_id)
        })
        .collect();
    if matches.is_empty() {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Tool occurrence not found",
            None,
            request_id,
        ));
    }
    let (outcome, reason) = if matches.len() != 1 {
        ("unknown", "evidence_conflict")
    } else {
        let row = matches[0];
        let effect = row.get("executionEffect").and_then(Value::as_object)?;
        let reference = effect.get("reconciliation").and_then(Value::as_object);
        if effect.get("scope").and_then(Value::as_str) != Some("attempt")
            || !row
                .get("toolName")
                .and_then(Value::as_str)
                .is_some_and(tofu_contracts::project_file_write::supports_managed_replacement)
            || reference.is_none()
        {
            ("unknown", "unsupported")
        } else {
            let ref_obj = reference?;
            if row.get("taskId") != ref_obj.get("taskId") {
                ("unknown", "evidence_conflict")
            } else if ref_obj.get("kind").and_then(Value::as_str) == Some("project_file_write")
                && effect.get("recovery").and_then(Value::as_str) == Some("reconcile")
            {
                #[cfg(unix)]
                if let Some(principal) = principal {
                    crate::routes::conversations_ext::inspect_managed_file_effect(
                        routes,
                        principal,
                        user_id,
                        conv_id,
                        turn_id,
                        operation_id,
                        &Value::Object(ref_obj.clone()),
                    )
                    .await
                } else {
                    ("unknown", "unsupported")
                }
                #[cfg(not(unix))]
                ("unknown", "unsupported")
            } else {
                // The resident writer verifies the prepared file itself; this
                // read reports the recorded evidence without re-inspecting disk.
                ("prepared", "resident_writer")
            }
        }
    };
    let env = json!({
        "ok": true,
        "contract": "tofu.conversation-sync.tool-effect-inspection/v1",
        "conversationId": conv_id,
        "turnId": turn_id,
        "operationId": operation_id,
        "outcome": outcome,
        "reason": reason,
    });
    let bytes = serde_json::to_vec(&env).unwrap_or_else(|_| b"{}".to_vec());
    Some(json_bytes_response(
        method,
        StatusCode::OK,
        bytes,
        Some("private, no-store"),
        &[],
    ))
}
