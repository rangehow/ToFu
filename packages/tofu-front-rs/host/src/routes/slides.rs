//! Native Rust handlers for finished slide-deck file & page preview delivery
//! (mirrors `routes/api_v1/slides.py`):
//! - `GET` / `HEAD` `/api/v4/slides/{task_id}/file` (raw conditional/Range PPTX)
//! - `GET` / `HEAD` `/api/v4/slides/{task_id}/pages/{n}.png` (raw conditional/Range PNG)
//!
//! Dynamic fallthrough: if `<data_dir>/slides/jobs/{task_id}` exists and its
//! `job.json` manifest is absent or has `state == "running"`, returns `None` so
//! Python's live `_slides_runtime` serves in-flight tasks authoritatively.

use crate::auth::AuthContext;
use crate::routes::{
    percent_decode_segment, require_owner_id, serve_conditional_file, v4_not_found,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::Value;
use std::path::PathBuf;

const PPTX_MIME: &str = "application/vnd.openxmlformats-officedocument.presentationml.presentation";

enum SlidesRoute {
    DeckFile { task_id: String },
    PagePng { task_id: String, page: u32 },
}

fn match_route(path: &str) -> Option<SlidesRoute> {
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
    }
    None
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
    Fallthrough,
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
    let Ok(text) = std::fs::read_to_string(&manifest_path) else {
        return WorkdirCheck::Fallthrough;
    };
    let Ok(Value::Object(manifest)) = serde_json::from_str::<Value>(&text) else {
        return WorkdirCheck::NotFound;
    };
    let manifest_uid = match manifest.get("user_id") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    if manifest_uid != owner_id {
        return WorkdirCheck::NotFound;
    }
    if manifest.get("state").and_then(Value::as_str) == Some("running") {
        return WorkdirCheck::Fallthrough;
    }
    WorkdirCheck::Owned(workdir)
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(method, &Method::GET | &Method::HEAD) {
        return None;
    }
    let route = match_route(path)?;
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    match route {
        SlidesRoute::DeckFile { task_id } => {
            let workdir = match resolve_finished_workdir(routes, &task_id, owner_id) {
                WorkdirCheck::NotFound => {
                    return Some(v4_not_found(method, "not_found", path, request_id));
                }
                WorkdirCheck::Fallthrough => return None,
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
                WorkdirCheck::Fallthrough => return None,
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
