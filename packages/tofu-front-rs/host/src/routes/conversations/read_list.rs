//! Conversation listing, single-document read, round directory, preview, activity, compactions, and search handlers.

use super::*;

// ── GET /api/v4/conversations ─────────────────────────────────────────

pub(super) async fn handle_list_conversations(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return v4_problem(
            method,
            StatusCode::UNAUTHORIZED,
            "permission",
            "Authentication required",
            "Authentication required. Send Authorization: Bearer tofu_live_\u{2026}",
            path,
            request_id,
        );
    };
    let params = parse_query_multi(query);
    if params.contains_key("full") {
        return v4_problem(
            method,
            StatusCode::BAD_REQUEST,
            "bad_request",
            "Bad request",
            "Full transcript lists were removed; read one conversation or its v3 snapshot",
            path,
            request_id,
        );
    }
    let requested_limit = query_first(&params, "limit")
        .and_then(|raw| {
            if raw.is_empty() {
                None
            } else {
                raw.parse::<i64>().ok()
            }
        })
        .unwrap_or(0);
    let default_limit = if query_first(&params, "meta") == Some("1") {
        SIDEBAR_DEFAULT_LIMIT
    } else {
        DEFAULT_LIST_LIMIT
    };
    let limit = if requested_limit != 0 {
        requested_limit
    } else {
        default_limit
    }
    .clamp(1, MAX_LIST_LIMIT);

    let folder_id = query_first(&params, "folderId")
        .unwrap_or("")
        .trim()
        .to_owned();
    let before_raw = query_first(&params, "before")
        .unwrap_or("")
        .trim()
        .to_owned();
    let before_id = query_first(&params, "before_id")
        .unwrap_or("")
        .trim()
        .to_owned();
    if folder_id.chars().count() > 512 {
        return v4_problem(
            method,
            StatusCode::BAD_REQUEST,
            "bad_request",
            "Bad request",
            "folderId is too long",
            path,
            request_id,
        );
    }
    if before_id.chars().count() > 256 {
        return v4_problem(
            method,
            StatusCode::BAD_REQUEST,
            "bad_request",
            "Bad request",
            "before_id is too long",
            path,
            request_id,
        );
    }
    let before_updated_at = if before_raw.is_empty() {
        None
    } else {
        match before_raw.parse::<i64>() {
            Ok(value) if value >= 0 => Some(value),
            Ok(_) => {
                return v4_problem(
                    method,
                    StatusCode::BAD_REQUEST,
                    "bad_request",
                    "Bad request",
                    "before must be non-negative",
                    path,
                    request_id,
                );
            }
            Err(_) => {
                return v4_problem(
                    method,
                    StatusCode::BAD_REQUEST,
                    "bad_request",
                    "Bad request",
                    "before must be an integer",
                    path,
                    request_id,
                );
            }
        }
    };

    let vocab = settings_vocabulary();
    let mut storage_payload = Map::new();
    storage_payload.insert("user_id".to_owned(), Value::from(user_id));
    storage_payload.insert("catalog_page".to_owned(), Value::Bool(true));
    storage_payload.insert("include_messages".to_owned(), Value::Bool(false));
    storage_payload.insert(
        "order_by".to_owned(),
        Value::String("updated_at_desc".to_owned()),
    );
    storage_payload.insert("limit".to_owned(), Value::from(limit));
    storage_payload.insert(
        "before_id".to_owned(),
        Value::String(if before_updated_at.is_some() {
            before_id
        } else {
            String::new()
        }),
    );
    storage_payload.insert(
        "settings_keys".to_owned(),
        Value::Array(
            vocab
                .catalog_keys
                .iter()
                .map(|key| Value::String(key.clone()))
                .collect(),
        ),
    );
    if !folder_id.is_empty() {
        storage_payload.insert("folder_id".to_owned(), Value::String(folder_id));
    }
    if let Some(before) = before_updated_at {
        storage_payload.insert("before_updated_at".to_owned(), Value::from(before));
    }

    let prefetch_id = query_first(&params, "prefetch").unwrap_or("").trim();
    let (window, before_seq) = if !prefetch_id.is_empty() {
        parse_window_args(&params)
    } else {
        (0, None)
    };
    let list_fut = routes.query("conversation.list", storage_payload);
    let busy_fut = live_busy_conversation_ids(routes, user_id);
    let prefetch_fut = async {
        if prefetch_id.is_empty() {
            Ok(None)
        } else {
            get_document(routes, prefetch_id, user_id, window, before_seq).await
        }
    };
    let (list_res, busy_ids, prefetch_res) = tokio::join!(list_fut, busy_fut, prefetch_fut);

    let result = match list_res {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let Some(obj) = result.as_object() else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            "The server could not complete this API v4 request.",
            path,
            request_id,
        );
    };
    let Some(documents) = obj.get("items").and_then(Value::as_array) else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            "The server could not complete this API v4 request.",
            path,
            request_id,
        );
    };
    let Some(total_count) = obj.get("total_count").and_then(Value::as_i64) else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            "The server could not complete this API v4 request.",
            path,
            request_id,
        );
    };
    let Some(has_more) = obj.get("has_more").and_then(Value::as_bool) else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            "The server could not complete this API v4 request.",
            path,
            request_id,
        );
    };
    if total_count < documents.len() as i64 || documents.len() as i64 > limit {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            "The server could not complete this API v4 request.",
            path,
            request_id,
        );
    }

    let mut page_items: Vec<Value> = Vec::with_capacity(documents.len());
    for doc in documents {
        let Some(meta) = doc.get("metadata").and_then(Value::as_object) else {
            return v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "The server could not complete this API v4 request.",
                path,
                request_id,
            );
        };
        let mut projected = project_metadata(meta, true);
        if let Some(id) = projected.get("id").and_then(Value::as_str) {
            if busy_ids.contains(id) {
                projected.insert("busy".to_owned(), Value::Bool(true));
            }
        }
        page_items.push(Value::Object(projected));
    }

    let mut page_obj = Map::new();
    page_obj.insert("hasMore".to_owned(), Value::Bool(has_more));
    page_obj.insert("totalCount".to_owned(), Value::from(total_count));
    if let Some(last) = page_items.last().and_then(Value::as_object) {
        page_obj.insert(
            "nextBefore".to_owned(),
            last.get("updatedAt").cloned().unwrap_or_else(|| json!(0)),
        );
        page_obj.insert(
            "nextBeforeId".to_owned(),
            last.get("id").cloned().unwrap_or_else(|| json!("")),
        );
    }

    let mut data_obj = Map::new();
    data_obj.insert("items".to_owned(), Value::Array(page_items));
    data_obj.insert("page".to_owned(), Value::Object(page_obj));

    if !prefetch_id.is_empty() {
        match prefetch_res {
            Ok(Some(doc)) => {
                let projected = apply_window(project_full_document(&doc), window, before_seq);
                data_obj.insert("prefetched".to_owned(), Value::Object(projected));
            }
            Ok(None) => {
                data_obj.insert("prefetched".to_owned(), Value::Null);
            }
            Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
        }
    }

    // The cached representation includes pagination and optional prefetch data.
    // Hash directly without cloning `data_obj`; negotiate gzip via the shared
    // static_http authority and check both strong and `-gz` tags on 304.
    let data_val = Value::Object(data_obj);
    let etag = sorted_json_sha256_hex(&data_val);
    let gz_tag = format!("{etag}-gz");

    if if_none_match_matches(headers, &etag, true) || if_none_match_matches(headers, &gz_tag, true)
    {
        let mut response = Response::new(full_body(Bytes::new()));
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        response.headers_mut().insert(
            http::header::VARY,
            HeaderValue::from_static("Accept-Encoding"),
        );
        return response;
    }

    let raw_body = encode_v4_envelope_bytes(&data_val, request_id, now_millis());
    let (body, active_tag, is_gzip) = if crate::static_http::accepts_gzip(headers) {
        if let Some(gz) = crate::static_http::gzip_if_smaller(&raw_body) {
            (gz.to_vec(), gz_tag, true)
        } else {
            (raw_body, etag, false)
        }
    } else {
        (raw_body, etag, false)
    };
    let mut extra = Vec::with_capacity(4);
    if let Ok(value) = HeaderValue::from_str(&format!("\"{active_tag}\"")) {
        extra.push((ETAG, value));
    }
    if let Ok(value) = HeaderValue::from_str(&total_count.to_string()) {
        extra.push((HEADER_X_TOTAL_COUNT, value));
    }
    extra.push((
        http::header::VARY,
        HeaderValue::from_static("Accept-Encoding"),
    ));
    if is_gzip {
        extra.push((
            http::header::CONTENT_ENCODING,
            HeaderValue::from_static("gzip"),
        ));
    }
    json_bytes_response(
        method,
        StatusCode::OK,
        body,
        Some("private, max-age=5"),
        &extra,
    )
}

// ── GET /api/v4/conversations/{conversationId} ────────────────────────

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_get_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return v4_problem(
            method,
            StatusCode::UNAUTHORIZED,
            "permission",
            "Authentication required",
            "Authentication required. Send Authorization: Bearer tofu_live_\u{2026}",
            path,
            request_id,
        );
    };
    let params = parse_query_multi(query);
    let (window, before) = parse_window_args(&params);
    let document = match get_document(routes, conv_id, user_id, window, before).await {
        Ok(Some(doc)) => doc,
        Ok(None) => {
            return v4_problem(
                method,
                StatusCode::NOT_FOUND,
                "not_found",
                "Resource not found",
                "Conversation not found",
                path,
                request_id,
            );
        }
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let projected = Value::Object(apply_window(
        project_full_document(&document),
        window,
        before,
    ));
    v4_conditional_read_response(method, headers, &projected, request_id)
}

// ── GET /api/v4/conversations/{conversationId}/turns/rounds ───────────

fn stale_round_directory_response(
    method: &Method,
    current_sync_seq: i64,
    request_id: &str,
) -> Response<BoxBody> {
    let mut body = Map::new();
    body.insert("currentSyncSeq".to_owned(), Value::from(current_sync_seq));
    body.insert(
        "error".to_owned(),
        Value::String("round_directory_stale".to_owned()),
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

pub(super) async fn handle_turn_round_directory(
    routes: &NativeRoutes,
    conv_id: &str,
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
    let params = parse_query_multi(query);
    let lane = query_first(&params, "laneId")
        .unwrap_or("")
        .trim()
        .to_owned();
    let anchor = query_first(&params, "anchorTurnId")
        .unwrap_or("")
        .trim()
        .to_owned();
    if lane.is_empty() || lane.chars().count() > 128 || anchor.chars().count() > 128 {
        let field = if lane.is_empty() || lane.chars().count() > 128 {
            "laneId"
        } else {
            "anchorTurnId"
        };
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid laneId or anchorTurnId",
            Some(field),
            request_id,
        );
    }

    let parse_int = |name: &'static str,
                     default: Option<i64>,
                     min: i64,
                     max: i64|
     -> Result<i64, (String, &'static str)> {
        match query_first(&params, name) {
            None => match default {
                Some(value) => Ok(value),
                None => Err((format!("{name} is required"), name)),
            },
            Some(raw) => match raw.parse::<i64>() {
                Ok(value) if (min..=max).contains(&value) => Ok(value),
                _ => Err((format!("Invalid {name}"), name)),
            },
        }
    };

    let expected_sync_sequence = match parse_int("syncSeq", None, 0, i64::MAX) {
        Ok(value) => value,
        Err((msg, field)) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &msg,
                Some(field),
                request_id,
            );
        }
    };
    let offset = match parse_int("offset", Some(0), 0, i64::MAX) {
        Ok(value) => value,
        Err((msg, field)) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &msg,
                Some(field),
                request_id,
            );
        }
    };
    let limit = match parse_int("limit", Some(50), 1, 100) {
        Ok(value) => value,
        Err((msg, field)) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &msg,
                Some(field),
                request_id,
            );
        }
    };

    let mut sequence = expected_sync_sequence;
    let mut stored_doc: Option<Value> = None;
    for _ in 0..STREAMING_HEAD_READ_ATTEMPTS {
        let mut payload = Map::new();
        payload.insert(
            "conversation_id".to_owned(),
            Value::String(conv_id.to_owned()),
        );
        payload.insert("user_id".to_owned(), Value::from(user_id));
        payload.insert("lane_id".to_owned(), Value::String(lane.clone()));
        payload.insert("sync_sequence".to_owned(), Value::from(sequence));
        payload.insert("offset".to_owned(), Value::from(offset));
        payload.insert("limit".to_owned(), Value::from(limit));
        payload.insert("anchor_turn_id".to_owned(), Value::String(anchor.clone()));
        let answer = match routes.query("turn.sync.round_directory", payload).await {
            Ok(value) => value,
            Err(error) => {
                return native_storage_error_response(
                    method,
                    &error,
                    "conversation.sync.round_directory",
                    request_id,
                );
            }
        };
        if answer.is_null() {
            return native_error_response(
                method,
                StatusCode::NOT_FOUND,
                "Conversation not found",
                None,
                request_id,
            );
        }
        let head = answer.get("syncSeq").and_then(Value::as_i64).unwrap_or(0);
        let stale = answer.get("stale").and_then(Value::as_bool) == Some(true);
        if !stale {
            stored_doc = Some(answer);
            break;
        }
        if head < expected_sync_sequence {
            return stale_round_directory_response(method, head, request_id);
        }
        sequence = head;
    }

    let Some(mut stored) = stored_doc else {
        return stale_round_directory_response(method, sequence, request_id);
    };

    // Match `packages/tofu-front-rs/host/src/routes/envelopes.rs` -> `_passthrough_body`:
    // storage returns the round-directory object without `ok`, and the HTTP
    // boundary defaults `ok: true` for 2xx responses.
    if let Some(obj) = stored.as_object_mut() {
        obj.entry("ok".to_owned()).or_insert(Value::Bool(true));
    }
    let bytes = serde_json::to_vec(&stored).unwrap_or_else(|_| b"{}".to_vec());
    json_bytes_response(method, StatusCode::OK, bytes, None, &[])
}

// ── Conversation preview, message activity, compaction archives ───────

fn strip_notranslate_tags(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rem = &input[i..];
            let matched_len = ["<notranslate>", "</notranslate>", "<nt>", "</nt>"]
                .iter()
                .find(|tag| {
                    rem.len() >= tag.len()
                        && rem.as_bytes()[..tag.len()].eq_ignore_ascii_case(tag.as_bytes())
                })
                .map(|tag| tag.len());
            if let Some(len) = matched_len {
                i += len;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_system_reminders(input: &str) -> String {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + OPEN.len()..];
        if let Some(end) = after_open.find(CLOSE) {
            rest = &after_open[end + CLOSE.len()..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn extract_msg_text(msg: &Map<String, Value>) -> String {
    let mut content = msg.get("content");
    if let Some(Value::String(orig)) = msg.get("originalContent") {
        if !orig.trim().is_empty() {
            content = msg.get("originalContent");
        }
    }
    let raw = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let mut parts: Vec<String> = Vec::new();
            for block in blocks {
                match block {
                    Value::String(s) => {
                        if !s.is_empty() {
                            parts.push(s.clone());
                        }
                    }
                    Value::Object(obj) => {
                        let ok_type = match obj.get("type") {
                            None | Some(Value::Null) => true,
                            Some(Value::String(t)) => t == "text" || t == "output_text",
                            _ => false,
                        };
                        if ok_type {
                            if let Some(Value::String(text)) = obj.get("text") {
                                if !text.is_empty() {
                                    parts.push(text.clone());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            parts.join("\n")
        }
        _ => return String::new(),
    };
    let no_nt = strip_notranslate_tags(&raw);
    let cleaned = strip_system_reminders(&no_nt);
    cleaned.trim().to_owned()
}

fn first_user_text(messages: &[Value], max_chars: usize) -> String {
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = extract_msg_text(obj);
        if !text.is_empty() {
            if text.chars().count() > max_chars {
                let mut truncated: String = text.chars().take(max_chars).collect();
                truncated.push('\u{2026}');
                return truncated;
            }
            return text;
        }
    }
    String::new()
}

pub(super) fn py_truthy_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Array(a)) if a.is_empty() => String::new(),
        Some(Value::Object(o)) if o.is_empty() => String::new(),
        Some(other) => other.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_conversation_preview(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let document = match get_document(routes, conv_id, owner_id, 0, None).await {
        Ok(Some(doc)) => doc,
        Ok(None) => return v4_not_found(method, "Conversation not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let full = project_full_document(&document);
    let messages = full
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let data = json!({
        "id": full.get("id").cloned().unwrap_or_else(|| Value::String(String::new())),
        "title": full.get("title").cloned().unwrap_or_else(|| Value::String(String::new())),
        "firstUserMessage": first_user_text(messages, PREVIEW_MAX_CHARS),
        "msgCount": messages.len(),
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_message_activity(
    routes: &NativeRoutes,
    conv_id: &str,
    msg_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let document = match get_document(routes, conv_id, owner_id, 0, None).await {
        Ok(Some(doc)) => doc,
        Ok(None) => return v4_not_found(method, "Conversation not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let messages = document
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut matches: Vec<(usize, &Map<String, Value>)> = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        if let Some(obj) = msg.as_object() {
            if obj.get("_msgId").and_then(Value::as_str) == Some(msg_id) {
                matches.push((idx, obj));
            }
        }
    }
    if matches.is_empty() {
        return v4_not_found(method, "Message not found", path, request_id);
    }
    if matches.len() != 1 {
        return v4_conflict(method, "duplicate_message_id", path, request_id);
    }
    let (idx, message) = matches[0];
    let mut activity = Map::new();
    for field in MESSAGE_ACTIVITY_FIELDS {
        if let Some(val) = message.get(*field) {
            activity.insert((*field).to_owned(), val.clone());
        }
    }
    let data = json!({
        "msgId": msg_id,
        "idx": idx,
        "activity": Value::Object(activity),
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_list_compactions(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("archive_scope".to_owned(), Value::String(String::new()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "limit".to_owned(),
        Value::from(COMPACTION_ARCHIVE_LIST_LIMIT),
    );
    let result = match routes.query("compaction_archive.list", payload).await {
        Ok(val) => val,
        Err(error) if error.code == "database_not_found" => {
            return v4_not_found(method, "Conversation not found", path, request_id);
        }
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let rows = result
        .as_object()
        .and_then(|obj| obj.get("archives"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let count = rows.len();
    let data = json!({
        "compactions": rows,
        "count": count,
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_get_compaction(
    routes: &NativeRoutes,
    conv_id: &str,
    archive_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let params = parse_query_multi(query);
    let include_arg = query_first(&params, "includeMessages")
        .unwrap_or("true")
        .to_ascii_lowercase();
    if !matches!(include_arg.as_str(), "true" | "false" | "1" | "0") {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_include_messages",
            "invalid_include_messages",
            path,
            request_id,
        ));
    }
    let mut include_messages = matches!(include_arg.as_str(), "true" | "1");
    let view = query_first(&params, "view")
        .unwrap_or("pre")
        .to_ascii_lowercase();
    if !matches!(view.as_str(), "pre" | "post") {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_view",
            "invalid_view",
            path,
            request_id,
        ));
    }
    let include_post_messages = view == "post";
    if include_post_messages {
        include_messages = false;
    }
    let download = matches!(
        query_first(&params, "download")
            .unwrap_or("false")
            .to_ascii_lowercase()
            .as_str(),
        "true" | "1"
    );
    if download && !include_post_messages {
        include_messages = true;
    }

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("archive_scope".to_owned(), Value::String(String::new()));
    payload.insert(
        "archive_id".to_owned(),
        Value::String(archive_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("include_messages".to_owned(), Value::Bool(include_messages));
    payload.insert(
        "include_post_messages".to_owned(),
        Value::Bool(include_post_messages),
    );
    let result = match routes.query("compaction_archive.get", payload).await {
        Ok(Value::Null) => {
            return Some(v4_not_found(method, "Archive not found", path, request_id))
        }
        Ok(Value::Object(doc)) => doc,
        Ok(_) => return Some(v4_not_found(method, "Archive not found", path, request_id)),
        Err(error) if error.code == "database_not_found" => {
            return Some(v4_not_found(
                method,
                "Conversation not found",
                path,
                request_id,
            ));
        }
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, true)),
    };
    let mut document = result;
    if include_post_messages {
        document.insert("view".to_owned(), Value::String("post".to_owned()));
        let captured = document.get("postMessages").is_some_and(Value::is_array);
        if !captured {
            document.insert("postMessages".to_owned(), Value::Null);
        }
        document.insert(
            "postSnapshot".to_owned(),
            json!({
                "stage": "compaction_result",
                "status": if captured { "captured" } else { "unavailable" },
                "includesRuntimeRecomposition": false,
                "includesProviderAdaptation": false,
            }),
        );
    }
    if download {
        let serialized =
            tokio::task::spawn_blocking(move || serde_json::to_vec(&Value::Object(document))).await;
        let Ok(Ok(bytes)) = serialized else {
            return Some(crate::routes::v4_internal_error(
                method,
                "Could not encode compaction archive",
                path,
                request_id,
            ));
        };
        let safe_archive: String = archive_id
            .chars()
            .take(64)
            .filter(|character| character.is_alphanumeric() || matches!(character, '-' | '_'))
            .collect();
        let archive_name = if safe_archive.is_empty() {
            "snapshot"
        } else {
            &safe_archive
        };
        let suffix = if include_post_messages { "-post" } else { "" };
        let filename = format!("attachment; filename=\"compaction-{archive_name}{suffix}.json\"");
        let Ok(disposition) = HeaderValue::from_bytes(filename.as_bytes()) else {
            return Some(crate::routes::v4_internal_error(
                method,
                "Could not name compaction attachment",
                path,
                request_id,
            ));
        };
        return Some(json_bytes_response(
            method,
            StatusCode::OK,
            bytes,
            Some("private, no-store"),
            &[
                (http::header::CONTENT_DISPOSITION, disposition),
                (
                    http::header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json; charset=utf-8"),
                ),
            ],
        ));
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &Value::Object(document),
        request_id,
    ))
}

// ── 1. GET /api/v4/conversations/search ───────────────────────────────

pub(super) async fn handle_search_conversations(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(user_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let params = parse_query_multi(query);
    let raw_q = query_first(&params, "q").unwrap_or("");
    let raw_cursor = query_first(&params, "cursor").filter(|s| !s.is_empty());

    if raw_q.chars().count() > SEARCH_MAX_QUERY_CHARS
        || raw_q.split_whitespace().count() > SEARCH_MAX_QUERY_TERMS
    {
        return v4_bad_request(method, "Search query is too long", path, request_id);
    }
    if raw_q.contains('\0') {
        return v4_bad_request(method, "Search query contains NUL", path, request_id);
    }
    let normalized = raw_q.trim().to_lowercase();
    if normalized.chars().count() > SEARCH_MAX_QUERY_CHARS {
        return v4_bad_request(method, "Search query is too long", path, request_id);
    }
    if let Some(c) = raw_cursor {
        if c.chars().count() > 8192 {
            return v4_bad_request(method, "Invalid search cursor", path, request_id);
        }
    }
    if normalized.chars().count() < 2 {
        return v4_conditional_read_response(
            method,
            headers,
            &json!({
                "items": [],
                "nextCursor": Value::Null,
                "coverage": "ready",
                "coverageReasons": [],
            }),
            request_id,
        );
    }

    let mut search_payload = Map::new();
    search_payload.insert("user_id".to_owned(), Value::from(user_id));
    search_payload.insert("query".to_owned(), Value::String(normalized));
    search_payload.insert("limit".to_owned(), Value::from(SEARCH_PAGE_RESULTS as i64));
    search_payload.insert("snippet_radius".to_owned(), Value::from(40));
    search_payload.insert("page".to_owned(), Value::Bool(true));
    if let Some(c) = raw_cursor {
        search_payload.insert("cursor".to_owned(), Value::String(c.to_owned()));
    }

    let page = match routes.query("conversation.search", search_payload).await {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, true),
    };
    let Some(page_obj) = page.as_object() else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_protocol_error",
            "Storage protocol error",
            "Invalid conversation search response",
            path,
            request_id,
        );
    };
    let Some(raw_items) = page_obj.get("items").and_then(Value::as_array) else {
        return v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "storage_protocol_error",
            "Storage protocol error",
            "Invalid conversation search response",
            path,
            request_id,
        );
    };
    let hits: Vec<&Value> = raw_items.iter().take(SEARCH_PAGE_RESULTS).collect();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    let mut ids: Vec<String> = Vec::new();
    for hit in &hits {
        if let Some(id_val) = hit.as_object().and_then(|h| h.get("id")) {
            if json_val_truthy(Some(id_val)) {
                let s = value_to_py_str(id_val);
                if seen_ids.insert(s.clone()) {
                    ids.push(s);
                }
            }
        }
    }

    let documents: Vec<Value> = if ids.is_empty() {
        Vec::new()
    } else {
        let mut list_payload = Map::new();
        list_payload.insert("user_id".to_owned(), Value::from(user_id));
        list_payload.insert(
            "ids".to_owned(),
            Value::Array(ids.iter().cloned().map(Value::String).collect()),
        );
        list_payload.insert("include_messages".to_owned(), Value::Bool(false));
        list_payload.insert("settings_keys".to_owned(), Value::Array(Vec::new()));
        list_payload.insert("limit".to_owned(), Value::from(ids.len() as i64));
        match routes.query("conversation.list", list_payload).await {
            Ok(Value::Array(arr)) => arr,
            Ok(Value::Object(obj)) => obj
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            Ok(_) => Vec::new(),
            Err(err) => return v4_storage_problem(method, &err, path, request_id, true),
        }
    };

    let mut metadata_by_id: BTreeMap<String, &Map<String, Value>> = BTreeMap::new();
    for doc in &documents {
        if let Some(meta) = doc.get("metadata").and_then(Value::as_object) {
            if let Some(id_val) = meta.get("id") {
                metadata_by_id.insert(value_to_py_str(id_val), meta);
            }
        }
    }

    let mut out_items: Vec<Value> = Vec::new();
    for hit in hits {
        let Some(hobj) = hit.as_object() else {
            continue;
        };
        let hid = hobj
            .get("id")
            .filter(|v| json_val_truthy(Some(v)))
            .map(value_to_py_str)
            .unwrap_or_default();
        let Some(row) = metadata_by_id.get(&hid) else {
            continue;
        };
        let field = hobj
            .get("match_field")
            .filter(|v| json_val_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::String("content".to_owned()));
        let turn_id = hobj.get("turn_id").cloned().unwrap_or(Value::Null);
        let ordinal = hobj.get("ordinal").cloned().unwrap_or(Value::Null);
        if !turn_id.is_null() {
            let valid_tid = turn_id.as_str().is_some_and(|s| !s.is_empty());
            let valid_ord = crate::routes::is_strict_int(&ordinal).is_some();
            if !valid_tid || !valid_ord {
                return v4_problem(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "storage_protocol_error",
                    "Storage protocol error",
                    "Invalid conversation search hit turn",
                    path,
                    request_id,
                );
            }
        }
        let row_id = row.get("id").map(value_to_py_str).unwrap_or_default();
        let title: String = row
            .get("title")
            .filter(|v| json_val_truthy(Some(v)))
            .map(value_to_py_str)
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        let snippet = hobj
            .get("snippet")
            .filter(|v| json_val_truthy(Some(v)))
            .map(value_to_py_str)
            .unwrap_or_default();
        let match_ord = if turn_id.is_null() {
            Value::Null
        } else {
            ordinal
        };
        out_items.push(json!({
            "id": row_id,
            "matchField": field,
            "matchSnippet": snippet,
            "matchRole": hobj.get("role").cloned().unwrap_or(Value::Null),
            "matchTurnId": turn_id,
            "matchTurnOrdinal": match_ord,
            "conversation": {
                "id": row_id,
                "title": title,
                "createdAt": row.get("created_at").and_then(crate::routes::is_strict_int).unwrap_or(0),
                "updatedAt": row.get("updated_at").and_then(crate::routes::is_strict_int).unwrap_or(0),
                "msgCount": row.get("msg_count").and_then(crate::routes::is_strict_int).unwrap_or(0),
                "rev": row.get("rev").and_then(crate::routes::is_strict_int).unwrap_or(0),
                "settings": {},
            },
        }));
    }
    let next_cursor = page_obj.get("next_cursor").cloned().unwrap_or(Value::Null);
    let coverage = page_obj
        .get("coverage")
        .filter(|v| json_val_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::String("indexing".to_owned()));
    let reasons: Vec<Value> = page_obj
        .get("coverage_reasons")
        .and_then(Value::as_array)
        .map(|a| a.iter().take(8).cloned().collect())
        .unwrap_or_default();

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "items": out_items,
            "nextCursor": next_cursor,
            "coverage": coverage,
            "coverageReasons": reasons,
        }),
        request_id,
    )
}
