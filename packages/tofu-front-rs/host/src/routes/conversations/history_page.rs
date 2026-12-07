//! Turn read adapters, single-turn read, and paginated turn history handlers.

use super::*;

// ── Turn read adapters (mirrors lib/conversation_sync/service.py +
//    lib/turn_projection_segments.py for modern normalized & simple turns) ──

pub(super) fn adapt_turn_read(turn: &mut Value) {
    let Some(turn_obj) = turn.as_object_mut() else {
        return;
    };
    let Some(projection) = turn_obj
        .get_mut("projection")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    // 1. `_backfill_legacy_observation_attempt_ids`
    if let Some(observations) = projection
        .get_mut("timingTrace")
        .and_then(Value::as_object_mut)
        .and_then(|trace| trace.get_mut("clientObservations"))
        .and_then(Value::as_array_mut)
    {
        for item in observations.iter_mut() {
            if let Some(obs) = item.as_object_mut() {
                obs.entry("attemptId".to_owned())
                    .or_insert_with(|| Value::String(String::new()));
            }
        }
    }
    // 2. `_drop_legacy_last_round_usage_attribution`
    if let Some(last_round) = projection
        .get_mut("lastRoundUsage")
        .and_then(Value::as_object_mut)
    {
        for key in LEGACY_LAST_ROUND_USAGE_FIELDS {
            last_round.remove(key);
        }
    }
}

/// Normalize one Turn for public read (`public_turn_with_stable_segments`).
///
/// Returns `true` when normalized cleanly in Rust with exact parity to
/// `lib/turn_projection_segments.py`, or `false` when a legacy archived Turn
/// requires Python's historical backfill/re-assembly (in which case the router
/// returns `None` and proxies transparently to Python).
pub(super) fn normalize_public_turn(turn: &mut Value) -> bool {
    let Some(turn_obj) = turn.as_object_mut() else {
        return true;
    };
    let status = turn_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed")
        .to_owned();
    // Pending / running turns are never mutated on read (they are live patch bases).
    if matches!(status.as_str(), "pending" | "running") {
        return true;
    }
    let actor = turn_obj
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("assistant")
        .to_owned();
    let Some(projection) = turn_obj
        .get_mut("projection")
        .and_then(Value::as_object_mut)
    else {
        return true;
    };

    // Refuse legacy overlay keys outside PUBLIC_PROJECTION_FIELDS so Python's
    // `normalize_projection_document` owns historical field lifting.
    if projection
        .keys()
        .any(|key| !PUBLIC_PROJECTION_FIELDS.contains(&key.as_str()))
    {
        return false;
    }
    // Complex normalized sub-documents handled by Python's projection_patch:
    if projection.contains_key("proposedPlan")
        || projection.contains_key("planExecution")
        || projection.contains_key("activityTimeline")
        || projection.contains_key("rolledBack")
    {
        return false;
    }

    // Reserve sidecar block IDs (mirroring `_normalize_sidecar_blocks`).
    let mut reserved_ids: BTreeSet<String> = BTreeSet::new();
    for (field, fallback) in SIDECAR_BLOCK_FIELDS {
        if let Some(sidecar) = projection.get_mut(*field).and_then(Value::as_object_mut) {
            let block_id = sidecar
                .get("blockId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(fallback)
                .to_owned();
            sidecar.insert("blockId".to_owned(), Value::String(block_id.clone()));
            reserved_ids.insert(block_id);
        }
    }
    if ATTACHMENT_SIDECAR_FIELDS.iter().any(|field| {
        projection.get(*field).is_some_and(|value| match value {
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => !map.is_empty(),
            Value::String(text) => !text.is_empty(),
            Value::Bool(flag) => *flag,
            Value::Number(_) => true,
            Value::Null => false,
        })
    }) {
        reserved_ids.insert("attachments".to_owned());
    }
    if let Some(provenance) = projection.get("provenance").and_then(Value::as_object) {
        if provenance.contains_key("blockId") {
            let block_id = provenance
                .get("blockId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("provenance");
            reserved_ids.insert(block_id.to_owned());
        }
    }
    for (field, channel) in INJECTION_LANE_FIELDS {
        if let Some(Value::Array(records)) = projection.get_mut(*field) {
            let mut claimed: BTreeMap<String, usize> = BTreeMap::new();
            for item in records.iter_mut() {
                let Some(record) = item.as_object_mut() else {
                    continue;
                };
                let declared = record
                    .get("blockId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
                let preferred = declared.unwrap_or_else(|| {
                    let round_token = record
                        .get("round")
                        .and_then(Value::as_i64)
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "unknown".to_owned());
                    format!("injection:{channel}:round-{round_token}")
                });
                let count = claimed.entry(preferred.clone()).or_insert(0);
                *count += 1;
                let block_id = if *count == 1 {
                    preferred
                } else {
                    format!("{preferred}~{count}")
                };
                record.insert("blockId".to_owned(), Value::String(block_id.clone()));
                reserved_ids.insert(block_id);
            }
        }
    }

    let tool_rounds = projection
        .get("toolRounds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // If any toolRound carries L1/_persistCompacted compaction, let Python
    // synchronize the compacted tool segment mirrors.
    if tool_rounds.iter().any(|round| {
        round.as_object().is_some_and(|obj| {
            obj.get("compactionLayer").and_then(Value::as_str) == Some("L1")
                || obj.get("_persistCompacted").and_then(Value::as_bool) == Some(true)
        })
    }) {
        return false;
    }

    let content = projection
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let thinking = projection
        .get("thinking")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let mut segments: Vec<Map<String, Value>> = match projection.get("segments") {
        Some(Value::Array(items)) => {
            let mut valid = Vec::with_capacity(items.len());
            let mut covered_tool_ids: BTreeMap<String, usize> = BTreeMap::new();
            for item in items {
                let Some(obj) = item.as_object() else {
                    return false;
                };
                let Some(seg_type) = obj.get("type").and_then(Value::as_str) else {
                    return false;
                };
                match seg_type {
                    "text" | "thinking" => {
                        if !obj.get("text").is_some_and(Value::is_string) {
                            return false;
                        }
                        valid.push(obj.clone());
                    }
                    "system_note" => {
                        // System-note normalization has noteKind/action tables;
                        // fall through to Python when present.
                        return false;
                    }
                    "tool_use" => {
                        let Some(result) = obj.get("result").and_then(Value::as_object) else {
                            return false;
                        };
                        let mut seg = obj.clone();
                        if result.get("status").is_some_and(|value| !value.is_string()) {
                            let mut cleaned_result = result.clone();
                            cleaned_result.remove("status");
                            seg.insert("result".to_owned(), Value::Object(cleaned_result));
                        }
                        if let Some(call_id) = seg
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                        {
                            *covered_tool_ids.entry(call_id.to_owned()).or_insert(0) += 1;
                        }
                        valid.push(seg);
                    }
                    _ => return false,
                }
            }
            // Check `_segments_missing_tool_round`: if any real tool round is
            // absent from segments, let Python re-assemble.
            let mut seen_rounds: BTreeMap<String, usize> = BTreeMap::new();
            for round in &tool_rounds {
                let Some(obj) = round.as_object() else {
                    continue;
                };
                if obj.get("syntheticInbox").and_then(Value::as_bool) == Some(true)
                    || obj.get("toolName").and_then(Value::as_str) == Some("_inbox")
                {
                    continue;
                }
                let call_id = obj
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if call_id.is_empty() {
                    continue;
                }
                let occ = seen_rounds.entry(call_id.to_owned()).or_insert(0);
                *occ += 1;
                if *occ > covered_tool_ids.get(call_id).copied().unwrap_or(0) {
                    return false;
                }
            }
            valid
        }
        None => {
            if !tool_rounds.is_empty() {
                // Needs `assemble_segments` for toolRounds -> proxy to Python.
                return false;
            }
            Vec::new()
        }
        Some(_) => return false,
    };

    // `_synchronize_terminal_blocks`
    let terminal_text_index = segments.iter().rposition(|seg| {
        seg.get("type").and_then(Value::as_str) == Some("text")
            && (seg.get("terminal").and_then(Value::as_bool) == Some(true)
                || seg.get("deliverable").and_then(Value::as_bool) == Some(true))
    });
    let resumable = matches!(status.as_str(), "interrupted" | "truncated");
    let terminal_text_index = match terminal_text_index {
        Some(index) => {
            let seg = &mut segments[index];
            seg.insert("text".to_owned(), Value::String(content.clone()));
            seg.insert("deliverable".to_owned(), Value::Bool(true));
            seg.insert("terminal".to_owned(), Value::Bool(true));
            if resumable {
                seg.insert("resumable".to_owned(), Value::Bool(true));
            } else {
                seg.remove("resumable");
            }
            Some(index)
        }
        None if !content.is_empty() || actor != "human" => {
            let mut seg = Map::new();
            seg.insert("type".to_owned(), Value::String("text".to_owned()));
            seg.insert(
                "blockId".to_owned(),
                Value::String("text:terminal".to_owned()),
            );
            seg.insert("text".to_owned(), Value::String(content.clone()));
            seg.insert("deliverable".to_owned(), Value::Bool(true));
            seg.insert("terminal".to_owned(), Value::Bool(true));
            if resumable {
                seg.insert("resumable".to_owned(), Value::Bool(true));
            }
            segments.push(seg);
            Some(segments.len() - 1)
        }
        None => None,
    };

    let terminal_thinking_index = segments.iter().rposition(|seg| {
        seg.get("type").and_then(Value::as_str) == Some("thinking")
            && seg.get("terminal").and_then(Value::as_bool) == Some(true)
    });
    if let Some(index) = terminal_thinking_index {
        segments[index].insert("text".to_owned(), Value::String(thinking));
    } else if !thinking.is_empty() {
        let mut seg = Map::new();
        seg.insert("type".to_owned(), Value::String("thinking".to_owned()));
        seg.insert(
            "blockId".to_owned(),
            Value::String("thinking:terminal".to_owned()),
        );
        seg.insert("text".to_owned(), Value::String(thinking));
        seg.insert("deliverable".to_owned(), Value::Bool(false));
        seg.insert("terminal".to_owned(), Value::Bool(true));
        match terminal_text_index {
            Some(text_index) => segments.insert(text_index, seg),
            None => segments.push(seg),
        }
    }

    // `_stable_block_ids`
    let mut claimed: BTreeMap<String, usize> = reserved_ids.into_iter().map(|id| (id, 1)).collect();
    let mut normalized_segments = Vec::with_capacity(segments.len());
    for (position, mut seg) in segments.into_iter().enumerate() {
        let preferred = seg
            .get("blockId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| fallback_block_id(&seg, position));
        let count = claimed.entry(preferred.clone()).or_insert(0);
        *count += 1;
        let block_id = if *count == 1 {
            preferred
        } else {
            format!("{preferred}~{count}")
        };
        seg.insert("blockId".to_owned(), Value::String(block_id));
        seg.remove("_round");
        normalized_segments.push(Value::Object(seg));
    }
    projection.insert("segments".to_owned(), Value::Array(normalized_segments));
    true
}

fn fallback_block_id(segment: &Map<String, Value>, position: usize) -> String {
    let seg_type = segment
        .get("type")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("text");
    if seg_type == "tool_use" {
        if let Some(call_id) = segment
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return format!("tool:{call_id}");
        }
    }
    if segment.get("terminal").and_then(Value::as_bool) == Some(true) {
        return format!("{seg_type}:terminal");
    }
    if let Some(llm_round) = segment.get("llmRound").and_then(Value::as_i64) {
        let scope = segment
            .get("attemptId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                segment
                    .get("taskId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            });
        let prefix = scope.map(|s| format!("attempt-{s}:")).unwrap_or_default();
        return format!("{seg_type}:{prefix}llm-{llm_round}");
    }
    format!("{seg_type}:legacy-{position}")
}

// ── GET /api/v4/conversations/{conversationId}/turns/{turnId} ─────────

pub(super) async fn handle_turn_read(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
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
    {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid conversation Turn identity",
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

    let mut stored = match routes.query("turn.get", payload).await {
        Ok(value) => value,
        Err(error) => {
            return Some(native_storage_error_response(
                method,
                &error,
                "conversation.sync.turn_read",
                request_id,
            ));
        }
    };
    if stored.is_null() {
        return Some(native_error_response(
            method,
            StatusCode::NOT_FOUND,
            "Conversation Turn not found",
            None,
            request_id,
        ));
    }
    #[cfg(unix)]
    if let Some(principal) = principal {
        crate::routes::conversations_ext::attach_legacy_file_history_resume(
            routes, principal, user_id, conv_id, &mut stored,
        )
        .await;
    }
    let Some(obj) = stored.as_object_mut() else {
        return Some(native_storage_error_response(
            method,
            &RouteStorageError::new(
                "database_protocol_error",
                "Invalid conversation Turn result",
                false,
                None,
                Some("turn.get".to_owned()),
            ),
            "conversation.sync.turn_read",
            request_id,
        ));
    };
    if !obj
        .get("presentationId")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
    {
        let fallback_id = obj
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        obj.insert("presentationId".to_owned(), Value::String(fallback_id));
    }
    adapt_turn_read(&mut stored);
    if !normalize_public_turn(&mut stored) && !snapshot_projection::normalize_legacy(&mut stored) {
        return None;
    }

    let turn_json = serde_json::to_string(&stored).unwrap_or_else(|_| "{}".to_owned());
    let body = format!(
        "{{\"ok\":true,\"contract\":\"tofu.conversation-sync.turn-read/v1\",\"turn\":{turn_json}}}"
    )
    .into_bytes();
    Some(json_bytes_response(
        method,
        StatusCode::OK,
        body,
        Some("private, no-store"),
        &[],
    ))
}

// ── GET /api/v4/conversations/{conversationId}/turns/history ──────────

fn stale_turn_page_response(
    method: &Method,
    current_sync_seq: Option<i64>,
    reason: Option<&str>,
    request_id: &str,
) -> Response<BoxBody> {
    let mut body = Map::new();
    if let Some(seq) = current_sync_seq {
        body.insert("currentSyncSeq".to_owned(), Value::from(seq));
    } else if let Some(reason) = reason {
        body.insert("reason".to_owned(), Value::String(reason.to_owned()));
    }
    body.insert(
        "error".to_owned(),
        Value::String("history_page_stale".to_owned()),
    );
    body.insert("ok".to_owned(), Value::Bool(false));
    if !request_id.is_empty() {
        body.insert(
            "request_id".to_owned(),
            Value::String(request_id.to_owned()),
        );
    }
    let mut bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    json_bytes_response(method, StatusCode::CONFLICT, bytes, None, &[])
}

pub(super) async fn handle_turn_history_page(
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

    let segment_values = params.get("segmentPayload");
    let segment_payload = match segment_values.map(Vec::as_slice) {
        None | Some([]) => "full",
        Some([single]) if single == "full" || single == "refs" => single.as_str(),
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
        Some([single]) if single == "full" || (single == "lazy" && segment_payload == "refs") => {
            single.as_str()
        }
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
        Some([single]) if single == "full" || (single == "none" && segment_payload == "refs") => {
            single.as_str()
        }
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

    let lane_id = match params.get("laneId").map(Vec::as_slice) {
        Some([single]) => {
            if single.is_empty() || single != single.trim() || single.chars().count() > 128 {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Invalid conversation history laneId",
                    Some("laneId"),
                    request_id,
                ));
            }
            single.clone()
        }
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "A conversation history laneId is required",
                Some("laneId"),
                request_id,
            ));
        }
    };

    let sync_sequence = match params.get("syncSeq").map(Vec::as_slice) {
        Some([single]) => match single.parse::<i64>() {
            Ok(value) if value >= 0 => value,
            _ => {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Invalid conversation history syncSeq",
                    Some("syncSeq"),
                    request_id,
                ));
            }
        },
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "A conversation history syncSeq is required",
                Some("syncSeq"),
                request_id,
            ));
        }
    };

    let before_ordinal = match params.get("beforeOrdinal").map(Vec::as_slice) {
        None | Some([]) => None,
        Some([single]) => match single.parse::<i64>() {
            Ok(value) if value >= 0 => Some(value),
            _ => {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Invalid conversation history beforeOrdinal",
                    Some("beforeOrdinal"),
                    request_id,
                ));
            }
        },
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation history beforeOrdinal",
                Some("beforeOrdinal"),
                request_id,
            ));
        }
    };

    let mut limit = match params.get("limit").map(Vec::as_slice) {
        None | Some([]) => 64,
        Some([single]) => match single.parse::<i64>() {
            Ok(value) if (1..=MAX_TURN_HISTORY_PAGE).contains(&value) => value,
            _ => {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Invalid conversation history limit",
                    Some("limit"),
                    request_id,
                ));
            }
        },
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation history limit",
                Some("limit"),
                request_id,
            ));
        }
    };

    let max_projection_bytes = match params.get("windowBytes").map(Vec::as_slice) {
        None | Some([]) => 0,
        Some([single]) => {
            let digits_only = !single.is_empty() && single.bytes().all(|b| b.is_ascii_digit());
            match single.parse::<i64>() {
                Ok(value)
                    if digits_only && (WINDOW_BYTES_MIN..=WINDOW_BYTES_MAX).contains(&value) =>
                {
                    value
                }
                _ => {
                    return Some(native_error_response(
                        method,
                        StatusCode::BAD_REQUEST,
                        "Invalid conversation windowBytes",
                        Some("windowBytes"),
                        request_id,
                    ));
                }
            }
        }
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation windowBytes",
                Some("windowBytes"),
                request_id,
            ));
        }
    };

    let position: Option<ReplayPosition> = match params.get("cursor").map(Vec::as_slice) {
        None | Some([]) => None,
        Some([single]) => match decode_cursor(conv_id, user_id, Some(single.as_str())) {
            Ok(pos) => {
                if pos.sequence != sync_sequence {
                    return Some(native_error_response(
                        method,
                        StatusCode::BAD_REQUEST,
                        "The conversation history cursor must name syncSeq",
                        Some("cursor"),
                        request_id,
                    ));
                }
                Some(pos)
            }
            Err(_) => {
                return Some(native_error_response(
                    method,
                    StatusCode::BAD_REQUEST,
                    "Invalid conversation history cursor",
                    Some("cursor"),
                    request_id,
                ));
            }
        },
        _ => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid conversation history cursor",
                Some("cursor"),
                request_id,
            ));
        }
    };

    let mut sequence = sync_sequence;
    let mut stored_doc: Option<Map<String, Value>> = None;
    for _ in 0..STREAMING_HEAD_READ_ATTEMPTS {
        let answer = loop {
            let mut payload = Map::new();
            payload.insert(
                "conversation_id".to_owned(),
                Value::String(conv_id.to_owned()),
            );
            payload.insert("user_id".to_owned(), Value::from(user_id));
            payload.insert("lane_id".to_owned(), Value::String(lane_id.clone()));
            payload.insert("sync_sequence".to_owned(), Value::from(sequence));
            payload.insert("limit".to_owned(), Value::from(limit));
            if let Some(before_ordinal) = before_ordinal {
                payload.insert("before_ordinal".to_owned(), Value::from(before_ordinal));
            }
            if max_projection_bytes > 0 {
                payload.insert(
                    "max_projection_bytes".to_owned(),
                    Value::from(max_projection_bytes),
                );
            }
            if let Some(pos) = position.as_ref().filter(|pos| pos.sequence > 0) {
                payload.insert("anchor_sequence".to_owned(), Value::from(pos.sequence));
            }
            match routes.query("turn.sync.page", payload).await {
                Ok(value) => break value,
                Err(error) if error.is_resource_bound_refusal() && limit > 1 => {
                    limit = (limit / 2).max(1);
                    continue;
                }
                Err(error) => {
                    return Some(native_storage_error_response(
                        method,
                        &error,
                        "conversation.sync.turn_page",
                        request_id,
                    ));
                }
            }
        };
        if answer.is_null() {
            return Some(native_error_response(
                method,
                StatusCode::NOT_FOUND,
                "Conversation not found",
                None,
                request_id,
            ));
        }
        let Some(obj) = answer.as_object() else {
            return Some(native_storage_error_response(
                method,
                &RouteStorageError::new(
                    "database_protocol_error",
                    "Invalid conversation sync turn page result",
                    false,
                    None,
                    Some("turn.sync.page".to_owned()),
                ),
                "conversation.sync.turn_page",
                request_id,
            ));
        };
        if obj.get("stale").and_then(Value::as_bool) != Some(true) {
            stored_doc = Some(obj.clone());
            break;
        }
        let head = obj.get("syncSequence").and_then(Value::as_i64).unwrap_or(0);
        if head < sync_sequence {
            if position.is_some() {
                return Some(stale_turn_page_response(
                    method,
                    None,
                    Some("cursor_invalid"),
                    request_id,
                ));
            }
            return Some(stale_turn_page_response(
                method,
                Some(head),
                None,
                request_id,
            ));
        }
        sequence = head;
    }

    let Some(stored) = stored_doc else {
        return Some(stale_turn_page_response(
            method,
            Some(sequence),
            None,
            request_id,
        ));
    };

    let page_seq = stored
        .get("syncSequence")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let epoch = match stored.get("authorityEpoch").and_then(Value::as_str) {
        Some(value) if is_lineage_value(value) => value.to_owned(),
        _ => {
            return Some(native_storage_error_response(
                method,
                &RouteStorageError::new(
                    "database_protocol_error",
                    "turn.sync.page result carries no replay lineage",
                    false,
                    None,
                    Some("turn.sync.page".to_owned()),
                ),
                "conversation.sync.turn_page",
                request_id,
            ));
        }
    };
    let head_digest = match stored.get("headDigest") {
        Some(Value::Null) => String::new(),
        Some(Value::String(value)) if is_lineage_value(value) => value.clone(),
        _ => {
            return Some(native_storage_error_response(
                method,
                &RouteStorageError::new(
                    "database_protocol_error",
                    "turn.sync.page result carries no replay lineage",
                    false,
                    None,
                    Some("turn.sync.page".to_owned()),
                ),
                "conversation.sync.turn_page",
                request_id,
            ));
        }
    };

    if let Some(pos) = position.as_ref() {
        let reset_reason = if pos.sequence > 0 && pos.epoch.is_empty() {
            Some("cursor_without_lineage")
        } else if stored.get("resetRequired").and_then(Value::as_bool) == Some(true) {
            Some(
                stored
                    .get("resetReason")
                    .and_then(Value::as_str)
                    .unwrap_or("cursor_invalid"),
            )
        } else if pos.sequence == 0 {
            None
        } else {
            match stored.get("anchorDigest") {
                Some(Value::Null) => {
                    if pos.epoch == epoch {
                        None
                    } else {
                        Some("cursor_lineage_unproven")
                    }
                }
                Some(Value::String(anchor)) if is_lineage_value(anchor) => {
                    if anchor == &pos.digest {
                        None
                    } else {
                        Some("cursor_change_replaced")
                    }
                }
                _ => {
                    return Some(native_storage_error_response(
                        method,
                        &RouteStorageError::new(
                            "database_protocol_error",
                            "turn.sync.page result does not name the cursor's change",
                            false,
                            None,
                            Some("turn.sync.page".to_owned()),
                        ),
                        "conversation.sync.turn_page",
                        request_id,
                    ));
                }
            }
        };
        if let Some(reason) = reset_reason {
            return Some(stale_turn_page_response(
                method,
                None,
                Some(reason),
                request_id,
            ));
        }
    }

    let cursor = match encode_cursor(
        conv_id,
        user_id,
        &ReplayPosition {
            sequence: page_seq,
            epoch,
            digest: head_digest,
        },
    ) {
        Ok(cursor) => cursor,
        Err(_) => {
            return Some(native_storage_error_response(
                method,
                &RouteStorageError::new(
                    "database_protocol_error",
                    "turn.sync.page result carries no replay lineage",
                    false,
                    None,
                    Some("turn.sync.page".to_owned()),
                ),
                "conversation.sync.turn_page",
                request_id,
            ));
        }
    };

    let mut turns = stored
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
        adapt_turn_read(turn);
        if !normalize_public_turn(turn) && !snapshot_projection::normalize_legacy(turn) {
            return None;
        }
    }
    let attempts = stored
        .get("attempts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let conversation_revision = stored
        .get("conversationRevision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let out_lane_id = stored
        .get("laneId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(&lane_id);
    let out_before_ordinal = stored
        .get("beforeOrdinal")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let next_before_ordinal = stored
        .get("nextBeforeOrdinal")
        .cloned()
        .unwrap_or(Value::Null);
    let has_more = stored
        .get("hasMore")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let total_turns = stored
        .get("totalTurns")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut page = json!({
        "ok": true,
        "contract": "tofu.conversation-sync.turn-page/v1",
        "conversationId": conv_id,
        "conversationRevision": conversation_revision,
        "syncSeq": page_seq,
        "cursor": cursor,
        "laneId": out_lane_id,
        "beforeOrdinal": out_before_ordinal,
        "nextBeforeOrdinal": next_before_ordinal,
        "hasMore": has_more,
        "totalTurns": total_turns,
        "turns": turns,
        "attempts": attempts,
    });
    if segment_payload == "refs" {
        snapshot_projection::apply(
            page.as_object_mut().expect("history page object"),
            conv_id,
            &turn_image_owner_scope(user_id, conv_id),
            tool_payload == "lazy",
            provider_replay == "none",
        );
    }
    let body = serde_json::to_vec(&page).unwrap_or_else(|_| b"{}".to_vec());
    Some(json_bytes_response(method, StatusCode::OK, body, None, &[]))
}

