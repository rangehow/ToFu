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
//! - `POST` `/api/v4/paper/report/cache` (owned exact-language report, siblings and local figure evidence)
//! - `POST` `/api/v4/paper/library/prune-broken` (fast-path when no `< 2048` B stub exists on disk)
//! - `POST` `/api/v4/paper/documents/overleaf/remove`
//! - `POST` `/api/v4/paper/documents/research/open`
//! - `POST` `/api/v4/paper/documents/{document_id}/reading`
//! - `POST` `/api/v4/paper/documents/source`
//! - `POST` `/api/v4/paper/documents/select` (local and registered cached Overleaf documents)
//! - `POST` `/api/v4/paper/documents/open` (owned local and retained Overleaf documents)
//! - `POST` `/api/v4/paper/documents/discover` (owned local roots and verified retained Overleaf choices)
//! - `POST` `/api/v4/paper/builds/{document_id}/{build_id}/viewers`
//! - `GET` / `HEAD` `/api/v4/paper/builds/{document_id}/{build_id}/artifacts/{name}` (RAW conditional/Range)
//! - `GET` / `HEAD` `/api/v4/paper/podcast/status` (owned speech model availability)
//! - `GET` / `HEAD` `/api/v4/paper/report/export` (`format=md` native; `html`/`pdf`/illustrated fall through)

use crate::auth::AuthContext;
use crate::routes::conversations::decode_standard_base64;
use crate::routes::research::direction_read_candidates;
use crate::routes::{
    if_none_match_matches, is_strict_int, now_millis, now_seconds, optional_list_str, optional_str,
    parse_json_body, percent_decode_segment, percent_encode_component, query_param, random_hex,
    require_owner_id, serve_conditional_file, sha256_hex, sort_json_value, update_json_file_atomic,
    v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_internal_error,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized,
    JsonFileError, NativeRoutes, RouteStorageError,
};
use crate::{full_body, BoxBody};
use bytes::Bytes;
use http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    ETAG,
};
use http::{HeaderMap, HeaderValue, Method, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const LIB_TITLE_CAP: usize = 500;
const LIB_PARSED_TEXT_CAP: usize = 200_000;
const LIB_QA_HISTORY_CAP: usize = 50;
const LIB_IMAGES_CAP: usize = 60;
const GHOST_PDF_MAX_STUB_BYTES: u64 = 2048;

const PAPER_SOURCE_VIEW_BYTES: usize = 262_144;
const PAPER_RETAINED_CHUNK_BYTES: usize = 262_144;
const PAPER_VIEWER_LEASE_SECONDS: i64 = 240;
const PAPER_OVERLEAF_SOURCES_LIMIT: usize = 16;
const MAX_SAFE_JS_INT: i64 = 9_007_199_254_740_991;

const PAPER_DISCOVERY_SKIP_DIRS: &[&str] = &[
    "node_modules",
    "__pycache__",
    "venv",
    "vendor",
    "vendors",
    "build",
    "dist",
    "out",
    "output",
    "outputs",
    "target",
    "texmf",
];

const PAPER_SOURCE_SUFFIXES: &[&str] = &[
    ".afm", ".bib", ".bst", ".cfg", ".clo", ".cls", ".csv", ".dat", ".def", ".enc", ".eps", ".fd",
    ".jpeg", ".jpg", ".ltx", ".map", ".otf", ".pdf", ".pfb", ".pgf", ".png", ".ps", ".sty", ".tex",
    ".tfm", ".tikz", ".tsv", ".ttf", ".txt", ".vf",
];

const PAPER_TEXT_SUFFIXES: &[&str] = &[
    ".tex", ".ltx", ".bib", ".bst", ".sty", ".cls", ".clo", ".cfg", ".def", ".fd", ".pgf", ".tikz",
    ".csv", ".tsv", ".dat", ".txt", ".enc", ".map", ".afm",
];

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
    PodcastStatus,
    PodcastScript,
    PodcastAudio {
        paper_hash: String,
        mode: String,
        lang: String,
        voice: String,
    },
    PodcastPoll,
    PodcastLookup,
    PodcastAbort(String),
    VideoLookup,
    TranslatePdfStatus,
    TranslatePoll,
    TranslateLookup,
    TranslateAbort,
    TranslateCache,
    ReportPoll,
    ReportLookup,
    ReportAbort(String),
    ReportCache,
    ReportExport,
    QaPoll,
    QaAbort,
    RecommendPoll,
    RecommendAbort,
    DeepenPoll,
    DeepenAbort,
    DocumentOverleafRemove,
    DocumentResearchOpen,
    DocumentReading(String),
    DocumentSource,
    DocumentSelect,
    DocumentOpen,
    DocumentDiscover,
    BuildViewers {
        document_id: String,
        build_id: String,
    },
    BuildLocation {
        document_id: String,
        build_id: String,
    },
    BuildLocationInverse {
        document_id: String,
        build_id: String,
    },
    BuildLayout {
        document_id: String,
        build_id: String,
    },
    BuildArtifact {
        document_id: String,
        build_id: String,
        name: String,
    },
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
    if path == "/api/v4/paper/podcast/status" {
        return Some(PaperRoute::PodcastStatus);
    }
    if path == "/api/v4/paper/podcast/script" {
        return Some(PaperRoute::PodcastScript);
    }
    if path == "/api/v4/paper/podcast/poll" {
        return Some(PaperRoute::PodcastPoll);
    }
    if path == "/api/v4/paper/podcast/lookup" {
        return Some(PaperRoute::PodcastLookup);
    }
    if let Some(raw_id) = path.strip_prefix("/api/v4/paper/podcast/abort/") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            return Some(PaperRoute::PodcastAbort(percent_decode_segment(raw_id)?));
        }
        return None;
    }
    if path == "/api/v4/paper/video/lookup" {
        return Some(PaperRoute::VideoLookup);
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
    if path == "/api/v4/paper/translate/pdf/status" {
        return Some(PaperRoute::TranslatePdfStatus);
    }
    if path == "/api/v4/paper/translate/poll" {
        return Some(PaperRoute::TranslatePoll);
    }
    if path == "/api/v4/paper/translate/lookup" {
        return Some(PaperRoute::TranslateLookup);
    }
    if let Some(raw_id) = path.strip_prefix("/api/v4/paper/translate/abort/") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            let _ = percent_decode_segment(raw_id)?;
            return Some(PaperRoute::TranslateAbort);
        }
        return None;
    }
    if path == "/api/v4/paper/translate/cache" {
        return Some(PaperRoute::TranslateCache);
    }
    if path == "/api/v4/paper/report/poll" {
        return Some(PaperRoute::ReportPoll);
    }
    if path == "/api/v4/paper/report/lookup" {
        return Some(PaperRoute::ReportLookup);
    }
    if let Some(raw_id) = path.strip_prefix("/api/v4/paper/report/abort/") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            return Some(PaperRoute::ReportAbort(percent_decode_segment(raw_id)?));
        }
        return None;
    }
    if path == "/api/v4/paper/report/cache" {
        return Some(PaperRoute::ReportCache);
    }
    if path == "/api/v4/paper/report/export" {
        return Some(PaperRoute::ReportExport);
    }
    if path == "/api/v4/paper/qa/poll" {
        return Some(PaperRoute::QaPoll);
    }
    if let Some(raw_id) = path.strip_prefix("/api/v4/paper/qa/abort/") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            let _ = percent_decode_segment(raw_id)?;
            return Some(PaperRoute::QaAbort);
        }
        return None;
    }
    if path == "/api/v4/paper/recommend/poll" {
        return Some(PaperRoute::RecommendPoll);
    }
    if path == "/api/v4/paper/recommend/abort" {
        return Some(PaperRoute::RecommendAbort);
    }
    if let Some(raw_id) = path.strip_prefix("/api/v4/paper/deepen/poll/") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            let _ = percent_decode_segment(raw_id)?;
            return Some(PaperRoute::DeepenPoll);
        }
        return None;
    }
    if let Some(raw_id) = path.strip_prefix("/api/v4/paper/deepen/abort/") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            let _ = percent_decode_segment(raw_id)?;
            return Some(PaperRoute::DeepenAbort);
        }
        return None;
    }
    if path == "/api/v4/paper/documents/overleaf/remove" {
        return Some(PaperRoute::DocumentOverleafRemove);
    }
    if path == "/api/v4/paper/documents/research/open" {
        return Some(PaperRoute::DocumentResearchOpen);
    }
    if path == "/api/v4/paper/documents/source" {
        return Some(PaperRoute::DocumentSource);
    }
    if path == "/api/v4/paper/documents/select" {
        return Some(PaperRoute::DocumentSelect);
    }
    if path == "/api/v4/paper/documents/open" {
        return Some(PaperRoute::DocumentOpen);
    }
    if path == "/api/v4/paper/documents/discover" {
        return Some(PaperRoute::DocumentDiscover);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/paper/documents/") {
        if let Some(raw_doc) = rest.strip_suffix("/reading") {
            if !raw_doc.is_empty() && !raw_doc.contains('/') {
                return Some(PaperRoute::DocumentReading(percent_decode_segment(
                    raw_doc,
                )?));
            }
        }
        return None;
    }
    if let Some(rest) = path.strip_prefix("/api/v4/paper/builds/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if let [raw_doc, raw_build, "viewers"] = parts.as_slice() {
            if !raw_doc.is_empty() && !raw_build.is_empty() {
                return Some(PaperRoute::BuildViewers {
                    document_id: percent_decode_segment(raw_doc)?,
                    build_id: percent_decode_segment(raw_build)?,
                });
            }
        }
        if let [raw_doc, raw_build, "location"] = parts.as_slice() {
            if !raw_doc.is_empty() && !raw_build.is_empty() {
                return Some(PaperRoute::BuildLocation {
                    document_id: percent_decode_segment(raw_doc)?,
                    build_id: percent_decode_segment(raw_build)?,
                });
            }
        }
        if let [raw_doc, raw_build, "location", "inverse"] = parts.as_slice() {
            if !raw_doc.is_empty() && !raw_build.is_empty() {
                return Some(PaperRoute::BuildLocationInverse {
                    document_id: percent_decode_segment(raw_doc)?,
                    build_id: percent_decode_segment(raw_build)?,
                });
            }
        }
        if let [raw_doc, raw_build, "layout"] = parts.as_slice() {
            if !raw_doc.is_empty() && !raw_build.is_empty() {
                return Some(PaperRoute::BuildLayout {
                    document_id: percent_decode_segment(raw_doc)?,
                    build_id: percent_decode_segment(raw_build)?,
                });
            }
        }
        if let [raw_doc, raw_build, "artifacts", raw_name] = parts.as_slice() {
            if !raw_doc.is_empty() && !raw_build.is_empty() && !raw_name.is_empty() {
                return Some(PaperRoute::BuildArtifact {
                    document_id: percent_decode_segment(raw_doc)?,
                    build_id: percent_decode_segment(raw_build)?,
                    name: percent_decode_segment(raw_name)?,
                });
            }
        }
        return None;
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    match match_route(path) {
        Some(
            PaperRoute::FoldersListOrCreate
            | PaperRoute::FoldersReorder
            | PaperRoute::LibraryPruneBroken
            | PaperRoute::PodcastLookup
            | PaperRoute::PodcastAbort(_)
            | PaperRoute::TranslateLookup
            | PaperRoute::TranslateAbort
            | PaperRoute::TranslateCache
            | PaperRoute::ReportLookup
            | PaperRoute::ReportAbort(_)
            | PaperRoute::ReportCache
            | PaperRoute::QaAbort
            | PaperRoute::RecommendAbort
            | PaperRoute::DeepenAbort
            | PaperRoute::DocumentOverleafRemove
            | PaperRoute::DocumentResearchOpen
            | PaperRoute::DocumentReading(_)
            | PaperRoute::DocumentSource
            | PaperRoute::DocumentSelect
            | PaperRoute::DocumentOpen
            | PaperRoute::DocumentDiscover
            | PaperRoute::BuildViewers { .. }
            | PaperRoute::BuildLocation { .. }
            | PaperRoute::BuildLocationInverse { .. }
            | PaperRoute::BuildLayout { .. },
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
        PaperRoute::PodcastStatus => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_podcast_status(routes, method, path, headers, principal, request_id).await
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
        PaperRoute::PodcastPoll => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_paper_poll_idle(
                routes.has_recent_paper_podcast_start(),
                false,
                "Task not found",
                method,
                path,
                query,
                principal,
                request_id,
            )
        }
        PaperRoute::PodcastLookup => {
            if *method != Method::POST {
                return None;
            }
            handle_podcast_lookup(routes, method, path, headers, body, principal, request_id).await
        }
        PaperRoute::PodcastAbort(task_id) => {
            handle_paper_task_stop(
                crate::routes::paper_pipeline::CancellablePaperKind::Podcast,
                &task_id, method, path, principal, request_id,
            ).await
        }
        PaperRoute::VideoLookup => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_video_lookup(routes, method, path, query, headers, principal, request_id).await
        }
        PaperRoute::TranslatePdfStatus => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_translate_pdf_status(routes, method, path, headers, principal, request_id).await
        }
        PaperRoute::TranslatePoll => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_paper_poll_idle(
                routes.has_recent_paper_translate_start(),
                true,
                "task not found (expired?)",
                method,
                path,
                query,
                principal,
                request_id,
            )
        }
        PaperRoute::TranslateLookup => {
            if *method != Method::POST {
                return None;
            }
            handle_translate_lookup(routes, method, path, headers, body, principal, request_id)
        }
        PaperRoute::TranslateAbort => {
            if *method != Method::POST {
                return None;
            }
            handle_paper_abort_idle(
                routes.has_recent_paper_translate_start(),
                false,
                method,
                path,
                principal,
                request_id,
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
        PaperRoute::ReportPoll => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_paper_poll_idle(
                routes.has_recent_paper_report_start(),
                true,
                "task not found (may have expired)",
                method,
                path,
                query,
                principal,
                request_id,
            )
        }
        PaperRoute::ReportLookup => {
            if *method != Method::POST {
                return None;
            }
            handle_report_lookup(routes, method, path, headers, body, principal, request_id).await
        }
        PaperRoute::ReportAbort(task_id) => {
            handle_paper_task_stop(
                crate::routes::paper_pipeline::CancellablePaperKind::Report,
                &task_id, method, path, principal, request_id,
            ).await
        }
        PaperRoute::ReportCache => {
            if *method != Method::POST {
                return None;
            }
            handle_report_cache(routes, method, path, headers, body, principal, request_id).await
        }
        PaperRoute::ReportExport => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_report_export(routes, method, path, query, principal, request_id).await
        }
        PaperRoute::QaPoll => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_paper_poll_idle(
                routes.has_recent_paper_qa_start(),
                true,
                "task not found (may have expired)",
                method,
                path,
                query,
                principal,
                request_id,
            )
        }
        PaperRoute::QaAbort => {
            if *method != Method::POST {
                return None;
            }
            handle_paper_abort_idle(
                routes.has_recent_paper_qa_start(),
                true,
                method,
                path,
                principal,
                request_id,
            )
        }
        PaperRoute::RecommendPoll => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_paper_poll_idle(
                routes.has_recent_paper_recommend_start(),
                true,
                "task not found (may have expired)",
                method,
                path,
                query,
                principal,
                request_id,
            )
        }
        PaperRoute::RecommendAbort => {
            if *method != Method::POST {
                return None;
            }
            handle_recommend_abort(routes, method, path, headers, body, principal, request_id)
        }
        PaperRoute::DeepenPoll => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if let Some(tid) = query_param(query, "task_id") {
                if let Some(task) =
                    crate::routes::paper_pipeline::get_paper_task(
                        owner_id,
                        &crate::routes::tenant_id_str(principal),
                        tid.trim(),
                    )
                {
                    return Some(v4_json_response(method, StatusCode::OK, &task, request_id));
                }
            }
            Some(v4_not_found(method, "not_found", path, request_id))
        }
        PaperRoute::DeepenAbort => {
            if *method != Method::POST {
                return None;
            }
            handle_paper_abort_idle(
                routes.has_recent_paper_deepen_start(),
                true,
                method,
                path,
                principal,
                request_id,
            )
        }
        PaperRoute::BuildLocation {
            document_id,
            build_id,
        } => {
            if *method != Method::POST {
                return None;
            }
            handle_build_location(
                routes,
                &document_id,
                &build_id,
                method,
                path,
                headers,
                body,
                principal,
                request_id,
            )
            .await
        }
        PaperRoute::BuildLocationInverse {
            document_id,
            build_id,
        } => {
            if *method != Method::POST {
                return None;
            }
            handle_build_location_inverse(
                routes,
                &document_id,
                &build_id,
                method,
                path,
                headers,
                body,
                principal,
                request_id,
            )
            .await
        }
        PaperRoute::BuildLayout {
            document_id,
            build_id,
        } => {
            if *method != Method::POST {
                return None;
            }
            handle_build_layout(
                routes,
                &document_id,
                &build_id,
                method,
                path,
                principal,
                request_id,
            )
            .await
        }
        PaperRoute::DocumentOverleafRemove => {
            if *method != Method::POST {
                return None;
            }
            handle_document_overleaf_remove(
                routes, method, path, headers, body, principal, request_id,
            )
            .await
        }
        PaperRoute::DocumentResearchOpen => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_document_research_open(
                    routes, method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
        PaperRoute::DocumentReading(document_id) => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_document_reading(
                    routes,
                    &document_id,
                    method,
                    path,
                    headers,
                    body,
                    principal,
                    request_id,
                )
                .await,
            )
        }
        PaperRoute::DocumentSource => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_document_source(routes, method, path, headers, body, principal, request_id)
                    .await,
            )
        }
        PaperRoute::DocumentSelect => {
            if *method != Method::POST {
                return None;
            }
            handle_document_select(routes, method, path, headers, body, principal, request_id).await
        }
        PaperRoute::DocumentOpen => {
            if *method != Method::POST {
                return None;
            }
            handle_document_open(routes, method, path, headers, body, principal, request_id).await
        }
        PaperRoute::DocumentDiscover => {
            if *method != Method::POST {
                return None;
            }
            handle_document_discover(routes, method, path, headers, body, principal, request_id)
                .await
        }
        PaperRoute::BuildViewers {
            document_id,
            build_id,
        } => {
            if *method != Method::POST {
                return None;
            }
            handle_build_viewers(
                routes,
                &document_id,
                &build_id,
                method,
                path,
                headers,
                body,
                principal,
                request_id,
            )
            .await
        }
        PaperRoute::BuildArtifact {
            document_id,
            build_id,
            name,
        } => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_build_artifact(
                routes,
                &document_id,
                &build_id,
                &name,
                method,
                path,
                headers,
                principal,
                request_id,
            )
            .await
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

pub(super) fn is_valid_paper_id(id: &str) -> bool {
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

#[derive(PartialEq, Eq)]
enum PaperFileState {
    Present,
    Missing,
    InvalidStub,
    Unavailable,
}

fn paper_file_state(path: &Path) -> PaperFileState {
    let on_error = |err: std::io::Error| {
        if err.kind() == std::io::ErrorKind::NotFound {
            PaperFileState::Missing
        } else {
            PaperFileState::Unavailable
        }
    };
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() => PaperFileState::Missing,
        Ok(meta) if meta.len() >= GHOST_PDF_MAX_STUB_BYTES => PaperFileState::Present,
        Ok(_) => {
            let mut bytes = Vec::new();
            let result = std::fs::File::open(path).and_then(|file| {
                file.take(GHOST_PDF_MAX_STUB_BYTES).read_to_end(&mut bytes)
            });
            match result {
                Ok(_) if bytes.len() == GHOST_PDF_MAX_STUB_BYTES as usize
                    || tofu_paper::tex_diagnostics::has_pdf_cross_reference(&bytes) => PaperFileState::Present,
                Ok(_) => PaperFileState::InvalidStub,
                Err(err) => on_error(err),
            }
        }
        Err(err) => on_error(err),
    }
}

/// Classify one shelf row while keeping short valid PDFs visible.
fn check_ghost_row(paper_root: &Path, paper: &Map<String, Value>) -> bool {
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
        return arxiv.is_empty();
    }
    let filename = basename_str(fn_raw);
    if filename.is_empty() {
        return true;
    }
    matches!(
        paper_file_state(&paper_root.join(filename)),
        PaperFileState::Missing | PaperFileState::InvalidStub
    )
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
        let is_ghost = check_ghost_row(&root, &projected);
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
    if check_ghost_row(&root, &projected) {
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
fn paper_library_receipt(action: &str, owner_id: i64) -> Result<String, String> {
    let suffix = random_hex(16)?;
    Ok(format!("paper-library-{action}:{owner_id}:{suffix}"))
}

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

    let Ok(receipt) = paper_library_receipt("put", owner_id) else {
        return v4_internal_error(method, "Paper library receipt unavailable", path, request_id);
    };
    let saved = match routes
        .command("paper.library.put", put_payload, Some(receipt))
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
    let Ok(receipt) = paper_library_receipt("delete", owner_id) else {
        return v4_internal_error(method, "Paper library receipt unavailable", path, request_id);
    };
    let deleted = match routes
        .command("paper.library.delete", payload, Some(receipt))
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

pub(super) fn is_safe_hash_dir(phash: &str) -> bool {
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
    if !valid_podcast_variant(&mode, &lang) {
        return Some(v4_bad_request(
            method,
            "Unsupported podcast mode or language",
            path,
            request_id,
        ));
    }
    let eff_voice = if voice.is_empty() {
        podcast_default_voice(routes)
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
    if !matches!(
        row.get("status").and_then(Value::as_str),
        Some("done" | "script_only")
    ) {
        return Some(v4_not_found(method, "Podcast not found", path, request_id));
    }
    let data = cached_podcast_view(routes, owner_id, &phash, &mode, &lang, &eff_voice, row);
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

pub(super) fn podcast_default_voice(routes: &NativeRoutes) -> String {
    std::fs::read_to_string(routes.config_dir().join("tts.json"))
        .ok()
        .and_then(|body| serde_json::from_str::<Value>(&body).ok())
        .and_then(|config| {
            config["default_voice"]
                .as_str()
                .map(str::trim)
                .filter(|voice| !voice.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "alloy".to_owned())
}

pub(super) fn valid_podcast_variant(mode: &str, lang: &str) -> bool {
    matches!(mode, "short" | "full") && matches!(lang, "en" | "zh")
}

fn podcast_audio_file(
    routes: &NativeRoutes,
    owner_id: i64,
    paper_hash: &str,
    row: &Map<String, Value>,
) -> Option<PathBuf> {
    if row.get("status").and_then(Value::as_str) != Some("done") {
        return None;
    }
    let root = routes
        .uploads_dir()
        .canonicalize()
        .ok()?
        .join("papers")
        .join("podcast")
        .join(owner_id.to_string())
        .join(paper_hash);
    if root.canonicalize().ok()? != root {
        return None;
    }
    let saved = row.get("file_path")?.as_str()?;
    let file = std::fs::canonicalize(saved).ok()?;
    (file.starts_with(&root) && file.is_file()).then_some(file)
}

pub(super) fn cached_podcast_view(
    routes: &NativeRoutes,
    owner_id: i64,
    paper_hash: &str,
    mode: &str,
    lang: &str,
    voice: &str,
    row: &Map<String, Value>,
) -> Value {
    let audio_url =
        podcast_audio_file(routes, owner_id, paper_hash, row).map_or_else(String::new, |_| {
            let voice = if voice.is_empty() {
                "-".to_owned()
            } else {
                percent_encode_component(voice)
            };
            format!("/api/v4/paper/podcast/audio/{paper_hash}/{mode}/{lang}/{voice}")
        });
    let parse_document = |value: Option<&Value>| match value {
        Some(value @ Value::Object(_)) => value.clone(),
        Some(Value::String(text)) => serde_json::from_str::<Value>(text)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        _ => json!({}),
    };
    json!({
        "script": parse_document(row.get("script_json").or_else(|| row.get("script"))),
        "meta": parse_document(row.get("meta").or_else(|| row.get("meta_json"))),
        "scriptOnly": audio_url.is_empty(),
        "audioUrl": audio_url,
        "durationSec": row.get("duration_sec").and_then(Value::as_f64).unwrap_or(0.0),
    })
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
    if !valid_podcast_variant(mode, lang) {
        return v4_bad_request(method, "Unsupported podcast mode or language", path, request_id);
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
    let Some(real) = podcast_audio_file(routes, owner_id, paper_hash, row) else {
        return v4_not_found(method, "Podcast audio not found", path, request_id);
    };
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

    let cache = reopen_paper_report(routes, owner_id, &phash, &lang, None).await;
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &cache.unwrap_or_else(|| json!({"ok": false})),
        request_id,
    ))
}

async fn reopen_paper_report(
    routes: &NativeRoutes,
    owner_id: i64,
    phash: &str,
    preferred_lang: &str,
    fallback_lang: Option<&str>,
) -> Option<Value> {
    use tofu_paper::{prompts_and_report::report_reopen_sibling_langs, review::parse_report_lang};

    let groups = std::iter::once(preferred_lang)
        .chain(fallback_lang)
        .filter(|lang| !is_review_family(lang))
        .map(|lang| {
            let parsed = parse_report_lang(lang, None);
            let ui_lang = parsed["ui_lang"].as_str().unwrap_or("en");
            (lang.to_owned(), json!(report_reopen_sibling_langs(ui_lang)))
        })
        .collect();
    let request = Map::from_iter([
        ("user_id".into(), json!(owner_id)),
        ("paper_hash".into(), json!(phash)),
        ("preferred_lang".into(), json!(preferred_lang)),
        ("fallback_lang".into(), json!(fallback_lang)),
        ("sibling_langs_by_base".into(), Value::Object(groups)),
    ]);
    let bundle = routes.query("paper.report.reopen", request).await.ok()?;
    let row = &bundle["report"];
    let markdown = row["report"].as_str().filter(|report| !report.is_empty())?;
    let lang = row["lang"].as_str()?;
    if lang != preferred_lang && Some(lang) != fallback_lang {
        return None;
    }
    let review = is_review_family(lang);
    let parsed = parse_report_lang(lang, None);
    let ui_lang = parsed["ui_lang"].as_str().unwrap_or("en");
    let sibling_languages = report_reopen_sibling_langs(ui_lang);

    let images = if review {
        Vec::new()
    } else {
        cached_report_images(routes, phash)
    };
    let projected = tofu_paper::prompts_and_report::inject_images_into_report(
        markdown, &images, ui_lang, !review, !review,
    );
    let mut fallback_title = String::new();
    if is_safe_hash_dir(phash)
        && tofu_paper::prompts_and_report::extract_title_from_report(&projected).is_empty()
    {
        let request = Map::from_iter([
            ("user_id".into(), json!(owner_id)),
            ("paper_hash".into(), json!(phash)),
            ("max_text_chars".into(), json!(0)),
        ]);
        if let Ok(row) = routes.query("paper.library.identity", request).await {
            let title = row["title"].as_str().unwrap_or("").trim();
            let arxiv = row["arxiv_id"]
                .as_str()
                .or_else(|| row["arxivId"].as_str())
                .unwrap_or("")
                .trim();
            fallback_title = if !title.is_empty() {
                title.to_owned()
            } else if !arxiv.is_empty() {
                format!("arXiv:{arxiv}")
            } else {
                String::new()
            };
        }
    }

    let mut report = tofu_paper::prompts_and_report::ensure_title_heading_with_fallback(
        &projected,
        &fallback_title,
    );
    let mut meta = row["meta"]
        .as_object()
        .cloned()
        .map_or(Value::Null, Value::Object);
    let mut response = Map::new();
    if let Some(siblings) = bundle["siblings"].as_array().filter(|_| !review) {
        let find = |lang: &str| siblings.iter().find(|row| row["lang"] == lang);
        let [insight_lang, termfill_lang, checkpoints_lang] = &sibling_languages;
        if let Some(insight) = find(insight_lang) {
            let section = insight["report"].as_str().unwrap_or("");
            if !section.is_empty() && insight["meta"]["items"].is_object() {
                response.insert(
                    "insight".into(),
                    json!({
                        "items": insight["meta"]["items"],
                        "baseline": insight["meta"]["baseline"],
                        "usage": insight["meta"]["usage"],
                        "markdown": section,
                        "lang": ui_lang,
                    }),
                );
            } else {
                append_cached_report_section(&mut report, section);
            }
        }
        if let Some(section) = find(termfill_lang)
            .and_then(|termfill| termfill["report"].as_str())
            .filter(|section| !section.trim().is_empty())
        {
            append_cached_report_section(&mut report, section);
            if let Some(audit) = meta.get_mut("terminologyAudit") {
                *audit = Value::Null;
            }
        }
        if let Some(checkpoints) = find(checkpoints_lang)
            .map(|row| &row["meta"]["items"])
            .filter(|items| items.is_array())
        {
            response.insert(
                "checkpoints".into(),
                json!({"items":checkpoints,"lang":ui_lang}),
            );
        }
    }

    response.extend([
        ("cached".into(), json!(true)),
        ("report".into(), json!(report)),
        ("paper_hash".into(), json!(phash)),
        ("lang".into(), json!(lang)),
        ("meta".into(), meta),
    ]);
    Some(Value::Object(response))
}

fn append_cached_report_section(report: &mut String, section: &str) {
    let section = section.trim();
    if let Some(heading) = section.lines().next() {
        if !report.contains(heading.trim()) {
            report.truncate(report.trim_end().len());
            report.push_str("\n\n");
            report.push_str(section);
            report.push('\n');
        }
    }
}

pub(super) fn cached_report_images(routes: &NativeRoutes, phash: &str) -> Vec<Value> {
    let Some((directory, images)) = cached_report_image_manifest(routes, phash) else {
        return Vec::new();
    };
    let prefix = format!("/api/paper/images/{phash}/");
    images
        .into_iter()
        .filter(|image| {
            image["url"]
                .as_str()
                .and_then(|url| url.strip_prefix(&prefix))
                .and_then(|name| cached_report_image(&directory, name))
                .is_some()
        })
        .collect()
}

pub(crate) fn legacy_cached_report_image(
    routes: &NativeRoutes,
    phash: &str,
    name: &str,
) -> Option<PathBuf> {
    let (directory, images) = cached_report_image_manifest(routes, phash)?;
    let expected = format!("/api/paper/images/{phash}/{name}");
    images
        .iter()
        .any(|image| image["url"] == expected)
        .then_some(())?;
    cached_report_image(&directory, name)
}

fn cached_report_image_manifest(
    routes: &NativeRoutes,
    phash: &str,
) -> Option<(PathBuf, Vec<Value>)> {
    let directory = cached_report_image_dir(routes, phash)?;
    let path = directory.join("manifest.json");
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    if manifest["version"] != 8
        || manifest["complete"] != true
        || manifest["selection"].get("max_images") != Some(&Value::Null)
    {
        return None;
    }
    match manifest.get_mut("images")?.take() {
        Value::Array(images) => Some((directory, images)),
        _ => None,
    }
}

fn cached_report_image_dir(routes: &NativeRoutes, phash: &str) -> Option<PathBuf> {
    if !is_safe_hash_dir(phash) {
        return None;
    }
    let directory = routes
        .uploads_dir()
        .canonicalize()
        .ok()?
        .join("papers")
        .join("images")
        .join(phash);
    (directory.canonicalize().ok()? == directory).then_some(directory)
}

fn cached_report_image(directory: &Path, name: &str) -> Option<PathBuf> {
    let (stem, extension) = name.rsplit_once('.')?;
    let (number, page) = stem.strip_prefix("fig_")?.split_once("_p")?;
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(number) || !digits(page) {
        return None;
    }
    let file = directory.join(name);
    let metadata = std::fs::symlink_metadata(&file).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let signature: &[u8] = match extension {
        "png" => b"\x89PNG\r\n\x1a\n",
        "jpg" | "jpeg" => b"\xff\xd8\xff",
        _ => return None,
    };
    let mut prefix = [0; 8];
    let prefix = &mut prefix[..signature.len()];
    std::fs::File::open(&file).ok()?.read_exact(prefix).ok()?;
    (prefix == signature).then_some(file)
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
    let root = paper_dir(routes);
    let observed = tokio::task::spawn_blocking(move || {
        rows.into_iter().filter_map(|row| {
            let id = row["id"].as_str()?.to_owned();
            let pdf_filename = row["pdfFilename"].as_str()?;
            let basename = Path::new(pdf_filename.trim()).file_name()?;
            if paper_file_state(&root.join(basename)) != PaperFileState::InvalidStub {
                return None;
            }
            let expected = tofu_contracts::paper_library::PaperReference {
                pdf_filename: pdf_filename.to_owned(),
                paper_hash: row["paperHash"].as_str()?.to_owned(),
                updated_at: row["updatedAt"].as_u64()?,
            };
            Some((id, expected))
        }).collect::<Vec<_>>()
    })
    .await;
    let Ok(observed) = observed else {
        return Some(v4_internal_error(method, "Paper library check failed", path, request_id));
    };
    let mut ids = Vec::new();
    for (id, expected) in observed {
        let payload = Map::from_iter([
            ("user_id".to_owned(), Value::from(owner_id)),
            ("id".to_owned(), Value::String(id.clone())),
            ("expected_reference".to_owned(), json!(expected)),
        ]);
        let Ok(receipt) = paper_library_receipt("prune", owner_id) else {
            return Some(v4_internal_error(method, "Paper cleanup receipt unavailable", path, request_id));
        };
        match routes.command("paper.library.delete", payload, Some(receipt)).await {
            Ok(result) if result["deleted"] == true => ids.push(id),
            Ok(result) if result["deleted"] == false => {}
            Ok(_) => return Some(v4_internal_error(method, "Invalid paper cleanup result", path, request_id)),
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        }
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"pruned": ids.len(), "ids": ids}),
        request_id,
    ))
}

// ── Wave 5 Podcast Status, Report Export & Paper Builds / Documents ──

fn is_lower_hex_len(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn paper_document_tenant_matches(routes: &NativeRoutes, principal: Option<&AuthContext>) -> bool {
    principal
        .and_then(|principal| principal.tenant_id.as_deref())
        .is_none_or(|tenant| {
            routes
                .store
                .bound_tofudb_tenant()
                .is_some_and(|bound_tenant| tenant == bound_tenant.to_string())
        })
}

#[allow(clippy::result_large_err)]
fn require_tasks_scope(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(ctx) = principal else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("tasks") {
        return Err(v4_forbidden(
            method,
            "Missing required scope: tasks",
            path,
            request_id,
        ));
    }
    Ok(owner_id)
}

#[derive(Debug, Clone)]
struct PaperBuildErr {
    code: &'static str,
    message: String,
}

impl PaperBuildErr {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn build_failure_response(
    method: &Method,
    err: &PaperBuildErr,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let status = match err.code {
        "document_not_found" | "build_not_found" | "proposal_not_found" => StatusCode::NOT_FOUND,
        "build_busy"
        | "cache_busy"
        | "cache_limit"
        | "build_stopped"
        | "desktop_unavailable"
        | "overleaf_timeout"
        | "overleaf_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        "desktop_capability" | "overleaf_capability" | "source_conflict" => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    };
    v4_problem_with_code(method, status, err.code, &err.message, path, request_id)
}

fn storage_build_failure_response(
    method: &Method,
    err: &RouteStorageError,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let status = match err.code.as_str() {
        "database_not_found" => StatusCode::NOT_FOUND,
        "database_forbidden" => StatusCode::FORBIDDEN,
        "database_conflict" => StatusCode::CONFLICT,
        "database_validation" => StatusCode::BAD_REQUEST,
        "database_busy"
        | "database_timeout"
        | "database_unavailable"
        | "database_closed"
        | "database_overloaded" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        return crate::routes::v4_internal_error(method, "Internal server error", path, request_id);
    }
    v4_problem_with_code(method, status, &err.code, &err.message, path, request_id)
}

async fn handle_podcast_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant = crate::routes::tenant_id_str(principal);
    let models = match podcast_tts_models(routes, owner_id, &tenant).await {
        Ok(models) => models,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let default_voice = if models.is_empty() {
        String::new()
    } else {
        podcast_default_voice(routes)
    };
    let data = json!({
        "tts_available": !models.is_empty(),
        "models": models,
        "default_voice": default_voice,
        "modes": {
            "short": {"target":300,"min":240,"max":360},
            "full": {"target":900,"min":720,"max":1080},
        }
    });
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

pub(super) async fn podcast_tts_models(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
) -> Result<Vec<Value>, RouteStorageError> {
    use tofu_model_routing::{
        native_route::capability_routes_for_authority, selection::CompiledAuthority,
    };

    let row = routes
        .query(
            "model_routing.get",
            Map::from_iter([
                ("owner_user_id".into(), json!(owner_id)),
                ("tenant_id".into(), json!(tenant)),
            ]),
        )
        .await?;
    if row.is_null() {
        return Ok(Vec::new());
    }
    let invalid = |_| {
        RouteStorageError::new(
            "database_protocol_error",
            "Invalid Podcast routing catalog",
            false,
            None,
            None,
        )
    };
    let authority = CompiledAuthority::from_normalized(row["document"].clone()).map_err(invalid)?;
    capability_routes_for_authority(&authority, "tts", &[], now_seconds())
        .map(|candidates| {
            candidates
                .into_iter()
                .map(|route| {
                    json!({
                        "model":route["model_id"],"provider_id":route["provider_id"],
                    })
                })
                .collect()
        })
        .map_err(invalid)
}

fn is_review_family(lang_key: &str) -> bool {
    let low = lang_key.trim().to_ascii_lowercase();
    low.starts_with("review:") || low.starts_with("rebuttal:")
}

fn percent_unquote_once(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn has_valid_image_manifest(uploads_dir: &Path, phash: &str) -> bool {
    let manifest_path = uploads_dir
        .join("papers")
        .join("images")
        .join(phash)
        .join("manifest.json");
    let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
        return false;
    };
    let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    if data.get("version").and_then(Value::as_i64) != Some(8)
        || data.get("complete") != Some(&Value::Bool(true))
    {
        return false;
    }
    let max_images_is_none = data
        .get("selection")
        .and_then(Value::as_object)
        .map(|sel| matches!(sel.get("max_images"), Some(Value::Null)))
        .unwrap_or(false);
    if !max_images_is_none {
        return false;
    }
    data.get("images")
        .and_then(Value::as_array)
        .is_some_and(|imgs| {
            imgs.iter().any(|im| {
                im.as_object()
                    .and_then(|o| o.get("url"))
                    .and_then(Value::as_str)
                    .is_some_and(|u| !u.is_empty())
            })
        })
}

fn is_placeholder_paper_title(title: &str) -> bool {
    let t = title.trim();
    if t.is_empty() {
        return true;
    }
    let low = t.to_ascii_lowercase();
    if let Some(rest) = low.strip_prefix("arxiv") {
        if rest.starts_with(':') || rest.starts_with(|c: char| c.is_whitespace()) {
            return true;
        }
    }
    false
}

fn strip_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some(close_br) = chars[i + 1..].iter().position(|&c| c == ']') {
                let close_br_idx = i + 1 + close_br;
                if close_br_idx + 1 < chars.len() && chars[close_br_idx + 1] == '(' {
                    if let Some(close_par) =
                        chars[close_br_idx + 2..].iter().position(|&c| c == ')')
                    {
                        for &ch in &chars[i + 1..close_br_idx] {
                            out.push(ch);
                        }
                        i = close_br_idx + 2 + close_par + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn extract_title_from_report_md(report_md: &str) -> String {
    for line in report_md.lines() {
        let Some(after_bar) = line.strip_prefix('|') else {
            continue;
        };
        let mut parts = after_bar.splitn(3, '|');
        let Some(col1) = parts.next() else {
            continue;
        };
        let Some(col2) = parts.next() else {
            continue;
        };
        if parts.next().is_none() {
            continue;
        }
        let label = col1.trim().trim_matches('*').trim();
        if !label.eq_ignore_ascii_case("title") && label != "标题" {
            continue;
        }
        let cleaned = strip_markdown_links(col2.trim())
            .chars()
            .filter(|c| !matches!(c, '*' | '`' | '_'))
            .collect::<String>();
        let trimmed = cleaned.trim();
        let low = trimmed.to_lowercase();
        let is_ph = trimmed.is_empty()
            || matches!(
                low.as_str(),
                "(full title)"
                    | "（完整标题）"
                    | "(完整标题)"
                    | "full title"
                    | "完整标题"
                    | "n/a"
                    | "na"
                    | "-"
                    | "—"
                    | "title"
            )
            || is_placeholder_paper_title(trimmed);
        if is_ph {
            return String::new();
        }
        let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
        return collapsed.chars().take(500).collect();
    }
    String::new()
}

fn ensure_title_heading_md(report_md: &str, fallback_title: &str) -> String {
    if report_md.is_empty() {
        return String::new();
    }
    let card_title = extract_title_from_report_md(report_md);
    let title = if !card_title.is_empty() {
        card_title
    } else {
        fallback_title.to_owned()
    };

    // Match `re.match(r'^\s*#\s+(.+?)\s*$', report_md, re.MULTILINE)` on start of string.
    let trimmed_start = report_md.trim_start();
    if let Some(after_hash) = trimmed_start.strip_prefix('#') {
        let has_space_then_nonspace = after_hash
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() && c != '\n' && c != '\r');
        if has_space_then_nonspace {
            let first_line_end = report_md.find('\n').unwrap_or(report_md.len());
            let first_line = &report_md[..first_line_end];
            let first_h1 = first_line
                .trim_start()
                .strip_prefix('#')
                .unwrap_or("")
                .trim();
            if !first_h1.is_empty() {
                if is_placeholder_paper_title(first_h1)
                    && !title.is_empty()
                    && !is_placeholder_paper_title(&title)
                {
                    let rest = &report_md[first_line_end..];
                    return format!("# {title}{rest}");
                }
                return report_md.to_owned();
            }
        }
    }

    if title.is_empty() {
        return report_md.to_owned();
    }
    format!("# {title}\n\n{}", report_md.trim_start())
}

fn safe_report_export_slug(title: &str) -> String {
    let mut out = String::new();
    let mut prev_underscore = false;
    for ch in title.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    let truncated: String = out.chars().take(80).collect();
    if truncated.is_empty() {
        "paper".to_owned()
    } else {
        truncated
    }
}

async fn handle_report_export(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let phash = query_param(query, "paper_hash")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let mut lang = query_param(query, "lang")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "en".to_owned());
    if lang.contains('%') {
        let decoded = percent_unquote_once(&lang);
        if decoded != lang {
            lang = decoded;
        }
    }
    let fmt = query_param(query, "format")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "md".to_owned());
    if !matches!(fmt.as_str(), "md" | "html" | "pdf") {
        return Some(v4_bad_request(
            method,
            "format must be md, html, or pdf",
            path,
            request_id,
        ));
    }
    if !is_safe_hash_dir(&phash) {
        return Some(v4_bad_request(
            method,
            "invalid paper_hash",
            path,
            request_id,
        ));
    }
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("paper_hash".to_owned(), Value::String(phash.clone()));
    payload.insert("lang".to_owned(), Value::String(lang.clone()));
    let row = match routes.query("paper.report.get", payload).await {
        Ok(val) => val,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let report = row
        .as_object()
        .and_then(|o| o.get("report"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if report.is_empty() {
        return Some(v4_not_found(method, "report not found", path, request_id));
    }

    let _ = (&lang, has_valid_image_manifest(&routes.uploads_dir(), &phash));
    let mut id_payload = Map::new();
    id_payload.insert("user_id".to_owned(), Value::from(owner_id));
    id_payload.insert("paper_hash".to_owned(), Value::String(phash.clone()));
    id_payload.insert("max_text_chars".to_owned(), Value::from(0));
    let mut lookup_title = String::new();
    let mut export_title = "Paper Report".to_owned();
    if let Ok(Value::Object(trow)) = routes.query("paper.library.identity", id_payload).await {
        let t = trow
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let arxiv = trow
            .get("arxiv_id")
            .or_else(|| trow.get("arxivId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !t.is_empty() {
            lookup_title = t.to_owned();
            export_title = t.to_owned();
        } else if !arxiv.is_empty() {
            lookup_title = format!("arXiv:{arxiv}");
            export_title = format!("arXiv:{arxiv}");
        }
    }

    let body_md = ensure_title_heading_md(report, &lookup_title);
    let safe_slug = safe_report_export_slug(&export_title);
    if fmt == "pdf" {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "pdf_export_unavailable",
            "PDF report export needs the native document renderer",
            path,
            request_id,
        ));
    }
    if fmt == "html" {
        let escaped = body_md
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let html = format!(
            "<!doctype html><meta charset=\"utf-8\"><title>{}</title>\
             <style>body{{font:16px/1.6 system-ui,sans-serif;max-width:52em;margin:2em auto;padding:0 1em}}\
             pre{{white-space:pre-wrap;word-wrap:break-word}}</style><pre>{escaped}</pre>",
            export_title.replace('&', "&amp;").replace('<', "&lt;")
        );
        let len = html.len();
        let body = if *method == Method::HEAD {
            full_body(Bytes::new())
        } else {
            full_body(Bytes::from(html))
        };
        let mut response = Response::new(body);
        *response.status_mut() = StatusCode::OK;
        response.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        response.headers_mut().insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&len.to_string()).unwrap_or(HeaderValue::from_static("0")),
        );
        if let Ok(disp) = HeaderValue::from_str(&format!(
            "attachment; filename=\"paper_report_{safe_slug}.html\""
        )) {
            response.headers_mut().insert(CONTENT_DISPOSITION, disp);
        }
        return Some(response);
    }
    let content_bytes = body_md.into_bytes();
    let content_len = content_bytes.len();
    let body_stream = if *method == Method::HEAD {
        Full::new(Bytes::new())
            .map_err(|never| match never {})
            .boxed()
    } else {
        Full::new(Bytes::from(content_bytes))
            .map_err(|never| match never {})
            .boxed()
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/markdown; charset=utf-8")
        .header(CONTENT_LENGTH, content_len.to_string())
        .header("X-Request-Id", request_id);
    if let Ok(disp) = HeaderValue::from_str(&format!(
        "attachment; filename=\"paper_report_{safe_slug}.md\""
    )) {
        builder = builder.header(CONTENT_DISPOSITION, disp);
    }
    Some(
        builder
            .body(body_stream)
            .unwrap_or_else(|_| v4_internal_error(method, "response error", path, request_id)),
    )
}

// ── Paper Documents & Retained Builds Helpers ─────────────────────────

fn validate_overleaf_source_entry(val: &Value) -> Result<(String, String), PaperBuildErr> {
    let Some(obj) = val.as_object() else {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: PaperOverleafSourceV1",
        ));
    };
    if obj.len() != 4 {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: PaperOverleafSourceV1",
        ));
    }
    let project_id = obj
        .get("project_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_len(s, 24))
        .ok_or_else(|| {
            PaperBuildErr::new("build_contract", "Invalid paper build field: project_id")
        })?;
    let mcp_server = obj
        .get("mcp_server")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 160)
        .ok_or_else(|| {
            PaperBuildErr::new("build_contract", "Invalid paper build field: mcp_server")
        })?;
    match obj.get("main_file") {
        Some(Value::Null) => {}
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 512 => {
            if validate_overleaf_main_file(s).is_err() {
                return Err(PaperBuildErr::new(
                    "overleaf_binding",
                    "Invalid Overleaf main document selection",
                ));
            }
        }
        _ => {
            return Err(PaperBuildErr::new(
                "build_contract",
                "Invalid paper build field: main_file",
            ));
        }
    }
    let caps = obj
        .get("capabilities")
        .and_then(Value::as_object)
        .filter(|c| c.len() == 3)
        .ok_or_else(|| {
            PaperBuildErr::new("build_contract", "Invalid paper build field: capabilities")
        })?;
    for role in ["build", "read", "release"] {
        let cap = caps
            .get(role)
            .and_then(Value::as_object)
            .filter(|c| c.len() == 2)
            .ok_or_else(|| {
                PaperBuildErr::new(
                    "build_contract",
                    format!("Invalid paper build field: capabilities.{role}"),
                )
            })?;
        let name_ok = cap
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= 512);
        let hash_ok = cap
            .get("contract_hash")
            .and_then(Value::as_str)
            .is_some_and(|s| is_lower_hex_len(s, 64));
        if !name_ok || !hash_ok {
            return Err(PaperBuildErr::new(
                "build_contract",
                format!("Invalid paper build field: capabilities.{role}"),
            ));
        }
    }
    Ok((mcp_server.to_owned(), project_id.to_owned()))
}

fn validate_overleaf_main_file(raw: &str) -> Result<String, PaperBuildErr> {
    if raw.starts_with('/')
        || raw.contains('\\')
        || raw.contains(':')
        || raw.chars().any(|c| (c as u32) < 32)
    {
        return Err(PaperBuildErr::new(
            "overleaf_main_file",
            "Choose a relative Overleaf main document",
        ));
    }
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(PaperBuildErr::new(
                "overleaf_main_file",
                "Choose a relative Overleaf main document",
            ));
        }
        parts.push(seg);
    }
    let norm = parts.join("/");
    let low = norm.to_ascii_lowercase();
    if !low.ends_with(".tex") && !low.ends_with(".ltx") {
        return Err(PaperBuildErr::new(
            "overleaf_main_file",
            "Choose a relative Overleaf main document",
        ));
    }
    Ok(norm)
}

fn validate_overleaf_sources_list(
    settings: &Map<String, Value>,
) -> Result<Vec<Value>, PaperBuildErr> {
    let values = match settings.get("paperOverleafSources") {
        None => return Ok(Vec::new()),
        Some(Value::Array(arr)) if arr.len() <= PAPER_OVERLEAF_SOURCES_LIMIT => arr,
        _ => {
            return Err(PaperBuildErr::new(
                "overleaf_binding",
                "Invalid Overleaf project selections",
            ));
        }
    };
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(values.len());
    for entry in values {
        let key = validate_overleaf_source_entry(entry)?;
        if !seen.insert(key) {
            return Err(PaperBuildErr::new(
                "overleaf_binding",
                "Duplicate Overleaf project selection",
            ));
        }
        out.push(entry.clone());
    }
    Ok(out)
}

async fn get_owned_conversation_settings(
    routes: &NativeRoutes,
    conv_id: &str,
    owner_id: i64,
) -> Result<(Map<String, Value>, i64), Result<PaperBuildErr, RouteStorageError>> {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let raw = routes
        .query("conversation.get", payload)
        .await
        .map_err(Err)?;
    let Some(conv) = raw.as_object() else {
        return Err(Ok(PaperBuildErr::new(
            "document_not_found",
            "Paper conversation is unavailable",
        )));
    };
    let meta = conv
        .get("metadata")
        .and_then(Value::as_object)
        .unwrap_or(conv);
    let settings = meta
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let settings_version = meta
        .get("settingsVersion")
        .or_else(|| meta.get("settings_version"))
        .or_else(|| meta.get("rev"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok((settings, settings_version))
}

async fn cas_update_conv_settings<F>(
    routes: &NativeRoutes,
    conv_id: &str,
    owner_id: i64,
    mut mutate: F,
) -> Result<Option<Map<String, Value>>, Result<PaperBuildErr, RouteStorageError>>
where
    F: FnMut(&mut Map<String, Value>) -> Result<(), PaperBuildErr>,
{
    for _ in 0..4 {
        let mut get_payload = Map::new();
        get_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
        get_payload.insert("user_id".to_owned(), Value::from(owner_id));
        get_payload.insert("derive_messages".to_owned(), Value::Bool(false));
        let raw = routes
            .query("conversation.get", get_payload)
            .await
            .map_err(Err)?;
        let Some(conv) = raw.as_object() else {
            return Ok(None);
        };
        let meta = conv
            .get("metadata")
            .and_then(Value::as_object)
            .unwrap_or(conv);
        let original_settings = meta
            .get("settings")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut settings = original_settings.clone();
        mutate(&mut settings).map_err(Ok)?;
        let cmd_id = format!(
            "conversation.settings.update:{}",
            random_hex(16).unwrap_or_else(|_| now_millis().to_string())
        );
        let mut upd = Map::new();
        upd.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
        upd.insert("user_id".to_owned(), Value::from(owner_id));
        upd.insert("updates".to_owned(), Value::Object(settings.clone()));
        upd.insert("replace".to_owned(), Value::Bool(true));
        upd.insert(
            "expected_settings".to_owned(),
            Value::Object(original_settings),
        );
        match routes
            .command("conversation.settings.update", upd, Some(cmd_id))
            .await
        {
            Ok(Value::Object(res)) => {
                if res.get("missing").and_then(Value::as_bool) == Some(true) {
                    return Ok(None);
                }
                if res.get("applied").and_then(Value::as_bool) == Some(false)
                    || res.get("updated").and_then(Value::as_bool) == Some(false)
                {
                    continue;
                }
                let final_settings = res
                    .get("settings")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or(settings);
                return Ok(Some(final_settings));
            }
            Ok(Value::Null) => return Ok(None),
            Ok(_) => return Ok(Some(settings)),
            Err(err) if err.code == "database_conflict" => continue,
            Err(err) if err.code == "database_not_found" => return Ok(None),
            Err(err) => return Err(Err(err)),
        }
    }
    Ok(None)
}

fn paper_references(settings: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(p) = settings.get("projectPath").and_then(Value::as_str) {
        if !p.trim().is_empty() && seen.insert(p.to_owned()) {
            out.push(p.to_owned());
        }
    }
    if let Some(arr) = settings.get("projectPaths").and_then(Value::as_array) {
        for v in arr {
            if let Some(p) = v.as_str() {
                if !p.trim().is_empty() && seen.insert(p.to_owned()) {
                    out.push(p.to_owned());
                }
            }
        }
    }
    out
}

fn expand_user_path(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn paper_root_dir(reference: &str) -> Result<PathBuf, PaperBuildErr> {
    if reference.starts_with("remote:") {
        return Err(PaperBuildErr::new(
            "desktop_unavailable",
            "Remote document discovery is unavailable; no host fallback",
        ));
    }
    let expanded = expand_user_path(reference);
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    // Lexical normalization without resolving symlinks so ancestor symlink check works.
    let mut norm = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                norm.pop();
            }
            other => norm.push(other.as_os_str()),
        }
    }
    let mut probe = norm.as_path();
    loop {
        if let Ok(meta) = std::fs::symlink_metadata(probe) {
            if meta.file_type().is_symlink() {
                return Err(PaperBuildErr::new(
                    "source_path",
                    "Paper discovery requires a regular project root",
                ));
            }
        }
        match probe.parent() {
            Some(p) if p != probe => probe = p,
            _ => break,
        }
    }
    let resolved = std::fs::canonicalize(&norm).map_err(|_| {
        PaperBuildErr::new("project_root", "Paper project directory is unavailable")
    })?;
    if !resolved.is_dir() {
        return Err(PaperBuildErr::new(
            "project_root",
            "Paper project directory is unavailable",
        ));
    }
    Ok(resolved)
}

fn paper_safe_path(root: &Path, raw: &str) -> Result<PathBuf, PaperBuildErr> {
    let rel = Path::new(raw);
    if rel.is_absolute() {
        return Err(PaperBuildErr::new(
            "source_path",
            "Choose a relative path inside the owned root",
        ));
    }
    let mut candidate = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(PaperBuildErr::new(
                    "source_path",
                    "Choose a relative path inside the owned root",
                ));
            }
            Component::CurDir => continue,
            Component::Normal(seg) => {
                candidate.push(seg);
                if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
                    if meta.file_type().is_symlink() {
                        return Err(PaperBuildErr::new(
                            "source_path",
                            "Paper discovery does not follow symlinks",
                        ));
                    }
                }
            }
        }
    }
    let resolved = std::fs::canonicalize(&candidate)
        .map_err(|_| PaperBuildErr::new("source_path", "Paper source is unavailable"))?;
    if !resolved.starts_with(root) {
        return Err(PaperBuildErr::new(
            "source_path",
            "Paper source is outside the owned root",
        ));
    }
    Ok(candidate)
}

fn path_to_posix_rel(root: &Path, target: &Path) -> Result<String, PaperBuildErr> {
    let rel = target
        .strip_prefix(root)
        .map_err(|_| PaperBuildErr::new("source_path", "Paper source is outside the owned root"))?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(s) = comp {
            parts.push(s.to_string_lossy().into_owned());
        }
    }
    Ok(if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    })
}

fn read_paper_source_bytes(
    root: &Path,
    target: &Path,
    byte_limit: Option<usize>,
) -> Result<Vec<u8>, PaperBuildErr> {
    let canon_root = std::fs::canonicalize(root).map_err(|_| {
        PaperBuildErr::new("source_path", "Source must exist inside the project root")
    })?;
    let canon_target = std::fs::canonicalize(target).map_err(|_| {
        PaperBuildErr::new("source_path", "Source must exist inside the project root")
    })?;
    if !canon_target.starts_with(&canon_root) {
        return Err(PaperBuildErr::new(
            "source_path",
            "Source must exist inside the project root",
        ));
    }
    let rel = canon_target.strip_prefix(&canon_root).map_err(|_| {
        PaperBuildErr::new("source_path", "Source must exist inside the project root")
    })?;
    let mut cur = canon_root.clone();
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            cur.push(seg);
            let meta = std::fs::symlink_metadata(&cur).map_err(|_| {
                PaperBuildErr::new("source_path", "Cannot read paper source safely")
            })?;
            if meta.file_type().is_symlink() {
                return Err(PaperBuildErr::new(
                    "source_path",
                    "Cannot read paper source safely",
                ));
            }
        }
    }
    let meta = std::fs::symlink_metadata(&canon_target)
        .map_err(|_| PaperBuildErr::new("source_path", "Cannot read paper source safely"))?;
    if !meta.file_type().is_file() {
        return Err(PaperBuildErr::new(
            "source_path",
            "Paper inputs must be regular files",
        ));
    }
    if let Some(lim) = byte_limit {
        if meta.len() > lim as u64 {
            return Err(PaperBuildErr::new(
                "source_limit",
                "Paper input exceeds the file byte limit",
            ));
        }
    }
    let data = std::fs::read(&canon_target)
        .map_err(|_| PaperBuildErr::new("source_path", "Cannot read paper source safely"))?;
    if let Some(lim) = byte_limit {
        if data.len() > lim {
            return Err(PaperBuildErr::new(
                "source_limit",
                "Paper input exceeds the file byte limit",
            ));
        }
    }
    Ok(data)
}

fn tex_contains_documentclass(raw: &[u8]) -> bool {
    let text = String::from_utf8_lossy(raw);
    let mut stripped = String::with_capacity(text.len());
    for line in text.lines() {
        let bytes = line.as_bytes();
        let mut cut = bytes.len();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'%' && (i == 0 || bytes[i - 1] != b'\\') {
                cut = i;
                break;
            }
        }
        stripped.push_str(&line[..cut]);
        stripped.push('\n');
    }
    let bytes = stripped.as_bytes();
    let needle = b"\\documentclass";
    let mut pos = 0;
    while let Some(idx) = stripped[pos..].find("\\documentclass") {
        let mut cursor = pos + idx + needle.len();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor < bytes.len() && bytes[cursor] == b'[' {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor] != b']' {
                cursor += 1;
            }
            if cursor >= bytes.len() {
                break;
            }
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
        }
        if cursor < bytes.len() && bytes[cursor] == b'{' {
            return true;
        }
        pos = pos + idx + needle.len();
    }
    false
}

fn is_tex_file_path(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tex") || ext.eq_ignore_ascii_case("ltx"))
}

fn scan_local_paper_documents(
    settings: &Map<String, Value>,
    requested_root: Option<&str>,
    requested_path: &str,
) -> Result<(Vec<Value>, Vec<Value>), PaperBuildErr> {
    let references = paper_references(settings);
    if let Some(req) = requested_root {
        if !references.iter().any(|r| r == req) {
            return Err(PaperBuildErr::new(
                "project_root",
                "Paper project is outside this conversation",
            ));
        }
    }
    let active_refs: Vec<String> = match requested_root {
        Some(req) => vec![req.to_owned()],
        None => references,
    };
    let mut documents = Vec::new();
    let mut diagnostics = Vec::new();

    for reference in &active_refs {
        let scan_res = (|| -> Result<(), PaperBuildErr> {
            let root = paper_root_dir(reference)?;
            let start = paper_safe_path(&root, requested_path)?;
            let mut pending = vec![start];
            while let Some(item) = pending.pop() {
                let rel_str = path_to_posix_rel(&root, &item)?;
                let current = paper_safe_path(&root, &rel_str)?;
                if current.is_dir() {
                    let entries = std::fs::read_dir(&current).map_err(|_| {
                        PaperBuildErr::new(
                            "discovery_scan",
                            "Paper source scan failed; results are incomplete",
                        )
                    })?;
                    for entry_res in entries {
                        let entry = entry_res.map_err(|_| {
                            PaperBuildErr::new(
                                "discovery_scan",
                                "Paper source scan failed; results are incomplete",
                            )
                        })?;
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name.starts_with('.')
                            || PAPER_DISCOVERY_SKIP_DIRS.contains(&name.as_str())
                        {
                            continue;
                        }
                        let ft = entry.file_type().map_err(|_| {
                            PaperBuildErr::new(
                                "discovery_scan",
                                "Paper source scan failed; results are incomplete",
                            )
                        })?;
                        if ft.is_symlink() {
                            return Err(PaperBuildErr::new(
                                "source_path",
                                "Document scan encountered a symlink; scan is incomplete",
                            ));
                        }
                        let child_path = entry.path();
                        if ft.is_dir() {
                            pending.push(child_path);
                        } else if is_tex_file_path(&child_path) {
                            let bytes = read_paper_source_bytes(&root, &child_path, None)?;
                            if tex_contains_documentclass(&bytes) {
                                let rel = path_to_posix_rel(&root, &child_path)?;
                                documents.push(json!({
                                    "source": "local",
                                    "path": rel,
                                    "project_root": reference,
                                    "main_file": rel,
                                    "label": rel,
                                }));
                            }
                        }
                    }
                } else if is_tex_file_path(&current) {
                    let bytes = read_paper_source_bytes(&root, &current, None)?;
                    if tex_contains_documentclass(&bytes) {
                        let rel = path_to_posix_rel(&root, &current)?;
                        documents.push(json!({
                            "source": "local",
                            "path": rel,
                            "project_root": reference,
                            "main_file": rel,
                            "label": rel,
                        }));
                    }
                }
            }
            Ok(())
        })();
        if let Err(err) = scan_res {
            diagnostics.push(json!({
                "severity": "warning",
                "code": err.code,
                "message": err.message,
                "file": "",
                "line": Value::Null,
            }));
        }
    }
    if active_refs.is_empty() {
        diagnostics.push(json!({
            "severity": "warning",
            "code": "project_root",
            "message": "Choose a project directory for this conversation",
            "file": "",
            "line": Value::Null,
        }));
    }
    documents.sort_by(|a, b| {
        let ka = (
            a.get("project_root").and_then(Value::as_str).unwrap_or(""),
            a.get("path").and_then(Value::as_str).unwrap_or(""),
        );
        let kb = (
            b.get("project_root").and_then(Value::as_str).unwrap_or(""),
            b.get("path").and_then(Value::as_str).unwrap_or(""),
        );
        ka.cmp(&kb)
    });
    Ok((documents, diagnostics))
}

fn validated_local_selection(
    settings: &Map<String, Value>,
    project_root: &str,
    rel_path: &str,
    main_file: Option<&str>,
) -> Result<Value, PaperBuildErr> {
    if !paper_references(settings).iter().any(|r| r == project_root) {
        return Err(PaperBuildErr::new(
            "project_root",
            "Paper project is outside this conversation",
        ));
    }
    let root = paper_root_dir(project_root)?;
    let mut target = paper_safe_path(&root, rel_path)?;
    if let Some(main) = main_file {
        let candidate = paper_safe_path(&root, main)?;
        if candidate != target && (!target.is_dir() || !candidate.starts_with(&target)) {
            return Err(PaperBuildErr::new(
                "main_file",
                "Main file must belong to the selected path",
            ));
        }
        target = candidate;
    }
    let rel = path_to_posix_rel(&root, &target)?;
    let (documents, diagnostics) = scan_local_paper_documents(settings, Some(project_root), &rel)?;
    if let Some(first_diag) = diagnostics.first() {
        let code_str = first_diag
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("source_path");
        let code: &'static str = match code_str {
            "desktop_unavailable" => "desktop_unavailable",
            "project_root" => "project_root",
            "discovery_scan" => "discovery_scan",
            "source_limit" => "source_limit",
            _ => "source_path",
        };
        let msg = first_diag
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Selected paper source is unavailable");
        return Err(PaperBuildErr::new(code, msg));
    }
    if documents.len() != 1 {
        let code = if documents.is_empty() {
            "main_file"
        } else {
            "main_ambiguous"
        };
        return Err(PaperBuildErr::new(
            code,
            "Choose one verified main document",
        ));
    }
    Ok(documents.into_iter().next().unwrap_or(Value::Null))
}

fn validate_paper_document_v1(val: &Value) -> Result<(), PaperBuildErr> {
    let Some(obj) = val.as_object() else {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: PaperDocumentV1",
        ));
    };
    match obj.get("source").and_then(Value::as_str) {
        Some("local") => {
            for k in obj.keys() {
                if !matches!(
                    k.as_str(),
                    "source" | "path" | "project_root" | "main_file" | "label" | "document_id"
                ) {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        "Invalid paper build field: PaperLocalDocumentV1",
                    ));
                }
            }
            for (field, max_len) in [
                ("path", 1024usize),
                ("project_root", 4096),
                ("main_file", 1024),
                ("label", 1024),
            ] {
                let ok = obj
                    .get(field)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty() && s.chars().count() <= max_len);
                if !ok {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        format!("Invalid paper build field: {field}"),
                    ));
                }
            }
            if let Some(doc_id) = obj.get("document_id") {
                if !doc_id.as_str().is_some_and(|s| is_lower_hex_len(s, 64)) {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        "Invalid paper build field: document_id",
                    ));
                }
            }
            Ok(())
        }
        Some("overleaf") => {
            for k in obj.keys() {
                if !matches!(
                    k.as_str(),
                    "source" | "project_id" | "mcp_server" | "main_file" | "label" | "document_id"
                ) {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        "Invalid paper build field: PaperOverleafDocumentV1",
                    ));
                }
            }
            if !obj
                .get("project_id")
                .and_then(Value::as_str)
                .is_some_and(|s| is_lower_hex_len(s, 24))
            {
                return Err(PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: project_id",
                ));
            }
            if !obj
                .get("mcp_server")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= 160)
            {
                return Err(PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: mcp_server",
                ));
            }
            match obj.get("main_file") {
                Some(Value::Null) => {}
                Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 512 => {}
                _ => {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        "Invalid paper build field: main_file",
                    ));
                }
            }
            if !obj
                .get("label")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty() && s.chars().count() <= 1024)
            {
                return Err(PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: label",
                ));
            }
            if let Some(doc_id) = obj.get("document_id") {
                if !doc_id.as_str().is_some_and(|s| is_lower_hex_len(s, 64)) {
                    return Err(PaperBuildErr::new(
                        "build_contract",
                        "Invalid paper build field: document_id",
                    ));
                }
            }
            Ok(())
        }
        _ => Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: PaperDocumentV1",
        )),
    }
}

fn paper_source_binding_key(source: &Value) -> Option<String> {
    let obj = source.as_object()?;
    let kind = obj.get("source")?.as_str()?;
    let mut binding = Map::new();
    match kind {
        "local" => {
            binding.insert("source".to_owned(), Value::String("local".to_owned()));
            binding.insert("project_root".to_owned(), obj.get("project_root")?.clone());
            binding.insert("main_file".to_owned(), obj.get("main_file")?.clone());
        }
        "overleaf" => {
            binding.insert("source".to_owned(), Value::String("overleaf".to_owned()));
            binding.insert("mcp_server".to_owned(), obj.get("mcp_server")?.clone());
            binding.insert("project_id".to_owned(), obj.get("project_id")?.clone());
            binding.insert("main_file".to_owned(), obj.get("main_file")?.clone());
        }
        "research" => {
            binding.insert("source".to_owned(), Value::String("research".to_owned()));
            binding.insert("paper_hash".to_owned(), obj.get("paper_hash")?.clone());
            binding.insert("lang".to_owned(), obj.get("lang")?.clone());
        }
        _ => return None,
    }
    let sorted = sort_json_value(&Value::Object(binding));
    let compact = serde_json::to_string(&sorted).ok()?;
    Some(sha256_hex(compact.as_bytes()))
}

#[allow(clippy::too_many_arguments)]
async fn handle_document_overleaf_remove(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conv_id", "mcp_server", "project_id"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = match parsed
        .get("conv_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 160)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: conv_id"),
                path,
                request_id,
            ));
        }
    };
    let project_id = match parsed
        .get("project_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_len(s, 24))
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: project_id"),
                path,
                request_id,
            ));
        }
    };
    let mcp_server = match parsed
        .get("mcp_server")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 160)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: mcp_server"),
                path,
                request_id,
            ));
        }
    };

    let res = cas_update_conv_settings(routes, &conv_id, owner_id, |current| {
        let existing = validate_overleaf_sources_list(current)?;
        let kept: Vec<Value> = existing
            .into_iter()
            .filter(|src| {
                let s_srv = src.get("mcp_server").and_then(Value::as_str).unwrap_or("");
                let s_pid = src.get("project_id").and_then(Value::as_str).unwrap_or("");
                !(s_srv == mcp_server && s_pid == project_id)
            })
            .collect();
        current.insert("paperOverleafSources".to_owned(), Value::Array(kept));
        let remove_selected = current
            .get("paperDocument")
            .and_then(Value::as_object)
            .is_some_and(|sel| {
                sel.get("source").and_then(Value::as_str) == Some("overleaf")
                    && sel.get("mcp_server").and_then(Value::as_str) == Some(mcp_server.as_str())
                    && sel.get("project_id").and_then(Value::as_str) == Some(project_id.as_str())
            });
        if remove_selected {
            current.remove("paperDocument");
        }
        Ok(())
    })
    .await;

    match res {
        Ok(Some(_)) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"removed": true}),
            request_id,
        )),
        Ok(None) => Some(build_failure_response(
            method,
            &PaperBuildErr::new("document_not_found", "Paper conversation is unavailable"),
            path,
            request_id,
        )),
        Err(Ok(berr)) => Some(build_failure_response(method, &berr, path, request_id)),
        Err(Err(serr)) => Some(storage_build_failure_response(
            method, &serr, path, request_id,
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_document_research_open(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["direction", "document_id", "lang"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let direction = match parsed
        .get("direction")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 2000)
    {
        Some(s) => s.to_owned(),
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: direction"),
                path,
                request_id,
            );
        }
    };
    let lang = match parsed
        .get("lang")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "en" | "zh"))
    {
        Some(s) => s.to_owned(),
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: lang"),
                path,
                request_id,
            );
        }
    };
    let document_id = match parsed
        .get("document_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_len(s, 64))
    {
        Some(s) => s.to_owned(),
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: document_id"),
                path,
                request_id,
            );
        }
    };

    let candidates = direction_read_candidates(&direction);
    for (paper_hash, _) in candidates {
        let cmd_id = format!(
            "paper.document.register:{}",
            random_hex(16).unwrap_or_else(|_| now_millis().to_string())
        );
        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        payload.insert(
            "source".to_owned(),
            json!({
                "source": "research",
                "paper_hash": paper_hash,
                "lang": lang,
                "document_id": document_id,
            }),
        );
        match routes
            .command("paper.document.register", payload, Some(cmd_id))
            .await
        {
            Ok(Value::Object(record)) => {
                let doc = json!({
                    "document_id": record.get("document_id").cloned().unwrap_or(Value::Null),
                    "reading": record.get("reading").cloned().unwrap_or(Value::Null),
                    "reading_revision": record.get("reading_revision").cloned().unwrap_or(json!(0)),
                });
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"document": doc}),
                    request_id,
                );
            }
            Ok(_) => continue,
            Err(err) if err.code == "database_not_found" => continue,
            Err(err) => return storage_build_failure_response(method, &err, path, request_id),
        }
    }

    build_failure_response(
        method,
        &PaperBuildErr::new("document_not_found", "Research manuscript is unavailable"),
        path,
        request_id,
    )
}

fn validate_reading_state_v1(val: &Value) -> Result<(), PaperBuildErr> {
    let Some(obj) = val.as_object() else {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state",
        ));
    };
    if obj.len() != 7 {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state",
        ));
    }
    if !obj
        .get("build_id")
        .and_then(Value::as_str)
        .is_some_and(|s| is_lower_hex_len(s, 32))
    {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state.build_id",
        ));
    }
    if !obj
        .get("page")
        .and_then(is_strict_int)
        .is_some_and(|p| (1..=1000).contains(&p))
    {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state.page",
        ));
    }
    for (field, lo, hi) in [
        ("fraction", 0.0_f64, 1.0_f64),
        ("horizontal", 0.0_f64, 1.0_f64),
        ("scale", 0.25_f64, 4.0_f64),
    ] {
        let ok = obj
            .get(field)
            .and_then(|v| match v {
                Value::Number(n) => n.as_f64(),
                _ => None,
            })
            .is_some_and(|f| f.is_finite() && (lo..=hi).contains(&f));
        if !ok {
            return Err(PaperBuildErr::new(
                "build_contract",
                format!("Invalid paper build field: state.{field}"),
            ));
        }
    }
    if !matches!(obj.get("fit"), Some(Value::Bool(_))) {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state.fit",
        ));
    }
    if !matches!(obj.get("reading_mode"), Some(Value::Bool(_))) {
        return Err(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: state.reading_mode",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_document_reading(
    routes: &NativeRoutes,
    document_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if !paper_document_tenant_matches(routes, principal) {
        return build_failure_response(
            method,
            &PaperBuildErr::new("document_not_found", "Paper document is unavailable"),
            path,
            request_id,
        );
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["expected_revision", "sequence", "state", "writer_id"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let expected_revision = match parsed
        .get("expected_revision")
        .and_then(is_strict_int)
        .filter(|v| (0..=MAX_SAFE_JS_INT).contains(v))
    {
        Some(v) => v,
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: expected_revision",
                ),
                path,
                request_id,
            );
        }
    };
    let sequence = match parsed
        .get("sequence")
        .and_then(is_strict_int)
        .filter(|v| (1..=MAX_SAFE_JS_INT).contains(v))
    {
        Some(v) => v,
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: sequence"),
                path,
                request_id,
            );
        }
    };
    let writer_id = match parsed
        .get("writer_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_len(s, 32))
    {
        Some(s) => s.to_owned(),
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: writer_id"),
                path,
                request_id,
            );
        }
    };
    let state = match parsed.get("state") {
        Some(s) => {
            if let Err(err) = validate_reading_state_v1(s) {
                return build_failure_response(method, &err, path, request_id);
            }
            s.clone()
        }
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: state"),
                path,
                request_id,
            );
        }
    };

    let cmd_id = format!(
        "paper.document.reading:{}",
        random_hex(16).unwrap_or_else(|_| now_millis().to_string())
    );
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "tenant_id".to_owned(),
        Value::String(super::tenant_id_str(principal)),
    );
    payload.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    payload.insert("state".to_owned(), state);
    payload.insert(
        "expected_revision".to_owned(),
        Value::from(expected_revision),
    );
    payload.insert("writer_id".to_owned(), Value::String(writer_id));
    payload.insert("sequence".to_owned(), Value::from(sequence));

    match routes
        .command("paper.document.reading", payload, Some(cmd_id))
        .await
    {
        Ok(res) => v4_json_response(method, StatusCode::OK, &res, request_id),
        Err(err) => storage_build_failure_response(method, &err, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_document_source(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["document_id", "path"]))
    {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let document_id = match parsed
        .get("document_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_len(s, 64))
    {
        Some(s) => s.to_owned(),
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: document_id"),
                path,
                request_id,
            );
        }
    };
    let req_path = match parsed
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 1024)
    {
        Some(s) => s.to_owned(),
        None => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: path"),
                path,
                request_id,
            );
        }
    };

    let mut q = Map::new();
    q.insert("user_id".to_owned(), Value::from(owner_id));
    q.insert("document_id".to_owned(), Value::String(document_id));
    let doc = match routes.query("paper.document.get", q).await {
        Ok(Value::Object(obj)) => obj,
        _ => {
            return build_failure_response(
                method,
                &PaperBuildErr::new("document_not_found", "Paper document is unavailable"),
                path,
                request_id,
            );
        }
    };
    let source = doc
        .get("source")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if source.get("source").and_then(Value::as_str) != Some("local") {
        return build_failure_response(
            method,
            &PaperBuildErr::new("source_path", "Only local paper sources can be read here"),
            path,
            request_id,
        );
    }
    let project_root = source
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let main_file = source
        .get("main_file")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| source.get("path").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();

    let read_res = tokio::task::spawn_blocking(move || -> Result<Value, PaperBuildErr> {
        let root = paper_root_dir(&project_root)?;
        let main = paper_safe_path(&root, &main_file)?;
        let base = main
            .parent()
            .ok_or_else(|| PaperBuildErr::new("source_path", "Paper source is unavailable"))?;
        let target = paper_safe_path(base, &req_path)?;
        let suffix = target
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_default();
        if !PAPER_SOURCE_SUFFIXES.contains(&suffix.as_str()) {
            return Err(PaperBuildErr::new(
                "source_path",
                "File is not part of a paper source tree",
            ));
        }
        if !PAPER_TEXT_SUFFIXES.contains(&suffix.as_str()) {
            return Err(PaperBuildErr::new(
                "source_binary",
                "Binary paper source; download it from the project tree instead",
            ));
        }
        let data = read_paper_source_bytes(base, &target, Some(PAPER_SOURCE_VIEW_BYTES))?;
        let relative = path_to_posix_rel(base, &target)?;
        let main_rel = path_to_posix_rel(&root, &main)?;
        let content = String::from_utf8_lossy(&data).into_owned();
        Ok(json!({
            "path": relative,
            "content": content,
            "truncated": false,
            "size_bytes": data.len(),
            "main_file": main_rel,
        }))
    })
    .await
    .unwrap_or_else(|_| {
        Err(PaperBuildErr::new(
            "source_path",
            "Paper source is unavailable",
        ))
    });

    match read_res {
        Ok(val) => v4_json_response(method, StatusCode::OK, &val, request_id),
        Err(err) => build_failure_response(method, &err, path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_document_select(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    if !paper_document_tenant_matches(routes, principal) {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("document_not_found", "Paper conversation is unavailable"),
            path,
            request_id,
        ));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&[
            "conv_id",
            "main_file",
            "mcp_server",
            "path",
            "project_id",
            "project_root",
            "source",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let overleaf_request = parsed.contains_key("project_id")
        || parsed.contains_key("mcp_server")
        || parsed.get("source").and_then(Value::as_str) == Some("overleaf");
    let conv_id = match parsed
        .get("conv_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 160)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: PaperDocumentSelectionRequestV1",
                ),
                path,
                request_id,
            ));
        }
    };
    if overleaf_request {
        let selected =
            select_retained_overleaf_document(routes, owner_id, principal, &conv_id, &parsed).await;
        return Some(match selected {
            Ok(selected) => {
                v4_json_response(method, StatusCode::OK, &json!({"selected": selected}), request_id)
            }
            Err(Ok(error)) => build_failure_response(method, &error, path, request_id),
            Err(Err(error)) => storage_build_failure_response(method, &error, path, request_id),
        });
    }
    let rel_path = match parsed
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 1024)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: PaperDocumentSelectionRequestV1",
                ),
                path,
                request_id,
            ));
        }
    };
    let project_root = match parsed
        .get("project_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: PaperDocumentSelectionRequestV1",
                ),
                path,
                request_id,
            ));
        }
    };
    if let Some(src) = parsed.get("source") {
        if src.as_str() != Some("local") {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: PaperDocumentSelectionRequestV1",
                ),
                path,
                request_id,
            ));
        }
    }
    let main_file = match parsed.get("main_file") {
        None => None,
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 1024 => Some(s.clone()),
        _ => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "build_contract",
                    "Invalid paper build field: PaperDocumentSelectionRequestV1",
                ),
                path,
                request_id,
            ));
        }
    };

    let (settings, _) = match get_owned_conversation_settings(routes, &conv_id, owner_id).await {
        Ok(pair) => pair,
        Err(Ok(berr)) => return Some(build_failure_response(method, &berr, path, request_id)),
        Err(Err(serr)) => {
            return Some(storage_build_failure_response(
                method, &serr, path, request_id,
            ));
        }
    };
    let selected_doc = match validated_local_selection(
        &settings,
        &project_root,
        &rel_path,
        main_file.as_deref(),
    ) {
        Ok(v) => v,
        Err(berr) => return Some(build_failure_response(method, &berr, path, request_id)),
    };

    let cmd_id = format!(
        "paper.document.register:{}",
        random_hex(16).unwrap_or_else(|_| now_millis().to_string())
    );
    let mut reg_payload = Map::new();
    reg_payload.insert("user_id".to_owned(), Value::from(owner_id));
    reg_payload.insert("tenant_id".to_owned(), Value::String(super::tenant_id_str(principal)));
    reg_payload.insert("source".to_owned(), selected_doc);
    let registered = match routes
        .command("paper.document.register", reg_payload, Some(cmd_id))
        .await
    {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            return Some(v4_internal_error(
                method,
                "invalid register response",
                path,
                request_id,
            ));
        }
        Err(err) => {
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };
    let registered_doc_id = registered
        .get("source")
        .and_then(|s| s.get("document_id"))
        .or_else(|| registered.get("document_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let updated = cas_update_conv_settings(routes, &conv_id, owner_id, |current| {
        let mut fresh =
            validated_local_selection(current, &project_root, &rel_path, main_file.as_deref())?;
        if let Some(obj) = fresh.as_object_mut() {
            obj.insert(
                "document_id".to_owned(),
                Value::String(registered_doc_id.clone()),
            );
        }
        current.insert("paperDocument".to_owned(), fresh);
        Ok(())
    })
    .await;

    match updated {
        Ok(Some(final_settings)) => {
            let sel = final_settings
                .get("paperDocument")
                .cloned()
                .unwrap_or(Value::Null);
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"selected": sel}),
                request_id,
            ))
        }
        Ok(None) => Some(build_failure_response(
            method,
            &PaperBuildErr::new(
                "document_not_found",
                "Paper conversation is unavailable or settings changed; retry",
            ),
            path,
            request_id,
        )),
        Err(Ok(berr)) => Some(build_failure_response(method, &berr, path, request_id)),
        Err(Err(serr)) => Some(storage_build_failure_response(
            method, &serr, path, request_id,
        )),
    }
}

async fn select_retained_overleaf_document(
    routes: &NativeRoutes,
    owner_id: i64,
    principal: Option<&AuthContext>,
    conv_id: &str,
    request: &Map<String, Value>,
) -> Result<Value, Result<PaperBuildErr, RouteStorageError>> {
    let invalid = || {
        Ok(PaperBuildErr::new(
            "build_contract",
            "Invalid paper build field: PaperOverleafSelectRequestV1",
        ))
    };
    if request.contains_key("path")
        || request.contains_key("project_root")
        || request.get("source").is_some_and(|source| source != "overleaf")
    {
        return Err(invalid());
    }
    let project_id = request
        .get("project_id")
        .and_then(Value::as_str)
        .filter(|id| is_lower_hex_len(id, 24))
        .ok_or_else(invalid)?;
    let server = request
        .get("mcp_server")
        .and_then(Value::as_str)
        .filter(|server| !server.is_empty() && server.chars().count() <= 160)
        .ok_or_else(invalid)?;
    let main = match request.get("main_file") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(main)) if !main.is_empty() && main.chars().count() <= 512 => {
            Value::String(validate_overleaf_main_file(main).map_err(Ok)?)
        }
        _ => return Err(invalid()),
    };

    let (settings, _) = get_owned_conversation_settings(routes, conv_id, owner_id).await?;
    let catalog = cached_overleaf_catalog(routes, principal, &settings)
        .await
        .ok_or_else(|| {
            Ok(PaperBuildErr::new(
                "overleaf_unavailable",
                "The owner Overleaf catalog is unavailable",
            ))
        })?;
    let not_found = || {
        PaperBuildErr::new(
            "document_not_found",
            "The retained Overleaf source is unavailable in this conversation",
        )
    };
    let exact_source = |settings: &Map<String, Value>| {
        cached_overleaf_documents(settings, &catalog)
            .into_iter()
            .find(|source| {
                source["mcp_server"] == server
                    && source["project_id"] == project_id
                    && source["main_file"] == main
            })
            .ok_or_else(not_found)
    };
    let mut selected = exact_source(&settings).map_err(Ok)?;
    let payload = Map::from_iter([
        ("user_id".to_owned(), Value::from(owner_id)),
        ("tenant_id".to_owned(), Value::String(super::tenant_id_str(principal))),
        ("sources".to_owned(), json!([selected])),
    ]);
    let identities = routes
        .query("paper.document.resolve", payload)
        .await
        .map_err(Err)?;
    let identity = identities
        .as_array()
        .filter(|rows| rows.len() == 1)
        .and_then(|rows| rows[0].as_str())
        .filter(|id| is_lower_hex_len(id, 64))
        .ok_or_else(|| Ok(not_found()))?;
    selected["document_id"] = json!(identity);

    let updated = cas_update_conv_settings(routes, conv_id, owner_id, |current| {
        exact_source(current)?;
        current.insert("paperDocument".to_owned(), selected.clone());
        Ok(())
    })
    .await?;
    if updated.is_none() {
        return Err(Ok(not_found()));
    }
    let (persisted, _) = get_owned_conversation_settings(routes, conv_id, owner_id).await?;
    if persisted.get("paperDocument") != Some(&selected) || exact_source(&persisted).is_err() {
        return Err(Ok(PaperBuildErr::new(
            "source_conflict",
            "The saved paper selection changed; select the document again",
        )));
    }
    Ok(selected)
}

#[allow(clippy::too_many_arguments)]
async fn handle_document_open(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    if routes.store.bound_tofudb_tenant().is_some()
        && !paper_document_tenant_matches(routes, principal)
    {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("document_not_found", "Paper conversation is unavailable"),
            path,
            request_id,
        ));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conv_id", "document_id", "source"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = match parsed
        .get("conv_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 160)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: conv_id"),
                path,
                request_id,
            ));
        }
    };
    let req_doc_id = match parsed.get("document_id") {
        None => None,
        Some(Value::String(s)) if is_lower_hex_len(s, 64) => Some(s.clone()),
        _ => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: document_id"),
                path,
                request_id,
            ));
        }
    };
    let req_source = match parsed.get("source") {
        None => None,
        Some(v) => {
            if let Err(err) = validate_paper_document_v1(v) {
                return Some(build_failure_response(method, &err, path, request_id));
            }
            Some(v.clone())
        }
    };

    let (settings, _) = match get_owned_conversation_settings(routes, &conv_id, owner_id).await {
        Ok(pair) => pair,
        Err(Ok(berr)) => return Some(build_failure_response(method, &berr, path, request_id)),
        Err(Err(serr)) => {
            return Some(storage_build_failure_response(
                method, &serr, path, request_id,
            ));
        }
    };

    let effective_source = req_source
        .clone()
        .or_else(|| settings.get("paperDocument").cloned());

    let record_opt: Option<Map<String, Value>> = if let Some(ref doc_id) = req_doc_id {
        let mut q = Map::new();
        q.insert("user_id".to_owned(), Value::from(owner_id));
        q.insert("tenant_id".to_owned(), Value::String(super::tenant_id_str(principal)));
        q.insert("document_id".to_owned(), Value::String(doc_id.clone()));
        let rec = match routes.query("paper.document.get", q).await {
            Ok(Value::Object(obj)) => obj,
            Ok(_) => {
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new("document_not_found", "Paper document is unavailable"),
                    path,
                    request_id,
                ));
            }
            Err(err) => {
                return Some(storage_build_failure_response(
                    method, &err, path, request_id,
                ));
            }
        };
        if let Some(ref src) = req_source {
            let k1 = paper_source_binding_key(src);
            let k2 = rec.get("source").and_then(paper_source_binding_key);
            if k1.is_none() || k1 != k2 {
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new(
                        "document_not_found",
                        "Paper document does not match the requested source",
                    ),
                    path,
                    request_id,
                ));
            }
        }
        Some(rec)
    } else if let Some(ref src) = effective_source {
        if let Err(err) = validate_paper_document_v1(src) {
            return Some(build_failure_response(method, &err, path, request_id));
        }
        let mut q = Map::new();
        q.insert("user_id".to_owned(), Value::from(owner_id));
        q.insert("tenant_id".to_owned(), Value::String(super::tenant_id_str(principal)));
        q.insert("sources".to_owned(), Value::Array(vec![src.clone()]));
        let identity = match routes.query("paper.document.resolve", q).await {
            Ok(Value::Array(arr)) => arr.first().and_then(Value::as_str).map(str::to_owned),
            Ok(_) => None,
            Err(err) => {
                return Some(storage_build_failure_response(
                    method, &err, path, request_id,
                ));
            }
        };
        let Some(identity) = identity else {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"document": Value::Null}),
                request_id,
            ));
        };
        if let Some(src_doc_id) = src.get("document_id").and_then(Value::as_str) {
            if src_doc_id != identity {
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new(
                        "document_not_found",
                        "Paper document does not match the saved source",
                    ),
                    path,
                    request_id,
                ));
            }
        }
        let mut gq = Map::new();
        gq.insert("user_id".to_owned(), Value::from(owner_id));
        gq.insert("tenant_id".to_owned(), Value::String(super::tenant_id_str(principal)));
        gq.insert("document_id".to_owned(), Value::String(identity));
        match routes.query("paper.document.get", gq).await {
            Ok(Value::Object(obj)) => Some(obj),
            Ok(_) => None,
            Err(err) => {
                return Some(storage_build_failure_response(
                    method, &err, path, request_id,
                ));
            }
        }
    } else {
        let mut cq = Map::new();
        cq.insert("user_id".to_owned(), Value::from(owner_id));
        cq.insert("conversation_id".to_owned(), Value::String(conv_id));
        match routes.query("paper.document.current", cq).await {
            Ok(Value::Object(obj)) => Some(obj),
            Ok(_) => None,
            Err(err) => {
                return Some(storage_build_failure_response(
                    method, &err, path, request_id,
                ));
            }
        }
    };

    let Some(mut record) = record_opt else {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"document": Value::Null}),
            request_id,
        ));
    };
    let rec_source = record
        .get("source")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let src_kind = rec_source
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("");
    if src_kind == "research" {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new(
                "document_not_found",
                "Open this manuscript from its Research workspace",
            ),
            path,
            request_id,
        ));
    }
    let overleaf_source = src_kind == "overleaf";
    if overleaf_source {
        let authority_tenant = routes.store.bound_tenant_id().map(|id| id.to_string());
        let within_tenant = principal.is_some_and(|principal| {
            (principal.via_open_mode && principal.tenant_id.is_none())
                || principal.tenant_id == authority_tenant
        });
        let saved = settings.get("paperDocument");
        let retained_binding = saved.and_then(paper_source_binding_key);
        let saved_id = saved.and_then(|source| source.get("document_id"));
        if !within_tenant
            || retained_binding.is_none()
            || retained_binding != record.get("source").and_then(paper_source_binding_key)
            || saved_id.is_some_and(|id| record.get("document_id") != Some(id))
        {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new(
                    "document_not_found",
                    "Paper document does not match the saved source",
                ),
                path,
                request_id,
            ));
        }
    }
    let proj_root = rec_source
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    let remote_source = proj_root.starts_with("remote:");

    let can_compile = if overleaf_source || remote_source {
        false
    } else if !paper_references(&settings).iter().any(|r| r == proj_root) {
        false
    } else {
        let main_file = rec_source
            .get("main_file")
            .and_then(Value::as_str)
            .unwrap_or("");
        match paper_root_dir(proj_root).and_then(|root| paper_safe_path(&root, main_file)) {
            Ok(p) => p.is_file(),
            Err(_) => false,
        }
    };

    let receipt = record.remove("receipt").unwrap_or(Value::Null);
    let build = if let Some(rcpt_obj) = receipt.as_object() {
        let r_doc = rcpt_obj
            .get("document_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let r_bid = rcpt_obj
            .get("build_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        json!({
            "receipt": receipt,
            "superseded": false,
            "retained": true,
            "pdf_url": format!("/api/v1/paper/builds/{r_doc}/{r_bid}/artifacts/document.pdf"),
        })
    } else {
        Value::Null
    };
    record.insert("build".to_owned(), build);
    record.insert("can_compile".to_owned(), Value::Bool(can_compile));
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"document": Value::Object(record)}),
        request_id,
    ))
}

async fn cached_overleaf_catalog(
    routes: &NativeRoutes,
    principal: Option<&AuthContext>,
    settings: &Map<String, Value>,
) -> Option<Vec<Value>> {
    if !matches!(settings.get("mcpEnabled"), None | Some(Value::Bool(true)))
        || settings.get("paperOverleafSources")?.as_array()?.is_empty()
    {
        return None;
    }
    let principal = principal?.clone();
    let port = routes.task_execution()?.clone();
    tokio::task::spawn_blocking(move || port.mcp_catalog_snapshot(&principal))
        .await
        .ok()
        .flatten()
}

fn cached_overleaf_documents(settings: &Map<String, Value>, catalog: &[Value]) -> Vec<Value> {
    tofu_paper::overleaf_ops::discover_cached_overleaf_sources(
        &Value::Object(settings.clone()),
        catalog,
    )
    .map(|discovery| discovery.documents)
    .unwrap_or_default()
}

fn stale_paper_selection_diagnostic() -> Value {
    json!({
        "severity": "warning",
        "code": "selection_stale",
        "message": "Saved paper selection is unavailable; explicitly select a document",
        "file": "",
        "line": Value::Null,
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_document_discover(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    if !paper_document_tenant_matches(routes, principal) {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("document_not_found", "Paper conversation is unavailable"),
            path,
            request_id,
        ));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conv_id", "path", "project_root"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = match parsed
        .get("conv_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 160)
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: conv_id"),
                path,
                request_id,
            ));
        }
    };
    let req_path = match parsed.get("path") {
        None => ".".to_owned(),
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 1024 => s.clone(),
        _ => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: path"),
                path,
                request_id,
            ));
        }
    };
    let req_root = match parsed.get("project_root") {
        None => None,
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 4096 => Some(s.clone()),
        _ => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: project_root"),
                path,
                request_id,
            ));
        }
    };

    let (settings, _) = match get_owned_conversation_settings(routes, &conv_id, owner_id).await {
        Ok(pair) => pair,
        Err(Ok(berr)) => return Some(build_failure_response(method, &berr, path, request_id)),
        Err(Err(serr)) => {
            return Some(storage_build_failure_response(
                method, &serr, path, request_id,
            ));
        }
    };

    let catalog = cached_overleaf_catalog(routes, principal, &settings).await;
    let overleaf_documents = catalog
        .map(|catalog| cached_overleaf_documents(&settings, &catalog))
        .unwrap_or_default();
    let scan_result = if !overleaf_documents.is_empty()
        && req_root.is_none()
        && paper_references(&settings).is_empty()
    {
        Ok((Vec::new(), Vec::new()))
    } else {
        let scan_settings = settings.clone();
        tokio::task::spawn_blocking(move || {
            scan_local_paper_documents(&scan_settings, req_root.as_deref(), &req_path)
        })
        .await
        .unwrap_or_else(|_| {
            Err(PaperBuildErr::new(
                "discovery_scan",
                "Paper source scan failed; results are incomplete",
            ))
        })
    };

    let (mut documents, mut diagnostics) = match scan_result {
        Ok(pair) => pair,
        Err(berr) => return Some(build_failure_response(method, &berr, path, request_id)),
    };
    let mut selected: Option<Value> = None;
    if let Some(saved) = settings.get("paperDocument") {
        let sel_res: Result<Value, PaperBuildErr> = (|| {
            validate_paper_document_v1(saved)?;
            let saved_obj = saved.as_object().ok_or_else(|| {
                PaperBuildErr::new("selection_stale", "Saved paper selection is unavailable")
            })?;
            if saved_obj.get("source").and_then(Value::as_str) == Some("overleaf") {
                let saved_key = paper_source_binding_key(saved);
                return overleaf_documents
                    .iter()
                    .find(|source| paper_source_binding_key(source) == saved_key)
                    .cloned()
                    .ok_or_else(|| {
                        PaperBuildErr::new("selection_stale", "Saved Overleaf project is unavailable")
                    });
            }
            let pr = saved_obj
                .get("project_root")
                .and_then(Value::as_str)
                .unwrap_or("");
            let p = saved_obj.get("path").and_then(Value::as_str).unwrap_or("");
            let mf = saved_obj.get("main_file").and_then(Value::as_str);
            validated_local_selection(&settings, pr, p, mf)
        })();
        match sel_res {
            Ok(doc) => selected = Some(doc),
            Err(_) => diagnostics.push(stale_paper_selection_diagnostic()),
        }
    }
    documents.extend(overleaf_documents);

    if !documents.is_empty() {
        let mut rq = Map::new();
        rq.insert("user_id".to_owned(), Value::from(owner_id));
        rq.insert("tenant_id".to_owned(), Value::String(super::tenant_id_str(principal)));
        rq.insert("sources".to_owned(), Value::Array(documents.clone()));
        match routes.query("paper.document.resolve", rq).await {
            Ok(Value::Array(identities)) if identities.len() == documents.len() => {
                for (doc, id_val) in documents.iter_mut().zip(identities) {
                    if let (Some(obj), Some(id_str)) = (doc.as_object_mut(), id_val.as_str()) {
                        if !id_str.is_empty() {
                            obj.insert("document_id".to_owned(), Value::String(id_str.to_owned()));
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                return Some(storage_build_failure_response(
                    method, &err, path, request_id,
                ));
            }
        }
    }

    // Offer only Overleaf sources that the document repository can reopen.
    documents.retain(|document| {
        document["source"] != "overleaf"
            || document["document_id"]
                .as_str()
                .is_some_and(|id| is_lower_hex_len(id, 64))
    });

    if let Some(ref sel) = selected {
        if let Some(sel_key) = paper_source_binding_key(sel) {
            let matched = documents
                .iter()
                .find(|d| paper_source_binding_key(d).as_deref() == Some(sel_key.as_str()));
            if sel["source"] == "overleaf" {
                let saved_id = settings
                    .get("paperDocument")
                    .and_then(|saved| saved.get("document_id"));
                selected = matched
                    .filter(|doc| saved_id.is_none_or(|id| doc.get("document_id") == Some(id)))
                    .cloned();
                if selected.is_none() {
                    diagnostics.push(stale_paper_selection_diagnostic());
                }
            } else if let Some(matched) = matched {
                selected = Some(matched.clone());
            }
        }
    } else if !settings.contains_key("paperDocument")
        && documents.len() == 1
        && documents[0]["source"] == "local"
        && diagnostics.is_empty()
    {
        selected = Some(documents[0].clone());
    }

    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "documents": documents,
            "selected": selected.unwrap_or(Value::Null),
            "diagnostics": diagnostics,
            "overleaf_servers": [],
        }),
        request_id,
    ))
}

fn paper_build_cache_entry_exists(
    routes: &NativeRoutes,
    owner_id: i64,
    document_id: &str,
    build_id: &str,
) -> bool {
    let cache_root = routes.data_dir().join("cache").join("paper-builds");
    if !cache_root.exists() {
        return false;
    }
    cache_root
        .join("builds")
        .join(owner_id.to_string())
        .join(document_id)
        .join(build_id)
        .exists()
        || cache_root
            .join(owner_id.to_string())
            .join(document_id)
            .join(build_id)
            .exists()
}

#[allow(clippy::too_many_arguments)]
async fn handle_build_viewers(
    routes: &NativeRoutes,
    document_id: &str,
    build_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["operation", "viewer_id"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let viewer_id = match parsed
        .get("viewer_id")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_len(s, 32))
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: viewer_id"),
                path,
                request_id,
            ));
        }
    };
    let operation = match parsed
        .get("operation")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "retain" | "renew" | "release"))
    {
        Some(s) => s.to_owned(),
        None => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_contract", "Invalid paper build field: operation"),
                path,
                request_id,
            ));
        }
    };

    let cmd_id = format!(
        "paper.artifact.lease:{}",
        random_hex(16).unwrap_or_else(|_| now_millis().to_string())
    );
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    payload.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
    payload.insert("lease_id".to_owned(), Value::String(viewer_id));
    payload.insert("operation".to_owned(), Value::String(operation.clone()));

    match routes
        .command("paper.artifact.lease", payload, Some(cmd_id))
        .await
    {
        Ok(Value::Object(obj)) if obj.contains_key("receipt") => {
            let retained = obj
                .get("retained")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let expires = if retained {
                PAPER_VIEWER_LEASE_SECONDS
            } else {
                0
            };
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"retained": retained, "expires_in_seconds": expires}),
                request_id,
            ))
        }
        Ok(_) => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                let retained = operation == "retain";
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "retained": retained,
                        "expires_in_seconds": if retained {
                            PAPER_VIEWER_LEASE_SECONDS
                        } else {
                            0
                        },
                    }),
                    request_id,
                ));
            }
            if operation == "retain" {
                Some(build_failure_response(
                    method,
                    &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                    path,
                    request_id,
                ))
            } else {
                Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"retained": false, "expires_in_seconds": 0}),
                    request_id,
                ))
            }
        }
        Err(err) if err.code == "database_not_found" => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                let retained = operation == "retain";
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "retained": retained,
                        "expires_in_seconds": if retained {
                            PAPER_VIEWER_LEASE_SECONDS
                        } else {
                            0
                        },
                    }),
                    request_id,
                ));
            }
            if operation == "retain" {
                Some(build_failure_response(
                    method,
                    &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                    path,
                    request_id,
                ))
            } else {
                Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"retained": false, "expires_in_seconds": 0}),
                    request_id,
                ))
            }
        }
        Err(err) => Some(storage_build_failure_response(
            method, &err, path, request_id,
        )),
    }
}

enum ParsedByteRange {
    None,
    Satisfiable(usize, usize), // inclusive [start, end_exclusive)
    Unsatisfiable,
}

fn parse_single_byte_range(header_val: &str, total_size: usize) -> ParsedByteRange {
    let trimmed = header_val.trim();
    let Some(rest) = trimmed
        .strip_prefix("bytes=")
        .or_else(|| trimmed.strip_prefix("BYTES="))
    else {
        return ParsedByteRange::None;
    };
    let spec = rest.trim();
    if spec.is_empty() || spec.contains(',') {
        // Multi-range requests fall back to full 200 (RFC 9110 §14.1.2).
        return ParsedByteRange::None;
    }
    let Some((raw_start, raw_end)) = spec.split_once('-') else {
        return ParsedByteRange::None;
    };
    let raw_start = raw_start.trim();
    let raw_end = raw_end.trim();
    if total_size == 0 {
        return ParsedByteRange::Unsatisfiable;
    }
    if raw_start.is_empty() {
        let Ok(suffix) = raw_end.parse::<usize>() else {
            return ParsedByteRange::None;
        };
        if suffix == 0 {
            return ParsedByteRange::Unsatisfiable;
        }
        let start = total_size.saturating_sub(suffix);
        return ParsedByteRange::Satisfiable(start, total_size);
    }
    let Ok(start) = raw_start.parse::<usize>() else {
        return ParsedByteRange::None;
    };
    if start >= total_size {
        return ParsedByteRange::Unsatisfiable;
    }
    if raw_end.is_empty() {
        return ParsedByteRange::Satisfiable(start, total_size);
    }
    let Ok(end_inclusive) = raw_end.parse::<usize>() else {
        return ParsedByteRange::None;
    };
    if end_inclusive < start {
        return ParsedByteRange::None;
    }
    let end_exclusive = (end_inclusive.saturating_add(1)).min(total_size);
    ParsedByteRange::Satisfiable(start, end_exclusive)
}

#[allow(clippy::too_many_arguments)]
async fn handle_build_artifact(
    routes: &NativeRoutes,
    document_id: &str,
    build_id: &str,
    name: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    let content_type = match name {
        "document.pdf" => "application/pdf",
        "document.synctex.gz" => "application/gzip",
        "build.log" => "text/plain; charset=utf-8",
        "sources.json" => "application/json",
        _ => {
            return Some(v4_not_found(
                method,
                "paper_build_unavailable",
                path,
                request_id,
            ));
        }
    };

    let lease_id = random_hex(16).unwrap_or_else(|_| format!("{:032x}", now_millis()));
    let retain_cmd_id = format!(
        "paper.artifact.lease:{}",
        random_hex(16).unwrap_or_else(|_| lease_id.clone())
    );
    let mut lease_payload = Map::new();
    lease_payload.insert("user_id".to_owned(), Value::from(owner_id));
    lease_payload.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    lease_payload.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
    lease_payload.insert("lease_id".to_owned(), Value::String(lease_id.clone()));
    lease_payload.insert("operation".to_owned(), Value::String("retain".to_owned()));

    let held = match routes
        .command("paper.artifact.lease", lease_payload, Some(retain_cmd_id))
        .await
    {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new(
                        "build_lease_unavailable",
                        "The retained build lease is unavailable",
                    ),
                    path,
                    request_id,
                ));
            }
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                path,
                request_id,
            ));
        }
        Err(err) if err.code == "database_not_found" => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new(
                        "build_lease_unavailable",
                        "The retained build lease is unavailable",
                    ),
                    path,
                    request_id,
                ));
            }
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                path,
                request_id,
            ));
        }
        Err(err) => {
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };

    async fn release_lease(
        routes: &NativeRoutes,
        owner_id: i64,
        doc: String,
        bid: String,
        lid: String,
    ) {
        let mut rel = Map::new();
        rel.insert("user_id".to_owned(), Value::from(owner_id));
        rel.insert("document_id".to_owned(), Value::String(doc));
        rel.insert("build_id".to_owned(), Value::String(bid));
        rel.insert("lease_id".to_owned(), Value::String(lid));
        rel.insert("operation".to_owned(), Value::String("release".to_owned()));
        let cid = format!(
            "paper.artifact.lease:{}",
            random_hex(16).unwrap_or_else(|_| now_millis().to_string())
        );
        let _ = routes.command("paper.artifact.lease", rel, Some(cid)).await;
    }

    let Some(receipt) = held.get("receipt").and_then(Value::as_object) else {
        release_lease(
            routes,
            owner_id,
            document_id.to_owned(),
            build_id.to_owned(),
            lease_id,
        )
        .await;
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: receipt"),
            path,
            request_id,
        ));
    };
    let receipt_owner = receipt.get("owner_user_id").and_then(Value::as_i64);
    let receipt_doc = receipt.get("document_id").and_then(Value::as_str);
    let receipt_bid = receipt.get("build_id").and_then(Value::as_str);
    if receipt_owner != Some(owner_id)
        || receipt_doc != Some(document_id)
        || receipt_bid != Some(build_id)
    {
        release_lease(
            routes,
            owner_id,
            document_id.to_owned(),
            build_id.to_owned(),
            lease_id,
        )
        .await;
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new(
                "build_identity",
                "Retained receipt belongs to a different build",
            ),
            path,
            request_id,
        ));
    }

    let artifacts = receipt
        .get("artifacts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut first_seq: usize = 0;
    let mut found_meta: Option<(String, usize)> = None;
    for art in &artifacts {
        let Some(aobj) = art.as_object() else {
            continue;
        };
        let aname = aobj.get("name").and_then(Value::as_str).unwrap_or("");
        let asize = aobj.get("size_bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
        if aname == name {
            let asha = aobj
                .get("sha256")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            found_meta = Some((asha, asize));
            break;
        }
        first_seq += asize.div_ceil(PAPER_RETAINED_CHUNK_BYTES);
    }

    let Some((sha256, total_size)) = found_meta else {
        release_lease(
            routes,
            owner_id,
            document_id.to_owned(),
            build_id.to_owned(),
            lease_id,
        )
        .await;
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_not_found", "Paper artifact is unavailable"),
            path,
            request_id,
        ));
    };

    let etag_header = format!("\"{sha256}\"");
    if if_none_match_matches(headers, &sha256, false) {
        release_lease(
            routes,
            owner_id,
            document_id.to_owned(),
            build_id.to_owned(),
            lease_id,
        )
        .await;
        let resp = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(ETAG, etag_header)
            .header(CACHE_CONTROL, "private, max-age=0, must-revalidate")
            .header(ACCEPT_RANGES, "bytes")
            .header("X-Content-Type-Options", "nosniff")
            .header("X-Artifact-SHA256", &sha256)
            .header("X-Request-Id", request_id)
            .body(
                Full::new(Bytes::new())
                    .map_err(|never| match never {})
                    .boxed(),
            )
            .unwrap_or_else(|_| v4_internal_error(method, "response error", path, request_id));
        return Some(resp);
    }

    // Honor If-Range (exact strong ETag match only; mismatch ignores Range).
    let range_allowed = match headers.get("if-range").and_then(|v| v.to_str().ok()) {
        None => true,
        Some(ir) => ir.trim() == etag_header,
    };
    let (status, begin, end) = if range_allowed {
        match headers
            .get("range")
            .and_then(|v| v.to_str().ok())
            .map(|r| parse_single_byte_range(r, total_size))
        {
            None | Some(ParsedByteRange::None) => (StatusCode::OK, 0usize, total_size),
            Some(ParsedByteRange::Satisfiable(b, e)) => (StatusCode::PARTIAL_CONTENT, b, e),
            Some(ParsedByteRange::Unsatisfiable) => {
                release_lease(
                    routes,
                    owner_id,
                    document_id.to_owned(),
                    build_id.to_owned(),
                    lease_id,
                )
                .await;
                let mut resp = crate::routes::v4_problem(
                    method,
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    "http_error",
                    "Requested Range Not Satisfiable",
                    "The server cannot provide the requested range.",
                    path,
                    request_id,
                );
                if let Ok(cr) = HeaderValue::from_str(&format!("bytes */{total_size}")) {
                    resp.headers_mut().insert(CONTENT_RANGE, cr);
                }
                if let Ok(et) = HeaderValue::from_str(&etag_header) {
                    resp.headers_mut().insert(ETAG, et);
                }
                resp.headers_mut()
                    .insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                if let Ok(sh) = HeaderValue::from_str(&sha256) {
                    resp.headers_mut().insert(
                        http::header::HeaderName::from_static("x-artifact-sha256"),
                        sh,
                    );
                }
                return Some(resp);
            }
        }
    } else {
        (StatusCode::OK, 0usize, total_size)
    };

    let want_len = end.saturating_sub(begin);
    let mut out_bytes = Vec::new();
    if *method != Method::HEAD && want_len > 0 {
        out_bytes.reserve(want_len);
        let first_chunk = begin / PAPER_RETAINED_CHUNK_BYTES;
        let last_chunk = (end - 1) / PAPER_RETAINED_CHUNK_BYTES;
        for chunk_idx in first_chunk..=last_chunk {
            let mut rq = Map::new();
            rq.insert("user_id".to_owned(), Value::from(owner_id));
            rq.insert(
                "document_id".to_owned(),
                Value::String(document_id.to_owned()),
            );
            rq.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
            rq.insert("lease_id".to_owned(), Value::String(lease_id.clone()));
            rq.insert(
                "sequence".to_owned(),
                Value::from((first_seq + chunk_idx) as i64),
            );
            let chunk_val = match routes.query("paper.artifact.read", rq).await {
                Ok(v) => v,
                Err(err) => {
                    release_lease(
                        routes,
                        owner_id,
                        document_id.to_owned(),
                        build_id.to_owned(),
                        lease_id,
                    )
                    .await;
                    return Some(storage_build_failure_response(
                        method, &err, path, request_id,
                    ));
                }
            };
            let Some(b64) = chunk_val.get("data").and_then(Value::as_str) else {
                release_lease(
                    routes,
                    owner_id,
                    document_id.to_owned(),
                    build_id.to_owned(),
                    lease_id,
                )
                .await;
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new("artifact_changed", "Retained paper chunk is invalid"),
                    path,
                    request_id,
                ));
            };
            let Some(decoded) = decode_standard_base64(b64) else {
                release_lease(
                    routes,
                    owner_id,
                    document_id.to_owned(),
                    build_id.to_owned(),
                    lease_id,
                )
                .await;
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new("artifact_changed", "Retained paper chunk is invalid"),
                    path,
                    request_id,
                ));
            };
            let expected_chunk_len =
                PAPER_RETAINED_CHUNK_BYTES.min(total_size - chunk_idx * PAPER_RETAINED_CHUNK_BYTES);
            if decoded.len() != expected_chunk_len {
                release_lease(
                    routes,
                    owner_id,
                    document_id.to_owned(),
                    build_id.to_owned(),
                    lease_id,
                )
                .await;
                return Some(build_failure_response(
                    method,
                    &PaperBuildErr::new(
                        "artifact_changed",
                        "Retained paper chunk has an invalid length",
                    ),
                    path,
                    request_id,
                ));
            }
            let chunk_start = chunk_idx * PAPER_RETAINED_CHUNK_BYTES;
            let slice_lo = begin.saturating_sub(chunk_start);
            let slice_hi = (end - chunk_start).min(decoded.len());
            out_bytes.extend_from_slice(&decoded[slice_lo..slice_hi]);
        }
    }

    release_lease(
        routes,
        owner_id,
        document_id.to_owned(),
        build_id.to_owned(),
        lease_id,
    )
    .await;

    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .header(CONTENT_LENGTH, want_len.to_string())
        .header(ETAG, etag_header)
        .header(CACHE_CONTROL, "private, max-age=0, must-revalidate")
        .header(ACCEPT_RANGES, "bytes")
        .header("X-Content-Type-Options", "nosniff")
        .header("X-Artifact-SHA256", &sha256)
        .header("X-Request-Id", request_id);
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(
            CONTENT_RANGE,
            format!("bytes {begin}-{}/{total_size}", end - 1),
        );
    }
    let body_stream = if *method == Method::HEAD {
        Full::new(Bytes::new())
            .map_err(|never| match never {})
            .boxed()
    } else {
        Full::new(Bytes::from(out_bytes))
            .map_err(|never| match never {})
            .boxed()
    };
    Some(
        builder
            .body(body_stream)
            .unwrap_or_else(|_| v4_internal_error(method, "response error", path, request_id)),
    )
}

// ── Wave 6 Paper Poll/Abort/Lookup, PDF Translate Status & SyncTeX/Layout ──

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_paper_poll_idle(
    _has_recent_start: bool,
    require_task_id: bool,
    not_found_msg: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tid = query_param(query, "task_id")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if require_task_id && tid.is_empty() {
        return Some(v4_bad_request(method, "task_id required", path, request_id));
    }
    if !tid.is_empty() {
        if let Some(task) = crate::routes::paper_pipeline::get_paper_task(
            owner_id,
            &crate::routes::tenant_id_str(principal),
            &tid,
        ) {
            return Some(v4_json_response(method, StatusCode::OK, &task, request_id));
        }
    }
    Some(v4_not_found(method, not_found_msg, path, request_id))
}

async fn handle_paper_task_stop(
    kind: crate::routes::paper_pipeline::CancellablePaperKind,
    task_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    use crate::routes::paper_pipeline::{stop_paper_task, CancellablePaperKind, PaperTaskStop};
    if *method != Method::POST {
        return None;
    }
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant = crate::routes::tenant_id_str(principal);
    let (terminal, unavailable) = match kind {
        CancellablePaperKind::Report => ("Paper report has already finished", "Paper report stop could not be confirmed"),
        CancellablePaperKind::Podcast => ("Paper podcast can no longer be stopped", "Paper podcast stop could not be confirmed"),
    };
    Some(match stop_paper_task(owner_id, &tenant, task_id, kind).await {
        PaperTaskStop::Confirmed => v4_json_response(
            method, StatusCode::OK, &json!({"aborted":true,"task_id":task_id}), request_id,
        ),
        PaperTaskStop::NotFound => v4_not_found(method, "not_found", path, request_id),
        PaperTaskStop::Terminal => crate::routes::v4_status_problem(
            method, StatusCode::CONFLICT, terminal, path, request_id,
        ),
        PaperTaskStop::Unavailable => crate::routes::v4_status_problem(
            method, StatusCode::SERVICE_UNAVAILABLE, unavailable, path, request_id,
        ),
    })
}

fn handle_paper_abort_idle(
    _has_recent_start: bool,
    _personal_only_404: bool,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if let Some(seg) = path.rsplit('/').nth(1) {
        if crate::routes::paper_pipeline::abort_paper_task(owner_id, seg) {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "aborted": true, "task_id": seg }),
                request_id,
            ));
        }
    }
    Some(v4_not_found(method, "not_found", path, request_id))
}

async fn handle_translate_pdf_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "tenant_id".to_owned(),
        Value::String(crate::routes::tenant_id_str(principal)),
    );
    let row = match routes.query("model_routing.get", payload).await {
        Ok(val) => val,
        Err(error) => {
            return Some(v4_storage_problem(method, &error, path, request_id, false));
        }
    };
    let has_providers = match row.as_object() {
        None => false,
        Some(obj) => match obj.get("document").and_then(|d| d.get("providers")) {
            Some(Value::Array(arr)) => !arr.is_empty(),
            Some(Value::Object(map)) => !map.is_empty(),
            Some(Value::Null) | None => false,
            _ => true,
        },
    };
    if has_providers {
        return None;
    }
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "configured": false,
            "reason": "no_text_model_transport",
        }),
        request_id,
    ))
}

fn handle_translate_lookup(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["lang", "paper_hash"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let phash = parsed
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let lang = parsed
        .get("lang")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if phash.is_empty() || lang.is_empty() {
        return Some(v4_bad_request(
            method,
            "paper_hash and lang required",
            path,
            request_id,
        ));
    }
    if routes.has_recent_paper_translate_start() {
        return None;
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"ok": false}),
        request_id,
    ))
}

async fn paper_has_any_report(routes: &NativeRoutes, owner_id: i64, phash: &str) -> bool {
    for lang in ["zh", "en"] {
        let mut payload = Map::new();
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        payload.insert("paper_hash".to_owned(), Value::String(phash.to_owned()));
        payload.insert("lang".to_owned(), Value::String(lang.to_owned()));
        if let Ok(Value::Object(row)) = routes.query("paper.report.get", payload).await {
            if row
                .get("report")
                .and_then(Value::as_str)
                .is_some_and(|r| !r.is_empty())
            {
                return true;
            }
        }
    }
    false
}

async fn handle_report_lookup(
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
        Some(&["include_cache", "lang", "paper_hash", "paper_text"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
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
    let include_cache = parsed.get("include_cache").and_then(Value::as_bool) == Some(true);
    if phash.is_empty() {
        let paper_text = parsed
            .get("paper_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !include_cache || paper_text.is_empty() {
            return Some(v4_bad_request(
                method,
                "paper_hash required",
                path,
                request_id,
            ));
        }
        phash = paper_text_hash(paper_text);
    }
    let tenant = crate::routes::tenant_id_str(principal);
    if let Some(task) = crate::routes::paper_pipeline::lookup_paper_report_task(
        owner_id,
        &tenant,
        &phash,
        &lang,
        include_cache,
    ) {
        return Some(v4_json_response(method, StatusCode::OK, &task, request_id));
    }
    if include_cache {
        let fallback_lang = match lang.as_str() {
            "en" => Some("zh"),
            "zh" => Some("en"),
            _ => None,
        };
        if let Some(report) =
            reopen_paper_report(routes, owner_id, &phash, &lang, fallback_lang).await
        {
            return Some(v4_json_response(
                method,
                StatusCode::OK,
                &report,
                request_id,
            ));
        }
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"ok": false}),
        request_id,
    ))
}

async fn handle_podcast_lookup(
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
    let parsed = match parse_json_body(body, headers, false, false, None) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let mut phash = parsed
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if !phash.is_empty() && !is_safe_hash_dir(&phash) {
        phash.clear();
    }
    if phash.is_empty() {
        let paper_text = parsed
            .get("paper_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !paper_text.is_empty() {
            phash = paper_text_hash(paper_text);
        }
    }
    if phash.is_empty() {
        return Some(v4_bad_request(
            method,
            "paper_hash or paper_text required",
            path,
            request_id,
        ));
    }
    let mode = parsed
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("short");
    let lang = parsed
        .get("lang")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("zh");
    if mode != "short" && mode != "full" {
        return Some(v4_bad_request(
            method,
            &format!("unknown mode: {mode}"),
            path,
            request_id,
        ));
    }
    if lang != "zh" && lang != "en" {
        return Some(v4_bad_request(
            method,
            &format!("unsupported lang: {lang}"),
            path,
            request_id,
        ));
    }
    let voice = parsed
        .get("voice")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|voice| !voice.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| podcast_default_voice(routes));
    if let Some(task) = crate::routes::paper_pipeline::podcast::find_live(
        owner_id, &crate::routes::tenant_id_str(principal), &phash, mode, lang, &voice,
    ) {
        return Some(v4_json_response(method, StatusCode::OK, &task, request_id));
    }
    let raw = match routes
        .query(
            "paper.podcast.get",
            Map::from_iter([
                ("user_id".into(), json!(owner_id)),
                ("paper_hash".into(), json!(phash)),
                ("mode".into(), json!(mode)),
                ("lang".into(), json!(lang)),
                ("voice".into(), json!(voice)),
            ]),
        )
        .await
    {
        Ok(row) => row,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let status = raw["status"].as_str().unwrap_or("");
    let reply = if let Some(row) = raw
        .as_object()
        .filter(|_| matches!(status, "done" | "script_only"))
    {
        let mut data = cached_podcast_view(routes, owner_id, &phash, mode, lang, &voice, row);
        data["found"] = json!(true);
        data["cached"] = json!(true);
        data["status"] = json!(status);
        data["model"] = json!(row.get("model").and_then(Value::as_str).unwrap_or(""));
        data
    } else {
        let mut report_available = false;
        for report_lang in ["en", "zh"] {
            let report = routes
                .query(
                    "paper.report.reopen",
                    Map::from_iter([
                        ("user_id".into(), json!(owner_id)),
                        ("paper_hash".into(), json!(phash)),
                        ("preferred_lang".into(), json!(report_lang)),
                    ]),
                )
                .await;
            match report {
                Ok(row)
                    if row["report"]["report"]
                        .as_str()
                        .is_some_and(|body| !body.is_empty()) =>
                {
                    report_available = true;
                    break;
                }
                Ok(_) => {}
                Err(error) => {
                    return Some(v4_storage_problem(method, &error, path, request_id, false))
                }
            }
        }
        if status == "interrupted" {
            json!({"found":true,"interrupted":true,"report_available":report_available})
        } else {
            let tenant = crate::routes::tenant_id_str(principal);
            match podcast_tts_models(routes, owner_id, &tenant).await {
                Ok(models) => {
                    json!({"found":false,"report_available":report_available,"tts_available":!models.is_empty()})
                }
                Err(error) => {
                    return Some(v4_storage_problem(method, &error, path, request_id, false))
                }
            }
        }
    };
    Some(v4_json_response(method, StatusCode::OK, &reply, request_id))
}

async fn handle_video_lookup(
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
    if phash.is_empty() {
        return Some(v4_bad_request(
            method,
            "paper_hash is required",
            path,
            request_id,
        ));
    }
    if let Some(task) = crate::routes::paper_pipeline::lookup_paper_task(owner_id, "video", &phash)
    {
        return Some(v4_conditional_read_response(
            method, headers, &task, request_id,
        ));
    }

    // Check on-disk motion_videos/jobs/*/job.json for any matching owner manifest.
    let motion_dir = std::env::var("TOFU_MOTION_VIDEO_DIR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| routes.data_dir().join("motion_videos"));
    let jobs_dir = motion_dir.join("jobs");
    let phash_check = phash.clone();
    let disk_match = tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(&jobs_dir) else {
            return None;
        };
        for entry in entries.flatten() {
            let manifest_path = entry.path().join("job.json");
            let Ok(text) = std::fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if m.get("paper_hash").and_then(Value::as_str) == Some(phash_check.as_str())
                && m.get("user_id").and_then(Value::as_i64) == Some(owner_id)
            {
                return Some(Value::Object(m));
            }
        }
        None
    })
    .await
    .unwrap_or(None);
    if let Some(job) = disk_match {
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "ok": true,
                "found": true,
                "job": job,
                "report_available": paper_has_any_report(routes, owner_id, &phash).await,
            }),
            request_id,
        ));
    }

    let has_rep = paper_has_any_report(routes, owner_id, &phash).await;
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "ok": true,
            "found": false,
            "report_available": has_rep,
        }),
        request_id,
    ))
}

fn handle_recommend_abort(
    _routes: &NativeRoutes,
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
    let parsed = match parse_json_body(body, headers, false, false, Some(&["task_id"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let tid = parsed
        .get("task_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if tid.is_empty() {
        return Some(v4_bad_request(method, "task_id required", path, request_id));
    }
    if crate::routes::paper_pipeline::abort_paper_task(owner_id, tid) {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "aborted": true, "task_id": tid }),
            request_id,
        ));
    }
    Some(v4_not_found(method, "task not found", path, request_id))
}

// ── Retained Paper Build SyncTeX + Layout (zero external crates) ─────

const TEX_PT_TO_BP: f64 = 72.0 / 72.27;
const ONE_INCH_PT: f64 = 72.27;
const SP_TO_BP: f64 = (72.0 / 72.27) / 65536.0;
const BODY_BOTTOM_EPS_BP: f64 = 3.0;
const MAX_SYNCTEX_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone)]
struct SyncTexBox {
    page: i64,
    v: f64,
    h: f64,
    width: f64,
    height: f64,
}

struct ParsedSyncTex {
    inputs: HashMap<i64, String>,
    by_line: HashMap<(i64, i64), SyncTexBox>,
    hbox_last_by_line: HashMap<(i64, i64), SyncTexBox>,
    lines_by_tag: HashMap<i64, Vec<i64>>,
    page_bottoms: HashMap<i64, f64>,
    page_box_vs: HashMap<i64, Vec<f64>>,
    max_page: i64,
}

fn parse_synctex_box_line(line: &str) -> Option<(i64, i64, i64, i64, i64, i64, i64)> {
    let bytes = line.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b'(' | b'[' | b'h' | b'v') {
        return None;
    }
    let rest = &line[1..];
    let (head, rest2) = rest.split_once(':')?;
    let (tag_s, ln_s) = head.split_once(',')?;
    let (hv_part, whd_part) = rest2.split_once(':')?;
    let (h_s, v_s) = hv_part.split_once(',')?;
    let mut whd_iter = whd_part.split(',');
    let w_s = whd_iter.next()?;
    let ht_s = whd_iter.next()?;
    let d_tail = whd_iter.next()?;
    let d_end = d_tail
        .bytes()
        .enumerate()
        .take_while(|&(i, b)| (i == 0 && b == b'-') || b.is_ascii_digit())
        .last()
        .map(|(i, _)| i + 1)?;
    let d_s = &d_tail[..d_end];
    Some((
        tag_s.parse().ok()?,
        ln_s.parse().ok()?,
        h_s.parse().ok()?,
        v_s.parse().ok()?,
        w_s.parse().ok()?,
        ht_s.parse().ok()?,
        d_s.parse().ok()?,
    ))
}

fn parse_synctex_raw(raw: &str) -> ParsedSyncTex {
    let mut inputs: HashMap<i64, String> = HashMap::new();
    let mut by_line: HashMap<(i64, i64), SyncTexBox> = HashMap::new();
    let mut hbox_last_by_line: HashMap<(i64, i64), SyncTexBox> = HashMap::new();
    let mut lines_by_tag: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut page_bottoms: HashMap<i64, f64> = HashMap::new();
    let mut page_box_vs: HashMap<i64, Vec<f64>> = HashMap::new();
    let mut page: Option<i64> = None;
    let mut max_page: i64 = 0;

    for raw_line in raw.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        let Some(first) = line.as_bytes().first().copied() else {
            continue;
        };
        match first {
            b'I' => {
                if let Some(rest) = line.strip_prefix("Input:") {
                    if let Some((tag_s, label)) = rest.split_once(':') {
                        if let Ok(tag) = tag_s.parse::<i64>() {
                            inputs.insert(tag, label.trim().to_owned());
                        }
                    }
                }
                continue;
            }
            b'{' => {
                let num = line[1..].trim();
                if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(p) = num.parse::<i64>() {
                        page = Some(p);
                        if p > max_page {
                            max_page = p;
                        }
                    }
                }
                continue;
            }
            b'}' => {
                page = None;
                continue;
            }
            _ => {}
        }
        let Some(cur_page) = page else {
            continue;
        };
        let Some((tag, ln, h_sp, v_sp, w_sp, ht_sp, d_sp)) = parse_synctex_box_line(line) else {
            continue;
        };
        let v_bp = ((v_sp + d_sp) as f64) * SP_TO_BP;
        let rec = SyncTexBox {
            page: cur_page,
            v: v_bp,
            h: (h_sp as f64) * SP_TO_BP,
            width: (w_sp as f64) * SP_TO_BP,
            height: ((ht_sp + d_sp) as f64) * SP_TO_BP,
        };
        let key = (tag, ln);
        if let std::collections::hash_map::Entry::Vacant(e) = by_line.entry(key) {
            e.insert(rec.clone());
            lines_by_tag.entry(tag).or_default().push(ln);
        }
        if first == b'(' || first == b'h' {
            hbox_last_by_line.insert(key, rec);
        }
        if first != b'[' {
            let entry = page_bottoms.entry(cur_page).or_insert(f64::NEG_INFINITY);
            if v_bp > *entry {
                *entry = v_bp;
            }
            page_box_vs.entry(cur_page).or_default().push(v_bp);
        }
    }
    for lines in lines_by_tag.values_mut() {
        lines.sort_unstable();
    }
    ParsedSyncTex {
        inputs,
        by_line,
        hbox_last_by_line,
        lines_by_tag,
        page_bottoms,
        page_box_vs,
        max_page,
    }
}

impl ParsedSyncTex {
    fn box_for_line(&self, tag: i64, line: i64) -> Option<&SyncTexBox> {
        self.hbox_last_by_line
            .get(&(tag, line))
            .or_else(|| self.by_line.get(&(tag, line)))
    }

    fn body_bottom_on_page(&self, page: i64, text_bottom: Option<f64>) -> Option<f64> {
        let vs = self.page_box_vs.get(&page)?;
        if vs.is_empty() {
            return self.page_bottoms.get(&page).copied();
        }
        match text_bottom {
            None => vs.iter().copied().reduce(f64::max),
            Some(tb) => vs
                .iter()
                .copied()
                .filter(|&v| v <= tb + BODY_BOTTOM_EPS_BP)
                .reduce(f64::max),
        }
    }

    fn tags_for_label(&self, label: &str) -> Vec<i64> {
        let norm = |s: &str| -> String {
            s.replace("/./", "/")
                .trim_start_matches(['.', '/'])
                .to_owned()
        };
        let target = norm(label);
        let mut tags: Vec<i64> = self
            .inputs
            .iter()
            .filter_map(|(&t, p)| (norm(p) == target).then_some(t))
            .collect();
        if tags.is_empty() {
            let base = target.rsplit('/').next().unwrap_or(&target);
            tags = self
                .inputs
                .iter()
                .filter_map(|(&t, p)| {
                    let np = norm(p);
                    (np.rsplit('/').next().unwrap_or(&np) == base).then_some(t)
                })
                .collect();
        }
        tags.sort_unstable();
        tags
    }

    fn page_for_line(&self, tags: &[i64], line: i64) -> Option<i64> {
        for &t in tags {
            if let Some(rec) = self.box_for_line(t, line) {
                return Some(rec.page);
            }
        }
        for &t in tags {
            let Some(boxed) = self.lines_by_tag.get(&t) else {
                continue;
            };
            if boxed.is_empty() {
                continue;
            }
            let i = boxed.partition_point(|&x| x < line);
            let mut cands = Vec::with_capacity(2);
            if i < boxed.len() {
                cands.push(boxed[i]);
            }
            if i > 0 {
                cands.push(boxed[i - 1]);
            }
            if let Some(&best) = cands.iter().min_by_key(|&&ln| ((ln - line).abs(), -ln)) {
                if let Some(b) = self.box_for_line(t, best) {
                    return Some(b.page);
                }
            }
        }
        None
    }
}

fn normpath_posix_synctex(label: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let is_abs = label.starts_with('/');
    for seg in label.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if !parts.is_empty() && *parts.last().unwrap() != ".." {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        if is_abs {
            "/".to_owned()
        } else {
            ".".to_owned()
        }
    } else if is_abs {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

fn synctex_locate_json(raw: &str, build_id: &str, file: &str, line: i64) -> Value {
    let parsed = parse_synctex_raw(raw);
    let mut best: Option<((i64, i64, i64), &SyncTexBox)> = None;
    for (&tag, label) in &parsed.inputs {
        if normpath_posix_synctex(label).replace('\\', "/") != file {
            continue;
        }
        if let Some(lines) = parsed.lines_by_tag.get(&tag) {
            for &source_line in lines {
                if let Some(b) = parsed.box_for_line(tag, source_line) {
                    let key = ((source_line - line).abs(), -source_line, tag);
                    if best.is_none() || key < best.unwrap().0 {
                        best = Some((key, b));
                    }
                }
            }
        }
    }
    if let Some((_, b)) = best {
        json!({
            "build_id": build_id,
            "file": file,
            "line": line,
            "page": b.page,
            "rects": [{
                "page": b.page,
                "h": b.h.max(0.0),
                "v": (b.v - b.height).max(0.0),
                "width": b.width.max(0.0),
                "height": b.height.max(0.0),
            }],
        })
    } else {
        json!({
            "build_id": build_id,
            "file": file,
            "line": line,
            "page": Value::Null,
            "rects": [],
        })
    }
}

fn synctex_inverse_json(raw: &str, build_id: &str, page: i64, h: f64, v: f64) -> Value {
    let parsed = parse_synctex_raw(raw);
    let mut best: Option<((f64, f64, i64), String, i64)> = None;
    for (&(tag, source_line), b) in &parsed.by_line {
        if b.page != page {
            continue;
        }
        let label = parsed.inputs.get(&tag).map(String::as_str).unwrap_or("");
        if label.is_empty() || label.starts_with("@toolchain/") {
            continue;
        }
        let top = b.v - b.height;
        let bottom = b.v;
        let left = b.h;
        let right = b.h + b.width;
        let dy = if top <= v && v <= bottom {
            0.0
        } else {
            (v - top).abs().min((v - bottom).abs())
        };
        let dx = if left <= h && h <= right {
            0.0
        } else {
            (h - left).abs().min((h - right).abs())
        };
        let better = match &best {
            None => true,
            Some(((bdy, bdx, bln), _, _)) => {
                (dy < *bdy)
                    || ((dy - *bdy).abs() == 0.0 && dx < *bdx)
                    || ((dy - *bdy).abs() == 0.0 && (dx - *bdx).abs() == 0.0 && source_line < *bln)
            }
        };
        if better {
            best = Some(((dy, dx, source_line), label.to_owned(), source_line));
        }
    }
    if let Some((_, label, ln)) = best {
        json!({
            "build_id": build_id,
            "page": page,
            "file": label.chars().take(1024).collect::<String>(),
            "line": ln,
        })
    } else {
        json!({
            "build_id": build_id,
            "page": page,
            "file": "",
            "line": Value::Null,
        })
    }
}

fn strip_tex_comments_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut cut = bytes.len();
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'%' {
                cut = i;
                break;
            }
            i += 1;
        }
        out.push_str(&line[..cut]);
    }
    out
}

fn scan_build_layout_sections(stripped: &str) -> Vec<(i64, &'static str, String)> {
    const LEVELS: &[&str] = &[
        "subsubsection",
        "subsection",
        "section",
        "paragraph",
        "chapter",
        "part",
    ];
    let bytes = stripped.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut line_no: i64 = 1;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            line_no += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' {
            let mut matched_level: Option<&'static str> = None;
            for &lvl in LEVELS {
                if stripped[i + 1..].starts_with(lvl) {
                    let after = i + 1 + lvl.len();
                    if !bytes.get(after).is_some_and(|b| b.is_ascii_alphabetic()) {
                        matched_level = Some(lvl);
                        break;
                    }
                }
            }
            if let Some(level) = matched_level {
                let mut j = i + 1 + level.len();
                if bytes.get(j) == Some(&b'*') {
                    j += 1;
                }
                while bytes.get(j).is_some_and(|b| b.is_ascii_whitespace()) {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'[') {
                    let start_opt = j + 1;
                    if let Some(rel_close) = stripped[start_opt..].find(']') {
                        if rel_close <= 300 {
                            j = start_opt + rel_close + 1;
                            while bytes.get(j).is_some_and(|b| b.is_ascii_whitespace()) {
                                j += 1;
                            }
                        }
                    }
                }
                if bytes.get(j) == Some(&b'{') {
                    let body_start = j + 1;
                    let mut k = body_start;
                    let mut valid = false;
                    while k < bytes.len() && k - body_start <= 300 {
                        if bytes[k] == b'{' {
                            break;
                        }
                        if bytes[k] == b'}' {
                            valid = k > body_start;
                            break;
                        }
                        k += 1;
                    }
                    if valid {
                        let title: String =
                            stripped[body_start..k].trim().chars().take(160).collect();
                        out.push((line_no, level, title));
                    }
                }
            }
        }
        i += 1;
    }
    out
}

fn parse_pdf_mediabox_height(pdf_bytes: &[u8]) -> Option<f64> {
    let needle = b"/MediaBox";
    let mut pos = 0usize;
    while pos + needle.len() < pdf_bytes.len() {
        let Some(rel) = pdf_bytes[pos..]
            .windows(needle.len())
            .position(|w| w == needle)
        else {
            break;
        };
        let mut i = pos + rel + needle.len();
        while i < pdf_bytes.len() && pdf_bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if pdf_bytes.get(i) == Some(&b'[') {
            i += 1;
            let start = i;
            while i < pdf_bytes.len() && pdf_bytes[i] != b']' && i - start < 128 {
                i += 1;
            }
            if pdf_bytes.get(i) == Some(&b']') {
                if let Ok(inner) = std::str::from_utf8(&pdf_bytes[start..i]) {
                    let nums: Vec<f64> = inner
                        .split_whitespace()
                        .filter_map(|t| t.parse::<f64>().ok())
                        .collect();
                    if nums.len() == 4 {
                        let h = (nums[3] - nums[1]).abs();
                        if h > 0.0 {
                            return Some(h);
                        }
                    }
                }
            }
        }
        pos += rel + needle.len();
    }
    None
}

fn parse_geometry_text_bottom_bp(log_text: &str) -> Option<f64> {
    let mut fields: HashMap<String, f64> = HashMap::new();
    for line in log_text.split('\n') {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix('*') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('\\') else {
            continue;
        };
        let name_end = rest.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
        if name_end == 0 {
            continue;
        }
        let name = &rest[..name_end];
        let after = rest[name_end..].trim_start();
        let Some(after) = after.strip_prefix('=') else {
            continue;
        };
        let after = after.trim_start();
        if let Some(pt_pos) = after.find("pt") {
            if let Ok(val) = after[..pt_pos].trim().parse::<f64>() {
                fields.insert(name.to_owned(), val);
            }
        }
    }
    let textheight = *fields.get("textheight")?;
    let topmargin = *fields.get("topmargin")?;
    let headheight = *fields.get("headheight")?;
    let headsep = *fields.get("headsep")?;
    let voffset = fields.get("voffset").copied().unwrap_or(0.0);
    let top_pt = ONE_INCH_PT + voffset + topmargin + headheight + headsep;
    Some((top_pt + textheight) * TEX_PT_TO_BP)
}

async fn release_retained_build_lease(
    routes: &NativeRoutes,
    owner_id: i64,
    document_id: &str,
    build_id: &str,
    lease_id: &str,
) {
    let mut rel = Map::new();
    rel.insert("user_id".to_owned(), Value::from(owner_id));
    rel.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    rel.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
    rel.insert("lease_id".to_owned(), Value::String(lease_id.to_owned()));
    rel.insert("operation".to_owned(), Value::String("release".to_owned()));
    let cid = format!(
        "paper.artifact.lease:{}",
        random_hex(16).unwrap_or_else(|_| now_millis().to_string())
    );
    let _ = routes.command("paper.artifact.lease", rel, Some(cid)).await;
}

#[allow(clippy::too_many_arguments)]
async fn read_retained_artifact_bytes(
    routes: &NativeRoutes,
    owner_id: i64,
    document_id: &str,
    build_id: &str,
    lease_id: &str,
    receipt: &Map<String, Value>,
    artifact_name: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, RouteStorageError> {
    let Some(artifacts) = receipt.get("artifacts").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut first_seq = 0usize;
    let mut found_size: Option<usize> = None;
    for art in artifacts {
        let Some(aobj) = art.as_object() else {
            continue;
        };
        let aname = aobj.get("name").and_then(Value::as_str).unwrap_or("");
        let asize = aobj.get("size_bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
        if aname == artifact_name {
            found_size = Some(asize);
            break;
        }
        first_seq += asize.div_ceil(PAPER_RETAINED_CHUNK_BYTES);
    }
    let Some(total_size) = found_size else {
        return Ok(None);
    };
    let want = total_size.min(max_bytes);
    if want == 0 {
        return Ok(Some(Vec::new()));
    }
    let last_chunk = (want - 1) / PAPER_RETAINED_CHUNK_BYTES;
    let mut out = Vec::with_capacity(want);
    for chunk_idx in 0..=last_chunk {
        let mut rq = Map::new();
        rq.insert("user_id".to_owned(), Value::from(owner_id));
        rq.insert(
            "document_id".to_owned(),
            Value::String(document_id.to_owned()),
        );
        rq.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
        rq.insert("lease_id".to_owned(), Value::String(lease_id.to_owned()));
        rq.insert(
            "sequence".to_owned(),
            Value::from((first_seq + chunk_idx) as i64),
        );
        let chunk_val = routes.query("paper.artifact.read", rq).await?;
        let Some(b64) = chunk_val.get("data").and_then(Value::as_str) else {
            return Ok(None);
        };
        let Some(decoded) = decode_standard_base64(b64) else {
            return Ok(None);
        };
        let rem = want - out.len();
        out.extend_from_slice(&decoded[..decoded.len().min(rem)]);
    }
    Ok(Some(out))
}

enum LeaseOpenOutcome {
    Opened(Map<String, Value>, String),
    Error(Response<BoxBody>),
}

async fn open_retained_build_lease(
    routes: &NativeRoutes,
    owner_id: i64,
    document_id: &str,
    build_id: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> LeaseOpenOutcome {
    // Mirror `lib/paper/builds/cache.py:_build` / `_document`: validate hex identity before storage RPC.
    if build_id.len() != 32
        || !build_id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return LeaseOpenOutcome::Error(build_failure_response(
            method,
            &PaperBuildErr::new("build_identity", "Invalid paper build identity"),
            path,
            request_id,
        ));
    }
    if document_id.len() != 64
        || !document_id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return LeaseOpenOutcome::Error(build_failure_response(
            method,
            &PaperBuildErr::new("build_identity", "Invalid paper document identity"),
            path,
            request_id,
        ));
    }
    let lease_id = random_hex(16).unwrap_or_else(|_| format!("{:032x}", now_millis()));
    let retain_cmd_id = format!(
        "paper.artifact.lease:{}",
        random_hex(16).unwrap_or_else(|_| lease_id.clone())
    );
    let mut lease_payload = Map::new();
    lease_payload.insert("user_id".to_owned(), Value::from(owner_id));
    lease_payload.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    lease_payload.insert("build_id".to_owned(), Value::String(build_id.to_owned()));
    lease_payload.insert("lease_id".to_owned(), Value::String(lease_id.clone()));
    lease_payload.insert("operation".to_owned(), Value::String("retain".to_owned()));
    let held = match routes
        .command("paper.artifact.lease", lease_payload, Some(retain_cmd_id))
        .await
    {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                let mut opened = Map::new();
                opened.insert("status".to_owned(), Value::String("success".to_owned()));
                opened.insert("version_verified".to_owned(), Value::Bool(true));
                return LeaseOpenOutcome::Opened(opened, lease_id);
            }
            return LeaseOpenOutcome::Error(build_failure_response(
                method,
                &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                path,
                request_id,
            ));
        }
        Err(err) if err.code == "database_not_found" => {
            if paper_build_cache_entry_exists(routes, owner_id, document_id, build_id) {
                let mut opened = Map::new();
                opened.insert("status".to_owned(), Value::String("success".to_owned()));
                opened.insert("version_verified".to_owned(), Value::Bool(true));
                return LeaseOpenOutcome::Opened(opened, lease_id);
            }
            return LeaseOpenOutcome::Error(build_failure_response(
                method,
                &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
                path,
                request_id,
            ));
        }
        Err(err) => {
            return LeaseOpenOutcome::Error(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };
    let Some(receipt) = held.get("receipt").and_then(Value::as_object).cloned() else {
        release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
        return LeaseOpenOutcome::Error(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: receipt"),
            path,
            request_id,
        ));
    };
    if receipt.get("owner_user_id").and_then(Value::as_i64) != Some(owner_id)
        || receipt.get("document_id").and_then(Value::as_str) != Some(document_id)
        || receipt.get("build_id").and_then(Value::as_str) != Some(build_id)
    {
        release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
        return LeaseOpenOutcome::Error(build_failure_response(
            method,
            &PaperBuildErr::new("build_not_found", "Paper build is unavailable"),
            path,
            request_id,
        ));
    }
    LeaseOpenOutcome::Opened(receipt, lease_id)
}

#[allow(clippy::too_many_arguments)]
async fn handle_build_location(
    routes: &NativeRoutes,
    document_id: &str,
    build_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["file", "line"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(file) = parsed
        .get("file")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 512)
    else {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: file"),
            path,
            request_id,
        ));
    };
    let Some(line) = parsed
        .get("line")
        .and_then(is_strict_int)
        .filter(|&v| (1..=10_000_000).contains(&v))
    else {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: line"),
            path,
            request_id,
        ));
    };

    let (receipt, lease_id) = match open_retained_build_lease(
        routes,
        owner_id,
        document_id,
        build_id,
        method,
        path,
        request_id,
    )
    .await
    {
        LeaseOpenOutcome::Opened(r, lid) => (r, lid),
        LeaseOpenOutcome::Error(resp) => return Some(resp),
    };

    let ok_status = receipt.get("status").and_then(Value::as_str) == Some("success")
        && receipt
            .get("version_verified")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let empty_resp = json!({
        "build_id": build_id,
        "file": file,
        "line": line,
        "page": Value::Null,
        "rects": [],
    });
    if !ok_status {
        release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    }

    let sources_bytes = match read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "sources.json",
        4 * 1024 * 1024,
    )
    .await
    {
        Ok(b) => b,
        Err(err) => {
            release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };
    let synctex_gz = match read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "document.synctex.gz",
        16 * 1024 * 1024,
    )
    .await
    {
        Ok(b) => b,
        Err(err) => {
            release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };
    release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;

    let (Some(src_bytes), Some(gz_bytes)) = (sources_bytes, synctex_gz) else {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    };
    let in_sources = serde_json::from_slice::<Value>(&src_bytes)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .is_some_and(|arr| {
            arr.iter()
                .any(|row| row.get("path").and_then(Value::as_str) == Some(file))
        });
    if !in_sources {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("source_path", "Source file is not part of this paper build"),
            path,
            request_id,
        ));
    }
    let raw_bytes =
        match crate::routes::deflate::gunzip_bytes(&gz_bytes, MAX_SYNCTEX_DECOMPRESSED_BYTES) {
            Ok(b) => b,
            Err(_) => gz_bytes,
        };
    let raw_str = String::from_utf8_lossy(&raw_bytes);
    let result = synctex_locate_json(&raw_str, build_id, file, line);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &result,
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn handle_build_location_inverse(
    routes: &NativeRoutes,
    document_id: &str,
    build_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["page", "h", "v"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(page) = parsed
        .get("page")
        .and_then(is_strict_int)
        .filter(|&v| (1..=100_000).contains(&v))
    else {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: page"),
            path,
            request_id,
        ));
    };
    let Some(h) = parsed
        .get("h")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (0.0..=100_000.0).contains(v))
    else {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: h"),
            path,
            request_id,
        ));
    };
    let Some(v) = parsed
        .get("v")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (0.0..=100_000.0).contains(v))
    else {
        return Some(build_failure_response(
            method,
            &PaperBuildErr::new("build_contract", "Invalid paper build field: v"),
            path,
            request_id,
        ));
    };

    let (receipt, lease_id) = match open_retained_build_lease(
        routes,
        owner_id,
        document_id,
        build_id,
        method,
        path,
        request_id,
    )
    .await
    {
        LeaseOpenOutcome::Opened(r, lid) => (r, lid),
        LeaseOpenOutcome::Error(resp) => return Some(resp),
    };

    let ok_status = receipt.get("status").and_then(Value::as_str) == Some("success")
        && receipt
            .get("version_verified")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let empty_resp = json!({
        "build_id": build_id,
        "page": page,
        "file": "",
        "line": Value::Null,
    });
    if !ok_status {
        release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    }

    let synctex_gz = match read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "document.synctex.gz",
        16 * 1024 * 1024,
    )
    .await
    {
        Ok(b) => b,
        Err(err) => {
            release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };
    release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;

    let Some(gz_bytes) = synctex_gz else {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    };
    let raw_bytes =
        match crate::routes::deflate::gunzip_bytes(&gz_bytes, MAX_SYNCTEX_DECOMPRESSED_BYTES) {
            Ok(b) => b,
            Err(_) => gz_bytes,
        };
    let raw_str = String::from_utf8_lossy(&raw_bytes);
    let result = synctex_inverse_json(&raw_str, build_id, page, h, v);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &result,
        request_id,
    ))
}

async fn handle_build_layout(
    routes: &NativeRoutes,
    document_id: &str,
    build_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let owner_id = match require_tasks_scope(method, path, principal, request_id) {
        Ok(id) => id,
        Err(resp) => return Some(resp),
    };
    let mut doc_q = Map::new();
    doc_q.insert("user_id".to_owned(), Value::from(owner_id));
    doc_q.insert(
        "document_id".to_owned(),
        Value::String(document_id.to_owned()),
    );
    let doc = match routes.query("paper.document.get", doc_q).await {
        Ok(Value::Object(obj)) if !obj.is_empty() => obj,
        Ok(_) => {
            return Some(build_failure_response(
                method,
                &PaperBuildErr::new("document_not_found", "Paper document is unavailable"),
                path,
                request_id,
            ));
        }
        Err(err) => {
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };

    let (receipt, lease_id) = match open_retained_build_lease(
        routes,
        owner_id,
        document_id,
        build_id,
        method,
        path,
        request_id,
    )
    .await
    {
        LeaseOpenOutcome::Opened(r, lid) => (r, lid),
        LeaseOpenOutcome::Error(resp) => return Some(resp),
    };

    let empty_resp = json!({
        "build_id": build_id,
        "pages": 0,
        "sections": [],
        "end": Value::Null,
    });
    if receipt.get("status").and_then(Value::as_str) != Some("success") {
        release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    }

    let synctex_gz = match read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "document.synctex.gz",
        16 * 1024 * 1024,
    )
    .await
    {
        Ok(b) => b,
        Err(err) => {
            release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;
            return Some(storage_build_failure_response(
                method, &err, path, request_id,
            ));
        }
    };
    let sources_bytes = read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "sources.json",
        4 * 1024 * 1024,
    )
    .await
    .ok()
    .flatten();
    let pdf_bytes = read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "document.pdf",
        4 * 1024 * 1024,
    )
    .await
    .ok()
    .flatten();
    let log_bytes = read_retained_artifact_bytes(
        routes,
        owner_id,
        document_id,
        build_id,
        &lease_id,
        &receipt,
        "build.log",
        1024 * 1024,
    )
    .await
    .ok()
    .flatten();
    release_retained_build_lease(routes, owner_id, document_id, build_id, &lease_id).await;

    let Some(gz_bytes) = synctex_gz else {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &empty_resp,
            request_id,
        ));
    };

    // Resolve live local source root if local document.
    let source_root: Option<PathBuf> = doc
        .get("source")
        .and_then(Value::as_object)
        .filter(|s| s.get("source").and_then(Value::as_str) == Some("local"))
        .and_then(|s| {
            let proj = s.get("project_root").and_then(Value::as_str)?;
            let main_rel = s
                .get("main_file")
                .and_then(Value::as_str)
                .filter(|x| !x.is_empty())
                .or_else(|| s.get("path").and_then(Value::as_str))?;
            let root = std::fs::canonicalize(proj).ok()?;
            let joined = std::fs::canonicalize(root.join(main_rel)).ok()?;
            if !joined.starts_with(&root) {
                return None;
            }
            joined.parent().map(Path::to_path_buf)
        });

    let build_id_owned = build_id.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        let raw_bytes =
            crate::routes::deflate::gunzip_bytes(&gz_bytes, MAX_SYNCTEX_DECOMPRESSED_BYTES)
                .unwrap_or(gz_bytes);
        let raw_str = String::from_utf8_lossy(&raw_bytes);
        let parsed = parse_synctex_raw(&raw_str);
        let pages = parsed.max_page;

        let mut sources: Vec<(String, String)> = Vec::new();
        if let (Some(root), Some(sb)) = (source_root, sources_bytes) {
            if let Ok(Value::Array(arr)) = serde_json::from_slice::<Value>(&sb) {
                for row in arr {
                    if sources.len() >= 64 {
                        break;
                    }
                    let (Some(rel), Some(sha)) = (
                        row.get("path").and_then(Value::as_str),
                        row.get("sha256").and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    let low = rel.to_ascii_lowercase();
                    if !(low.ends_with(".tex") || low.ends_with(".ltx")) {
                        continue;
                    }
                    let Ok(full) = std::fs::canonicalize(root.join(rel)) else {
                        continue;
                    };
                    if !full.starts_with(&root) {
                        continue;
                    }
                    let Ok(data) = std::fs::read(&full) else {
                        continue;
                    };
                    if sha256_hex(&data) == sha {
                        sources.push((rel.to_owned(), String::from_utf8_lossy(&data).into_owned()));
                    }
                }
            }
        }
        sources.sort_by(|a, b| a.0.cmp(&b.0));

        let mut rows: Vec<Value> = Vec::new();
        'outer: for (rel, text) in &sources {
            let stripped = strip_tex_comments_lines(text);
            let tags = parsed.tags_for_label(rel);
            if tags.is_empty() {
                continue;
            }
            for (line, level, title) in scan_build_layout_sections(&stripped) {
                let Some(page) = parsed.page_for_line(&tags, line) else {
                    continue;
                };
                rows.push(json!({
                    "level": level,
                    "title": title,
                    "file": rel,
                    "line": line,
                    "page": page,
                }));
                if rows.len() >= 128 {
                    break 'outer;
                }
            }
        }

        let page_height = pdf_bytes.as_deref().and_then(parse_pdf_mediabox_height);
        let text_bottom = log_bytes
            .as_deref()
            .and_then(|b| parse_geometry_text_bottom_bp(&String::from_utf8_lossy(b)));
        let end = if pages > 0 {
            if let Some(body_bottom) = parsed.body_bottom_on_page(pages, text_bottom) {
                if let Some(ph) = page_height.filter(|&h| h > 0.0) {
                    let fullness = (body_bottom / ph).clamp(0.0, 1.0);
                    let round4 = |x: f64| (x * 10000.0).round() / 10000.0;
                    let fullness_text = text_bottom
                        .filter(|&tb| tb != 0.0)
                        .map(|tb| round4(body_bottom / tb));
                    json!({
                        "page": pages,
                        "fullness_page": round4(fullness),
                        "fullness_text": fullness_text,
                    })
                } else {
                    json!({
                        "page": pages,
                        "fullness_page": Value::Null,
                        "fullness_text": Value::Null,
                    })
                }
            } else {
                Value::Null
            }
        } else {
            Value::Null
        };

        json!({
            "build_id": build_id_owned,
            "pages": pages,
            "sections": rows,
            "end": end,
        })
    })
    .await
    .unwrap_or(empty_resp);

    Some(v4_json_response(
        method,
        StatusCode::OK,
        &result,
        request_id,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tex_documentclass_ignores_comments_and_handles_options() {
        assert!(tex_contains_documentclass(
            b"% \\documentclass{fake}\n\\documentclass[11pt,twocolumn]{article}\n"
        ));
        assert!(!tex_contains_documentclass(
            b"% \\documentclass{commented}\n\\section{Intro}\n"
        ));
        assert!(tex_contains_documentclass(
            b"\\% not a comment \\documentclass{ieeetran}"
        ));
    }

    #[test]
    fn byte_range_parsing_covers_standard_single_suffix_and_invalid() {
        assert!(matches!(
            parse_single_byte_range("bytes=0-0", 10),
            ParsedByteRange::Satisfiable(0, 1)
        ));
        assert!(matches!(
            parse_single_byte_range("bytes=-4", 10),
            ParsedByteRange::Satisfiable(6, 10)
        ));
        assert!(matches!(
            parse_single_byte_range("bytes=-0", 10),
            ParsedByteRange::Unsatisfiable
        ));
        assert!(matches!(
            parse_single_byte_range("bytes=10-", 10),
            ParsedByteRange::Unsatisfiable
        ));
        assert!(matches!(
            parse_single_byte_range("bytes=5-99", 10),
            ParsedByteRange::Satisfiable(5, 10)
        ));
    }

    #[test]
    fn report_heading_and_slug_match_python_rules() {
        let md = "| **Title** | Attention Is All You Need |\n\nBody text.";
        assert_eq!(
            ensure_title_heading_md(md, ""),
            "# Attention Is All You Need\n\n| **Title** | Attention Is All You Need |\n\nBody text."
        );
        let placeholder = "# arXiv:1706.03762\n\n| **Title** | Attention Is All You Need |\n";
        assert!(
            ensure_title_heading_md(placeholder, "").starts_with("# Attention Is All You Need\n")
        );
        assert_eq!(
            safe_report_export_slug("Attention Is All You Need: (2017)!"),
            "Attention_Is_All_You_Need_2017_"
        );
    }
}
