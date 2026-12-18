//! Owner-scoped interactive Deliverable Studio (Cinema / Slides / Documents) HTTP handlers:
//! - `GET` / `HEAD` `/api/v4/motion/cinema/file?conv_id=...&path=...`
//! - `GET` / `HEAD` `/api/v4/motion/cinema/workspace?conv_id=...&project_dir=...`
//! - `GET` / `HEAD` `/api/v4/motion/cinema/slides/manifest?conv_id=...&path=...`
//! - `GET` / `HEAD` `/api/v4/motion/cinema/slides/page-html?conv_id=...&path=...&page=N`
//! - `POST` `/api/v4/motion/cinema/slides/patch`
//! - `POST` `/api/v4/motion/cinema/approve-quote`
//! - `POST` `/api/v4/motion/cinema/taste`
//!
//! Security & enterprise invariants:
//! - Every endpoint requires an authenticated owner (`owner_id`) and verifies
//!   ownership of `conv_id` via `conversation.get` before touching the filesystem.
//! - File serving strictly confines paths inside the owned conversation's
//!   workspace (after canonicalization, rejecting traversal & external symlinks)
//!   and allowlists only safe deliverable extensions: inline media
//!   (`png/jpg/jpeg/webp/gif/mp4/webm/mov/wav/mp3/m4a`) and forced-attachment
//!   deliverable packages (`pptx`, `pdf`). Active web content (`html`, `svg`, `js`)
//!   and secrets/config (`json`, `key`, `env`) are refused fail-closed.
//! - Quote approvals are server-signed with `approved_by = "user:{owner_id}"`
//!   and persisted atomically to `<project_dir>/approvals.json`.

use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use http::{
    header::{
        CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
    },
    HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode,
};
use serde_json::{json, Map, Value};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::{
    read_regular_nofollow_to_string_bounded, write_private_bytes_atomic,
};
use tofu_media_studio::{
    motion::cinema::{
        budget::{
            issue_approval_token, list_approval_records, read_ledger_total_usd,
            save_approval_record,
        },
        cutlist::{summarize_taste_ratings, CandidateRating},
    },
    slides::deck_composer,
};

use crate::routes::{
    non_v4::text_body_response, parse_json_body, query_param, serve_conditional_file,
    v4_bad_request, v4_conditional_read_response, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;

const SLIDES_PREVIEW_CSP: &str = "default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src data:; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox allow-same-origin";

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

/// Resolve the default lazily-provisioned deliverable workspace directory for `conv_id`.
/// Prefers `<data_dir>/deliverables/<safe_conv_id>` and seamlessly falls back to legacy
/// `<data_dir>/cinema_projects/<safe_conv_id>` if a prior conversation already stored
/// artifacts there.
pub(crate) fn default_cinema_workspace(data_dir: &Path, conv_id: &str) -> Option<PathBuf> {
    let slug = safe_cinema_conv_slug(conv_id)?;
    let primary = data_dir.join("deliverables").join(&slug);
    let legacy = data_dir.join("cinema_projects").join(&slug);
    if !primary.is_dir() && legacy.is_dir() {
        Some(legacy)
    } else {
        Some(primary)
    }
}

/// Allowlisted deliverable artifact MIME types.
/// Returns `(mime_type, logical_kind, force_attachment)`.
/// Active browser types (`.html`, `.svg`, `.js`) and metadata/secrets (`.json`, `.key`)
/// are strictly refused.
fn allowed_deliverable_mime(path: &Path) -> Option<(&'static str, &'static str, bool)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some(("image/png", "image", false)),
        "jpg" | "jpeg" => Some(("image/jpeg", "image", false)),
        "webp" => Some(("image/webp", "image", false)),
        "gif" => Some(("image/gif", "image", false)),
        "mp4" => Some(("video/mp4", "video", false)),
        "webm" => Some(("video/webm", "video", false)),
        "mov" => Some(("video/quicktime", "video", false)),
        "wav" => Some(("audio/wav", "audio", false)),
        "mp3" => Some(("audio/mpeg", "audio", false)),
        "m4a" => Some(("audio/mp4", "audio", false)),
        "vtt" => Some(("text/vtt; charset=utf-8", "subtitle", false)),
        "srt" => Some(("text/plain; charset=utf-8", "subtitle", true)),
        "pptx" => Some((
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "slides",
            true,
        )),
        "pdf" => Some(("application/pdf", "document", true)),
        _ => None,
    }
}

fn sanitize_download_filename(path: &Path, fallback: &str) -> String {
    let raw = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(fallback);
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    if cleaned.is_empty() || cleaned.starts_with('.') {
        fallback.to_owned()
    } else {
        cleaned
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
    let Some((mime, kind, force_attachment)) = allowed_deliverable_mime(&target) else {
        return v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "unsupported_media_type",
            "Only image, video, audio, PPTX, and PDF deliverable artifacts may be served",
            path,
            request_id,
        );
    };
    let mut extra_headers: Vec<(HeaderName, HeaderValue)> =
        vec![(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))];
    if force_attachment {
        let fallback = if kind == "slides" {
            "presentation.pptx"
        } else {
            "document.pdf"
        };
        let filename = sanitize_download_filename(&target, fallback);
        if let Ok(val) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
            extra_headers.push((CONTENT_DISPOSITION, val));
        }
    }
    serve_conditional_file(
        method,
        headers,
        &target,
        mime,
        "private, no-cache",
        &extra_headers,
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

fn is_deliverable_image_rel_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    let first_seg = lower.split('/').next().unwrap_or("");
    matches!(
        first_seg,
        ".tofu_cinema"
            | "deliverables"
            | "plates"
            | "renders"
            | "cinema"
            | "slides"
            | "output"
            | "out"
    ) || lower.contains("lock_sheet")
        || lower.contains("lines_sheet")
        || lower.contains("first_frame")
        || lower.contains("contact_sheet")
}

fn scan_workspace_tree(
    root: &Path,
    dir: &Path,
    depth: usize,
    isolated_workspace: bool,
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
            let skip_common = matches!(
                name.as_str(),
                ".git" | "node_modules" | "target" | "__pycache__" | ".venv"
            );
            let skip_repo_assets = !isolated_workspace
                && matches!(
                    name.as_str(),
                    "static"
                        | "dist"
                        | "build"
                        | "public"
                        | "vendor"
                        | ".next"
                        | ".nuxt"
                        | "assets"
                );
            if skip_common || skip_repo_assets {
                continue;
            }
            if name == ".tofu_cinema" {
                flags.has_cinema_meta = true;
            }
            scan_workspace_tree(root, &p, depth + 1, isolated_workspace, media, flags);
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower == "derived_rules.json" || lower.contains("lines_sheet") {
            flags.has_forensics = true;
            flags.has_cinema_meta = true;
        }
        if lower == "lock.json" || lower.contains("lock_sheet") {
            flags.has_lock = true;
            flags.has_cinema_meta = true;
        }
        if lower == "taste_summary.json" && flags.taste_summary_path.is_none() {
            flags.taste_summary_path = Some(p.clone());
            flags.has_cinema_meta = true;
        }
        if lower.starts_with("first_frame") {
            flags.has_motion = true;
            flags.has_cinema_meta = true;
        }
        if let Some(rest) = lower.strip_prefix("cut_v") {
            if let Some(num_str) = rest.strip_suffix(".json") {
                if let Ok(ver) = num_str.parse::<u32>() {
                    flags.cut_versions.push(ver);
                    flags.has_cinema_meta = true;
                }
            }
        }
        if let Some((_mime, kind, _force_attachment)) = allowed_deliverable_mime(&p) {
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
                flags.has_cinema_meta = true;
                if lower.contains("cut")
                    || lower.contains("final")
                    || lower.contains("compare")
                    || lower.contains("render")
                {
                    flags.has_final_video = true;
                }
            } else if kind == "audio" {
                flags.has_score = true;
                flags.has_cinema_meta = true;
            } else if kind == "image" {
                if !isolated_workspace && !is_deliverable_image_rel_path(&rel_path) {
                    continue;
                }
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
    has_cinema_meta: bool,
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

fn is_isolated_deliverable_workspace(workspace: &Path) -> bool {
    workspace
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| matches!(n, "deliverables" | "cinema_projects"))
}

/// Pure filesystem projection used by `GET /api/v4/motion/cinema/workspace` and unit tests.
pub(crate) fn build_workspace_snapshot(
    conv_id: &str,
    workspace: &Path,
    project_dir: &Path,
) -> Value {
    let mut media = Vec::new();
    let mut flags = WorkspaceScanFlags::default();
    let isolated_workspace = is_isolated_deliverable_workspace(workspace);
    if workspace.is_dir() {
        scan_workspace_tree(
            workspace,
            workspace,
            0,
            isolated_workspace,
            &mut media,
            &mut flags,
        );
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
    let taste_json: Value =
        match read_regular_nofollow_to_string_bounded(&taste_path, MAX_FRAME_BODY_BYTES) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or(Value::Null),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => flags
                .taste_summary_path
                .as_deref()
                .and_then(|fallback| {
                    read_regular_nofollow_to_string_bounded(fallback, MAX_FRAME_BODY_BYTES).ok()
                })
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .unwrap_or(Value::Null),
            Err(_) => Value::Null,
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

    let companion_vtt_for = |rel_video: &str| -> Option<String> {
        let vtt_candidate = Path::new(rel_video).with_extension("vtt");
        let full = workspace.join(&vtt_candidate);
        if full.is_file() {
            Some(vtt_candidate.to_string_lossy().replace('\\', "/"))
        } else {
            None
        }
    };
    let slide_meta_for = |rel_pptx: &str| -> (bool, Option<usize>, Option<String>, Option<Value>) {
        let full = workspace.join(rel_pptx);
        let sidecar = deck_composer::sidecar_path_for_pptx(&full);
        let Ok(raw) = read_regular_nofollow_to_string_bounded(&sidecar, MAX_FRAME_BODY_BYTES)
        else {
            return (false, None, None, None);
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            return (false, None, None, None);
        };
        let deck = parsed.get("deck").unwrap_or(&parsed);
        let slide_count = deck.get("pages").and_then(Value::as_array).map(Vec::len);
        let theme_preset = deck
            .get("theme_preset")
            .or_else(|| deck.get("theme").and_then(|t| t.get("preset")))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let palette = deck.get("theme").and_then(|t| t.get("colors")).cloned();
        (true, slide_count, theme_preset, palette)
    };

    let latest_video_vtt = latest_video.as_deref().and_then(companion_vtt_for);
    let artifacts: Vec<Value> = media
        .iter()
        .map(|m| {
            let mut item = json!({
                "name": m.name,
                "path": m.rel_path,
                "kind": m.kind,
                "size_bytes": m.size_bytes,
                "modified_ms": m.modified_ms,
            });
            if m.kind == "video" {
                if let Some(vtt) = companion_vtt_for(&m.rel_path) {
                    item["subtitle_vtt"] = json!(vtt);
                }
                let narrated = tofu_media_studio::motion::cinema::narrated_deck::narrated_manifest_path_for_video(
                    &workspace.join(&m.rel_path),
                );
                if narrated.is_file() {
                    item["can_redub"] = json!(true);
                }
            } else if m.kind == "slides" {
                let (editable, slide_count, theme_preset, palette) = slide_meta_for(&m.rel_path);
                item["editable"] = json!(editable);
                if let Some(cnt) = slide_count {
                    item["slide_count"] = json!(cnt);
                }
                if let Some(preset) = theme_preset {
                    item["theme_preset"] = json!(preset);
                }
                if let Some(pal) = palette {
                    item["palette"] = pal;
                }
            }
            item
        })
        .collect();
    let slides: Vec<Value> = media
        .iter()
        .filter(|m| m.kind == "slides")
        .map(|m| {
            let (editable, slide_count, theme_preset, palette) = slide_meta_for(&m.rel_path);
            let mut item = json!({
                "name": m.name,
                "path": m.rel_path,
                "size_bytes": m.size_bytes,
                "modified_ms": m.modified_ms,
                "editable": editable,
            });
            if let Some(cnt) = slide_count {
                item["slide_count"] = json!(cnt);
            }
            if let Some(preset) = theme_preset {
                item["theme_preset"] = json!(preset);
            }
            if let Some(pal) = palette {
                item["palette"] = pal;
            }
            item
        })
        .collect();
    let documents: Vec<Value> = media
        .iter()
        .filter(|m| m.kind == "document")
        .map(|m| {
            json!({
                "name": m.name,
                "path": m.rel_path,
                "size_bytes": m.size_bytes,
                "modified_ms": m.modified_ms,
            })
        })
        .collect();
    let audio_tracks: Vec<Value> = media
        .iter()
        .filter(|m| m.kind == "audio")
        .map(|m| {
            json!({
                "name": m.name,
                "path": m.rel_path,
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
    let has_cinema = flags.has_cinema_meta
        || total_usd > 0.0
        || !approvals.is_empty()
        || !taste_json.is_null()
        || !flags.cut_versions.is_empty();
    let has_slides = !slides.is_empty();
    let has_documents = !documents.is_empty();
    let has_deliverables = has_cinema || !media.is_empty();

    json!({
        "conv_id": conv_id,
        "workspace_exists": workspace.is_dir(),
        "project_dir": rel_display(workspace, project_dir),
        "has_deliverables": has_deliverables,
        "has_cinema": has_cinema,
        "has_slides": has_slides,
        "has_documents": has_documents,
        "stages": stages,
        "cut_versions": flags.cut_versions,
        "latest_video": latest_video,
        "latest_video_vtt": latest_video_vtt,
        "latest_audio": latest_audio,
        "lock_sheet": flags.lock_sheet,
        "spend": {
            "total_usd": total_usd,
            "entries": ledger_entries,
            "approved_quotes": approved_quotes,
        },
        "taste": taste_json,
        "slides": slides,
        "audio": audio_tracks,
        "documents": documents,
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
    let snapshot =
        crate::spawn_blocking(move || build_workspace_snapshot(&conv_id, &workspace, &project_dir))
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
    let ratings_path = project_dir.join("taste_ratings.json");
    let ratings_bytes = serde_json::to_vec_pretty(&ratings).unwrap_or_default();
    let _ =
        crate::spawn_blocking(move || write_private_bytes_atomic(&ratings_path, &ratings_bytes))
            .await;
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

fn is_allowed_slide_target(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.ends_with(".pptx") || lower.ends_with(".pptd.json")
}

/// `GET` / `HEAD` `/api/v4/motion/cinema/slides/manifest?conv_id=...&path=...`
/// Returns editable slide pages, element inventories, speaker notes, theme tokens,
/// curated theme presets, and QA status for a workspace-confined PPTX deck.
pub(crate) async fn handle_slides_manifest(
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
    if !target.is_file() || !is_allowed_slide_target(&target) {
        return v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "unsupported_slide_target",
            "Only workspace .pptx or .pptd.json slide decks may be inspected",
            path,
            request_id,
        );
    }
    let rel_deck = rel_display(&workspace, &target);
    let manifest_res =
        crate::spawn_blocking(move || deck_composer::inspect_deck_manifest(&target)).await;
    match manifest_res {
        Ok(Ok(mut manifest)) => {
            if let Some(obj) = manifest.as_object_mut() {
                obj.insert("conv_id".into(), json!(conv_id));
                obj.insert("rel_path".into(), json!(rel_deck));
            }
            v4_conditional_read_response(method, headers, &manifest, request_id)
        }
        Ok(Err(err)) => v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "slide_manifest_failed",
            &err.to_string(),
            path,
            request_id,
        ),
        Err(err) => v4_problem_with_code(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "slide_manifest_join_failed",
            &err.to_string(),
            path,
            request_id,
        ),
    }
}

/// `GET` / `HEAD` `/api/v4/motion/cinema/slides/page-html?conv_id=...&path=...&page=N`
/// Renders a single slide page to pure-Rust HTML+SVG with strict fail-closed CSP headers
/// (identical to `/api/v4/slides/{task_id}/pages/{page}/html`) for live iframe preview.
pub(crate) async fn handle_slides_page_html(
    routes: &NativeRoutes,
    owner_id: i64,
    method: &Method,
    path: &str,
    query: Option<&str>,
    request_id: &str,
) -> Response<BoxBody> {
    let conv_id = query_param(query, "conv_id").unwrap_or_default();
    let req_path = query_param(query, "path").unwrap_or_default();
    if req_path.trim().is_empty() {
        return v4_bad_request(method, "path query parameter is required", path, request_id);
    }
    let page_num = query_param(query, "page")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(1);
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
    if !target.is_file() || !is_allowed_slide_target(&target) {
        return v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "unsupported_slide_target",
            "Only workspace .pptx or .pptd.json slide decks may be previewed",
            path,
            request_id,
        );
    }
    let html_res = crate::spawn_blocking(move || {
        deck_composer::render_deck_page_html_from_disk(&target, page_num)
    })
    .await;

    let html = match html_res {
        Ok(Ok(Some(rendered))) => rendered,
        Ok(Ok(None)) => {
            return v4_not_found(method, "slide_page_not_found", path, request_id);
        }
        Ok(Err(err)) => {
            return v4_problem_with_code(
                method,
                StatusCode::NOT_FOUND,
                "slide_page_not_found",
                &err.to_string(),
                path,
                request_id,
            );
        }
        Err(err) => {
            return v4_problem_with_code(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "slide_preview_failed",
                &err.to_string(),
                path,
                request_id,
            );
        }
    };

    let mut resp = text_body_response(
        method,
        StatusCode::OK,
        "text/html; charset=utf-8",
        "private, no-store",
        html,
    );
    let headers = resp.headers_mut();
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(SLIDES_PREVIEW_CSP),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    resp
}

/// `POST /api/v4/motion/cinema/slides/patch`
/// Applies live browser edits (`ops`, `notes`) and/or zero-LLM theme switches
/// (`theme_preset`, `colors`, `fonts`, `theme`) to a workspace-confined `.pptx` +
/// `.pptd.json` deck, re-exports the native editable PPTX, and returns the updated
/// manifest + `pptx_qa`.
pub(crate) async fn handle_slides_patch(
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
        Some(&[
            "conv_id",
            "path",
            "page",
            "ops",
            "page_ops",
            "notes",
            "history_action",
            "restore_version",
            "theme_preset",
            "colors",
            "fonts",
            "theme",
        ]),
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
    let req_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if req_path.is_empty() {
        return v4_bad_request(method, "path is required", path, request_id);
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
    if !target.is_file() || !is_allowed_slide_target(&target) {
        return v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "unsupported_slide_target",
            "Only workspace .pptx or .pptd.json slide decks may be edited",
            path,
            request_id,
        );
    }

    // Confine any image `src` inside `swap_image`, `set_image`, or `add_element` strictly inside workspace.
    let mut sanitized_ops = parsed.get("ops").cloned();
    if let Some(Value::Array(ref mut arr)) = sanitized_ops {
        for op in arr.iter_mut() {
            let op_name = op.get("op").and_then(Value::as_str).unwrap_or("");
            if matches!(op_name, "swap_image" | "set_image" | "add_element") {
                if let Some(src) = op
                    .get("src")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    match confine_to_workspace(&workspace, src, true) {
                        Ok(resolved) => {
                            op["src"] = json!(resolved.to_string_lossy());
                        }
                        Err(msg) => return v4_bad_request(method, msg, path, request_id),
                    }
                }
                if let Some(src) = op
                    .get("image")
                    .and_then(|im| im.get("src"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    match confine_to_workspace(&workspace, src, true) {
                        Ok(resolved) => {
                            op["image"]["src"] = json!(resolved.to_string_lossy());
                        }
                        Err(msg) => return v4_bad_request(method, msg, path, request_id),
                    }
                }
            }
        }
    }

    let has_history = parsed
        .get("history_action")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || parsed
            .get("restore_version")
            .and_then(Value::as_u64)
            .is_some();
    let has_page_ops = parsed
        .get("page_ops")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let has_patch = has_history
        || has_page_ops
        || sanitized_ops
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || parsed.get("notes").and_then(Value::as_str).is_some();
    let has_restyle = parsed
        .get("theme_preset")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || parsed.get("colors").is_some_and(Value::is_object)
        || parsed.get("fonts").is_some_and(Value::is_object)
        || parsed.get("theme").is_some_and(Value::is_object);
    if !has_patch && !has_restyle {
        return v4_bad_request(
            method,
            "provide ops/page_ops/notes/history_action or theme_preset/colors/fonts/theme to edit the slide deck",
            path,
            request_id,
        );
    }

    let target_str = target.to_string_lossy().into_owned();
    let rel_deck = rel_display(&workspace, &target);
    let page_val = parsed.get("page").cloned();
    let page_ops_val = parsed.get("page_ops").cloned();
    let notes_val = parsed.get("notes").cloned();
    let history_action_val = parsed.get("history_action").cloned();
    let restore_version_val = parsed.get("restore_version").cloned();
    let theme_preset_val = parsed.get("theme_preset").cloned();
    let colors_val = parsed.get("colors").cloned();
    let fonts_val = parsed.get("fonts").cloned();
    let theme_val = parsed.get("theme").cloned();

    let edit_res = crate::spawn_blocking(move || -> Result<Value, String> {
        let mut last_receipt = Value::Null;
        if has_patch {
            let mut req = Map::new();
            req.insert("path".into(), json!(target_str));
            if let Some(p) = page_val {
                req.insert("page".into(), p);
            }
            if let Some(o) = sanitized_ops {
                req.insert("ops".into(), o);
            }
            if let Some(po) = page_ops_val {
                req.insert("page_ops".into(), po);
            }
            if let Some(n) = notes_val {
                req.insert("notes".into(), n);
            }
            if let Some(ha) = history_action_val {
                req.insert("history_action".into(), ha);
            }
            if let Some(rv) = restore_version_val {
                req.insert("restore_version".into(), rv);
            }
            last_receipt = deck_composer::patch_deck_from_payload(&Value::Object(req))
                .map_err(|e| e.to_string())?;
        }
        if has_restyle {
            let mut req = Map::new();
            req.insert("path".into(), json!(target.to_string_lossy()));
            if let Some(tp) = theme_preset_val {
                req.insert("theme_preset".into(), tp);
            }
            if let Some(c) = colors_val {
                req.insert("colors".into(), c);
            }
            if let Some(f) = fonts_val {
                req.insert("fonts".into(), f);
            }
            if let Some(t) = theme_val {
                req.insert("theme".into(), t);
            }
            last_receipt = deck_composer::restyle_deck_from_payload(&Value::Object(req))
                .map_err(|e| e.to_string())?;
        }
        let mut manifest =
            deck_composer::inspect_deck_manifest(&target).map_err(|e| e.to_string())?;
        if let Some(obj) = manifest.as_object_mut() {
            obj.insert("conv_id".into(), json!(conv_id));
            obj.insert("rel_path".into(), json!(rel_deck));
        }
        Ok(json!({
            "ok": true,
            "receipt": last_receipt,
            "manifest": manifest,
        }))
    })
    .await;

    match edit_res {
        Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Ok(Err(msg)) => v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "slide_patch_failed",
            &msg,
            path,
            request_id,
        ),
        Err(err) => v4_problem_with_code(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "slide_patch_join_failed",
            &err.to_string(),
            path,
            request_id,
        ),
    }
}

/// `POST /api/v4/motion/cinema/slides/to-video`
/// Deterministically renders an editable workspace PPTX deck directly into a synchronized
/// narrated MP4 with per-page audio caching, Ken Burns, BGM sidechain ducking, CJK+Latin
/// vector subtitles/lower-thirds, and companion `.vtt`/`.srt`/`.narrated.json`.
pub(crate) async fn handle_slides_to_video(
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
        Some(&[
            "conv_id",
            "path",
            "deck_path",
            "out_mp4",
            "tts_backend",
            "voice",
            "voices",
            "speed",
            "bgm_path",
            "bgm_preset",
            "bgm_gain_db",
            "duck_bgm_db",
            "transition",
            "transition_frames",
            "ken_burns",
            "burn_subtitles",
            "lower_third",
            "fps",
            "width",
            "height",
        ]),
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
    let raw_deck = parsed
        .get("deck_path")
        .or_else(|| parsed.get("path"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if raw_deck.is_empty() {
        return v4_bad_request(method, "path or deck_path is required", path, request_id);
    }
    let workspace =
        match resolve_owned_cinema_workspace(routes, owner_id, &conv_id, method, path, request_id)
            .await
        {
            Ok(w) => w,
            Err(resp) => return *resp,
        };
    let target_deck = match confine_to_workspace(&workspace, &raw_deck, true) {
        Ok(p) => p,
        Err("path escapes workspace boundary") => {
            return v4_problem_with_code(
                method,
                StatusCode::FORBIDDEN,
                "path_outside_workspace",
                "Requested deck path escapes the conversation workspace",
                path,
                request_id,
            );
        }
        Err(_) => return v4_not_found(method, "file_not_found", path, request_id),
    };
    if !target_deck.is_file() || !is_allowed_slide_target(&target_deck) {
        return v4_problem_with_code(
            method,
            StatusCode::FORBIDDEN,
            "unsupported_slide_target",
            "Only workspace .pptx or .pptd.json slide decks may be converted to video",
            path,
            request_id,
        );
    }

    let mut payload = parsed.clone();
    payload.insert("deck_path".into(), json!(target_deck.to_string_lossy()));
    if let Some(raw_out) = parsed
        .get("out_mp4")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        match confine_to_workspace(&workspace, raw_out, false) {
            Ok(p) => {
                payload.insert("out_mp4".into(), json!(p.to_string_lossy()));
            }
            Err(msg) => return v4_bad_request(method, msg, path, request_id),
        }
    }
    if let Some(raw_bgm) = parsed
        .get("bgm_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        match confine_to_workspace(&workspace, raw_bgm, true) {
            Ok(p) => {
                payload.insert("bgm_path".into(), json!(p.to_string_lossy()));
            }
            Err(msg) => return v4_bad_request(method, msg, path, request_id),
        }
    }

    let (ffmpeg_opt, _ffprobe_opt) = super::motion_codec_paths(&routes.data_dir());
    let Some(ffmpeg) = ffmpeg_opt.or_else(|| {
        tofu_media_studio::motion::cinema::resolve_binary(None, "TOFU_FFMPEG_PATH", "ffmpeg")
    }) else {
        return v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "ffmpeg_unavailable",
            "ffmpeg binary is required to render narrated slide video (set TOFU_FFMPEG or install ffmpeg)",
            path,
            request_id,
        );
    };

    let ws_clone = workspace.clone();
    let res = crate::spawn_blocking(move || -> Result<Value, String> {
        let req =
            tofu_media_studio::motion::cinema::narrated_deck::NarratedDeckRequest::from_payload(
                &Value::Object(payload),
                &ws_clone,
            )?;
        let mut receipt = tofu_media_studio::motion::cinema::narrated_deck::render_narrated_deck(
            &req, &ffmpeg, None, None,
        )?;
        // Convert absolute paths to workspace-relative paths for browser File API consumption
        if let Some(obj) = receipt.as_object_mut() {
            for k in [
                "output_path",
                "mp4_path",
                "subtitle_vtt_path",
                "subtitle_srt_path",
                "contact_sheet",
                "sheet_path",
            ] {
                if let Some(abs) = obj.get(k).and_then(Value::as_str).map(PathBuf::from) {
                    obj.insert(k.to_owned(), json!(rel_display(&ws_clone, &abs)));
                }
            }
            obj.insert("conv_id".into(), json!(conv_id));
        }
        Ok(receipt)
    })
    .await;

    match res {
        Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Ok(Err(msg)) => v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "slides_to_video_failed",
            &msg,
            path,
            request_id,
        ),
        Err(err) => v4_problem_with_code(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "slides_to_video_join_failed",
            &err.to_string(),
            path,
            request_id,
        ),
    }
}

/// `GET` / `HEAD` `/api/v4/motion/cinema/video/subtitles?conv_id=...&path=...`
/// Returns structured subtitle cues & narrated-deck segment info for Video Theater.
pub(crate) async fn handle_video_subtitles_get(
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
                "Requested video path escapes the conversation workspace",
                path,
                request_id,
            );
        }
        Err(_) => return v4_not_found(method, "file_not_found", path, request_id),
    };
    let res = crate::spawn_blocking(move || {
        tofu_media_studio::motion::cinema::narrated_deck::inspect_video_subtitles(&target)
    })
    .await;
    match res {
        Ok(Ok(mut data)) => {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("conv_id".into(), json!(conv_id));
                obj.insert("rel_path".into(), json!(req_path));
            }
            v4_conditional_read_response(method, headers, &data, request_id)
        }
        Ok(Err(msg)) => v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "video_subtitles_failed",
            &msg,
            path,
            request_id,
        ),
        Err(err) => v4_problem_with_code(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "video_subtitles_join_failed",
            &err.to_string(),
            path,
            request_id,
        ),
    }
}

/// `POST /api/v4/motion/cinema/video/subtitles`
/// Updates subtitle cues (`.vtt` + `.srt`) from Video Theater and optionally re-dubs edited
/// segments using cached untouched pages (`redub: true`).
pub(crate) async fn handle_video_subtitles_post(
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
        Some(&["conv_id", "path", "cues", "redub"]),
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
    let req_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let Some(cues) = parsed.get("cues").and_then(Value::as_array).cloned() else {
        return v4_bad_request(method, "cues array is required", path, request_id);
    };
    let redub = parsed
        .get("redub")
        .and_then(Value::as_bool)
        .unwrap_or(false);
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
                "Requested video path escapes the conversation workspace",
                path,
                request_id,
            );
        }
        Err(_) => return v4_not_found(method, "file_not_found", path, request_id),
    };
    let (ffmpeg_opt, ffprobe_opt) = super::motion_codec_paths(&routes.data_dir());
    let ffmpeg = ffmpeg_opt.or_else(|| {
        tofu_media_studio::motion::cinema::resolve_binary(None, "TOFU_FFMPEG_PATH", "ffmpeg")
    });
    let ffprobe = ffprobe_opt.or_else(|| {
        tofu_media_studio::motion::cinema::resolve_binary(None, "TOFU_FFPROBE_PATH", "ffprobe")
    });
    let res = crate::spawn_blocking(move || {
        let mut out = tofu_media_studio::motion::cinema::narrated_deck::update_video_subtitles(
            &target,
            &cues,
            redub,
            ffmpeg.as_deref(),
            ffprobe.as_deref(),
            None,
            None,
        )?;
        let refreshed =
            tofu_media_studio::motion::cinema::narrated_deck::inspect_video_subtitles(&target)?;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("subtitles".into(), refreshed);
        }
        Ok::<Value, String>(out)
    })
    .await;

    match res {
        Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
        Ok(Err(msg)) => v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "video_subtitles_update_failed",
            &msg,
            path,
            request_id,
        ),
        Err(err) => v4_problem_with_code(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "video_subtitles_update_join_failed",
            &err.to_string(),
            path,
            request_id,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::sync::Arc;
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
        assert_eq!(
            allowed_deliverable_mime(&resolved),
            Some(("image/png", "image", false))
        );

        // Traversal outside workspace MUST fail closed
        assert!(confine_to_workspace(&ws, "../secret.png", true).is_err());
        assert!(confine_to_workspace(&ws, &secret.to_string_lossy(), true).is_err());
        assert!(confine_to_workspace(&ws, "../escape_dir", false).is_err());

        // Active web files & secrets/metadata MUST be refused fail-closed
        assert_eq!(allowed_deliverable_mime(Path::new("approvals.json")), None);
        assert_eq!(allowed_deliverable_mime(Path::new("evil.html")), None);
        assert_eq!(allowed_deliverable_mime(Path::new("vector.svg")), None);
        assert_eq!(
            allowed_deliverable_mime(Path::new(".secret_encryption.key")),
            None
        );
        // Media is served inline; PPTX and PDF require forced attachment download
        assert_eq!(
            allowed_deliverable_mime(Path::new("final.mp4")),
            Some(("video/mp4", "video", false))
        );
        assert_eq!(
            allowed_deliverable_mime(Path::new("score.wav")),
            Some(("audio/wav", "audio", false))
        );
        assert_eq!(
            allowed_deliverable_mime(Path::new("deck.pptx")),
            Some((
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                "slides",
                true
            ))
        );
        assert_eq!(
            allowed_deliverable_mime(Path::new("report.pdf")),
            Some(("application/pdf", "document", true))
        );
        // WebVTT subtitles are served inline for <video><track>; SRT is attachment download
        assert_eq!(
            allowed_deliverable_mime(Path::new("narration.vtt")),
            Some(("text/vtt; charset=utf-8", "subtitle", false))
        );
        assert_eq!(
            allowed_deliverable_mime(Path::new("narration.srt")),
            Some(("text/plain; charset=utf-8", "subtitle", true))
        );
        assert!(SLIDES_PREVIEW_CSP.contains("script-src 'none'"));
        assert!(SLIDES_PREVIEW_CSP.contains("sandbox allow-same-origin"));
    }

    #[test]
    fn workspace_snapshot_enriches_editable_pptx_sidecar_and_video_vtt_captions() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("deliverables").join("conv-rich");
        std::fs::create_dir_all(ws.join("slides")).unwrap();
        std::fs::create_dir_all(ws.join("renders")).unwrap();

        let pptx_path = ws.join("slides/product.pptx");
        deck_composer::export_deck_with_sidecar(&json!({
            "out_path": pptx_path.to_string_lossy(),
            "title": "Product Deck",
            "theme_preset": "midnight_tech",
            "slides": [
                {"layout": "cover", "title": "Product Deck", "subtitle": "Live Studio"},
                {"layout": "content", "title": "Overview", "bullets": ["Editable", "Fast"]}
            ]
        }))
        .unwrap();
        std::fs::write(ws.join("renders/demo.mp4"), b"ftyp").unwrap();
        std::fs::write(
            ws.join("renders/demo.vtt"),
            b"WEBVTT\n\n1\n00:00:00.000 --> 00:00:02.000\nHi\n",
        )
        .unwrap();

        let snap = build_workspace_snapshot("conv-rich", &ws, &ws.join(".tofu_cinema"));
        assert_eq!(snap["has_slides"], true);
        assert_eq!(snap["slides"][0]["editable"], true);
        assert_eq!(snap["slides"][0]["slide_count"], 2);
        assert_eq!(snap["slides"][0]["theme_preset"], "midnight_tech");
        assert_eq!(snap["latest_video"], "renders/demo.mp4");
        assert_eq!(snap["latest_video_vtt"], "renders/demo.vtt");
        let vid_artifact = snap["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["path"] == "renders/demo.mp4")
            .unwrap();
        assert_eq!(vid_artifact["subtitle_vtt"], "renders/demo.vtt");
    }

    #[test]
    fn default_deliverable_workspace_prefers_deliverables_with_legacy_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        assert_eq!(
            default_cinema_workspace(data, "conv_new").unwrap(),
            data.join("deliverables").join("conv_new")
        );
        let legacy = data.join("cinema_projects").join("conv_old");
        std::fs::create_dir_all(&legacy).unwrap();
        assert_eq!(default_cinema_workspace(data, "conv_old").unwrap(), legacy);
    }

    #[test]
    fn workspace_snapshot_surfaces_slides_and_reports_without_false_positives_on_code_repos() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("my_code_repo");
        std::fs::create_dir_all(repo.join("static")).unwrap();
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        // Repo boilerplate icons / screenshots should NOT trigger Deliverable Studio bar
        std::fs::write(repo.join("static/favicon.png"), b"\x89PNG").unwrap();
        std::fs::write(repo.join("docs/screenshot.png"), b"\x89PNG").unwrap();

        let empty_snap = build_workspace_snapshot("conv-code", &repo, &repo.join(".tofu_cinema"));
        assert_eq!(empty_snap["has_deliverables"], false);
        assert_eq!(empty_snap["has_cinema"], false);
        assert_eq!(empty_snap["has_slides"], false);
        assert_eq!(empty_snap["has_documents"], false);

        // Once a deck or report is produced, Deliverable Studio surfaces cleanly
        std::fs::write(repo.join("launch_deck.pptx"), b"PK\x03\x04").unwrap();
        std::fs::write(repo.join("q4_report.pdf"), b"%PDF-1.7").unwrap();
        let snap = build_workspace_snapshot("conv-code", &repo, &repo.join(".tofu_cinema"));
        assert_eq!(snap["has_deliverables"], true);
        assert_eq!(snap["has_cinema"], false);
        assert_eq!(snap["has_slides"], true);
        assert_eq!(snap["has_documents"], true);
        assert_eq!(snap["slides"][0]["name"], "launch_deck.pptx");
        assert_eq!(snap["documents"][0]["name"], "q4_report.pdf");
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
        assert_eq!(snap["has_deliverables"], true);
        assert_eq!(snap["has_cinema"], true);
        assert_eq!(snap["has_slides"], false);
        assert_eq!(snap["has_documents"], false);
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

    #[cfg(unix)]
    #[test]
    fn cinema_snapshot_rejects_symlinked_fifo_and_oversized_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let proj = ws.join(".tofu_cinema");
        std::fs::create_dir_all(&proj).unwrap();
        let max_bytes = tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

        let taste_target = tmp.path().join("taste-target.json");
        std::fs::write(&taste_target, r#"{"liked":7}"#).unwrap();
        let taste_path = proj.join("taste_summary.json");
        std::os::unix::fs::symlink(&taste_target, &taste_path).unwrap();
        assert!(build_workspace_snapshot("conv-taste-link", &ws, &proj)["taste"].is_null());
        std::fs::remove_file(&taste_path).unwrap();

        let mut oversized_taste = r#"{"liked":7,"pad":""#.to_owned();
        oversized_taste.push_str(&"a".repeat(max_bytes + 1 - oversized_taste.len()));
        oversized_taste.push_str(r#""}"#);
        std::fs::write(&taste_path, oversized_taste).unwrap();
        assert!(build_workspace_snapshot("conv-taste-big", &ws, &proj)["taste"].is_null());
        std::fs::remove_file(&taste_path).unwrap();

        crate::test_fs_helpers::make_fifo(&taste_path);
        let fifo_ws = ws.clone();
        let fifo_proj = proj.clone();
        let snap = crate::test_fs_helpers::run_sync_no_fifo_block(
            &taste_path,
            false,
            "cinema taste FIFO",
            move || build_workspace_snapshot("conv-taste-fifo", &fifo_ws, &fifo_proj),
        );
        assert!(snap["taste"].is_null());
        std::fs::remove_file(&taste_path).unwrap();

        let slides_dir = ws.join("slides");
        std::fs::create_dir_all(&slides_dir).unwrap();
        let pptx = slides_dir.join("deck.pptx");
        std::fs::write(&pptx, b"PK\x03\x04dummy").unwrap();
        let sidecar = deck_composer::sidecar_path_for_pptx(&pptx);
        let sidecar_target = tmp.path().join("real-sidecar.json");
        std::fs::write(
            &sidecar_target,
            r#"{"pages":[{"title":"A"},{"title":"B"}],"theme_preset":"midnight_tech"}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&sidecar_target, &sidecar).unwrap();
        let snap = build_workspace_snapshot("conv-side-link", &ws, &proj);
        assert_eq!(snap["slides"][0]["editable"], false);
        std::fs::remove_file(&sidecar).unwrap();

        let mut oversized_sidecar =
            r#"{"pages":[{"title":"A"}],"theme_preset":"midnight_tech","pad":""#.to_owned();
        oversized_sidecar.push_str(&"a".repeat(max_bytes + 1 - oversized_sidecar.len()));
        oversized_sidecar.push_str(r#""}"#);
        std::fs::write(&sidecar, oversized_sidecar).unwrap();
        let snap = build_workspace_snapshot("conv-side-big", &ws, &proj);
        assert_eq!(snap["slides"][0]["editable"], false);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cinema_taste_write_refuses_symlinked_taste_ratings() {
        struct ConvStore;

        impl ApiStoragePort for ConvStore {
            fn query(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "conversation.get" {
                    Ok(json!({"settings": {}}))
                } else {
                    Ok(Value::Null)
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

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let proj = data.join("deliverables").join("conv1").join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let victim = tmp.path().join("victim.json");
        std::fs::write(&victim, "victim-sentinel").unwrap();
        let ratings_link = proj.join("taste_ratings.json");
        std::os::unix::fs::symlink(&victim, &ratings_link).unwrap();
        let routes = NativeRoutes::with_store(Arc::new(ConvStore)).with_data_dir(data);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        let body = json!({
            "conv_id": "conv1",
            "project_dir": "proj",
            "ratings": [{"candidate_id": "p1", "score": 5}]
        })
        .to_string();
        let resp = handle_taste(
            &routes,
            crate::auth::PERSONAL_USER_ID,
            &Method::POST,
            "/api/v4/motion/cinema/taste",
            &headers,
            body.as_bytes(),
            "taste-link",
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "victim-sentinel");
        assert!(std::fs::symlink_metadata(&ratings_link)
            .unwrap()
            .file_type()
            .is_symlink());
    }
}
