//! Paper reading notes CRUD and review venues handlers.

use super::*;

// ── Paper Notes CRUD (storage-backed over paper.note.*) ───────────────

pub(super) async fn handle_notes_list(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let paper_hash = query_param(query, "paper_hash")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if paper_hash.is_empty() {
        return v4_bad_request(method, "No paper_hash provided", path, request_id);
    }
    let lang = query_param(query, "lang")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("paper_hash".to_owned(), Value::String(paper_hash));
    payload.insert("lang".to_owned(), Value::String(lang));
    let rows = match routes.query("paper.note.list", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(_) => return v4_internal_error(method, "failed to load notes", path, request_id),
    };
    v4_conditional_read_response(method, headers, &json!({"notes": rows}), request_id)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_note_create(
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
    let data = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["anchor", "lang", "note", "paper_hash"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let phash = value_as_py_text(data.get("paper_hash")).trim().to_owned();
    let lang = value_as_py_text(data.get("lang")).trim().to_owned();
    let note_text = value_as_py_text(data.get("note")).trim().to_owned();
    if phash.is_empty() {
        return v4_bad_request(method, "No paper_hash provided", path, request_id);
    }
    if note_text.is_empty() {
        return v4_bad_request(method, "Empty note", path, request_id);
    }
    let empty_anchor = Map::new();
    let anchor = data
        .get("anchor")
        .and_then(Value::as_object)
        .unwrap_or(&empty_anchor);
    let safe_anchor = json!({
        "heading_idx": anchor.get("heading_idx").cloned().unwrap_or(Value::Null),
        "char_offset": anchor.get("char_offset").cloned().unwrap_or(Value::Null),
        "quote": truncate_chars(&value_as_py_text(anchor.get("quote")), 400),
    });
    let suffix = match random_hex(16) {
        Ok(h) => h,
        Err(_) => return v4_internal_error(method, "failed to save note", path, request_id),
    };
    let note_id = format!("pn_{suffix}");
    let now = now_seconds() as i64;
    let cmd_suffix = random_hex(16).unwrap_or_else(|_| suffix.clone());

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("id".to_owned(), Value::String(note_id.clone()));
    payload.insert("paper_hash".to_owned(), Value::String(phash.clone()));
    payload.insert("lang".to_owned(), Value::String(lang.clone()));
    payload.insert("anchor".to_owned(), safe_anchor.clone());
    payload.insert("note".to_owned(), Value::String(note_text.clone()));
    payload.insert("created_at".to_owned(), Value::from(now));
    payload.insert("updated_at".to_owned(), Value::from(now));

    if routes
        .command(
            "paper.note.create",
            payload,
            Some(format!("paper.note.create:{cmd_suffix}")),
        )
        .await
        .is_err()
    {
        return v4_internal_error(method, "failed to save note", path, request_id);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "note": {
                "id": note_id,
                "paper_hash": phash,
                "lang": lang,
                "anchor": safe_anchor,
                "note": note_text,
                "created_at": now,
                "updated_at": now,
            },
        }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_note_update(
    routes: &NativeRoutes,
    note_id: &str,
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
    let data = match parse_json_body(body, headers, false, false, Some(&["note"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let note_text = value_as_py_text(data.get("note")).trim().to_owned();
    if note_text.is_empty() {
        return v4_bad_request(method, "Empty note", path, request_id);
    }
    let now = now_seconds() as i64;
    let cmd_suffix = random_hex(16).unwrap_or_else(|_| format!("{now}"));
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("id".to_owned(), Value::String(note_id.to_owned()));
    payload.insert("note".to_owned(), Value::String(note_text.clone()));
    payload.insert("updated_at".to_owned(), Value::from(now));

    let updated = match routes
        .command(
            "paper.note.update",
            payload,
            Some(format!("paper.note.update:{cmd_suffix}")),
        )
        .await
    {
        Ok(Value::Object(obj)) => obj.get("updated").and_then(Value::as_bool) == Some(true),
        Ok(_) => false,
        Err(_) => return v4_internal_error(method, "failed to update note", path, request_id),
    };
    if !updated {
        return v4_not_found(method, "note not found", path, request_id);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"id": note_id, "note": note_text}),
        request_id,
    )
}

pub(super) async fn handle_note_delete(
    routes: &NativeRoutes,
    note_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let cmd_suffix = random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()));
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("id".to_owned(), Value::String(note_id.to_owned()));
    if routes
        .command(
            "paper.note.delete",
            payload,
            Some(format!("paper.note.delete:{cmd_suffix}")),
        )
        .await
        .is_err()
    {
        return v4_internal_error(method, "failed to delete note", path, request_id);
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"deleted": note_id}),
        request_id,
    )
}

// ── Wave 4 Paper Review Venues, Podcast, Caches & Prune ───────────────

pub(in crate::routes) fn is_safe_hash_dir(phash: &str) -> bool {
    (8..=64).contains(&phash.len())
        && phash
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn paper_text_hash(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    sha256_hex(trimmed.as_bytes())[..32].to_owned()
}

pub(super) fn handle_review_venues(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let data = json!({
        "venues": [
            {"key": "neurips", "name": "NeurIPS"},
            {"key": "iclr", "name": "ICLR"},
            {"key": "icml", "name": "ICML"},
            {"key": "cvpr", "name": "CVPR"},
            {"key": "iccv", "name": "ICCV"},
            {"key": "eccv", "name": "ECCV"},
            {"key": "acl", "name": "ACL (ARR)"},
            {"key": "emnlp", "name": "EMNLP (ARR)"},
            {"key": "nlpcc", "name": "NLPCC"},
            {"key": "generic", "name": "Top-tier (generic)"},
        ]
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

