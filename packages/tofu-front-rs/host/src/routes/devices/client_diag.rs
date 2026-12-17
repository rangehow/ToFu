use crate::auth::AuthContext;
use crate::routes::database_panel::{open_regular_nofollow, BoundedReadError};
use crate::routes::{
    now_seconds, parse_json_body, require_owner_id, v4_bad_request, v4_conditional_read_response,
    v4_json_response, v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub(super) const DIAG_LIST_LIMIT: usize = 20;
pub(super) const DIAG_MAX_CHARS: usize = 200_000;
pub(super) const DIAG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;
pub(super) const DIAG_SEEK_THRESHOLD_BYTES: u64 = 2_000_000;
pub(super) const DIAG_TAIL_WINDOW_BYTES: u64 = 1_000_000;

fn read_client_diag_tail_lines<R: Read + Seek>(
    reader: &mut R,
    initial_size: u64,
    seek_threshold: u64,
    tail_window: u64,
) -> std::io::Result<Vec<Vec<u8>>> {
    let sought = initial_size > seek_threshold;
    let read_limit = if sought {
        reader.seek(SeekFrom::Start(initial_size.saturating_sub(tail_window)))?;
        tail_window
    } else {
        seek_threshold
    };
    let mut reader = BufReader::new(reader.take(read_limit));
    if sought {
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
    Ok(raw_lines)
}

pub(super) fn read_client_diag_entries(
    diag_path: &std::path::Path,
    requesting_owner: &str,
    include_all_users: bool,
) -> Result<Vec<Value>, std::io::Error> {
    let mut file = match open_regular_nofollow(diag_path) {
        Ok(file) => file,
        Err(BoundedReadError::NotFound) => return Ok(Vec::new()),
        Err(BoundedReadError::Symlink) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "client-diag log must not be a symlink",
            ));
        }
        Err(BoundedReadError::NotRegularFile) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "client-diag log must be a regular file",
            ));
        }
        Err(BoundedReadError::TooLarge { limit }) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("client-diag log exceeds {limit} bytes"),
            ));
        }
        Err(BoundedReadError::Io(err)) => return Err(err),
    };
    let size = file.metadata()?.len();
    let raw_lines = read_client_diag_tail_lines(
        &mut file,
        size,
        DIAG_SEEK_THRESHOLD_BYTES,
        DIAG_TAIL_WINDOW_BYTES,
    )?;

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

    let entries = match crate::spawn_blocking(move || {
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
        crate::spawn_blocking(move || append_client_diag_line(&diag_path, line.as_bytes())).await;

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, ErrorKind};

    #[test]
    fn client_diag_missing_returns_empty_and_rejects_symlink_and_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("absent.log");
        assert_eq!(
            read_client_diag_entries(&missing, "1", false).expect("missing returns empty"),
            Vec::<Value>::new()
        );

        let subdir = dir.path().join("as_dir.log");
        fs::create_dir(&subdir).expect("mkdir");
        let dir_err =
            read_client_diag_entries(&subdir, "1", false).expect_err("directory must be rejected");
        assert_eq!(dir_err.kind(), ErrorKind::InvalidInput);

        #[cfg(unix)]
        {
            let target = dir.path().join("secret.log");
            fs::write(&target, b"{\"owner_user_id\":\"1\",\"text\":\"secret\"}\n")
                .expect("write target");
            let live = dir.path().join("live.log");
            std::os::unix::fs::symlink(&target, &live).expect("symlink live");
            let live_err = read_client_diag_entries(&live, "1", false)
                .expect_err("live symlink must be rejected");
            assert_eq!(live_err.kind(), ErrorKind::InvalidInput);

            let dangling = dir.path().join("dangling.log");
            std::os::unix::fs::symlink(dir.path().join("nope"), &dangling)
                .expect("symlink dangling");
            let dangling_err = read_client_diag_entries(&dangling, "1", false)
                .expect_err("dangling symlink must be rejected");
            assert_eq!(dangling_err.kind(), ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn client_diag_bounds_read_when_single_line_exceeds_tail_window() {
        // Sought path: single line exceeds DIAG_TAIL_WINDOW_BYTES and grows concurrently past initial_size.
        let initial_size = DIAG_SEEK_THRESHOLD_BYTES + DIAG_TAIL_WINDOW_BYTES;
        let mut cursor = Cursor::new(vec![b'a'; (initial_size + DIAG_TAIL_WINDOW_BYTES) as usize]);
        let start = initial_size - DIAG_TAIL_WINDOW_BYTES;
        let lines = read_client_diag_tail_lines(
            &mut cursor,
            initial_size,
            DIAG_SEEK_THRESHOLD_BYTES,
            DIAG_TAIL_WINDOW_BYTES,
        )
        .expect("bounded tail read succeeds");
        assert!(lines.is_empty());
        assert!(
            cursor.position().saturating_sub(start) <= DIAG_TAIL_WINDOW_BYTES,
            "read {} bytes past seek start, exceeding DIAG_TAIL_WINDOW_BYTES",
            cursor.position().saturating_sub(start)
        );

        // Sought path: exact tail truncation preserves complete trailing line and ignores concurrent append.
        let prefix_len = DIAG_SEEK_THRESHOLD_BYTES as usize + 100;
        let entry = br#"{"owner_user_id":"1","text":"hi"}"#;
        let mut buf = Vec::with_capacity(prefix_len + 1 + entry.len() + 65_536);
        buf.resize(prefix_len, b'x');
        buf.push(b'\n');
        buf.extend_from_slice(entry);
        let exact_size = buf.len() as u64;
        buf.resize(buf.len() + 65_536, b'y');
        let mut exact_cursor = Cursor::new(buf);
        let exact_lines = read_client_diag_tail_lines(
            &mut exact_cursor,
            exact_size,
            DIAG_SEEK_THRESHOLD_BYTES,
            DIAG_TAIL_WINDOW_BYTES,
        )
        .expect("exact tail truncation succeeds");
        assert_eq!(exact_cursor.position(), exact_size);
        assert_eq!(exact_lines, vec![entry.to_vec()]);

        // Unsought path: concurrent growth past DIAG_SEEK_THRESHOLD_BYTES stays bounded.
        let mut small_cursor = Cursor::new(vec![
            b'b';
            (DIAG_SEEK_THRESHOLD_BYTES + DIAG_TAIL_WINDOW_BYTES)
                as usize
        ]);
        let small_lines = read_client_diag_tail_lines(
            &mut small_cursor,
            128,
            DIAG_SEEK_THRESHOLD_BYTES,
            DIAG_TAIL_WINDOW_BYTES,
        )
        .expect("bounded unsought read succeeds");
        assert!(small_cursor.position() <= DIAG_SEEK_THRESHOLD_BYTES);
        let total: u64 = small_lines.iter().map(|l| l.len() as u64).sum();
        assert!(total <= DIAG_SEEK_THRESHOLD_BYTES);

        // End-to-end file read: oversized single line + trailing valid entry returns the valid entry.
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("desktop_client_diag.log");
        let mut file_bytes = vec![b'z'; DIAG_SEEK_THRESHOLD_BYTES as usize + 512];
        file_bytes.push(b'\n');
        file_bytes.extend_from_slice(br#"{"ts":1,"owner_user_id":1,"text":"kept"}"#);
        file_bytes.push(b'\n');
        fs::write(&log_path, &file_bytes).expect("write log");
        let entries = read_client_diag_entries(&log_path, "1", false).expect("read diag entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["preview"], "kept");
    }
}
