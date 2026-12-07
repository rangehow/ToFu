//! Conversation sync snapshot read handler (`GET /api/v4/conversations/{id}/sync`).

use super::*;

// ── 12. GET /api/v4/conversations/{id}/sync ───────────────────────────

fn parse_window_uint(
    params: &BTreeMap<String, Vec<String>>,
    name: &'static str,
    min: i64,
    max: i64,
) -> Result<i64, (String, &'static str)> {
    let Some(vals) = params.get(name) else {
        return Ok(0);
    };
    let [single] = vals.as_slice() else {
        return Err((format!("Invalid conversation {name}"), name));
    };
    if single.is_empty() || !single.bytes().all(|b| b.is_ascii_digit()) {
        return Err((format!("Invalid conversation {name}"), name));
    }
    let Ok(v) = single.parse::<i64>() else {
        return Err((format!("Invalid conversation {name}"), name));
    };
    if !(min..=max).contains(&v) {
        return Err((format!("Invalid conversation {name}"), name));
    }
    Ok(v)
}

pub(super) async fn handle_sync_snapshot(
    routes: &NativeRoutes,
    conv_id: &str,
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
    let params = parse_query_multi(query);
    let segment_payload = match params.get("segmentPayload").map(Vec::as_slice) {
        None | Some([]) => "full",
        Some([s]) if s == "full" || s == "refs" => s.as_str(),
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation segment payload",
                Some("segmentPayload"),
                request_id,
            ));
        }
    };
    let tool_payload = match params.get("toolPayload").map(Vec::as_slice) {
        None | Some([]) => "full",
        Some([s]) if s == "full" || (s == "lazy" && segment_payload == "refs") => s.as_str(),
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation tool payload",
                Some("toolPayload"),
                request_id,
            ));
        }
    };
    let provider_replay = match params.get("providerReplayPayload").map(Vec::as_slice) {
        None | Some([]) => "full",
        Some([s]) if s == "full" || (s == "none" && segment_payload == "refs") => s.as_str(),
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation provider replay payload",
                Some("providerReplayPayload"),
                request_id,
            ));
        }
    };
    let turn_limit: Option<i64> = match params.get("turnWindow").map(Vec::as_slice) {
        None | Some([]) => {
            if params.get("windowLimit").is_some_and(|v| !v.is_empty()) {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "windowLimit requires a bounded conversation tail",
                    Some("windowLimit"),
                    request_id,
                ));
            }
            None
        }
        Some([tw]) if tw == "full" => {
            let wl = match parse_window_uint(&params, "windowLimit", 1, 96) {
                Ok(v) => v,
                Err((msg, field)) => {
                    return Some(native_error_response(
                        method,
                        StatusCode::BAD_REQUEST,
                        &msg,
                        Some(field),
                        request_id,
                    ));
                }
            };
            if wl > 0 {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "windowLimit requires a bounded conversation tail",
                    Some("windowLimit"),
                    request_id,
                ));
            }
            None
        }
        Some([tw]) if tw == "tail-96" => {
            let wl = match parse_window_uint(&params, "windowLimit", 1, 96) {
                Ok(v) => v,
                Err((msg, field)) => {
                    return Some(native_error_response(
                        method,
                        StatusCode::BAD_REQUEST,
                        &msg,
                        Some(field),
                        request_id,
                    ));
                }
            };
            Some(if wl > 0 { wl } else { 96 })
        }
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation snapshot turn window",
                Some("turnWindow"),
                request_id,
            ));
        }
    };
    let max_projection_bytes =
        match parse_window_uint(&params, "windowBytes", WINDOW_BYTES_MIN, WINDOW_BYTES_MAX) {
            Ok(v) => v,
            Err((msg, field)) => {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    &msg,
                    Some(field),
                    request_id,
                ));
            }
        };
    if max_projection_bytes > 0 && turn_limit.is_none() {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "windowBytes requires a bounded conversation tail",
            Some("windowBytes"),
            request_id,
        ));
    }
    let include_artifact_hint = match params.get("artifactHint").map(Vec::as_slice) {
        None | Some([]) => false,
        Some([v]) if v == "has-any" => true,
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation snapshot artifact hint",
                Some("artifactHint"),
                request_id,
            ));
        }
    };

    let read_start = std::time::Instant::now();
    let mut cur_limit = turn_limit;
    let stored = loop {
        let mut payload = Map::new();
        payload.insert(
            "conversation_id".to_owned(),
            Value::String(conv_id.to_owned()),
        );
        payload.insert("user_id".to_owned(), Value::from(user_id));
        if let Some(lim) = cur_limit {
            payload.insert("turn_limit".to_owned(), Value::from(lim));
        }
        if include_artifact_hint {
            payload.insert("include_artifact_hint".to_owned(), Value::Bool(true));
        }
        if max_projection_bytes > 0 {
            payload.insert(
                "max_projection_bytes".to_owned(),
                Value::from(max_projection_bytes),
            );
        }
        match routes.query("turn.sync.snapshot", payload).await {
            Ok(val) => break val,
            Err(err) if err.is_resource_bound_refusal() => {
                if let Some(lim) = cur_limit.filter(|&l| l > 1) {
                    cur_limit = Some((lim / 2).max(1));
                    continue;
                }
                return Some(native_storage_error_response(
                    method,
                    &err,
                    "conversation.sync.snapshot",
                    request_id,
                ));
            }
            Err(err) => {
                return Some(native_storage_error_response(
                    method,
                    &err,
                    "conversation.sync.snapshot",
                    request_id,
                ));
            }
        }
    };
    let read_ms = read_start.elapsed().as_secs_f64() * 1000.0;

    if stored.is_null() {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation not found",
            None,
            request_id,
        ));
    }
    let Some(obj) = stored.as_object() else {
        return Some(native_storage_error_response(
            method,
            &RouteStorageError::new(
                "database_protocol_error",
                "Invalid conversation sync snapshot result",
                false,
                None,
                Some("turn.sync.snapshot".to_owned()),
            ),
            "conversation.sync.snapshot",
            request_id,
        ));
    };
    let sequence = obj.get("syncSequence").and_then(Value::as_i64).unwrap_or(0);
    let epoch = obj
        .get("authorityEpoch")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_lineage_value(epoch) {
        return Some(native_storage_error_response(
            method,
            &RouteStorageError::new(
                "database_protocol_error",
                "turn.sync.snapshot result carries no replay lineage",
                false,
                None,
                Some("turn.sync.snapshot".to_owned()),
            ),
            "conversation.sync.snapshot",
            request_id,
        ));
    }
    let head_digest = match obj.get("headDigest") {
        Some(Value::Null) => String::new(),
        Some(Value::String(s)) if is_lineage_value(s) => s.clone(),
        _ => {
            return Some(native_storage_error_response(
                method,
                &RouteStorageError::new(
                    "database_protocol_error",
                    "turn.sync.snapshot result carries no replay lineage",
                    false,
                    None,
                    Some("turn.sync.snapshot".to_owned()),
                ),
                "conversation.sync.snapshot",
                request_id,
            ));
        }
    };
    let Ok(cursor) = encode_cursor(
        conv_id,
        user_id,
        &ReplayPosition {
            sequence,
            epoch: epoch.to_owned(),
            digest: head_digest,
        },
    ) else {
        return Some(native_storage_error_response(
            method,
            &RouteStorageError::new(
                "database_protocol_error",
                "turn.sync.snapshot result carries no replay lineage",
                false,
                None,
                Some("turn.sync.snapshot".to_owned()),
            ),
            "conversation.sync.snapshot",
            request_id,
        ));
    };

    let mut turns = obj
        .get("turns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for turn in &mut turns {
        #[cfg(unix)]
        if let Some(principal) = principal {
            crate::routes::conversations_ext::attach_legacy_file_history_resume(
                routes, principal, user_id, conv_id, turn,
            )
            .await;
        }
        if let Some(tobj) = turn.as_object_mut() {
            let needs_pres = tobj
                .get("presentationId")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty);
            if needs_pres {
                let tid = tobj
                    .get("turnId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                tobj.insert("presentationId".to_owned(), Value::String(tid));
            }
        }
        adapt_turn_read(turn);
        if !normalize_public_turn(turn) && !snapshot_projection::normalize_legacy(turn) {
            return Some(crate::routes::v4_native_runtime_unavailable(
                method,
                "Stored turn projection could not be normalized.",
                &format!("/api/v4/conversations/{conv_id}/sync"),
                request_id,
            ));
        }
    }

    let settings = public_settings(obj.get("settings"), false);
    let mut env = Map::new();
    env.insert("ok".to_owned(), Value::Bool(true));
    env.insert(
        "contract".to_owned(),
        Value::String("tofu.conversation-sync.snapshot/v1".to_owned()),
    );
    env.insert(
        "scope".to_owned(),
        json!({
            "kind": "conversation",
            "ownerId": user_id,
            "threadId": conv_id,
        }),
    );
    env.insert(
        "conversationId".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    env.insert(
        "conversationRevision".to_owned(),
        Value::from(
            obj.get("conversationRevision")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        ),
    );
    env.insert("syncSeq".to_owned(), Value::from(sequence));
    env.insert("cursor".to_owned(), Value::String(cursor));
    env.insert(
        "serverBootId".to_owned(),
        Value::String(server_boot_id().to_owned()),
    );
    env.insert(
        "heartbeatIntervalMs".to_owned(),
        Value::from(SYNC_HEARTBEAT_INTERVAL_MS),
    );
    env.insert("settings".to_owned(), settings);
    env.insert("turns".to_owned(), Value::Array(turns));
    if segment_payload == "refs" {
        snapshot_projection::apply(
            &mut env,
            conv_id,
            &turn_image_owner_scope(user_id, conv_id),
            tool_payload == "lazy",
            provider_replay == "none",
        );
    }
    env.insert(
        "attempts".to_owned(),
        Value::Array(
            obj.get("attempts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    env.insert(
        "queueItems".to_owned(),
        Value::Array(
            obj.get("queueItems")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        ),
    );
    env.insert("pushWithheld".to_owned(), Value::Bool(false));
    if let Some(Value::Object(phase)) = obj.get("activeAttemptPhase") {
        env.insert(
            "activeAttemptPhase".to_owned(),
            Value::Object(phase.clone()),
        );
    }
    if let Some(Value::Object(window)) = obj.get("turnWindow") {
        env.insert("turnWindow".to_owned(), Value::Object(window.clone()));
    }
    if include_artifact_hint {
        if let Some(Value::Bool(has_art)) = obj.get("hasArtifacts") {
            env.insert("hasArtifacts".to_owned(), Value::Bool(*has_art));
        }
    }

    let enc_start = std::time::Instant::now();
    let bytes = serde_json::to_vec(&Value::Object(env)).unwrap_or_else(|_| b"{}".to_vec());
    let encode_ms = enc_start.elapsed().as_secs_f64() * 1000.0;
    let mut extra = Vec::new();
    if let Ok(st) = HeaderValue::from_str(&format!(
        "snapshot;dur={read_ms:.2}, encode;dur={encode_ms:.2}"
    )) {
        extra.push((HeaderName::from_static("server-timing"), st));
    }
    Some(json_bytes_response(
        method,
        StatusCode::OK,
        bytes,
        None,
        &extra,
    ))
}

