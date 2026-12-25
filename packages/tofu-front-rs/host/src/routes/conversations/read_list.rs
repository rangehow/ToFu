//! Conversation listing, single-document read, round directory, preview, activity, compactions, and search handlers.

use super::*;

// ── GET /api/v4/conversations ─────────────────────────────────────────

const LIST_CACHE_CONTROL: &str = "private, max-age=5";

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
    let exclude_workers = matches!(
        query_first(&params, "excludeWorkers")
            .or_else(|| query_first(&params, "exclude_workers"))
            .map(str::trim),
        Some("1" | "true" | "TRUE" | "yes")
    );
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
    if exclude_workers {
        storage_payload.insert("exclude_workers".to_owned(), Value::Bool(true));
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
    // When `If-None-Match` is present, keep the hash-only 304 fast path; when
    // absent, serialize sorted UTF-8 envelope bytes and hash the `data` slice
    // in one single pass with zero-copy gzip `Bytes`.
    let data_val = Value::Object(data_obj);
    let (raw_body, etag) = if headers.contains_key(http::header::IF_NONE_MATCH) {
        let etag = sorted_json_sha256_hex(&data_val);
        let gz_tag = format!("{etag}-gz");
        let matched_tag = if if_none_match_matches(headers, &etag, true) {
            Some(etag.as_str())
        } else if if_none_match_matches(headers, &gz_tag, true) {
            Some(gz_tag.as_str())
        } else {
            None
        };
        if let Some(matched_tag) = matched_tag {
            let mut response = Response::new(full_body(Bytes::new()));
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            if let Ok(value) = HeaderValue::from_str(&format!("\"{matched_tag}\"")) {
                response.headers_mut().insert(ETAG, value);
            }
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static(LIST_CACHE_CONTROL));
            response.headers_mut().insert(
                http::header::VARY,
                HeaderValue::from_static("Accept-Encoding"),
            );
            return response;
        }
        (
            encode_v4_envelope_bytes(&data_val, request_id, now_millis()),
            etag,
        )
    } else {
        crate::routes::encode_v4_envelope_and_utf8_sha256(&data_val, request_id, now_millis())
    };
    let (body, active_tag, is_gzip): (Bytes, String, bool) =
        if crate::static_http::accepts_gzip(headers) {
            if let Some(gz) = crate::static_http::gzip_if_smaller(&raw_body) {
                (gz, format!("{etag}-gz"), true)
            } else {
                (Bytes::from(raw_body), etag, false)
            }
        } else {
            (Bytes::from(raw_body), etag, false)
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
        Some(LIST_CACHE_CONTROL),
        &extra,
    )
}

// ── GET /api/v4/conversations/{conversationId} ────────────────────────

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
    json_bytes_response(
        method,
        StatusCode::OK,
        bytes,
        Some("private, no-store"),
        &[],
    )
}

// ── Conversation preview, message activity, compaction archives ───────

fn strip_notranslate_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while let Some(ch) = input[i..].chars().next() {
        if ch == '<' {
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
    // Scan forward from sequence 0 in bounded windows (starting at 1 message,
    // doubling up to `MAX_WINDOW`) so preview reads only the head needed for
    // `firstUserMessage` while getting the authoritative `total_count`.
    let mut cursor: i64 = 0;
    let mut page_size: i64 = 1;
    let mut max_page_size: i64 = MAX_WINDOW;
    let mut known_total: Option<i64> = None;
    let mut header_meta: Option<Map<String, Value>> = None;
    let mut first_user = String::new();
    let mut msg_count: i64 = 0;

    loop {
        let req_window = match known_total {
            Some(total) => {
                let remaining = total.saturating_sub(cursor);
                if remaining == 0 {
                    break;
                }
                page_size.min(remaining)
            }
            None => page_size,
        };
        let req_before = cursor.saturating_add(req_window);
        let doc = match get_document(routes, conv_id, owner_id, req_window, Some(req_before)).await
        {
            Ok(Some(doc)) => doc,
            Ok(None) => return v4_not_found(method, "Conversation not found", path, request_id),
            Err(error) if error.is_resource_bound_refusal() && req_window > 1 => {
                page_size = (req_window / 2).max(1);
                max_page_size = page_size;
                continue;
            }
            Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
        };
        let Some(messages) = doc.get("messages").and_then(Value::as_array) else {
            let err = malformed_conversation_get("conversation transcript projection is malformed");
            return v4_storage_problem(method, &err, path, request_id, true);
        };
        let Some(page) = doc.get("message_page").and_then(Value::as_object) else {
            let err = malformed_conversation_get("conversation message page is malformed");
            return v4_storage_problem(method, &err, path, request_id, true);
        };
        let (Some(start), Some(end), Some(total)) = (
            page.get("start").and_then(Value::as_i64),
            page.get("end").and_then(Value::as_i64),
            page.get("total_count").and_then(Value::as_i64),
        ) else {
            let err = malformed_conversation_get("conversation message page is malformed");
            return v4_storage_problem(method, &err, path, request_id, true);
        };
        if !(0 <= start && start <= end && end <= total && end - start == messages.len() as i64) {
            let err = malformed_conversation_get("conversation message page is malformed");
            return v4_storage_problem(method, &err, path, request_id, true);
        }
        if end != req_before.min(total) {
            let err = RouteStorageError::new(
                "database_conflict",
                "conversation transcript changed during a windowed read",
                false,
                None,
                Some("conversation.get".to_owned()),
            );
            return v4_storage_problem(method, &err, path, request_id, true);
        }
        if header_meta.is_none() {
            header_meta = Some(
                doc.get("metadata")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        msg_count = total;
        known_total = Some(total);
        let found = first_user_text(messages, PREVIEW_MAX_CHARS);
        if !found.is_empty() {
            first_user = found;
            break;
        }
        if end >= total || end <= cursor {
            break;
        }
        cursor = end;
        page_size = page_size.saturating_mul(2).min(max_page_size);
    }

    let meta = project_metadata(&header_meta.unwrap_or_default(), false);
    let data = json!({
        "id": meta.get("id").cloned().unwrap_or_else(|| Value::String(String::new())),
        "title": meta.get("title").cloned().unwrap_or_else(|| Value::String(String::new())),
        "firstUserMessage": first_user,
        "msgCount": msg_count,
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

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
            crate::spawn_blocking(move || serde_json::to_vec(&Value::Object(document))).await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use http::header::{ACCEPT_ENCODING, CONTENT_ENCODING, IF_NONE_MATCH, VARY};
    use http_body_util::BodyExt as _;
    use std::sync::Arc;

    struct ListStore {
        docs: Vec<Value>,
    }

    impl ApiStoragePort for ListStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "conversation.list" => Ok(json!({
                    "items": self.docs,
                    "total_count": self.docs.len(),
                    "has_more": false,
                })),
                "worker_job.active.list" => Ok(Value::Array(Vec::new())),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    fn test_auth() -> AuthContext {
        AuthContext {
            key_id: "k-1".to_owned(),
            name: "user-1".to_owned(),
            scopes: BTreeSet::from(["conversations".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: "1".to_owned(),
            tenant_id: Some("default".to_owned()),
        }
    }

    fn sample_docs(count: usize) -> Vec<Value> {
        (0..count)
            .map(|i| {
                json!({
                    "metadata": {
                        "id": format!("conv-{i:04}"),
                        "title": format!("Conversation title repeated payload for caching parity #{i}"),
                        "created_at": 1_790_000_000_000_i64 + i as i64 * 1000,
                        "updated_at": 1_800_000_000_000_i64 - i as i64 * 1000,
                        "msg_count": 2,
                        "rev": 1,
                    }
                })
            })
            .collect()
    }

    #[tokio::test]
    async fn list_conversations_304_matches_200_cache_control_and_etag() {
        let auth = test_auth();

        // Identity (uncompressed) 200 -> 304 parity.
        let routes = NativeRoutes::with_store(Arc::new(ListStore {
            docs: sample_docs(1),
        }));
        let resp_200 = handle_list_conversations(
            &routes,
            &Method::GET,
            "/api/v4/conversations",
            None,
            &HeaderMap::new(),
            Some(&auth),
            "req-list-200",
        )
        .await;
        assert_eq!(resp_200.status(), StatusCode::OK);
        assert!(resp_200.headers().get(CONTENT_ENCODING).is_none());
        let cc_200 = resp_200
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .expect("200 cache-control")
            .to_owned();
        let etag_200 = resp_200
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("200 etag")
            .to_owned();
        assert_eq!(cc_200, "private, max-age=5");

        let mut inm_headers = HeaderMap::new();
        inm_headers.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag_200).unwrap());
        let resp_304 = handle_list_conversations(
            &routes,
            &Method::GET,
            "/api/v4/conversations",
            None,
            &inm_headers,
            Some(&auth),
            "req-list-304",
        )
        .await;
        assert_eq!(resp_304.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            resp_304
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(cc_200.as_str())
        );
        assert_eq!(
            resp_304.headers().get(ETAG).and_then(|v| v.to_str().ok()),
            Some(etag_200.as_str())
        );
        assert_eq!(
            resp_304.headers().get(VARY).and_then(|v| v.to_str().ok()),
            Some("Accept-Encoding")
        );
        assert!(resp_304
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty());

        // Gzipped 200 -> 304 parity preserves the `-gz` validator.
        let gz_routes = NativeRoutes::with_store(Arc::new(ListStore {
            docs: sample_docs(20),
        }));
        let mut gz_req = HeaderMap::new();
        gz_req.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let gz_200 = handle_list_conversations(
            &gz_routes,
            &Method::GET,
            "/api/v4/conversations",
            None,
            &gz_req,
            Some(&auth),
            "req-list-gz-200",
        )
        .await;
        assert_eq!(gz_200.status(), StatusCode::OK);
        assert_eq!(
            gz_200
                .headers()
                .get(CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        let etag_gz = gz_200
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .expect("200 gz etag")
            .to_owned();
        assert!(etag_gz.ends_with("-gz\""), "expected -gz etag: {etag_gz}");

        gz_req.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag_gz).unwrap());
        let gz_304 = handle_list_conversations(
            &gz_routes,
            &Method::GET,
            "/api/v4/conversations",
            None,
            &gz_req,
            Some(&auth),
            "req-list-gz-304",
        )
        .await;
        assert_eq!(gz_304.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            gz_304
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(cc_200.as_str())
        );
        assert_eq!(
            gz_304.headers().get(ETAG).and_then(|v| v.to_str().ok()),
            Some(etag_gz.as_str())
        );
        assert_eq!(
            gz_304.headers().get(VARY).and_then(|v| v.to_str().ok()),
            Some("Accept-Encoding")
        );
    }

    #[tokio::test]
    async fn handle_list_conversations_forwards_exclude_workers_query_flag() {
        struct CapturingStore {
            captured: std::sync::Mutex<Vec<Map<String, Value>>>,
        }
        impl ApiStoragePort for CapturingStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "conversation.list" {
                    self.captured.lock().unwrap().push(payload.clone());
                    return Ok(json!({ "items": [], "total_count": 0, "has_more": false }));
                }
                Ok(Value::Array(Vec::new()))
            }
            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }
        let store = Arc::new(CapturingStore {
            captured: std::sync::Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let auth = test_auth();

        let resp_default = handle_list_conversations(
            &routes,
            &Method::GET,
            "/api/v4/conversations",
            Some("meta=1&limit=50"),
            &HeaderMap::new(),
            Some(&auth),
            "req-default",
        )
        .await;
        assert_eq!(resp_default.status(), StatusCode::OK);

        let resp_filtered = handle_list_conversations(
            &routes,
            &Method::GET,
            "/api/v4/conversations",
            Some("meta=1&limit=50&excludeWorkers=1"),
            &HeaderMap::new(),
            Some(&auth),
            "req-filtered",
        )
        .await;
        assert_eq!(resp_filtered.status(), StatusCode::OK);

        let calls = store.captured.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].get("exclude_workers").is_none());
        assert_eq!(calls[1].get("exclude_workers"), Some(&Value::Bool(true)));
    }
}

#[cfg(test)]
mod bench_tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use http::header::ACCEPT_ENCODING;
    use http_body_util::BodyExt as _;
    use std::hint::black_box;
    use std::sync::Arc;
    use std::time::Instant;

    #[ignore]
    #[tokio::test]
    async fn bench_p2_conditional_read_and_list_500_convs() {
        let docs: Vec<Value> = (0..500usize)
            .map(|i| {
                json!({
                    "metadata": {
                        "id": format!("conv-{i:04}"),
                        "title": format!("性能优化与系统架构讨论 #{i} — Tofu Workspace"),
                        "created_at": 1_790_000_000_000_i64 + i as i64 * 1000,
                        "updated_at": 1_800_000_000_000_i64 - i as i64 * 1000,
                        "msg_count": (i % 40) + 1,
                        "rev": (i % 20) + 1,
                        "folder_id": if i % 3 == 0 { Value::String(format!("folder-{}", i % 10)) } else { Value::Null },
                        "settings": {
                            "model": "claude-sonnet-4-5",
                            "preset": "high",
                            "projectPath": format!("/workspace/project-{}", i % 8),
                            "coordinatorId": if i % 4 == 0 { Value::String("lead-00".to_owned()) } else { Value::Null }
                        }
                    }
                })
            })
            .collect();

        let catalog_payload = json!({
            "items": docs.iter().map(|d| project_metadata(d["metadata"].as_object().unwrap(), true)).collect::<Vec<_>>(),
            "page": { "hasMore": false, "totalCount": 500 }
        });

        let plain_headers = HeaderMap::new();
        let mut gz_headers = HeaderMap::new();
        gz_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip, deflate"));

        let iters = 50usize;
        let t0 = Instant::now();
        for _ in 0..iters {
            let resp = v4_conditional_read_response(
                &Method::GET,
                &plain_headers,
                &catalog_payload,
                "req-bench",
            );
            black_box(resp.status());
        }
        let cond_plain_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        for _ in 0..iters {
            let resp = v4_conditional_read_response(
                &Method::GET,
                &gz_headers,
                &catalog_payload,
                "req-bench-gz",
            );
            black_box(resp.status());
        }
        let cond_gz_ms = t1.elapsed().as_secs_f64() * 1000.0;

        struct BenchListStore {
            docs: Vec<Value>,
        }
        impl ApiStoragePort for BenchListStore {
            fn query(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "conversation.list" => Ok(json!({
                        "items": self.docs,
                        "total_count": self.docs.len(),
                        "has_more": false,
                    })),
                    "worker_job.active.list" => Ok(Value::Array(Vec::new())),
                    _ => Ok(Value::Null),
                }
            }
            fn command(
                &self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }

        let routes = NativeRoutes::with_store(Arc::new(BenchListStore { docs }));
        let auth = AuthContext {
            key_id: "bench".to_owned(),
            name: "bench".to_owned(),
            scopes: BTreeSet::from(["conversations".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: "1".to_owned(),
            tenant_id: Some("default".to_owned()),
        };

        let t2 = Instant::now();
        let mut last_etag = String::new();
        for _ in 0..iters {
            let resp = handle_list_conversations(
                &routes,
                &Method::GET,
                "/api/v4/conversations",
                Some("limit=500"),
                &plain_headers,
                Some(&auth),
                "req-list",
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK);
            last_etag = resp
                .headers()
                .get(ETAG)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            black_box(bytes.len());
        }
        let list_plain_ms = t2.elapsed().as_secs_f64() * 1000.0;

        let t3 = Instant::now();
        for _ in 0..iters {
            let resp = handle_list_conversations(
                &routes,
                &Method::GET,
                "/api/v4/conversations",
                Some("limit=500"),
                &gz_headers,
                Some(&auth),
                "req-list-gz",
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            black_box(bytes.len());
        }
        let list_gz_ms = t3.elapsed().as_secs_f64() * 1000.0;

        println!(
            "BENCH_P2_ENVELOPES(500 convs, 50 iters) v4_cond_plain_ms={:.3} ({:.3}/call) | v4_cond_gz_ms={:.3} ({:.3}/call) | list_plain_ms={:.3} ({:.3}/call) | list_gz_ms={:.3} ({:.3}/call) etag={}",
            cond_plain_ms,
            cond_plain_ms / iters as f64,
            cond_gz_ms,
            cond_gz_ms / iters as f64,
            list_plain_ms,
            list_plain_ms / iters as f64,
            list_gz_ms,
            list_gz_ms / iters as f64,
            last_etag
        );
    }
}
