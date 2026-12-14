use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, parse_json_body, require_owner_id, v4_bad_request, v4_conditional_read_response,
    v4_json_response, v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::Path;

pub(super) const DIAG_LIST_LIMIT: usize = 20;
pub(super) const DIAG_MAX_CHARS: usize = 200_000;
pub(super) const DIAG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;
pub(super) const DIAG_SEEK_THRESHOLD_BYTES: u64 = 2_000_000;
pub(super) const DIAG_TAIL_WINDOW_BYTES: u64 = 1_000_000;

pub(super) fn read_client_diag_entries(
    diag_path: &std::path::Path,
    requesting_owner: &str,
    include_all_users: bool,
) -> Result<Vec<Value>, std::io::Error> {
    let meta = match std::fs::symlink_metadata(diag_path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "client-diag log must not be a symlink",
        ));
    }
    let mut file = std::fs::File::open(diag_path)?;
    let size = file.metadata()?.len();
    if size > DIAG_SEEK_THRESHOLD_BYTES {
        file.seek(SeekFrom::Start(size - DIAG_TAIL_WINDOW_BYTES))?;
    }
    let mut reader = BufReader::new(file);
    if size > DIAG_SEEK_THRESHOLD_BYTES {
        let mut discard = Vec::new();
        let _ = reader.read_until(b'\n', &mut discard)?;
    }
    let mut raw_lines: Vec<Vec<u8>> = Vec::new();
    loop {
        let mut line = Vec::new();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        raw_lines.push(line);
    }

    let mut entries = Vec::new();
    for raw in raw_lines.into_iter().rev() {
        let text = String::from_utf8_lossy(&raw);
        let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(obj) = parsed.as_object() else {
            continue;
        };
        let entry_owner = match obj.get("owner_user_id") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        if !include_all_users && entry_owner != requesting_owner {
            continue;
        }
        let body_text = obj.get("text").and_then(Value::as_str).unwrap_or("");
        let preview: String = body_text.chars().take(200).collect();
        entries.push(json!({
            "ts": obj.get("ts").cloned().unwrap_or(Value::Null),
            "owner_user_id": obj.get("owner_user_id").cloned().unwrap_or(Value::Null),
            "chars": body_text.chars().count(),
            "preview": preview,
        }));
        if entries.len() >= DIAG_LIST_LIMIT {
            break;
        }
    }
    Ok(entries)
}

pub(super) async fn handle_client_diag(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let include_all = principal.is_some_and(|ctx| ctx.has_scope("admin"));
    let requesting_owner = owner.to_string();
    let diag_path = routes.logs_dir().join("desktop_client_diag.log");

    let entries = match tokio::task::spawn_blocking(move || {
        read_client_diag_entries(&diag_path, &requesting_owner, include_all)
    })
    .await
    {
        Ok(Ok(items)) => items,
        Ok(Err(_)) | Err(_) => {
            return crate::routes::v4_problem(
                method,
                http::StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            );
        }
    };

    v4_conditional_read_response(method, headers, &json!({"entries": entries}), request_id)
}

// ── Wave 4 desktop distribution & mutation handlers ────────────────────

pub(super) fn append_client_diag_line(diag_path: &Path, line: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = diag_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(diag_path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "client-diag log must not be a symlink",
            ));
        }
        if meta.len().saturating_add(line.len() as u64) > DIAG_ROTATE_BYTES {
            let backup = diag_path.with_extension("log.1");
            let _ = fs::copy(diag_path, &backup);
            let _ = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(diag_path);
        }
    }
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(diag_path)?;
    f.write_all(line)?;
    f.flush()?;
    Ok(())
}

pub(super) async fn handle_client_diag_submit(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["text"])) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(raw_text) = parsed.get("text").and_then(Value::as_str) else {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "bad_diag",
            "bad_diag",
            path,
            request_id,
        );
    };
    let text = raw_text.trim().to_owned();
    let char_len = text.chars().count();
    if char_len > DIAG_MAX_CHARS {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "diag_too_large",
            "diag_too_large",
            path,
            request_id,
        );
    }
    if text.is_empty() {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "empty_diag",
            "empty_diag",
            path,
            request_id,
        );
    }

    let entry = json!({
        "ts": now_seconds(),
        "owner_user_id": owner,
        "text": text,
    });
    let mut line = serde_json::to_string(&entry).unwrap_or_else(|_| "{}".to_owned());
    line.push('\n');
    let diag_path = routes.logs_dir().join("desktop_client_diag.log");
    let write_res =
        tokio::task::spawn_blocking(move || append_client_diag_line(&diag_path, line.as_bytes()))
            .await;

    match write_res {
        Ok(Ok(())) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"received": char_len}),
            request_id,
        ),
        _ => v4_problem_with_code(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "diag_store_failed",
            "diag_store_failed",
            path,
            request_id,
        ),
    }
}

// ── Wave 6 Desktop Status, Node Mutations & Device Policy Writes ──────
