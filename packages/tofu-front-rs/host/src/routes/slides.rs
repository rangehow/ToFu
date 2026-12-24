//! Native Rust handlers for slide-deck file delivery, page inspection, patch
//! validation & template import validation (mirrors `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/slides/{task_id}/file` (raw conditional/Range PPTX)
//! - `GET` / `HEAD` `/api/v4/slides/{task_id}/pages/{n}.png` (raw conditional/Range PNG)
//! - `GET` / `HEAD` `/api/v4/slides/{task_id}/pages/{n}.html` (editor canvas)
//! - `GET` / `HEAD` `/api/v4/slides/{task_id}/pages/{n}/elements` (deck element inventory)
//! - `POST` `/api/v4/slides/{task_id}/pages/{n}/patch` (strict ops/workdir guard)
//! - `POST` `/api/v4/slides/import-template` (multipart `.pptx` & ZIP validation)
//!
//! Dynamic fallthrough: if `<data_dir>/slides/jobs/{task_id}` exists and its
//! `job.json` manifest is absent or has `state == "running"`, returns `None` so
//! Python's live `_slides_runtime` serves in-flight tasks authoritatively.

use crate::auth::AuthContext;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::multipart::{multipart_boundary, parse_multipart, parse_zip_directory};
use crate::routes::{
    parse_json_body, percent_decode_segment, require_owner_id, serve_conditional_file,
    tenant_id_str, v4_bad_request, v4_forbidden, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::header::{CONTENT_SECURITY_POLICY, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS};
use http::{HeaderMap, HeaderValue, Method, Response, StatusCode};
use serde_json::{json, Value};
use std::path::PathBuf;

const PPTX_MIME: &str = "application/vnd.openxmlformats-officedocument.presentationml.presentation";
const MAX_TEMPLATE_BYTES: usize = 32 * 1024 * 1024;
const MAX_PATCH_OPERATIONS: usize = 16;

pub struct TemplateUpload {
    pub owner_user_id: i64,
    pub tenant_id: String,
    pub title: String,
    pub pptx: Vec<u8>,
}

pub type TemplateImport = dyn Fn(TemplateUpload) -> std::io::Result<Value> + Send + Sync;
pub type PageInventory = dyn Fn(PathBuf, u32) -> std::io::Result<Option<Value>> + Send + Sync;
pub type PageHtml = dyn Fn(PathBuf, u32) -> std::io::Result<Option<String>> + Send + Sync;
pub struct PagePatch {
    pub project_root: PathBuf,
    pub workdir: PathBuf,
    pub owner_user_id: i64,
    pub page: u32,
    pub operations: Vec<Value>,
}

pub type PatchPage = dyn Fn(PagePatch) -> std::io::Result<Value> + Send + Sync;

enum SlidesRoute {
    ImportTemplate,
    WorkspaceManifest,
    WorkspacePageHtml,
    WorkspacePatch,
    WorkspaceToVideo,
    DeckFile { task_id: String },
    PagePng { task_id: String, page: u32 },
    PageHtml { task_id: String, page: u32 },
    PageElements { task_id: String, page: u32 },
    PagePatch { task_id: String, page: u32 },
}

fn match_route(path: &str) -> Option<SlidesRoute> {
    match path {
        "/api/v4/slides/import-template" => return Some(SlidesRoute::ImportTemplate),
        "/api/v4/slides/manifest" => return Some(SlidesRoute::WorkspaceManifest),
        "/api/v4/slides/page-html" => return Some(SlidesRoute::WorkspacePageHtml),
        "/api/v4/slides/patch" => return Some(SlidesRoute::WorkspacePatch),
        "/api/v4/slides/to-video" => return Some(SlidesRoute::WorkspaceToVideo),
        _ => {}
    }
    let rest = path.strip_prefix("/api/v4/slides/")?;
    let (raw_task, tail) = rest.split_once('/')?;
    if raw_task.is_empty() {
        return None;
    }
    let task_id = percent_decode_segment(raw_task)?;
    if tail == "file" {
        return Some(SlidesRoute::DeckFile { task_id });
    }
    if let Some(page_part) = tail.strip_prefix("pages/") {
        if let Some(num_str) = page_part.strip_suffix(".png") {
            if !num_str.is_empty() && num_str.bytes().all(|b| b.is_ascii_digit()) {
                let page: u32 = num_str.parse().ok()?;
                return Some(SlidesRoute::PagePng { task_id, page });
            }
        }
        if let Some(num_str) = page_part.strip_suffix(".html") {
            if !num_str.is_empty() && num_str.bytes().all(|b| b.is_ascii_digit()) {
                let page: u32 = num_str.parse().ok()?;
                return Some(SlidesRoute::PageHtml { task_id, page });
            }
        }
        if let Some((num_str, action)) = page_part.split_once('/') {
            if !num_str.is_empty() && num_str.bytes().all(|b| b.is_ascii_digit()) {
                let page: u32 = num_str.parse().ok()?;
                return match action {
                    "elements" => Some(SlidesRoute::PageElements { task_id, page }),
                    "patch" => Some(SlidesRoute::PagePatch { task_id, page }),
                    _ => None,
                };
            }
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(
            match_route(path),
            Some(
                SlidesRoute::ImportTemplate
                    | SlidesRoute::WorkspacePatch
                    | SlidesRoute::WorkspaceToVideo
                    | SlidesRoute::PagePatch { .. }
            )
        )
}

fn valid_task_id(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id.len() <= 64
        && task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

enum WorkdirCheck {
    NotFound,
    Owned(PathBuf),
}

fn resolve_finished_workdir(routes: &NativeRoutes, task_id: &str, owner_id: i64) -> WorkdirCheck {
    if !valid_task_id(task_id) {
        return WorkdirCheck::NotFound;
    }
    let workdir = routes.data_dir().join("slides").join("jobs").join(task_id);
    if !workdir.is_dir() {
        return WorkdirCheck::NotFound;
    }
    let manifest_path = workdir.join("job.json");
    let Ok(text) =
        read_regular_nofollow_to_string_bounded(&manifest_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    else {
        return WorkdirCheck::NotFound;
    };
    let Ok(Value::Object(manifest)) = serde_json::from_str::<Value>(&text) else {
        return WorkdirCheck::NotFound;
    };
    if job_owner(manifest.get("user_id")) != owner_id {
        return WorkdirCheck::NotFound;
    }
    WorkdirCheck::Owned(workdir)
}

pub fn job_owner(owner: Option<&Value>) -> i64 {
    match owner {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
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
    let route = match_route(path)?;
    match route {
        SlidesRoute::WorkspaceManifest
        | SlidesRoute::WorkspacePageHtml
        | SlidesRoute::DeckFile { .. }
        | SlidesRoute::PagePng { .. }
        | SlidesRoute::PageHtml { .. }
        | SlidesRoute::PageElements { .. } => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
        }
        SlidesRoute::ImportTemplate
        | SlidesRoute::WorkspacePatch
        | SlidesRoute::WorkspaceToVideo
        | SlidesRoute::PagePatch { .. } => {
            if *method != Method::POST {
                return None;
            }
        }
    }
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    match route {
        SlidesRoute::WorkspaceManifest => Some(
            crate::routes::motion::cinema_api::handle_slides_manifest(
                routes, owner_id, method, path, query, headers, request_id,
            )
            .await,
        ),
        SlidesRoute::WorkspacePageHtml => Some(
            crate::routes::motion::cinema_api::handle_slides_page_html(
                routes, owner_id, method, path, query, request_id,
            )
            .await,
        ),
        SlidesRoute::WorkspacePatch => Some(
            crate::routes::motion::cinema_api::handle_slides_patch(
                routes, owner_id, method, path, headers, body, request_id,
            )
            .await,
        ),
        SlidesRoute::WorkspaceToVideo => Some(
            crate::routes::motion::cinema_api::handle_slides_to_video(
                routes, owner_id, method, path, headers, body, request_id,
            )
            .await,
        ),
        SlidesRoute::ImportTemplate => {
            if multipart_boundary(headers).is_none() {
                return Some(v4_bad_request(method, "No file provided", path, request_id));
            }
            let parts = match parse_multipart(headers, body) {
                Ok(p) => p,
                Err(_) => {
                    return Some(v4_bad_request(method, "No file provided", path, request_id))
                }
            };
            let Some(file_index) = parts.iter().position(|p| p.name == "file") else {
                return Some(v4_bad_request(method, "No file provided", path, request_id));
            };
            let file_part = &parts[file_index];
            let filename = file_part.filename.as_deref().unwrap_or("");
            if !filename.to_ascii_lowercase().ends_with(".pptx") {
                return Some(v4_bad_request(
                    method,
                    "Only .pptx files are supported",
                    path,
                    request_id,
                ));
            }
            if file_part.data.is_empty() {
                return Some(v4_bad_request(method, "Empty file", path, request_id));
            }
            if file_part.data.len() > MAX_TEMPLATE_BYTES {
                return Some(v4_bad_request(
                    method,
                    &format!("File too large (max {}MB)", MAX_TEMPLATE_BYTES / 1_048_576),
                    path,
                    request_id,
                ));
            }
            if parse_zip_directory(&file_part.data, 4096, 64 * 1024 * 1024).is_err() {
                return Some(v4_bad_request(
                    method,
                    "Invalid .pptx archive",
                    path,
                    request_id,
                ));
            }
            let Some(import) = routes.slide_template_import.clone() else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "slides_import_unavailable",
                    "PPTX template import needs the native slides runtime",
                    path,
                    request_id,
                ));
            };
            let authenticated_tenant = tenant_id_str(principal);
            let tenant_id = match routes
                .store
                .bound_tenant_id()
                .map(|tenant| tenant.to_string())
            {
                Some(bound)
                    if !authenticated_tenant.is_empty() && bound != authenticated_tenant =>
                {
                    return Some(v4_forbidden(
                        method,
                        "Template tenant differs from the storage scope",
                        path,
                        request_id,
                    ));
                }
                Some(bound) => bound,
                None => authenticated_tenant,
            };
            let title = parts
                .iter()
                .find(|part| part.name == "title" && part.filename.is_none())
                .and_then(|part| std::str::from_utf8(&part.data).ok())
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| filename.rsplit_once('.').map_or(filename, |(stem, _)| stem))
                .chars()
                .take(160)
                .collect();
            let mut parts = parts;
            let input = TemplateUpload {
                owner_user_id: owner_id,
                tenant_id,
                title,
                pptx: parts.swap_remove(file_index).data,
            };
            let response = match crate::spawn_blocking(move || import(input)).await {
                Ok(Ok(value)) => v4_json_response(method, StatusCode::OK, &value, request_id),
                Ok(Err(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
                    v4_bad_request(method, "Invalid .pptx presentation", path, request_id)
                }
                _ => v4_problem_with_code(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "slide_template_import_failed",
                    "Slide template could not be saved",
                    path,
                    request_id,
                ),
            };
            Some(response)
        }
        SlidesRoute::PageElements { task_id, page } => {
            if !(1..=99).contains(&page) {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            let WorkdirCheck::Owned(workdir) = resolve_finished_workdir(routes, &task_id, owner_id)
            else {
                return Some(v4_not_found(method, "not_found", path, request_id));
            };
            let Some(read) = routes.slide_page_inventory.clone() else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "slides_render_unavailable",
                    "Rendering a deck page needs the native slides runtime",
                    path,
                    request_id,
                ));
            };
            let response = match crate::spawn_blocking(move || read(workdir, page)).await {
                Ok(Ok(Some(mut inventory))) => {
                    inventory["task_id"] = Value::String(task_id);
                    inventory["page"] = Value::from(page);
                    v4_json_response(method, StatusCode::OK, &inventory, request_id)
                }
                Ok(Ok(None)) => v4_not_found(method, "not_found", path, request_id),
                _ => v4_not_found(method, "deck_not_ready", path, request_id),
            };
            Some(response)
        }
        SlidesRoute::PageHtml { task_id, page } => {
            if !(1..=99).contains(&page) {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            let WorkdirCheck::Owned(workdir) = resolve_finished_workdir(routes, &task_id, owner_id)
            else {
                return Some(v4_not_found(method, "not_found", path, request_id));
            };
            let Some(render) = routes.slide_page_html.clone() else {
                if !workdir.join("deck/deck.pptd").is_file() {
                    return Some(v4_not_found(method, "deck_not_ready", path, request_id));
                }
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "slides_render_unavailable",
                    "Rendering a deck page needs the native slides runtime",
                    path,
                    request_id,
                ));
            };
            let html = match crate::spawn_blocking(move || render(workdir, page)).await {
                Ok(Ok(Some(html))) => html,
                Ok(Ok(None)) => return Some(v4_not_found(method, "not_found", path, request_id)),
                _ => return Some(v4_not_found(method, "deck_not_ready", path, request_id)),
            };
            let mut response = super::non_v4::text_body_response(
                method,
                StatusCode::OK,
                "text/html; charset=utf-8",
                "private, no-store",
                html,
            );
            // The editor reads the iframe DOM. The page may keep its origin
            // while scripts, outbound resources and form submissions stay blocked.
            let headers = response.headers_mut();
            headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(
                "default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src data:; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox allow-same-origin",
            ));
            headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
            headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
            Some(response)
        }
        SlidesRoute::PagePatch { task_id, page } => {
            if !(1..=99).contains(&page) {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            let parsed = match parse_json_body(body, headers, false, false, Some(&["ops"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let Some(ops) = parsed
                .get("ops")
                .and_then(Value::as_array)
                .filter(|ops| !ops.is_empty())
            else {
                return Some(v4_bad_request(
                    method,
                    "ops must be a non-empty array",
                    path,
                    request_id,
                ));
            };
            let WorkdirCheck::Owned(workdir) = resolve_finished_workdir(routes, &task_id, owner_id)
            else {
                return Some(v4_not_found(method, "not_found", path, request_id));
            };
            let Some(patch) = routes.slide_page_patch.clone() else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "slides_patch_unavailable",
                    "Editing deck pages needs the native slides runtime",
                    path,
                    request_id,
                ));
            };
            let request = PagePatch {
                project_root: routes.project_root(),
                workdir,
                owner_user_id: owner_id,
                page,
                operations: ops.iter().take(MAX_PATCH_OPERATIONS).cloned().collect(),
            };
            let response = match crate::spawn_blocking(move || patch(request)).await {
                Ok(Ok(mut result)) => {
                    if result["ok"] == true {
                        result["preview_url"] =
                            json!(format!("/api/v4/slides/{task_id}/pages/{page}.png"));
                        result["download"] = json!(format!("/api/v4/slides/{task_id}/file"));
                    }
                    v4_json_response(method, StatusCode::OK, &result, request_id)
                }
                Ok(Err(error)) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    v4_not_found(method, "not_found", path, request_id)
                }
                _ => v4_problem_with_code(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "slides_patch_failed",
                    "Slide edit could not be committed",
                    path,
                    request_id,
                ),
            };
            Some(response)
        }
        SlidesRoute::DeckFile { task_id } => {
            let workdir = match resolve_finished_workdir(routes, &task_id, owner_id) {
                WorkdirCheck::NotFound => {
                    return Some(v4_not_found(method, "not_found", path, request_id));
                }
                WorkdirCheck::Owned(dir) => dir,
            };
            let deck_dir = workdir.join("deck");
            let pptx = std::fs::read_dir(&deck_dir).ok().and_then(|entries| {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.extension().and_then(|e| e.to_str()) == Some("pptx") && p.is_file() {
                        return Some(p);
                    }
                }
                None
            });
            let Some(file) = pptx else {
                return Some(v4_not_found(method, "file_not_ready", path, request_id));
            };
            Some(
                serve_conditional_file(
                    method,
                    headers,
                    &file,
                    PPTX_MIME,
                    "private, no-cache",
                    &[],
                    "file_not_ready",
                    path,
                    request_id,
                )
                .await,
            )
        }
        SlidesRoute::PagePng { task_id, page } => {
            if !(1..=99).contains(&page) {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            let workdir = match resolve_finished_workdir(routes, &task_id, owner_id) {
                WorkdirCheck::NotFound => {
                    return Some(v4_not_found(method, "not_found", path, request_id));
                }
                WorkdirCheck::Owned(dir) => dir,
            };
            let file = workdir
                .join("deck")
                .join("preview")
                .join("pages")
                .join(format!("{page:02}.png"));
            if !file.is_file() {
                return Some(v4_not_found(method, "file_not_ready", path, request_id));
            }
            Some(
                serve_conditional_file(
                    method,
                    headers,
                    &file,
                    "image/png",
                    "private, no-cache",
                    &[],
                    "file_not_ready",
                    path,
                    request_id,
                )
                .await,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use serde_json::Map;
    use std::sync::Arc;

    struct StubStore;
    impl ApiStoragePort for StubStore {
        fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    #[test]
    fn resolve_finished_workdir_rejects_symlink_oversized_and_wrong_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());
        let jobs = tmp.path().join("slides/jobs");

        let ok_dir = jobs.join("task_ok");
        std::fs::create_dir_all(&ok_dir).unwrap();
        let ok_manifest = ok_dir.join("job.json");
        std::fs::write(&ok_manifest, r#"{"user_id":7,"state":"done"}"#).unwrap();
        assert!(matches!(
            resolve_finished_workdir(&routes, "task_ok", 7),
            WorkdirCheck::Owned(_)
        ));
        assert!(matches!(
            resolve_finished_workdir(&routes, "task_ok", 8),
            WorkdirCheck::NotFound
        ));

        let big_dir = jobs.join("task_big");
        std::fs::create_dir_all(&big_dir).unwrap();
        let prefix = r#"{"user_id":7,"pad":""#;
        let suffix = r#""}"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(big_dir.join("job.json"), format!("{prefix}{pad}{suffix}")).unwrap();
        assert!(matches!(
            resolve_finished_workdir(&routes, "task_big", 7),
            WorkdirCheck::NotFound
        ));

        #[cfg(unix)]
        {
            let link_dir = jobs.join("task_link");
            std::fs::create_dir_all(&link_dir).unwrap();
            std::os::unix::fs::symlink(&ok_manifest, link_dir.join("job.json")).unwrap();
            assert!(matches!(
                resolve_finished_workdir(&routes, "task_link", 7),
                WorkdirCheck::NotFound
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_finished_workdir_rejects_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(StubStore)).with_data_dir(tmp.path());
        let fifo_dir = tmp.path().join("slides/jobs/task_fifo");
        std::fs::create_dir_all(&fifo_dir).unwrap();
        let fifo = fifo_dir.join("job.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        let routes_bg = Arc::clone(&routes);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let not_found = matches!(
                resolve_finished_workdir(&routes_bg, "task_fifo", 7),
                WorkdirCheck::NotFound
            );
            let _ = tx.send(not_found);
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(not_found) => assert!(not_found, "FIFO job.json must be rejected"),
            Err(_) => {
                let _ = open(
                    &fifo,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                );
                let _ = rx.recv_timeout(Duration::from_secs(1));
                panic!("resolve_finished_workdir blocked on FIFO");
            }
        }
    }
}
