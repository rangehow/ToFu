//! Native Rust handlers for API v4 paper folders, paper library, and paper
//! margin notes CRUD routes (mirrors `routes/api_v1/paper_folders.py`,
//! `routes/paper_pkg/_library.py`, and `routes/paper_pkg/_deepen_notes.py`):
//! - `GET` / `HEAD` `/api/v4/paper-folders`
//! - `POST` `/api/v4/paper-folders`
//! - `PUT` `/api/v4/paper-folders/{folder_id}`
//! - `DELETE` `/api/v4/paper-folders/{folder_id}`
//! - `POST` `/api/v4/paper-folders/reorder`
//! - `GET` / `HEAD` `/api/v4/paper/library`
//! - `GET` / `HEAD` `/api/v4/paper/library/summaries`
//! - `GET` / `HEAD` `/api/v4/paper/library/{paper_id}`
//! - `PUT` `/api/v4/paper/library/{paper_id}`
//! - `DELETE` `/api/v4/paper/library/{paper_id}`
//! - `GET` / `HEAD` `/api/v4/paper/notes`
//! - `POST` `/api/v4/paper/notes`
//! - `PATCH` `/api/v4/paper/notes/{note_id}`
//! - `DELETE` `/api/v4/paper/notes/{note_id}`
//! - `GET` / `HEAD` `/api/v4/paper/review/venues`
//! - `GET` / `HEAD` `/api/v4/paper/podcast/script`
//! - `GET` / `HEAD` `/api/v4/paper/podcast/audio/{paper_hash}/{mode}/{lang}/{voice}` (RAW conditional/Range)
//! - `POST` `/api/v4/paper/translate/cache`
//! - `POST` `/api/v4/paper/report/cache` (fast-path cache miss; falls through on hit for image/sibling projection)
//! - `POST` `/api/v4/paper/library/prune-broken` (fast-path when no `< 2048` B stub exists on disk)
//!
//! Dynamic fallthrough to Python:
//! - Any library row whose PDF exists on disk with size `< 2048` bytes falls
//!   through cleanly to Python so `validate_pdf_bytes` distinguishes valid tiny
//!   PDFs from truncated upload stubs.

use crate::auth::AuthContext;
use crate::routes::{
    now_millis, now_seconds, optional_list_str, optional_str, parse_json_body,
    percent_decode_segment, percent_encode_component, query_param, random_hex, require_owner_id,
    serve_conditional_file, sha256_hex, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_internal_error, v4_json_response, v4_not_found,
    v4_storage_problem, v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const LIB_TITLE_CAP: usize = 500;
const LIB_PARSED_TEXT_CAP: usize = 200_000;
const LIB_QA_HISTORY_CAP: usize = 50;
const LIB_IMAGES_CAP: usize = 60;
const GHOST_PDF_MAX_STUB_BYTES: u64 = 2048;

enum PaperRoute {
    FoldersListOrCreate,
    FoldersReorder,
    FolderById(String),
    LibraryList,
    LibrarySummaries,
    LibraryPruneBroken,
    LibraryEntry(String),
    NotesListOrCreate,
    NoteById(String),
    ReviewVenues,
    PodcastScript,
    PodcastAudio {
        paper_hash: String,
        mode: String,
        lang: String,
        voice: String,
    },
    TranslateCache,
    ReportCache,
}

fn match_route(path: &str) -> Option<PaperRoute> {
    if path == "/api/v4/paper-folders" {
        return Some(PaperRoute::FoldersListOrCreate);
    }
    if path == "/api/v4/paper-folders/reorder" {
        return Some(PaperRoute::FoldersReorder);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/paper-folders/") {
        if !rest.is_empty() && !rest.contains('/') {
            return Some(PaperRoute::FolderById(percent_decode_segment(rest)?));
        }
        return None;
    }
    if path == "/api/v4/paper/library" {
        return Some(PaperRoute::LibraryList);
    }
    if path == "/api/v4/paper/library/summaries" {
        return Some(PaperRoute::LibrarySummaries);
    }
    if path == "/api/v4/paper/library/prune-broken" {
        return Some(PaperRoute::LibraryPruneBroken);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/paper/library/") {
        if !rest.is_empty() && !rest.contains('/') {
            return Some(PaperRoute::LibraryEntry(percent_decode_segment(rest)?));
        }
        return None;
    }
    if path == "/api/v4/paper/notes" {
        return Some(PaperRoute::NotesListOrCreate);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/paper/notes/") {
        if !rest.is_empty() && !rest.contains('/') {
            return Some(PaperRoute::NoteById(percent_decode_segment(rest)?));
        }
        return None;
    }
    if path == "/api/v4/paper/review/venues" {
        return Some(PaperRoute::ReviewVenues);
    }
    if path == "/api/v4/paper/podcast/script" {
        return Some(PaperRoute::PodcastScript);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/paper/podcast/audio/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if let [raw_hash, raw_mode, raw_lang, raw_voice] = parts.as_slice() {
            return Some(PaperRoute::PodcastAudio {
                paper_hash: percent_decode_segment(raw_hash)?,
                mode: percent_decode_segment(raw_mode)?,
                lang: percent_decode_segment(raw_lang)?,
                voice: percent_decode_segment(raw_voice)?,
            });
        }
        return None;
    }
    if path == "/api/v4/paper/translate/cache" {
        return Some(PaperRoute::TranslateCache);
    }
    if path == "/api/v4/paper/report/cache" {
        return Some(PaperRoute::ReportCache);
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(
            PaperRoute::FoldersListOrCreate
            | PaperRoute::FoldersReorder
            | PaperRoute::LibraryPruneBroken
            | PaperRoute::TranslateCache
            | PaperRoute::ReportCache,
        ) => method == Method::POST,
        Some(PaperRoute::FolderById(_)) => matches!(method, &Method::PUT | &Method::DELETE),
        Some(PaperRoute::LibraryEntry(_)) => matches!(method, &Method::PUT | &Method::DELETE),
        Some(PaperRoute::NotesListOrCreate) => method == Method::POST,
        Some(PaperRoute::NoteById(_)) => matches!(method, &Method::PATCH | &Method::DELETE),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match match_route(path)? {
        PaperRoute::FoldersListOrCreate => match *method {
            Method::GET | Method::HEAD => Some(handle_list_paper_folders(
                routes, method, path, headers, principal, request_id,
            )),
            Method::POST => Some(handle_create_paper_folder(
                routes, method, path, headers, body, principal, request_id,
            )),
            _ => None,
        },
        PaperRoute::FoldersReorder => {
            if method != Method::POST {
                return None;
            }
            Some(handle_reorder_paper_folders(
                routes, method, path, headers, body, principal, request_id,
            ))
        }
        PaperRoute::FolderById(folder_id) => match *method {
            Method::PUT => Some(handle_update_paper_folder(
                routes, &folder_id, method, path, headers, body, principal, request_id,
            )),
            Method::DELETE => Some(handle_delete_paper_folder(
                routes, &folder_id, method, path, principal, request_id,
            )),
            _ => None,
        },
        PaperRoute::LibraryList => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_library_list(routes, false, method, path, headers, principal, request_id).await
        }
        PaperRoute::LibrarySummaries => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_library_list(routes, true, method, path, headers, principal, request_id).await
        }
        PaperRoute::LibraryPruneBroken => {
            if *method != Method::POST {
                return None;
            }
            handle_library_prune_broken(routes, method, path, principal, request_id).await
        }
        PaperRoute::LibraryEntry(paper_id) => match *method {
            Method::GET | Method::HEAD => {
                handle_library_get(
                    routes, &paper_id, method, path, headers, principal, request_id,
                )
                .await
            }
            Method::PUT => Some(
                handle_library_put(
                    routes, &paper_id, method, path, headers, body, principal, request_id,
                )
                .await,
            ),
            Method::DELETE => Some(
                handle_library_delete(routes, &paper_id, method, path, principal, request_id).await,
            ),
            _ => None,
        },
        PaperRoute::NotesListOrCreate => match *method {
            Method::GET | Method::HEAD => Some(
                handle_notes_list(routes, method, path, query, headers, principal, request_id)
                    .await,
            ),
            Method::POST => Some(
                handle_note_create(routes, method, path, headers, body, principal, request_id)
                    .await,
            ),
            _ => None,
        },
        PaperRoute::NoteById(note_id) => match *method {
            Method::PATCH => Some(
                handle_note_update(
                    routes, &note_id, method, path, headers, body, principal, request_id,
                )
                .await,
            ),
            Method::DELETE => Some(
                handle_note_delete(routes, &note_id, method, path, principal, request_id).await,
            ),
            _ => None,
        },
        PaperRoute::ReviewVenues => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(handle_review_venues(
                method, path, headers, principal, request_id,
            ))
        }
        PaperRoute::PodcastScript => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_podcast_script(routes, method, path, query, headers, principal, request_id).await
        }
        PaperRoute::PodcastAudio {
            paper_hash,
            mode,
            lang,
            voice,
        } => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_podcast_audio(
                    routes,
                    &paper_hash,
                    &mode,
                    &lang,
                    &voice,
                    method,
                    path,
                    headers,
                    principal,
                    request_id,
                )
                .await,
            )
        }
        PaperRoute::TranslateCache => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_translate_cache(routes, method, path, headers, body, principal, request_id)
                    .await,
            )
        }
        PaperRoute::ReportCache => {
            if *method != Method::POST {
                return None;
            }
            handle_report_cache(routes, method, path, headers, body, principal, request_id).await
        }
    }
}

// ── Paper Folders (JSON file in <config_dir>/paper_folders.json) ──────

fn paper_folders_path(routes: &NativeRoutes) -> PathBuf {
    routes.config_dir().join("paper_folders.json")
}

fn read_paper_folders(routes: &NativeRoutes) -> Vec<Value> {
    let path = paper_folders_path(routes);
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Array(items)) => items,
            _ => Vec::new(),
        },
        Err(_) => Vec::new(),
    }
}

fn handle_list_paper_folders(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let items = read_paper_folders(routes);
    v4_conditional_read_response(method, headers, &json!({"items": items}), request_id)
}

#[allow(clippy::too_many_arguments)]
fn handle_create_paper_folder(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["color", "name"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let name = match optional_str(&parsed, "name", "", Some(80)) {
        Ok(s) => s.trim().to_owned(),
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    if name.is_empty() {
        return v4_bad_request(method, "Folder name is required", path, request_id);
    }
    let color = match optional_str(&parsed, "color", "", Some(32)) {
        Ok(s) => s,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let now = now_millis();
    let suffix = random_hex(2).unwrap_or_else(|_| "0000".to_owned());
    let new_id = format!("pf_{now:x}{suffix}");
    let store_path = paper_folders_path(routes);

    let outcome = update_json_file_atomic::<_, Value, ()>(
        &store_path,
        Value::Array(Vec::new()),
        false,
        |current| {
            let mut folders = match current {
                Value::Array(arr) => arr,
                _ => Vec::new(),
            };
            let created = json!({
                "id": new_id,
                "name": name,
                "color": color,
                "collapsed": false,
                "order": folders.len(),
                "createdAt": now,
            });
            folders.push(created.clone());
            Ok((Some(Value::Array(folders)), created))
        },
    );
    match outcome {
        Ok(created) => v4_json_response(method, StatusCode::CREATED, &created, request_id),
        Err(JsonFileError::Io(e) | JsonFileError::Corrupt(e)) => {
            v4_internal_error(method, &e, path, request_id)
        }
        Err(JsonFileError::Mutator(())) => {
            v4_internal_error(method, "folder create failed", path, request_id)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_update_paper_folder(
    routes: &NativeRoutes,
    folder_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["collapsed", "color", "name", "order"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let name_opt = if parsed.contains_key("name") {
        match optional_str(&parsed, "name", "", Some(80)) {
            Ok(s) => Some(s.trim().to_owned()),
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        }
    } else {
        None
    };
    let color_opt = if parsed.contains_key("color") {
        match optional_str(&parsed, "color", "", Some(32)) {
            Ok(s) => Some(s),
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        }
    } else {
        None
    };
    let collapsed_opt = parsed.get("collapsed").map(|v| match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Number(n) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    });
    let order_opt = parsed.get("order").and_then(|v| match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    });

    let store_path = paper_folders_path(routes);
    let outcome = update_json_file_atomic::<_, Option<Value>, ()>(
        &store_path,
        Value::Array(Vec::new()),
        false,
        |current| {
            let mut folders = match current {
                Value::Array(arr) => arr,
                _ => Vec::new(),
            };
            let mut found = None;
            for item in &mut folders {
                let Some(obj) = item.as_object_mut() else {
                    continue;
                };
                if obj.get("id").and_then(Value::as_str) != Some(folder_id) {
                    continue;
                }
                if let Some(ref new_name) = name_opt {
                    if !new_name.is_empty() {
                        obj.insert("name".to_owned(), Value::String(new_name.clone()));
                    }
                }
                if let Some(ref color) = color_opt {
                    obj.insert("color".to_owned(), Value::String(color.clone()));
                }
                if let Some(collapsed) = collapsed_opt {
                    obj.insert("collapsed".to_owned(), Value::Bool(collapsed));
                }
                if let Some(order) = order_opt {
                    obj.insert("order".to_owned(), Value::from(order));
                }
                found = Some(Value::Object(obj.clone()));
                break;
            }
            Ok((Some(Value::Array(folders)), found))
        },
    );
    match outcome {
        Ok(Some(updated)) => v4_json_response(method, StatusCode::OK, &updated, request_id),
        Ok(None) => v4_not_found(method, "Folder not found", path, request_id),
        Err(JsonFileError::Io(e) | JsonFileError::Corrupt(e)) => {
            v4_internal_error(method, &e, path, request_id)
        }
        Err(JsonFileError::Mutator(())) => {
            v4_internal_error(method, "folder update failed", path, request_id)
        }
    }
}

fn handle_delete_paper_folder(
    routes: &NativeRoutes,
    folder_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let store_path = paper_folders_path(routes);
    let outcome = update_json_file_atomic::<_, bool, ()>(
        &store_path,
        Value::Array(Vec::new()),
        false,
        |current| {
            let folders = match current {
                Value::Array(arr) => arr,
                _ => Vec::new(),
            };
            let orig_len = folders.len();
            let kept: Vec<Value> = folders
                .into_iter()
                .filter(|f| f.get("id").and_then(Value::as_str) != Some(folder_id))
                .collect();
            let deleted = kept.len() != orig_len;
            Ok((Some(Value::Array(kept)), deleted))
        },
    );
    match outcome {
        Ok(true) => v4_json_response(method, StatusCode::OK, &json!({}), request_id),
        Ok(false) => v4_not_found(method, "Folder not found", path, request_id),
        Err(JsonFileError::Io(e) | JsonFileError::Corrupt(e)) => {
            v4_internal_error(method, &e, path, request_id)
        }
        Err(JsonFileError::Mutator(())) => {
            v4_internal_error(method, "folder delete failed", path, request_id)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_reorder_paper_folders(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["order"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let order = match optional_list_str(&parsed, "order") {
        Ok(list) => list,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let idx_map: HashMap<String, usize> = order
        .into_iter()
        .enumerate()
        .map(|(i, id)| (id, i))
        .collect();
    let store_path = paper_folders_path(routes);
    let outcome = update_json_file_atomic::<_, (), ()>(
        &store_path,
        Value::Array(Vec::new()),
        false,
        |current| {
            let mut folders = match current {
                Value::Array(arr) => arr,
                _ => Vec::new(),
            };
            for item in &mut folders {
                if let Some(obj) = item.as_object_mut() {
                    if let Some(fid) = obj.get("id").and_then(Value::as_str) {
                        if let Some(&pos) = idx_map.get(fid) {
                            obj.insert("order".to_owned(), Value::from(pos));
                        }
                    }
                }
            }
            Ok((Some(Value::Array(folders)), ()))
        },
    );
    match outcome {
        Ok(()) => v4_json_response(method, StatusCode::OK, &json!({}), request_id),
        Err(JsonFileError::Io(e) | JsonFileError::Corrupt(e)) => {
            v4_internal_error(method, &e, path, request_id)
        }
        Err(JsonFileError::Mutator(())) => {
            v4_internal_error(method, "folder reorder failed", path, request_id)
        }
    }
}

// ── Paper Library (storage-backed over paper.library.*) ───────────────

fn paper_dir(routes: &NativeRoutes) -> PathBuf {
    let data = routes.data_dir();
    data.parent()
        .unwrap_or_else(|| Path::new("."))
        .join("uploads")
        .join("papers")
}

fn is_valid_paper_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= 128
        && id
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

fn basename_str(raw: &str) -> String {
    Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned()
}

/// Evaluate ghost status of one projected paper row. Returns `None` if a small
/// `< 2048`-byte PDF exists on disk and needs Python `validate_pdf_bytes`.
fn check_ghost_row(paper_root: &Path, paper: &Map<String, Value>) -> Option<bool> {
    let fn_raw = paper
        .get("pdfFilename")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if fn_raw.is_empty() {
        let arxiv = paper
            .get("arxivId")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        return Some(arxiv.is_empty());
    }
    let filename = basename_str(fn_raw);
    if filename.is_empty() {
        return Some(true);
    }
    let full_path = paper_root.join(&filename);
    match std::fs::metadata(&full_path) {
        Ok(meta) => {
            if meta.len() < GHOST_PDF_MAX_STUB_BYTES {
                None // Fall through to Python `validate_pdf_bytes`
            } else {
                Some(false)
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(true),
        Err(_) => Some(false), // Transient stat error: never hide real paper
    }
}

fn project_library_row(row: &Map<String, Value>, summary: bool) -> Map<String, Value> {
    let str_or_empty = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let int_or_zero = |k: &str| row.get(k).and_then(Value::as_i64).unwrap_or(0);
    let mut out = Map::new();
    out.insert("id".to_owned(), Value::String(str_or_empty("id")));
    out.insert("title".to_owned(), Value::String(str_or_empty("title")));
    out.insert("pdfUrl".to_owned(), Value::String(str_or_empty("pdfUrl")));
    out.insert(
        "pdfFilename".to_owned(),
        Value::String(str_or_empty("pdfFilename")),
    );
    out.insert("arxivId".to_owned(), Value::String(str_or_empty("arxivId")));
    out.insert(
        "paperHash".to_owned(),
        Value::String(str_or_empty("paperHash")),
    );
    if !summary {
        out.insert(
            "parsedText".to_owned(),
            Value::String(str_or_empty("parsedText")),
        );
        out.insert(
            "parserVersion".to_owned(),
            Value::String(str_or_empty("parserVersion")),
        );
        out.insert(
            "qaHistory".to_owned(),
            Value::Array(
                row.get("qaHistory")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
        out.insert(
            "images".to_owned(),
            Value::Array(
                row.get("images")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
        out.insert(
            "babelCache".to_owned(),
            Value::Object(
                row.get("babelCache")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
    }
    out.insert(
        "pageCount".to_owned(),
        Value::from(int_or_zero("pageCount")),
    );
    out.insert(
        "folderId".to_owned(),
        Value::String(str_or_empty("folderId")),
    );
    out.insert(
        "createdAt".to_owned(),
        Value::from(int_or_zero("createdAt")),
    );
    out.insert(
        "updatedAt".to_owned(),
        Value::from(int_or_zero("updatedAt")),
    );
    out.insert(
        "hasReport".to_owned(),
        Value::Bool(
            row.get("hasReport")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
    );
    out
}

#[allow(clippy::too_many_arguments)]
async fn handle_library_list(
    routes: &NativeRoutes,
    summaries: bool,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let op = if summaries {
        "paper.library.summaries"
    } else {
        "paper.library.list"
    };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let rows = match routes.query(op, payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let root = paper_dir(routes);
    let mut papers = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let projected = project_library_row(obj, summaries);
        let is_ghost = check_ghost_row(&root, &projected)?;
        if !is_ghost {
            papers.push(Value::Object(projected));
        }
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"papers": papers}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_library_get(
    routes: &NativeRoutes,
    raw_paper_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let paper_id = raw_paper_id.trim();
    if !is_valid_paper_id(paper_id) {
        return Some(v4_bad_request(method, "invalid id", path, request_id));
    }
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("id".to_owned(), Value::String(paper_id.to_owned()));
    let row = match routes.query("paper.library.reader", payload).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return Some(v4_not_found(method, "not_found", path, request_id)),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let mut projected = project_library_row(&row, false);
    projected.remove("babelCache");
    let root = paper_dir(routes);
    if check_ghost_row(&root, &projected)? {
        return Some(v4_not_found(method, "not_found", path, request_id));
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({"paper": Value::Object(projected)}),
        request_id,
    ))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn value_as_py_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_library_put(
    routes: &NativeRoutes,
    raw_paper_id: &str,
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
    let paper_id = raw_paper_id.trim();
    if !is_valid_paper_id(paper_id) {
        return v4_bad_request(method, "invalid id", path, request_id);
    }
    let data = match parse_json_body(body, headers, false, false, None) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let now = now_millis();

    let mut get_payload = Map::new();
    get_payload.insert("user_id".to_owned(), Value::from(owner_id));
    get_payload.insert("id".to_owned(), Value::String(paper_id.to_owned()));
    let existing = match routes.query("paper.library.get", get_payload).await {
        Ok(Value::Object(obj)) => project_library_row(&obj, false),
        Ok(_) => Map::new(),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };

    let merge_text = |req_key: &str, max: usize, as_basename: bool| -> String {
        let existing_val = existing.get(req_key).and_then(Value::as_str).unwrap_or("");
        let chosen = match data.get(req_key) {
            None | Some(Value::Null) => existing_val.to_owned(),
            Some(Value::String(s)) if s.is_empty() => existing_val.to_owned(),
            Some(v) => value_as_py_text(Some(v)),
        };
        let s = if as_basename {
            basename_str(&chosen)
        } else {
            chosen
        };
        truncate_chars(&s, max)
    };

    let qa_history: Vec<Value> = if data.contains_key("qaHistory") {
        let mut items = data
            .get("qaHistory")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if items.len() > LIB_QA_HISTORY_CAP {
            items = items.split_off(items.len() - LIB_QA_HISTORY_CAP);
        }
        items
    } else {
        existing
            .get("qaHistory")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };

    let images: Vec<Value> = if data.contains_key("images") {
        data.get("images")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(LIB_IMAGES_CAP)
            .collect()
    } else {
        existing
            .get("images")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };

    let babel_cache: Map<String, Value> = if data.contains_key("babelCache") {
        data.get("babelCache")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    } else {
        existing
            .get("babelCache")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };

    let parse_nonneg_int = |val: Option<&Value>, fallback: i64| -> Result<i64, ()> {
        match val {
            None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(fallback),
            Some(Value::Bool(true)) => Ok(1),
            Some(Value::Number(n)) => {
                let v = n
                    .as_i64()
                    .or_else(|| n.as_f64().map(|f| f as i64))
                    .ok_or(())?;
                Ok(if v == 0 { fallback } else { v }.max(0))
            }
            Some(Value::String(s)) => {
                if s.is_empty() {
                    return Ok(fallback);
                }
                let v = s.trim().parse::<i64>().map_err(|_| ())?;
                Ok(if v == 0 { fallback } else { v }.max(0))
            }
            _ => Err(()),
        }
    };

    let page_count = if data.contains_key("pageCount") {
        match parse_nonneg_int(data.get("pageCount"), 0) {
            Ok(v) => v,
            Err(()) => {
                return v4_bad_request(method, "pageCount must be an integer", path, request_id)
            }
        }
    } else {
        existing
            .get("pageCount")
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };

    let existing_created = existing
        .get("createdAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let created_at = if data.contains_key("createdAt") && existing_created == 0 {
        match parse_nonneg_int(data.get("createdAt"), now) {
            Ok(v) => v,
            Err(()) => {
                return v4_bad_request(method, "createdAt must be an integer", path, request_id)
            }
        }
    } else if existing_created > 0 {
        existing_created
    } else {
        now
    };

    let folder_id = if data.contains_key("folderId") {
        truncate_chars(&value_as_py_text(data.get("folderId")), 64)
    } else {
        existing
            .get("folderId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let parser_version = if data.contains_key("parserVersion") {
        truncate_chars(&value_as_py_text(data.get("parserVersion")), 128)
    } else {
        existing
            .get("parserVersion")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };

    let mut put_payload = Map::new();
    put_payload.insert("id".to_owned(), Value::String(paper_id.to_owned()));
    put_payload.insert("user_id".to_owned(), Value::from(owner_id));
    put_payload.insert(
        "title".to_owned(),
        Value::String(merge_text("title", LIB_TITLE_CAP, false)),
    );
    put_payload.insert(
        "pdf_url".to_owned(),
        Value::String(merge_text("pdfUrl", 2000, false)),
    );
    put_payload.insert(
        "pdf_filename".to_owned(),
        Value::String(merge_text("pdfFilename", 500, true)),
    );
    put_payload.insert(
        "arxiv_id".to_owned(),
        Value::String(merge_text("arxivId", 64, false)),
    );
    put_payload.insert(
        "paper_hash".to_owned(),
        Value::String(merge_text("paperHash", 64, false)),
    );
    put_payload.insert(
        "parsed_text".to_owned(),
        Value::String(merge_text("parsedText", LIB_PARSED_TEXT_CAP, false)),
    );
    put_payload.insert("parser_version".to_owned(), Value::String(parser_version));
    put_payload.insert(
        "qa_history".to_owned(),
        Value::String(serde_json::to_string(&qa_history).unwrap_or_else(|_| "[]".to_owned())),
    );
    put_payload.insert(
        "images".to_owned(),
        Value::String(serde_json::to_string(&images).unwrap_or_else(|_| "[]".to_owned())),
    );
    put_payload.insert(
        "babel_cache".to_owned(),
        Value::String(serde_json::to_string(&babel_cache).unwrap_or_else(|_| "{}".to_owned())),
    );
    put_payload.insert("page_count".to_owned(), Value::from(page_count));
    put_payload.insert("folder_id".to_owned(), Value::String(folder_id));
    put_payload.insert("created_at".to_owned(), Value::from(created_at));
    put_payload.insert("updated_at".to_owned(), Value::from(now));

    let suffix = random_hex(16).unwrap_or_else(|_| format!("{now}"));
    let saved = match routes
        .command(
            "paper.library.put",
            put_payload,
            Some(format!("paper-library-put:{owner_id}:{paper_id}:{suffix}")),
        )
        .await
    {
        Ok(Value::Object(obj)) => obj.get("saved").and_then(Value::as_bool) == Some(true),
        Ok(_) => false,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    if !saved {
        return v4_internal_error(
            method,
            "Paper library write was not acknowledged",
            path,
            request_id,
        );
    }
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"id": paper_id, "updatedAt": now}),
        request_id,
    )
}

async fn handle_library_delete(
    routes: &NativeRoutes,
    raw_paper_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let paper_id = raw_paper_id.trim();
    if paper_id.is_empty() {
        return v4_bad_request(method, "invalid id", path, request_id);
    }
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("id".to_owned(), Value::String(paper_id.to_owned()));
    let suffix = random_hex(16).unwrap_or_else(|_| format!("{}", now_millis()));
    let deleted = match routes
        .command(
            "paper.library.delete",
            payload,
            Some(format!(
                "paper-library-delete:{owner_id}:{paper_id}:{suffix}"
            )),
        )
        .await
    {
        Ok(Value::Object(obj)) => obj.get("deleted").and_then(Value::as_bool) == Some(true),
        Ok(_) => false,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    if !deleted {
        return v4_not_found(method, "not_found", path, request_id);
    }
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

// ── Paper Notes CRUD (storage-backed over paper.note.*) ───────────────

async fn handle_notes_list(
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
async fn handle_note_create(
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
async fn handle_note_update(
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

async fn handle_note_delete(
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

fn is_safe_hash_dir(phash: &str) -> bool {
    (8..=64).contains(&phash.len())
        && phash
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn paper_text_hash(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    sha256_hex(trimmed.as_bytes())[..32].to_owned()
}

fn handle_review_venues(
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

async fn handle_podcast_script(
    routes: &NativeRoutes,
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
    let phash = query_param(query, "paper_hash")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let mode = query_param(query, "mode")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "short".to_owned());
    let lang = query_param(query, "lang")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "zh".to_owned());
    let voice = query_param(query, "voice")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if phash.is_empty() || !is_safe_hash_dir(&phash) {
        return Some(v4_bad_request(
            method,
            "paper_hash required",
            path,
            request_id,
        ));
    }
    // When voice is omitted, Python defaults via `tts.default_voice()` (defaults to `"alloy"` if TTS config exists).
    let eff_voice = if voice.is_empty() {
        let tts_cfg = routes.data_dir().join("config").join("tts.json");
        if tts_cfg.exists() {
            return None;
        }
        "alloy".to_owned()
    } else {
        voice
    };

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("paper_hash".to_owned(), Value::String(phash.clone()));
    payload.insert("mode".to_owned(), Value::String(mode.clone()));
    payload.insert("lang".to_owned(), Value::String(lang.clone()));
    payload.insert("voice".to_owned(), Value::String(eff_voice.clone()));

    let raw = match routes.query("paper.podcast.get", payload).await {
        Ok(val) => val,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(row) = raw.as_object() else {
        return Some(v4_not_found(method, "Podcast not found", path, request_id));
    };
    let status = row.get("status").and_then(Value::as_str).unwrap_or("");
    let audio_url = if status == "done" {
        let v_seg = if eff_voice.is_empty() {
            "-".to_owned()
        } else {
            percent_encode_component(&eff_voice)
        };
        format!("/api/v4/paper/podcast/audio/{phash}/{mode}/{lang}/{v_seg}")
    } else {
        String::new()
    };
    let script = row
        .get("script")
        .or_else(|| row.get("script_json"))
        .and_then(|v| match v {
            Value::Object(_) => Some(v.clone()),
            Value::String(s) => serde_json::from_str::<Value>(s).ok(),
            _ => None,
        })
        .unwrap_or_else(|| json!({}));
    let meta = row
        .get("meta")
        .or_else(|| row.get("meta_json"))
        .and_then(|v| match v {
            Value::Object(_) => Some(v.clone()),
            Value::String(s) => serde_json::from_str::<Value>(s).ok(),
            _ => None,
        })
        .unwrap_or_else(|| json!({}));
    let duration_sec = row
        .get("duration_sec")
        .cloned()
        .filter(|v| !v.is_null())
        .unwrap_or_else(|| json!(0));

    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "script": script,
            "meta": meta,
            "scriptOnly": status == "script_only",
            "audioUrl": audio_url,
            "durationSec": duration_sec,
        }),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_podcast_audio(
    routes: &NativeRoutes,
    paper_hash: &str,
    mode: &str,
    lang: &str,
    raw_voice: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !is_safe_hash_dir(paper_hash) {
        return v4_bad_request(method, "invalid paper_hash", path, request_id);
    }
    let voice = if raw_voice == "-" { "" } else { raw_voice };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "paper_hash".to_owned(),
        Value::String(paper_hash.to_owned()),
    );
    payload.insert("mode".to_owned(), Value::String(mode.to_owned()));
    payload.insert("lang".to_owned(), Value::String(lang.to_owned()));
    payload.insert("voice".to_owned(), Value::String(voice.to_owned()));

    let raw = match routes.query("paper.podcast.get", payload).await {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(row) = raw.as_object() else {
        return v4_not_found(method, "Podcast audio not found", path, request_id);
    };
    let fpath = row.get("file_path").and_then(Value::as_str).unwrap_or("");
    if fpath.is_empty() {
        return v4_not_found(method, "Podcast audio not found", path, request_id);
    }
    let root = routes
        .uploads_dir()
        .join("papers")
        .join("podcast")
        .join(owner_id.to_string())
        .join(paper_hash);
    let root_canon = std::fs::canonicalize(&root).unwrap_or(root);
    let file_path = PathBuf::from(fpath);
    let real = match std::fs::canonicalize(&file_path) {
        Ok(p) => p,
        Err(_) => {
            return v4_not_found(method, "Podcast audio file missing", path, request_id);
        }
    };
    if !real.starts_with(&root_canon) || real == root_canon {
        return v4_not_found(method, "Podcast audio not found", path, request_id);
    }
    let mime = match real
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        _ => "application/octet-stream",
    };
    serve_conditional_file(
        method,
        headers,
        &real,
        mime,
        "private, no-cache",
        &[],
        "Podcast audio file missing",
        path,
        request_id,
    )
    .await
}

async fn handle_translate_cache(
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
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["lang", "paper_hash", "paper_text"]),
    ) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let mut phash = parsed
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let lang = parsed
        .get("lang")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if phash.is_empty() {
        let paper_text = parsed
            .get("paper_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if paper_text.is_empty() {
            return v4_bad_request(
                method,
                "paper_hash or paper_text required",
                path,
                request_id,
            );
        }
        phash = paper_text_hash(paper_text);
    }
    if lang.is_empty() {
        return v4_bad_request(method, "lang required", path, request_id);
    }

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("paper_hash".to_owned(), Value::String(phash.clone()));
    payload.insert("lang".to_owned(), Value::String(lang));

    if let Ok(Value::Object(row)) = routes.query("paper.translation.get", payload).await {
        if let Some(text) = row.get("text").and_then(Value::as_str) {
            if !text.is_empty() {
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"text": text, "paper_hash": phash}),
                    request_id,
                );
            }
        }
    }
    v4_json_response(method, StatusCode::OK, &json!({"ok": false}), request_id)
}

async fn handle_report_cache(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["lang", "paper_hash", "paper_text"]),
    ) {
        Ok(map) => map,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let mut phash = parsed
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let lang = parsed
        .get("lang")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("en")
        .to_owned();
    if phash.is_empty() {
        let paper_text = parsed
            .get("paper_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if paper_text.is_empty() {
            return Some(v4_bad_request(
                method,
                "No paper_hash or paper_text",
                path,
                request_id,
            ));
        }
        phash = paper_text_hash(paper_text);
    }

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("paper_hash".to_owned(), Value::String(phash));
    payload.insert("lang".to_owned(), Value::String(lang));

    match routes.query("paper.report.get", payload).await {
        Ok(Value::Object(row))
            if row
                .get("report")
                .and_then(Value::as_str)
                .is_some_and(|r| !r.is_empty()) =>
        {
            // Cache hit: delegate to Python for full image-manifest injection & sibling projection.
            None
        }
        _ => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"ok": false}),
            request_id,
        )),
    }
}

async fn handle_library_prune_broken(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let rows = match routes.query("paper.library.summaries", payload).await {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let paper_dir = routes.uploads_dir().join("papers");
    let has_small_stub = tokio::task::spawn_blocking(move || {
        for row in rows {
            let fn_raw = row
                .get("pdf_filename")
                .or_else(|| row.get("pdfFilename"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if fn_raw.is_empty() {
                continue;
            }
            let Some(base) = Path::new(fn_raw).file_name() else {
                continue;
            };
            let full = paper_dir.join(base);
            if let Ok(meta) = std::fs::metadata(&full) {
                if meta.is_file() && meta.len() < GHOST_PDF_MAX_STUB_BYTES {
                    return true;
                }
            }
        }
        false
    })
    .await
    .unwrap_or(true);

    if has_small_stub {
        // Delegate to Python for `validate_pdf_bytes` inspection & stub pruning.
        return None;
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"pruned": 0, "ids": []}),
        request_id,
    ))
}
