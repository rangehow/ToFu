//! Native Rust handlers for API v4 paper folders, paper library, and paper
//! margin notes CRUD routes (mirrors `packages/tofu-front-rs/host/src/routes`,
//! `packages/tofu-front-rs/host/src/routes`, and `packages/tofu-front-rs/host/src/routes`):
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

mod builds;
mod campaigns;
pub(in crate::routes) mod documents;
mod documents_open;
mod folders_library;
mod media_caches;
mod notes_review;
mod poll_lookup;
mod project_overview;
mod retained_builds_digest;
mod submission_ledger;
mod synctex;

use builds::{
    handle_build_artifact, handle_build_layout, handle_build_location,
    handle_build_location_inverse, handle_build_viewers,
};
#[cfg(test)]
use builds::{parse_single_byte_range, ParsedByteRange};
use campaigns::{
    handle_paper_campaign_bundle_zip, handle_paper_campaign_by_id, handle_paper_campaign_export,
    handle_paper_campaigns, handle_paper_submissions_bundle_zip, handle_paper_submissions_export,
};
#[cfg(test)]
use documents::tex_contains_documentclass;
use documents::{
    build_failure_response, cas_update_conv_settings, get_owned_conversation_settings,
    handle_document_overleaf_remove, handle_document_reading, handle_document_research_open,
    is_lower_hex_len, paper_document_tenant_matches, paper_references, paper_root_dir,
    paper_safe_path, paper_source_binding_key, path_to_posix_rel, read_paper_source_bytes,
    require_tasks_scope, scan_local_paper_documents, storage_build_failure_response,
    validate_overleaf_main_file, validate_paper_document_v1, validated_local_selection,
    PaperBuildErr,
};
use documents_open::{
    handle_document_discover, handle_document_open, handle_document_select, handle_document_source,
};
pub(super) use folders_library::is_valid_paper_id;
use folders_library::{
    handle_create_paper_folder, handle_delete_paper_folder, handle_library_delete,
    handle_library_get, handle_library_list, handle_library_prune_broken, handle_library_put,
    handle_list_paper_folders, handle_reorder_paper_folders, handle_update_paper_folder,
    truncate_chars, value_as_py_text,
};
pub(crate) use media_caches::legacy_cached_report_image;
pub(super) use media_caches::{
    cached_podcast_view, cached_report_images, podcast_default_voice, podcast_tts_models,
    valid_podcast_variant,
};
#[cfg(test)]
use media_caches::{ensure_title_heading_md, safe_report_export_slug};
use media_caches::{
    handle_podcast_audio, handle_podcast_script, handle_podcast_status, handle_report_cache,
    handle_report_export, handle_translate_cache, reopen_paper_report,
};
use notes_review::{
    handle_note_create, handle_note_delete, handle_note_update, handle_notes_list,
    handle_review_venues,
};
pub(super) use notes_review::{is_safe_hash_dir, paper_text_hash};
pub(crate) use poll_lookup::handle_paper_poll_idle;
use poll_lookup::{
    handle_paper_abort_idle, handle_paper_task_stop, handle_podcast_lookup, handle_recommend_abort,
    handle_report_lookup, handle_translate_lookup, handle_translate_pdf_status,
    handle_video_lookup,
};
pub(super) use project_overview::project_review_source;
use project_overview::{
    handle_paper_project_asset, handle_paper_projects_list, handle_paper_submission_override,
    handle_project_paper_overview,
};
use submission_ledger::handle_paper_submission_ledger;
use synctex::{
    parse_geometry_text_bottom_bp, parse_pdf_mediabox_height, parse_synctex_raw,
    scan_build_layout_sections, strip_tex_comments_lines, synctex_inverse_json,
    synctex_locate_json, MAX_SYNCTEX_DECOMPRESSED_BYTES,
};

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
    ProjectPaperOverview(String),
    PaperSubmissionOverride(String),
    PaperSubmissionLedger(String),
    PaperProjectsList,
    PaperProjectAsset,
    PaperCampaigns,
    PaperCampaignById(String),
    PaperCampaignExport(String),
    PaperCampaignBundleZip(String),
    PaperSubmissionsExport,
    PaperSubmissionsBundleZip,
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
    if path == "/api/v4/paper/projects" {
        return Some(PaperRoute::PaperProjectsList);
    }
    if path == "/api/v4/paper/project-asset" {
        return Some(PaperRoute::PaperProjectAsset);
    }
    if path == "/api/v4/paper/campaigns" {
        return Some(PaperRoute::PaperCampaigns);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/paper/campaigns/") {
        if let Some(raw_id) = rest.strip_suffix("/export") {
            if !raw_id.is_empty() && !raw_id.contains('/') {
                return Some(PaperRoute::PaperCampaignExport(percent_decode_segment(
                    raw_id,
                )?));
            }
        }
        if let Some(raw_id) = rest.strip_suffix("/bundle.zip") {
            if !raw_id.is_empty() && !raw_id.contains('/') {
                return Some(PaperRoute::PaperCampaignBundleZip(percent_decode_segment(
                    raw_id,
                )?));
            }
        }
        if !rest.is_empty() && !rest.contains('/') {
            return Some(PaperRoute::PaperCampaignById(percent_decode_segment(rest)?));
        }
        return None;
    }
    if path == "/api/v4/paper/submissions/export" {
        return Some(PaperRoute::PaperSubmissionsExport);
    }
    if path == "/api/v4/paper/submissions/bundle.zip" {
        return Some(PaperRoute::PaperSubmissionsBundleZip);
    }
    if let Some(rest) = path.strip_prefix("/api/v4/projects/") {
        if let Some(raw_proj) = rest.strip_suffix("/paper-overview") {
            if !raw_proj.is_empty() && !raw_proj.contains('/') {
                return Some(PaperRoute::ProjectPaperOverview(percent_decode_segment(
                    raw_proj,
                )?));
            }
        }
        if let Some(raw_proj) = rest.strip_suffix("/paper-submission-override") {
            if !raw_proj.is_empty() && !raw_proj.contains('/') {
                return Some(PaperRoute::PaperSubmissionOverride(percent_decode_segment(
                    raw_proj,
                )?));
            }
        }
        if let Some(raw_proj) = rest.strip_suffix("/paper-submission-ledger") {
            if !raw_proj.is_empty() && !raw_proj.contains('/') {
                return Some(PaperRoute::PaperSubmissionLedger(percent_decode_segment(
                    raw_proj,
                )?));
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
            | PaperRoute::BuildLayout { .. }
            | PaperRoute::PaperSubmissionOverride(_)
            | PaperRoute::PaperSubmissionLedger(_)
            | PaperRoute::PaperCampaigns
            | PaperRoute::PaperCampaignExport(_)
            | PaperRoute::PaperCampaignBundleZip(_)
            | PaperRoute::PaperSubmissionsExport
            | PaperRoute::PaperSubmissionsBundleZip,
        ) => method == Method::POST,
        Some(PaperRoute::PaperCampaignById(_)) => matches!(method, &Method::PUT | &Method::DELETE),
        Some(PaperRoute::FolderById(_)) => matches!(method, &Method::PUT | &Method::DELETE),
        Some(PaperRoute::LibraryEntry(_)) => matches!(method, &Method::PUT | &Method::DELETE),
        Some(PaperRoute::NotesListOrCreate) => method == Method::POST,
        Some(PaperRoute::NoteById(_)) => matches!(method, &Method::PATCH | &Method::DELETE),
        _ => false,
    }
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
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
                routes,
                false,
                "Task not found",
                method,
                path,
                query,
                principal,
                request_id,
            )
            .await
        }
        PaperRoute::PodcastLookup => {
            if *method != Method::POST {
                return None;
            }
            handle_podcast_lookup(routes, method, path, headers, body, principal, request_id).await
        }
        PaperRoute::PodcastAbort(task_id) => {
            handle_paper_task_stop(
                routes,
                crate::routes::paper_pipeline::CancellablePaperKind::Podcast,
                &task_id,
                method,
                path,
                principal,
                request_id,
            )
            .await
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
                routes,
                true,
                "task not found (expired?)",
                method,
                path,
                query,
                principal,
                request_id,
            )
            .await
        }
        PaperRoute::TranslateLookup => {
            if *method != Method::POST {
                return None;
            }
            handle_translate_lookup(method, path, headers, body, principal, request_id)
        }
        PaperRoute::TranslateAbort => {
            if *method != Method::POST {
                return None;
            }
            handle_paper_abort_idle(routes, method, path, principal, request_id).await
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
                routes,
                true,
                "task not found (may have expired)",
                method,
                path,
                query,
                principal,
                request_id,
            )
            .await
        }
        PaperRoute::ReportLookup => {
            if *method != Method::POST {
                return None;
            }
            handle_report_lookup(routes, method, path, headers, body, principal, request_id).await
        }
        PaperRoute::ReportAbort(task_id) => {
            handle_paper_task_stop(
                routes,
                crate::routes::paper_pipeline::CancellablePaperKind::Report,
                &task_id,
                method,
                path,
                principal,
                request_id,
            )
            .await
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
                routes,
                true,
                "task not found (may have expired)",
                method,
                path,
                query,
                principal,
                request_id,
            )
            .await
        }
        PaperRoute::QaAbort => {
            if *method != Method::POST {
                return None;
            }
            handle_paper_abort_idle(routes, method, path, principal, request_id).await
        }
        PaperRoute::RecommendPoll => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            handle_paper_poll_idle(
                routes,
                true,
                "task not found (may have expired)",
                method,
                path,
                query,
                principal,
                request_id,
            )
            .await
        }
        PaperRoute::RecommendAbort => {
            if *method != Method::POST {
                return None;
            }
            handle_recommend_abort(routes, method, path, headers, body, principal, request_id).await
        }
        PaperRoute::DeepenPoll => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let tid = query_param(query, "task_id")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    path.strip_prefix("/api/v4/paper/deepen/poll/")
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.contains('/'))
                        .map(str::to_owned)
                });
            if let Some(tid) = tid {
                if let Some(task) = crate::routes::paper_pipeline::get_paper_task(
                    routes,
                    owner_id,
                    &crate::routes::tenant_id_str(principal),
                    &tid,
                )
                .await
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
            handle_paper_abort_idle(routes, method, path, principal, request_id).await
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
        PaperRoute::ProjectPaperOverview(project_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_project_paper_overview(
                    routes,
                    &project_id,
                    method,
                    path,
                    query,
                    headers,
                    principal,
                    request_id,
                )
                .await,
            )
        }
        PaperRoute::PaperSubmissionOverride(project_id) => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_paper_submission_override(
                    routes,
                    &project_id,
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
        PaperRoute::PaperSubmissionLedger(project_id) => {
            if !matches!(method, &Method::GET | &Method::HEAD | &Method::POST) {
                return None;
            }
            Some(
                handle_paper_submission_ledger(
                    routes,
                    &project_id,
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
        PaperRoute::PaperProjectsList => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_paper_projects_list(routes, method, path, headers, principal, request_id)
                    .await,
            )
        }
        PaperRoute::PaperProjectAsset => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
            Some(
                handle_paper_project_asset(
                    routes, method, path, query, headers, principal, request_id,
                )
                .await,
            )
        }
        PaperRoute::PaperCampaigns => {
            if !matches!(method, &Method::GET | &Method::HEAD | &Method::POST) {
                return None;
            }
            Some(
                handle_paper_campaigns(routes, method, path, headers, body, principal, request_id)
                    .await,
            )
        }
        PaperRoute::PaperCampaignById(campaign_id) => {
            if !matches!(method, &Method::PUT | &Method::DELETE) {
                return None;
            }
            Some(
                handle_paper_campaign_by_id(
                    routes,
                    &campaign_id,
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
        PaperRoute::PaperCampaignExport(campaign_id) => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_paper_campaign_export(
                    routes,
                    &campaign_id,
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
        PaperRoute::PaperCampaignBundleZip(campaign_id) => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_paper_campaign_bundle_zip(
                    routes,
                    &campaign_id,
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
        PaperRoute::PaperSubmissionsExport => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_paper_submissions_export(
                    routes, method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
        PaperRoute::PaperSubmissionsBundleZip => {
            if *method != Method::POST {
                return None;
            }
            Some(
                handle_paper_submissions_bundle_zip(
                    routes, method, path, headers, body, principal, request_id,
                )
                .await,
            )
        }
    }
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
