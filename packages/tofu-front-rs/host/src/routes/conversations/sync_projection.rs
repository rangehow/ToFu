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

/// Fallback for huge or non-linear branched conversations whose full
/// `turn.sync.snapshot` exceeds the 64 MiB frame cap (`database_resource_exhausted`):
/// fetches a bounded tail window on the `"main"` lane via `turn.sync.page`
/// (with `sync_sequence` handshake and halving on resource exhaustion) plus
/// O(1) `conversation.get(derive_messages: false)` and `queue.list`.
async fn build_bounded_page_sync_fallback(
    routes: &NativeRoutes,
    user_id: i64,
    conv_id: &str,
    initial_limit: i64,
    max_projection_bytes: i64,
) -> Result<Option<Value>, RouteStorageError> {
    let mut page_limit = initial_limit.clamp(1, 96);
    let mut expected_seq = 0_u64;
    let mut stale_retries = 0_u8;
    let mut page_obj = loop {
        let mut payload = Map::new();
        payload.insert(
            "conversation_id".to_owned(),
            Value::String(conv_id.to_owned()),
        );
        payload.insert("user_id".to_owned(), Value::from(user_id));
        payload.insert("lane_id".to_owned(), Value::String("main".to_owned()));
        payload.insert("before_ordinal".to_owned(), Value::from(i64::MAX));
        payload.insert("limit".to_owned(), Value::from(page_limit));
        payload.insert("sync_sequence".to_owned(), Value::from(expected_seq));
        if max_projection_bytes > 0 {
            payload.insert(
                "max_projection_bytes".to_owned(),
                Value::from(max_projection_bytes),
            );
        }
        match routes.query("turn.sync.page", payload).await {
            Ok(Value::Null) => return Ok(Some(Value::Null)),
            Ok(Value::Object(obj)) => {
                if obj.get("stale").and_then(Value::as_bool) == Some(true) {
                    if let Some(head) = obj.get("syncSequence").and_then(Value::as_u64) {
                        if head != expected_seq && stale_retries < 3 {
                            expected_seq = head;
                            stale_retries += 1;
                            continue;
                        }
                    }
                    return Ok(None);
                }
                break obj;
            }
            Err(err) if err.is_resource_bound_refusal() && page_limit > 1 => {
                page_limit = (page_limit / 2).max(1);
                continue;
            }
            _ => return Ok(None),
        }
    };

    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(user_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));

    let mut queue_payload = Map::new();
    queue_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    queue_payload.insert("user_id".to_owned(), Value::from(user_id));

    let (conv_res, queue_res) = tokio::join!(
        routes.query("conversation.get", conv_payload),
        routes.query("queue.list", queue_payload),
    );
    let settings = match conv_res {
        Ok(Value::Null) => return Ok(Some(Value::Null)),
        Ok(doc) => doc
            .get("metadata")
            .and_then(|m| m.get("settings"))
            .or_else(|| doc.get("settings"))
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new())),
        Err(conv_err) => {
            eprintln!(
                "[sync_projection] conversation.get failed in bounded fallback user_id={user_id} conv_id={conv_id} code={} retryable={} detail={}",
                conv_err.code, conv_err.retryable, conv_err.message
            );
            return Err(conv_err);
        }
    };
    let queue_items = match queue_res {
        Ok(raw) => match raw {
            Value::Array(items) => items,
            Value::Object(obj) => obj
                .get("items")
                .or_else(|| obj.get("queueItems"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            _ => Vec::new(),
        },
        Err(queue_err) => {
            eprintln!(
                "[sync_projection] queue.list failed in bounded fallback user_id={user_id} conv_id={conv_id} code={} retryable={} detail={}",
                queue_err.code, queue_err.retryable, queue_err.message
            );
            return Err(queue_err);
        }
    };

    let next_before_ordinal = page_obj.remove("nextBeforeOrdinal").unwrap_or(Value::Null);
    let has_more = page_obj
        .remove("hasMore")
        .as_ref()
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let total_turns = page_obj
        .remove("totalTurns")
        .unwrap_or_else(|| Value::from(0));
    let lane_id = page_obj
        .remove("laneId")
        .unwrap_or_else(|| Value::String("main".to_owned()));

    let mut synthesized = Map::new();
    synthesized.insert(
        "conversationId".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    if let Some(v) = page_obj.remove("conversationRevision") {
        synthesized.insert("conversationRevision".to_owned(), v);
    }
    if let Some(v) = page_obj.remove("syncSequence") {
        synthesized.insert("syncSequence".to_owned(), v);
    }
    if let Some(v) = page_obj.remove("authorityEpoch") {
        synthesized.insert("authorityEpoch".to_owned(), v);
    }
    if let Some(v) = page_obj.remove("headDigest") {
        synthesized.insert("headDigest".to_owned(), v);
    }
    synthesized.insert("settings".to_owned(), settings);
    synthesized.insert(
        "turns".to_owned(),
        page_obj
            .remove("turns")
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    synthesized.insert(
        "attempts".to_owned(),
        page_obj
            .remove("attempts")
            .unwrap_or_else(|| Value::Array(Vec::new())),
    );
    synthesized.insert("queueItems".to_owned(), Value::Array(queue_items));
    synthesized.insert(
        "turnWindow".to_owned(),
        json!({
            "laneId": lane_id,
            "nextBeforeOrdinal": if has_more { next_before_ordinal } else { Value::Null },
            "hasMore": has_more,
            "totalTurns": total_turns,
        }),
    );
    Ok(Some(Value::Object(synthesized)))
}

pub(super) async fn handle_sync_snapshot(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    query: Option<&str>,
    headers: &HeaderMap,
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
                if cur_limit.is_none() {
                    // Long-lived Coordinator conversations exceed the 64 MiB
                    // unbounded full-history frame cap; downgrade cleanly to a
                    // bounded reverse tail window instead of returning HTTP 500.
                    cur_limit = Some(64);
                    continue;
                }
                // Even `turn_limit = 1` hit `database_resource_exhausted` (for
                // example a non-linear branched Coordinator conversation where
                // `turn.sync.snapshot` fell back to a full-history scan). Fall
                // back to bounded `turn.sync.page` on `"main"` lane + O(1)
                // `conversation.get(derive_messages: false)` + `queue.list`.
                match build_bounded_page_sync_fallback(
                    routes,
                    user_id,
                    conv_id,
                    cur_limit.unwrap_or(16),
                    max_projection_bytes,
                )
                .await
                {
                    Ok(Some(synthesized)) => break synthesized,
                    Ok(None) => {
                        return Some(native_storage_error_response(
                            method,
                            &err,
                            "conversation.sync.snapshot",
                            request_id,
                        ));
                    }
                    Err(fallback_err) => {
                        return Some(native_storage_error_response(
                            method,
                            &fallback_err,
                            "conversation.get",
                            request_id,
                        ));
                    }
                }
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
    let Value::Object(mut obj) = stored else {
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

    let mut turns = match obj.remove("turns") {
        Some(Value::Array(arr)) => arr,
        _ => Vec::new(),
    };
    let mut attempts = match obj.remove("attempts") {
        Some(Value::Array(arr)) => arr,
        _ => Vec::new(),
    };
    let mut turn_window = match obj.remove("turnWindow") {
        Some(Value::Object(window)) => Some(window),
        _ => None,
    };
    let session_boundary = session_clear::apply_sync_session_boundary_floor(
        obj.get("settings"),
        &mut turns,
        &mut attempts,
        &mut turn_window,
    );
    crate::routes::swarm::hydrate_turns_swarm_snapshots(routes, principal, user_id, &mut turns)
        .await;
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
    env.insert("attempts".to_owned(), Value::Array(attempts));
    env.insert(
        "queueItems".to_owned(),
        Value::Array(match obj.remove("queueItems") {
            Some(Value::Array(arr)) => arr,
            _ => Vec::new(),
        }),
    );
    env.insert("pushWithheld".to_owned(), Value::Bool(false));
    if let Some(Value::Object(phase)) = obj.remove("activeAttemptPhase") {
        env.insert("activeAttemptPhase".to_owned(), Value::Object(phase));
    }
    if let Some(window) = turn_window {
        env.insert("turnWindow".to_owned(), Value::Object(window));
    }
    if let Some(boundary) = session_boundary {
        env.insert("sessionBoundary".to_owned(), boundary.to_public_json());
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
    Some(json_bytes_gzip_response(
        method,
        headers,
        StatusCode::OK,
        bytes,
        Some("private, no-store"),
        &extra,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};

    enum ConvGetBehavior {
        RequireConvId(Value),
        Null,
        Error(RouteStorageError),
    }

    enum QueueListBehavior {
        RequireConvId(Value),
        Error(RouteStorageError),
    }

    struct FallbackMockStore {
        conv_get: ConvGetBehavior,
        conv_get_payloads: Mutex<Vec<Map<String, Value>>>,
        queue_list: QueueListBehavior,
        queue_list_payloads: Mutex<Vec<Map<String, Value>>>,
    }

    impl ApiStoragePort for FallbackMockStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "turn.sync.snapshot" => Err(RouteStorageError::new(
                    "database_resource_exhausted",
                    "snapshot frame exceeded cap",
                    false,
                    None,
                    Some("turn.sync.snapshot".to_owned()),
                )),
                "turn.sync.page" => Ok(json!({
                    "conversationRevision": 3,
                    "syncSequence": 7,
                    "authorityEpoch": "0123456789abcdef",
                    "headDigest": Value::Null,
                    "turns": [],
                    "attempts": [],
                    "hasMore": false,
                    "totalTurns": 10,
                    "laneId": "main",
                })),
                "conversation.get" => {
                    self.conv_get_payloads.lock().unwrap().push(payload.clone());
                    match &self.conv_get {
                        ConvGetBehavior::RequireConvId(doc) => {
                            if payload.get("conv_id").and_then(Value::as_str).is_some()
                                && !payload.contains_key("include_messages")
                            {
                                Ok(doc.clone())
                            } else {
                                Err(RouteStorageError::new(
                                    "database_invalid_payload",
                                    "conversation.get: missing conv_id",
                                    false,
                                    None,
                                    Some("conversation.get".to_owned()),
                                ))
                            }
                        }
                        ConvGetBehavior::Null => Ok(Value::Null),
                        ConvGetBehavior::Error(err) => Err(err.clone()),
                    }
                }
                "queue.list" => {
                    self.queue_list_payloads
                        .lock()
                        .unwrap()
                        .push(payload.clone());
                    match &self.queue_list {
                        QueueListBehavior::RequireConvId(items) => {
                            if payload.get("conv_id").and_then(Value::as_str).is_some()
                                && !payload.contains_key("conversation_id")
                            {
                                Ok(items.clone())
                            } else {
                                Err(RouteStorageError::new(
                                    "database_invalid_payload",
                                    "queue.list: missing conv_id",
                                    false,
                                    None,
                                    Some("queue.list".to_owned()),
                                ))
                            }
                        }
                        QueueListBehavior::Error(err) => Err(err.clone()),
                    }
                }
                other => Err(RouteStorageError::new(
                    "database_unsupported",
                    format!("unexpected op: {other}"),
                    false,
                    None,
                    Some(other.to_owned()),
                )),
            }
        }

        fn command(
            &self,
            operation: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Err(RouteStorageError::new(
                "database_unsupported",
                format!("unexpected command: {operation}"),
                false,
                None,
                Some(operation.to_owned()),
            ))
        }
    }

    fn owner_principal(owner_id: i64) -> AuthContext {
        AuthContext {
            key_id: "k-sync".to_owned(),
            name: "sync-user".to_owned(),
            scopes: BTreeSet::from(["conversations".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_id),
            account_user_id: String::new(),
            tenant_id: None,
        }
    }

    async fn read_json(resp: Response<BoxBody>) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body = serde_json::from_slice(&bytes).unwrap();
        (status, body)
    }

    #[tokio::test]
    async fn bounded_page_fallback_uses_conv_id_without_include_messages_and_keeps_settings() {
        let store = Arc::new(FallbackMockStore {
            conv_get: ConvGetBehavior::RequireConvId(json!({
                "metadata": {
                    "settings": {
                        "model": "test-model"
                    }
                }
            })),
            conv_get_payloads: Mutex::new(Vec::new()),
            queue_list: QueueListBehavior::RequireConvId(Value::Array(Vec::new())),
            queue_list_payloads: Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let principal = owner_principal(7);

        let resp = handle_sync_snapshot(
            &routes,
            "conv-42",
            &Method::GET,
            Some("turnWindow=tail-96&windowLimit=1"),
            &HeaderMap::new(),
            Some(&principal),
            "req-sync-ok",
        )
        .await
        .expect("sync response");
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        let (status, body) = read_json(resp).await;
        assert_eq!(status, StatusCode::OK, "body={body}");
        assert_eq!(body["settings"]["model"], json!("test-model"));

        let payloads = store.conv_get_payloads.lock().unwrap();
        assert_eq!(payloads.len(), 1);
        let sent = &payloads[0];
        assert_eq!(sent.get("conv_id"), Some(&json!("conv-42")));
        assert!(!sent.contains_key("conversation_id"));
        assert_eq!(sent.get("user_id"), Some(&json!(7)));
        assert_eq!(sent.get("derive_messages"), Some(&json!(false)));
        assert!(!sent.contains_key("include_messages"));
    }

    #[tokio::test]
    async fn bounded_page_fallback_surfaces_unexpected_conversation_get_error() {
        let store = Arc::new(FallbackMockStore {
            conv_get: ConvGetBehavior::Error(RouteStorageError::new(
                "database_unavailable",
                "storage backend temporarily offline",
                true,
                Some(250),
                Some("conversation.get".to_owned()),
            )),
            conv_get_payloads: Mutex::new(Vec::new()),
            queue_list: QueueListBehavior::RequireConvId(Value::Array(Vec::new())),
            queue_list_payloads: Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(store);
        let principal = owner_principal(7);

        let resp = handle_sync_snapshot(
            &routes,
            "conv-42",
            &Method::GET,
            Some("turnWindow=tail-96&windowLimit=1"),
            &HeaderMap::new(),
            Some(&principal),
            "req-sync-err",
        )
        .await
        .expect("sync response");
        let (status, body) = read_json(resp).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body={body}");
        assert_eq!(body["ok"], json!(false));
        assert_eq!(body["storageCode"], json!("database_unavailable"));
    }

    #[tokio::test]
    async fn bounded_page_fallback_preserves_null_conversation_as_not_found() {
        let store = Arc::new(FallbackMockStore {
            conv_get: ConvGetBehavior::Null,
            conv_get_payloads: Mutex::new(Vec::new()),
            queue_list: QueueListBehavior::RequireConvId(Value::Array(Vec::new())),
            queue_list_payloads: Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(store);
        let principal = owner_principal(7);

        let resp = handle_sync_snapshot(
            &routes,
            "conv-42",
            &Method::GET,
            Some("turnWindow=tail-96&windowLimit=1"),
            &HeaderMap::new(),
            Some(&principal),
            "req-sync-null",
        )
        .await
        .expect("sync response");
        let (status, body) = read_json(resp).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "body={body}");
    }

    #[tokio::test]
    async fn bounded_page_fallback_queue_list_uses_conv_id_and_keeps_items() {
        let store = Arc::new(FallbackMockStore {
            conv_get: ConvGetBehavior::RequireConvId(json!({ "metadata": { "settings": {} } })),
            conv_get_payloads: Mutex::new(Vec::new()),
            queue_list: QueueListBehavior::RequireConvId(json!([
                { "id": "q-1", "content": "queued follow-up" }
            ])),
            queue_list_payloads: Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let principal = owner_principal(7);

        let resp = handle_sync_snapshot(
            &routes,
            "conv-42",
            &Method::GET,
            Some("turnWindow=tail-96&windowLimit=1"),
            &HeaderMap::new(),
            Some(&principal),
            "req-sync-queue-ok",
        )
        .await
        .expect("sync response");
        let (status, body) = read_json(resp).await;
        assert_eq!(status, StatusCode::OK, "body={body}");
        assert_eq!(
            body["queueItems"],
            json!([{ "id": "q-1", "content": "queued follow-up" }])
        );

        let payloads = store.queue_list_payloads.lock().unwrap();
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0].get("conv_id"), Some(&json!("conv-42")));
        assert!(!payloads[0].contains_key("conversation_id"));
        assert_eq!(payloads[0].get("user_id"), Some(&json!(7)));
    }

    #[tokio::test]
    async fn bounded_page_fallback_surfaces_queue_list_error() {
        let store = Arc::new(FallbackMockStore {
            conv_get: ConvGetBehavior::RequireConvId(json!({ "metadata": { "settings": {} } })),
            conv_get_payloads: Mutex::new(Vec::new()),
            queue_list: QueueListBehavior::Error(RouteStorageError::new(
                "database_unavailable",
                "queue store temporarily offline",
                true,
                Some(250),
                Some("queue.list".to_owned()),
            )),
            queue_list_payloads: Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(store);
        let principal = owner_principal(7);

        let resp = handle_sync_snapshot(
            &routes,
            "conv-42",
            &Method::GET,
            Some("turnWindow=tail-96&windowLimit=1"),
            &HeaderMap::new(),
            Some(&principal),
            "req-sync-queue-err",
        )
        .await
        .expect("sync response");
        let (status, body) = read_json(resp).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body={body}");
        assert_eq!(body["ok"], json!(false));
        assert_eq!(body["storageCode"], json!("database_unavailable"));
    }
}
