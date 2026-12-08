//! Owner-scoped interactive Cinema Director HTTP handlers:
//! - `GET` / `HEAD` `/api/v4/motion/cinema/file?conv_id=...&path=...`
//! - `GET` / `HEAD` `/api/v4/motion/cinema/workspace?conv_id=...&project_dir=...`
//! - `POST` `/api/v4/motion/cinema/approve-quote`
//! - `POST` `/api/v4/motion/cinema/taste`
//!
//! Security & enterprise invariants:
//! - Every endpoint requires an authenticated owner (`owner_id`) and verifies
//!   ownership of `conv_id` via `conversation.get` before touching the filesystem.
//! - File serving strictly confines paths inside the owned conversation's
//!   workspace (after canonicalization, rejecting traversal & external symlinks)
//!   and allowlists only media extensions (`png/jpg/jpeg/webp/gif/mp4/webm/mov/wav/mp3/m4a`).
//! - Quote approvals are server-signed with `approved_by = "user:{owner_id}"`
//!   and persisted atomically to `<project_dir>/approvals.json`.

use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_media_studio::motion::cinema::{
    budget::{
        issue_approval_token, list_approval_records, read_ledger_total_usd, save_approval_record,
    },
    cutlist::{summarize_taste_ratings, CandidateRating},
};

use crate::routes::{
    parse_json_body, query_param, serve_conditional_file, v4_bad_request,
    v4_conditional_read_response, v4_json_response, v4_not_found, v4_problem_with_code,
    v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;

/// Sanitize a conversation ID into a safe single directory component for
/// auto-provisioned `<data_dir>/cinema_projects/<safe_conv_id>` workspaces.
pub(crate) fn safe_cinema_conv_slug(conv_id: &str) -> Option<String> {
    let cleaned: String = conv_id
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(96)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Resolve the default auto-provisioned Cinema workspace directory for `conv_id`.
pub(crate) fn default_cinema_workspace(data_dir: &Path, conv_id: &str) -> Option<PathBuf> {
    let slug = safe_cinema_conv_slug(conv_id)?;
    Some(data_dir.join("cinema_projects").join(slug))
}

fn allowed_media_mime(path: &Path) -> Option<(&'static str, &'static str)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some(("image/png", "image")),
        "jpg" | "jpeg" => Some(("image/jpeg", "image")),
        "webp" => Some(("image/webp", "image")),
        "gif" => Some(("image/gif", "image")),
        "mp4" => Some(("video/mp4", "video")),
        "webm" => Some(("video/webm", "video")),
        "mov" => Some(("video/quicktime", "video")),
        "wav" => Some(("audio/wav", "audio")),
        "mp3" => Some(("audio/mpeg", "audio")),
        "m4a" => Some(("audio/mp4", "audio")),
        _ => None,
    }
}

/// Normalize a path lexically without hitting the filesystem (to reject `..` escapes
/// even for not-yet-created directories such as `project_dir`).
fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Confine a caller-supplied relative or absolute path strictly inside `root`.
/// When `must_exist` is true, canonicalizes both root and candidate to block symlinks
/// escaping `root`.
pub(crate) fn confine_to_workspace(
    root: &Path,
    raw_path: &str,
    must_exist: bool,
) -> Result<PathBuf, &'static str> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err("path is empty or invalid");
    }
    let raw = Path::new(trimmed);
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        root.join(raw)
    };
    if must_exist {
        let canon_root = std::fs::canonicalize(root).map_err(|_| "workspace not found")?;
        let canon_target = std::fs::canonicalize(&candidate).map_err(|_| "file not found")?;
        if !canon_target.starts_with(&canon_root) {
            return Err("path escapes workspace boundary");
        }
        Ok(canon_target)
    } else {
        let clean_root = std::fs::canonicalize(root).unwrap_or_else(|_| lexical_clean(root));
        let clean_cand = if candidate.exists() {
            std::fs::canonicalize(&candidate).unwrap_or_else(|_| lexical_clean(&candidate))
        } else {
            let joined = if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                clean_root.join(raw)
            };
            lexical_clean(&joined)
        };
        if !clean_cand.starts_with(&clean_root) {
            return Err("path escapes workspace boundary");
        }
        Ok(clean_cand)
    }
}

/// Verify that `conv_id` belongs to `owner_id` and return the conversation's
/// effective workspace directory (`settings.workspace` / `settings.projectPath`
/// if configured, otherwise `<data_dir>/cinema_projects/<safe_conv_id>`).
async fn resolve_owned_cinema_workspace(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<PathBuf, Box<Response<BoxBody>>> {
    let conv_id = conv_id.trim();
    if conv_id.is_empty() || safe_cinema_conv_slug(conv_id).is_none() {
        return Err(Box::new(v4_bad_request(
            method,
            "conv_id is required",
            path,
            request_id,
        )));
    }
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv_row = match routes.query("conversation.get", payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            return Err(Box::new(v4_not_found(
                method,
                "conv_not_found",
                path,
                request_id,
            )))
        }
        Err(err) => {
            return Err(Box::new(v4_storage_problem(
                method, &err, path, request_id, false,
            )))
        }
    };

    let settings = conv_row.get("settings").and_then(Value::as_object);
    let configured = settings
        .and_then(|s| s.get("workspace").or_else(|| s.get("projectPath")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir());

    if let Some(dir) = configured {
        return Ok(dir);
    }
    default_cinema_workspace(&routes.data_dir(), conv_id)
        .ok_or_else(|| Box::new(v4_bad_request(method, "invalid conv_id", path, request_id)))
}

fn rel_display(root: &Path, target: &Path) -> String {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_target = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    canon_target
        .strip_prefix(&canon_root)
        .unwrap_or(target)
        .to_string_lossy()
        .replace('\\', "/")
}

/// `GET` / `HEAD` `/api/v4/motion/cinema/file?conv_id=...&path=...`
pub(crate) async fn handle_file(
    routes: &NativeRoutes,
    owner_id: i64,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    request_id: &str,
) -> Response<BoxBody> {
    let conv_id = query_param(query, "conv_id").unwrap_or_default();
    let req_path = query_param(query, "path").unwrap_or_default();
    if req_path.trim().is_empty() {
        return v4_bad_request(method, "path query parameter is required", path, request_id);
    }
    let workspace =
        match resolve_owned_cinema_workspace(routes, owner_id, &conv_id, method, path, request_id)
            .await
        {
            Ok(w) => w,
            Err(resp) => return *resp,
        };
    let target = match confine_to_workspace(&workspace, &req_path, true) {
        Ok(p) => p,
        Err("path escapes workspace boundary") => {
            return v4_problem_with_code(
                method,
                StatusCode::FORBIDDEN,
                "path_outside_workspace",
                "Requested path escapes the conversation workspace",
                path,
                request_id,
            );
        }
        Err(_) => return v4_not_found(method, "file_not_found", path, request_id),
    };
    if !target.is_file() {
        return v4_not_found(method, "file_not_found", path, request_id);
    }
    let Some((mime, _kind)) = allowed_media_mime(&target) else {
        return v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "unsupported_media_type",
            "Only image, video, and audio artifacts may be served by cinema/file",
            path,
            request_id,
        );
    };
    serve_conditional_file(
        method,
        headers,
        &target,
        mime,
        "private, no-cache",
        &[],
        "file_not_found",
        path,
        request_id,
    )
    .await
}

#[derive(Clone)]
struct ScannedMedia {
    name: String,
    rel_path: String,
    kind: &'static str,
    size_bytes: u64,
    modified_ms: u64,
}

fn scan_workspace_tree(
    root: &Path,
    dir: &Path,
    depth: usize,
    media: &mut Vec<ScannedMedia>,
    flags: &mut WorkspaceScanFlags,
) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if p.is_dir() {
            if matches!(
                name.as_str(),
                ".git" | "node_modules" | "target" | "__pycache__" | ".venv"
            ) {
                continue;
            }
            scan_workspace_tree(root, &p, depth + 1, media, flags);
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower == "derived_rules.json" || lower.contains("lines_sheet") {
            flags.has_forensics = true;
        }
        if lower == "lock.json" || lower.contains("lock_sheet") {
            flags.has_lock = true;
        }
        if lower == "taste_summary.json" && flags.taste_summary_path.is_none() {
            flags.taste_summary_path = Some(p.clone());
        }
        if lower.starts_with("first_frame") {
            flags.has_motion = true;
        }
        if let Some(rest) = lower.strip_prefix("cut_v") {
            if let Some(num_str) = rest.strip_suffix(".json") {
                if let Ok(ver) = num_str.parse::<u32>() {
                    flags.cut_versions.push(ver);
                }
            }
        }
        if let Some((_mime, kind)) = allowed_media_mime(&p) {
            let meta = entry.metadata().ok();
            let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified_ms = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let rel_path = rel_display(root, &p);
            if kind == "video" {
                flags.has_motion = true;
                if lower.contains("cut")
                    || lower.contains("final")
                    || lower.contains("compare")
                    || lower.contains("render")
                {
                    flags.has_final_video = true;
                }
            } else if kind == "audio" {
                flags.has_score = true;
            } else if kind == "image" {
                flags.has_plates = true;
                if lower.contains("lock_sheet") && flags.lock_sheet.is_none() {
                    flags.lock_sheet = Some(rel_path.clone());
                }
            }
            media.push(ScannedMedia {
                name,
                rel_path,
                kind,
                size_bytes,
                modified_ms,
            });
        }
    }
}

#[derive(Default)]
struct WorkspaceScanFlags {
    has_forensics: bool,
    has_plates: bool,
    has_lock: bool,
    has_motion: bool,
    has_score: bool,
    has_final_video: bool,
    lock_sheet: Option<String>,
    taste_summary_path: Option<PathBuf>,
    cut_versions: Vec<u32>,
}

/// Pure filesystem projection used by `GET /api/v4/motion/cinema/workspace` and unit tests.
pub(crate) fn build_workspace_snapshot(
    conv_id: &str,
    workspace: &Path,
    project_dir: &Path,
) -> Value {
    let mut media = Vec::new();
    let mut flags = WorkspaceScanFlags::default();
    if workspace.is_dir() {
        scan_workspace_tree(workspace, workspace, 0, &mut media, &mut flags);
    }
    media.sort_by(|a, b| {
        b.modified_ms
            .cmp(&a.modified_ms)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    flags.cut_versions.sort_unstable();
    flags.cut_versions.dedup();

    // Aggregate spend & approvals across `project_dir` (and `workspace` root if distinct).
    let (mut total_usd, mut ledger_entries) =
        read_ledger_total_usd(project_dir).unwrap_or((0.0, 0));
    let mut approvals = list_approval_records(project_dir).unwrap_or_default();
    if project_dir != workspace {
        let (ws_usd, ws_entries) = read_ledger_total_usd(workspace).unwrap_or((0.0, 0));
        total_usd = ((total_usd + ws_usd) * 10000.0).round() / 10000.0;
        ledger_entries += ws_entries;
        for rec in list_approval_records(workspace).unwrap_or_default() {
            if !approvals.iter().any(|a| a.quote_hash == rec.quote_hash) {
                approvals.push(rec);
            }
        }
    }

    let taste_path = project_dir.join("taste_summary.json");
    let taste_json: Value = if taste_path.is_file() {
        std::fs::read_to_string(&taste_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null)
    } else if let Some(ref fallback) = flags.taste_summary_path {
        std::fs::read_to_string(fallback)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let has_final = flags.has_final_video || !flags.cut_versions.is_empty();
    let stage_flags = [
        ("forensics", flags.has_forensics),
        ("plates", flags.has_plates || !taste_json.is_null()),
        ("lock", flags.has_lock),
        ("motion", flags.has_motion),
        ("score", flags.has_score),
        ("final", has_final),
    ];
    let mut first_pending_seen = false;
    let stages: Vec<Value> = stage_flags
        .iter()
        .map(|(id, done)| {
            let status = if *done {
                "done"
            } else if !first_pending_seen {
                first_pending_seen = true;
                "active"
            } else {
                "pending"
            };
            json!({ "id": id, "status": status })
        })
        .collect();

    let latest_video = media
        .iter()
        .find(|m| m.kind == "video")
        .map(|m| m.rel_path.clone());
    let latest_audio = media
        .iter()
        .find(|m| m.kind == "audio")
        .map(|m| m.rel_path.clone());
    let artifacts: Vec<Value> = media
        .iter()
        .map(|m| {
            json!({
                "name": m.name,
                "path": m.rel_path,
                "kind": m.kind,
                "size_bytes": m.size_bytes,
                "modified_ms": m.modified_ms,
            })
        })
        .collect();
    let approved_quotes: Vec<Value> = approvals
        .iter()
        .map(|a| {
            json!({
                "quote_hash": a.quote_hash,
                "max_usd": a.max_usd,
                "issued_at_ms": a.issued_at_ms,
            })
        })
        .collect();

    json!({
        "conv_id": conv_id,
        "workspace_exists": workspace.is_dir(),
        "project_dir": rel_display(workspace, project_dir),
        "stages": stages,
        "cut_versions": flags.cut_versions,
        "latest_video": latest_video,
        "latest_audio": latest_audio,
        "lock_sheet": flags.lock_sheet,
        "spend": {
            "total_usd": total_usd,
            "entries": ledger_entries,
            "approved_quotes": approved_quotes,
        },
        "taste": taste_json,
        "artifacts": artifacts,
    })
}

/// `GET` / `HEAD` `/api/v4/motion/cinema/workspace?conv_id=...&project_dir=...`
pub(crate) async fn handle_workspace(
    routes: &NativeRoutes,
    owner_id: i64,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    request_id: &str,
) -> Response<BoxBody> {
    let conv_id = query_param(query, "conv_id").unwrap_or_default();
    let workspace =
        match resolve_owned_cinema_workspace(routes, owner_id, &conv_id, method, path, request_id)
            .await
        {
            Ok(w) => w,
            Err(resp) => return *resp,
        };
    let project_dir = match query_param(query, "project_dir").filter(|s| !s.trim().is_empty()) {
        Some(raw) => match confine_to_workspace(&workspace, &raw, false) {
            Ok(p) => p,
            Err(msg) => return v4_bad_request(method, msg, path, request_id),
        },
        None => workspace.join(".tofu_cinema"),
    };
    let snapshot = tokio::task::spawn_blocking(move || {
        build_workspace_snapshot(&conv_id, &workspace, &project_dir)
    })
    .await
    .unwrap_or_else(|_| json!({ "stages": [], "artifacts": [] }));

    v4_conditional_read_response(method, headers, &snapshot, request_id)
}

/// `POST /api/v4/motion/cinema/approve-quote`
pub(crate) async fn handle_approve_quote(
    routes: &NativeRoutes,
    owner_id: i64,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        false,
        Some(&["conv_id", "quote_hash", "max_usd", "project_dir"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let conv_id = parsed
        .get("conv_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let quote_hash = parsed
        .get("quote_hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if quote_hash.is_empty()
        || quote_hash.len() > 128
        || !quote_hash
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return v4_bad_request(method, "invalid or missing quote_hash", path, request_id);
    }
    let Some(max_usd) = parsed
        .get("max_usd")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
    else {
        return v4_bad_request(
            method,
            "max_usd must be a finite non-negative number",
            path,
            request_id,
        );
    };

    let workspace =
        match resolve_owned_cinema_workspace(routes, owner_id, &conv_id, method, path, request_id)
            .await
        {
            Ok(w) => w,
            Err(resp) => return *resp,
        };
    if let Err(err) = std::fs::create_dir_all(&workspace) {
        return v4_problem_with_code(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "workspace_create_failed",
            &format!("failed creating cinema workspace: {err}"),
            path,
            request_id,
        );
    }
    let project_dir = match parsed
        .get("project_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        Some(raw) => match confine_to_workspace(&workspace, raw, false) {
            Ok(p) => p,
            Err(msg) => return v4_bad_request(method, msg, path, request_id),
        },
        None => workspace.join(".tofu_cinema"),
    };

    let approved_by = format!("user:{owner_id}");
    let token = issue_approval_token(&quote_hash, &approved_by, max_usd);
    if let Err(err) = save_approval_record(&project_dir, &token) {
        return v4_problem_with_code(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "approval_persist_failed",
            &format!("failed saving approval record: {err}"),
            path,
            request_id,
        );
    }
    let rel_project = rel_display(&workspace, &project_dir);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "conv_id": conv_id,
            "quote_hash": quote_hash,
            "max_usd": max_usd,
            "project_dir": rel_project,
            "approval_token": token,
        }),
        request_id,
    )
}

/// `POST /api/v4/motion/cinema/taste`
pub(crate) async fn handle_taste(
    routes: &NativeRoutes,
    owner_id: i64,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        false,
        Some(&["conv_id", "ratings", "project_dir"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let conv_id = parsed
        .get("conv_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let Some(ratings_val) = parsed.get("ratings") else {
        return v4_bad_request(method, "ratings array is required", path, request_id);
    };
    let ratings: Vec<CandidateRating> =
        match serde_json::from_value::<Vec<CandidateRating>>(ratings_val.clone()) {
            Ok(v) if !v.is_empty() => v,
            Ok(_) => return v4_bad_request(method, "ratings must be non-empty", path, request_id),
            Err(e) => {
                return v4_bad_request(
                    method,
                    &format!("invalid ratings payload: {e}"),
                    path,
                    request_id,
                )
            }
        };

    let workspace =
        match resolve_owned_cinema_workspace(routes, owner_id, &conv_id, method, path, request_id)
            .await
        {
            Ok(w) => w,
            Err(resp) => return *resp,
        };
    if let Err(err) = std::fs::create_dir_all(&workspace) {
        return v4_problem_with_code(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "workspace_create_failed",
            &format!("failed creating cinema workspace: {err}"),
            path,
            request_id,
        );
    }
    let project_dir = match parsed
        .get("project_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        Some(raw) => match confine_to_workspace(&workspace, raw, false) {
            Ok(p) => p,
            Err(msg) => return v4_bad_request(method, msg, path, request_id),
        },
        None => workspace.join(".tofu_cinema"),
    };
    let _ = std::fs::create_dir_all(&project_dir);
    let _ = std::fs::write(
        project_dir.join("taste_ratings.json"),
        serde_json::to_vec_pretty(&ratings).unwrap_or_default(),
    );
    let out_path = project_dir.join("taste_summary.json");
    let summary = match summarize_taste_ratings(&ratings, Some(&out_path)) {
        Ok(s) => s,
        Err(err) => {
            return v4_problem_with_code(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "taste_summary_failed",
                &format!("failed computing taste summary: {err}"),
                path,
                request_id,
            );
        }
    };
    let rel_project = rel_display(&workspace, &project_dir);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "conv_id": conv_id,
            "project_dir": rel_project,
            "summary": summary,
        }),
        request_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tofu_media_studio::motion::cinema::budget::{
        load_approval_record, record_spend_and_check_budget, verify_approval_token, LedgerEntry,
        MediaSpendKind,
    };

    #[test]
    fn cinema_path_confinement_blocks_traversal_and_non_media_files() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("plates")).unwrap();
        let plate = ws.join("plates/s01.png");
        std::fs::write(&plate, b"\x89PNG\r\n\x1a\n").unwrap();
        let secret = tmp.path().join("secret.png");
        std::fs::write(&secret, b"\x89PNG\r\n\x1a\n").unwrap();

        // Allowed media inside workspace
        let resolved = confine_to_workspace(&ws, "plates/s01.png", true).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&plate).unwrap());
        assert_eq!(allowed_media_mime(&resolved), Some(("image/png", "image")));

        // Traversal outside workspace MUST fail closed
        assert!(confine_to_workspace(&ws, "../secret.png", true).is_err());
        assert!(confine_to_workspace(&ws, &secret.to_string_lossy(), true).is_err());
        assert!(confine_to_workspace(&ws, "../escape_dir", false).is_err());

        // Non-media files (json, key, rs) MUST be refused by MIME allowlist
        assert_eq!(allowed_media_mime(Path::new("approvals.json")), None);
        assert_eq!(
            allowed_media_mime(Path::new(".secret_encryption.key")),
            None
        );
        assert_eq!(
            allowed_media_mime(Path::new("final.mp4")),
            Some(("video/mp4", "video"))
        );
        assert_eq!(
            allowed_media_mime(Path::new("score.wav")),
            Some(("audio/wav", "audio"))
        );
    }

    #[test]
    fn cinema_workspace_snapshot_tracks_stages_spend_approvals_and_taste() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let proj = ws.join(".tofu_cinema");
        std::fs::create_dir_all(&proj).unwrap();

        std::fs::write(proj.join("derived_rules.json"), r#"{"median_shot_s":0.5}"#).unwrap();
        std::fs::write(ws.join("lock_sheet.jpg"), b"\xFF\xD8\xFF").unwrap();
        std::fs::write(ws.join("score_master.wav"), b"RIFF").unwrap();
        std::fs::write(ws.join("final_v1.mp4"), b"ftyp").unwrap();
        std::fs::write(proj.join("cut_v1.json"), r#"{"version":1}"#).unwrap();

        let token = issue_approval_token("abc123", "user:42", 1.25);
        assert!(verify_approval_token(&token, "abc123", 0.50).is_ok());
        save_approval_record(&proj, &token).unwrap();
        assert!(load_approval_record(&proj, "abc123").unwrap().is_some());

        record_spend_and_check_budget(
            &proj,
            &LedgerEntry {
                timestamp_ms: 100,
                owner_id: "42".into(),
                quote_hash: "abc123".into(),
                kind: MediaSpendKind::Image,
                creator_id: "openai".into(),
                model_id: "gpt-image-2".into(),
                units: 2.0,
                cost_usd: 0.14,
                provider_request_id: None,
            },
            Some(1.25),
        )
        .unwrap();

        summarize_taste_ratings(
            &[CandidateRating {
                candidate_id: "p1".into(),
                shot_id: None,
                modality: Some("image".into()),
                moving: Some(true),
                score: Some(5),
                verdict: Some("like".into()),
                tags: vec!["clean".into()],
                comment: None,
            }],
            Some(&proj.join("taste_summary.json")),
        )
        .unwrap();

        let snap = build_workspace_snapshot("conv-1", &ws, &proj);
        assert_eq!(snap["conv_id"], "conv-1");
        assert_eq!(snap["spend"]["total_usd"], 0.14);
        assert_eq!(snap["spend"]["approved_quotes"][0]["quote_hash"], "abc123");
        assert_eq!(snap["cut_versions"], json!([1]));
        assert_eq!(snap["latest_video"], "final_v1.mp4");
        assert_eq!(snap["latest_audio"], "score_master.wav");
        assert_eq!(snap["lock_sheet"], "lock_sheet.jpg");
        assert_eq!(snap["taste"]["liked"], 1);
        let stages = snap["stages"].as_array().unwrap();
        assert_eq!(stages.len(), 6);
        assert!(stages.iter().all(|s| s["status"] == "done"));
    }
}
