//! Native Rust handlers for all 14 heavy API v4 paper pipeline endpoints plus
//! the 4 legacy non-v4 `/api/paper/*` endpoints (mirrors `routes/paper_pkg/*.py`):
//!
//! API v4 (14):
//! - `POST /api/v4/paper/fetch-arxiv`
//! - `POST /api/v4/paper/extract-images`
//! - `POST /api/v4/paper/openreview/autofill`
//! - `POST /api/v4/paper/deepen/start`
//! - `POST /api/v4/paper/reparse`
//! - `POST /api/v4/paper/translate/pdf`
//! - `POST /api/v4/paper/podcast/start`
//! - `POST /api/v4/paper/video/start`
//! - `POST /api/v4/paper/qa/start`
//! - `POST /api/v4/paper/translate/start`
//! - `POST /api/v4/paper/recommend`
//! - `POST /api/v4/paper/recommend/start`
//! - `POST /api/v4/paper/search-arxiv`
//! - `POST /api/v4/paper/report/start`
//!
//! Non-v4 (4):
//! - `POST /api/paper/fetch-arxiv-stream` (SSE progress stream)
//! - `GET` / `HEAD` `/api/paper/images/{phash}/{filename}`
//! - `GET` / `HEAD` `/api/paper/pdf/{filename}` (Range-aware conditional file)
//! - `POST /api/paper/upload` (multipart PDF ingest)

use crate::auth::AuthContext;
use crate::routes::http_client::{
    post_bytes_until_stopped, request_bytes, resolve_owner_provider_target, sse_channel_response,
};
use crate::routes::llm_live::{build_upstream_chat_request, extract_completion_parts};
use crate::routes::multipart::parse_multipart;
use crate::routes::{
    guess_mime_type, now_millis, now_seconds, parse_json_body, percent_decode_segment,
    percent_encode_component, random_hex, raw_json_response, require_owner_id,
    serve_conditional_file, sha256_hex, tenant_id_str, v4_bad_request, v4_internal_error,
    v4_json_response, v4_not_found, v4_status_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use bytes::Bytes;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc;

pub(super) mod podcast;

const MAX_ARXIV_XML_BYTES: usize = 4 * 1024 * 1024;
const MAX_PDF_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;
const ARXIV_API_BASE: &str = "https://export.arxiv.org/api/query";

/// Shared in-process paper task registry backing start/poll/lookup/abort across
/// `paper_pipeline.rs` and `paper.rs` with strict `(owner_user_id, task_id)` isolation.
#[derive(Clone, Debug)]
pub(crate) struct PaperTaskRecord {
    pub(crate) task_id: String,
    pub(crate) kind: String,
    pub(crate) owner_user_id: i64,
    tenant: String,
    report_language: Option<String>,
    stop_signal: Option<PaperTaskStopSignal>,
    podcast_scope: Option<podcast::Scope>,
    pub(crate) paper_hash: String,
    pub(crate) status: String,
    pub(crate) progress: f64,
    pub(crate) stage: String,
    pub(crate) result: Value,
    pub(crate) error: Option<String>,
    pub(crate) aborted: bool,
    pub(crate) created_at: f64,
    pub(crate) updated_at: f64,
}

#[derive(Clone, Debug)]
struct PaperTaskStopSignal {
    requested: tokio::sync::watch::Sender<bool>,
    exited: tokio::sync::watch::Receiver<bool>,
}

pub(crate) enum PaperTaskStop {
    Confirmed,
    NotFound,
    Terminal,
    Unavailable,
}

impl PaperTaskRecord {
    pub(crate) fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("task_id".to_owned(), Value::String(self.task_id.clone()));
        obj.insert("taskId".to_owned(), Value::String(self.task_id.clone()));
        obj.insert("kind".to_owned(), Value::String(self.kind.clone()));
        obj.insert(
            "paper_hash".to_owned(),
            Value::String(self.paper_hash.clone()),
        );
        obj.insert("status".to_owned(), Value::String(self.status.clone()));
        obj.insert("progress".to_owned(), Value::from(self.progress));
        obj.insert("stage".to_owned(), Value::String(self.stage.clone()));
        obj.insert("aborted".to_owned(), Value::Bool(self.aborted));
        obj.insert("created_at".to_owned(), Value::from(self.created_at));
        obj.insert("updated_at".to_owned(), Value::from(self.updated_at));
        if !self.result.is_null() {
            obj.insert("result".to_owned(), self.result.clone());
            if let Some(res_obj) = self.result.as_object() {
                for (k, v) in res_obj {
                    obj.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
        }
        if self.kind == "report" {
            obj.insert("workerActive".to_owned(), json!(self.is_live()));
            if let Some(report) = self.result["content"].as_str() {
                obj.insert("report".to_owned(), json!(report));
            }
        }
        if let Some(err) = &self.error {
            obj.insert("error".to_owned(), Value::String(err.clone()));
        }
        Value::Object(obj)
    }

    fn is_live(&self) -> bool {
        matches!(self.status.as_str(), "pending" | "running") && !self.aborted
    }

    fn is_owned_by(&self, owner_id: i64, tenant: &str) -> bool {
        self.owner_user_id == owner_id && self.tenant == tenant
    }
}

fn task_registry() -> &'static Mutex<HashMap<String, PaperTaskRecord>> {
    static REG: OnceLock<Mutex<HashMap<String, PaperTaskRecord>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn get_paper_task(owner_id: i64, tenant: &str, task_id: &str) -> Option<Value> {
    let guard = task_registry().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get(task_id)
        .filter(|r| r.is_owned_by(owner_id, tenant))
        .map(PaperTaskRecord::to_json)
}

pub(crate) fn lookup_paper_task(owner_id: i64, kind: &str, paper_hash: &str) -> Option<Value> {
    let guard = task_registry().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .values()
        .filter(|r| {
            r.owner_user_id == owner_id
                && r.kind == kind
                && (paper_hash.is_empty() || r.paper_hash == paper_hash)
        })
        .max_by(|a, b| a.updated_at.total_cmp(&b.updated_at))
        .map(PaperTaskRecord::to_json)
}

pub(crate) fn lookup_paper_report_task(
    owner_id: i64,
    tenant: &str,
    paper_hash: &str,
    language: &str,
    live_only: bool,
) -> Option<Value> {
    let tasks = task_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let task = tasks
        .values()
        .filter(|task| {
            task.is_owned_by(owner_id, tenant)
                && task.kind == "report"
                && task.paper_hash == paper_hash
                && task.report_language.as_deref() == Some(language)
        })
        .max_by(|left, right| {
            left.created_at
                .total_cmp(&right.created_at)
                .then_with(|| left.task_id.cmp(&right.task_id))
        })?;
    if live_only && !task.is_live() {
        return None;
    }
    Some(json!({"task_id":task.task_id,"status":task.status,"paper_hash":task.paper_hash}))
}

pub(crate) fn abort_paper_task(owner_id: i64, task_id: &str) -> bool {
    let mut guard = task_registry().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rec) = guard.get_mut(task_id) {
        if rec.owner_user_id == owner_id && rec.podcast_scope.is_none() {
            rec.aborted = true;
            rec.status = "aborted".to_owned();
            rec.updated_at = now_seconds();
            return true;
        }
    }
    false
}

fn register_task(rec: PaperTaskRecord) {
    let mut guard = task_registry().lock().unwrap_or_else(|e| e.into_inner());
    insert_paper_task(&mut guard, rec);
}

fn insert_paper_task(guard: &mut HashMap<String, PaperTaskRecord>, rec: PaperTaskRecord) {
    if guard.len() > 512 {
        let mut keys: Vec<(String, f64)> = guard
            .iter()
            .filter(|(_, task)| task.podcast_scope.is_none() || !task.is_live())
            .map(|(k, v)| (k.clone(), v.updated_at))
            .collect();
        keys.sort_by(|a, b| a.1.total_cmp(&b.1));
        for (k, _) in keys.into_iter().take(128) {
            guard.remove(&k);
        }
    }
    guard.insert(rec.task_id.clone(), rec);
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancellablePaperKind {
    Report,
    Podcast,
}

impl CancellablePaperKind {
    fn matches(self, task: &PaperTaskRecord) -> bool {
        match self {
            Self::Report => task.kind == "report",
            Self::Podcast => task.kind == "podcast" && task.podcast_scope.is_some(),
        }
    }
}

pub(crate) async fn stop_paper_task(
    owner_id: i64,
    tenant: &str,
    task_id: &str,
    kind: CancellablePaperKind,
) -> PaperTaskStop {
    let mut exited = {
        let tasks = task_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(task) = tasks
            .get(task_id)
            .filter(|task| kind.matches(task) && task.is_owned_by(owner_id, tenant))
        else {
            return PaperTaskStop::NotFound;
        };
        if task.status == "aborted" {
            return PaperTaskStop::Confirmed;
        }
        if !task.is_live() || (kind == CancellablePaperKind::Podcast && task.stage == "publishing")
        {
            return PaperTaskStop::Terminal;
        }
        let Some(signal) = &task.stop_signal else {
            return PaperTaskStop::Unavailable;
        };
        signal.requested.send_replace(true);
        signal.exited.clone()
    };

    if exited.wait_for(|exited| *exited).await.is_err() {
        return PaperTaskStop::Unavailable;
    }
    let tasks = task_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if tasks
        .get(task_id)
        .is_some_and(|task| task.aborted && task.status == "aborted")
    {
        PaperTaskStop::Confirmed
    } else {
        PaperTaskStop::Unavailable
    }
}

fn finish_paper_task(task_id: &str, outcome: Result<Option<Value>, String>) -> Option<Value> {
    let mut tasks = task_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let task = tasks.get_mut(task_id)?;
    if task.aborted {
        return None;
    }
    let stop_requested = task
        .stop_signal
        .as_ref()
        .is_some_and(|signal| *signal.requested.borrow());
    let outcome = if stop_requested {
        outcome.map(|_| None)
    } else {
        outcome
    };
    task.updated_at = now_seconds();
    match outcome {
        Ok(None) => {
            task.aborted = true;
            task.status = "aborted".to_owned();
            task.stage = "aborted".to_owned();
            Some(json!({"type":"aborted","status":"aborted"}))
        }
        Ok(Some(result)) => {
            task.status = "done".to_owned();
            task.progress = 1.0;
            task.stage = "done".to_owned();
            task.result = result.clone();
            Some(json!({"type":"done","status":"done","progress":1.0,"result":result}))
        }
        Err(error) => {
            task.status = "error".to_owned();
            task.stage = "error".to_owned();
            task.error = Some(error.clone());
            Some(json!({"type":"error","status":"error","error":error}))
        }
    }
}

fn push_paper_event(
    hub: Option<&Arc<crate::push::hub::PushHub>>,
    owner_id: i64,
    channel: &str,
    task_id: &str,
    payload: Value,
) {
    let Some(hub) = hub else { return };
    let mut obj = payload.as_object().cloned().unwrap_or_default();
    obj.entry("channel".to_owned())
        .or_insert_with(|| Value::String(channel.to_owned()));
    obj.entry("taskId".to_owned())
        .or_insert_with(|| Value::String(task_id.to_owned()));
    if let Ok(text) = serde_json::to_string(&Value::Object(obj)) {
        hub.deliver(
            channel,
            task_id,
            &owner_id.to_string(),
            None,
            Arc::from(text),
        );
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(
            path,
            "/api/v4/paper/fetch-arxiv"
                | "/api/v4/paper/extract-images"
                | "/api/v4/paper/openreview/autofill"
                | "/api/v4/paper/deepen/start"
                | "/api/v4/paper/reparse"
                | "/api/v4/paper/translate/pdf"
                | "/api/v4/paper/podcast/start"
                | "/api/v4/paper/video/start"
                | "/api/v4/paper/qa/start"
                | "/api/v4/paper/translate/start"
                | "/api/v4/paper/recommend"
                | "/api/v4/paper/recommend/start"
                | "/api/v4/paper/search-arxiv"
                | "/api/v4/paper/report/start"
                | "/api/paper/fetch-arxiv-stream"
                | "/api/paper/upload"
        )
}

fn papers_dir(routes: &NativeRoutes) -> PathBuf {
    routes.uploads_dir().join("papers")
}

fn paper_images_dir(routes: &NativeRoutes, phash: &str) -> PathBuf {
    routes.data_dir().join("paper_images").join(phash)
}

fn is_safe_segment(s: &str) -> bool {
    !s.is_empty() && !s.contains('/') && !s.contains('\\') && !s.contains("..") && !s.contains('\0')
}

/// Extract canonical arXiv identifier (e.g. `2303.08774` or `2303.08774v2`)
/// from raw ID, `arXiv:2303.08774`, or `https://arxiv.org/abs/2303.08774`.
pub(crate) fn extract_arxiv_id(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = trimmed
        .strip_prefix("arXiv:")
        .or_else(|| trimmed.strip_prefix("arxiv:"))
        .unwrap_or(trimmed);
    let candidate = if let Some(pos) = candidate.find("/abs/") {
        &candidate[pos + 5..]
    } else if let Some(pos) = candidate.find("/pdf/") {
        &candidate[pos + 5..]
    } else if let Some(pos) = candidate.find("/html/") {
        &candidate[pos + 6..]
    } else {
        candidate
    };
    let candidate = candidate
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches(".pdf")
        .trim_matches('/');

    // Modern format: YYMM.NNNNN[vN]
    let bytes = candidate.as_bytes();
    if bytes.len() >= 9 && bytes[4] == b'.' && bytes[0..4].iter().all(|b| b.is_ascii_digit()) {
        let rest = &candidate[5..];
        let digits_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if (4..=5).contains(&digits_end) {
            let tail = &rest[digits_end..];
            if tail.is_empty()
                || (tail.starts_with('v')
                    && tail.len() >= 2
                    && tail[1..].bytes().all(|b| b.is_ascii_digit()))
            {
                return Some(candidate.to_owned());
            }
        }
    }
    // Legacy format: archive/YYMMNNN[vN]
    if let Some((arch, num)) = candidate.split_once('/') {
        if !arch.is_empty()
            && arch
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            && num
                .as_bytes()
                .get(..7)
                .is_some_and(|p| p.iter().all(u8::is_ascii_digit))
        {
            return Some(candidate.to_owned());
        }
    }
    None
}

fn xml_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
}

fn extract_xml_tag(block: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start = block.find(&open)?;
    let after_open = block[start..].find('>')? + start + 1;
    let end = block[after_open..].find(&close)? + after_open;
    let raw = block[after_open..end].trim();
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(xml_unescape(&collapsed))
}

fn extract_all_xml_tags(block: &str, tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut cursor = block;
    while let Some(start) = cursor.find(&open) {
        let Some(gt) = cursor[start..].find('>') else {
            break;
        };
        let after = start + gt + 1;
        let Some(end_rel) = cursor[after..].find(&close) else {
            break;
        };
        let val = cursor[after..after + end_rel].trim();
        let collapsed = val.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            out.push(xml_unescape(&collapsed));
        }
        cursor = &cursor[after + end_rel + close.len()..];
    }
    out
}

/// Pure-Rust arXiv Atom XML parser returning normalized paper metadata dicts.
pub(crate) fn parse_arxiv_atom_xml(xml: &str) -> Vec<Map<String, Value>> {
    let mut results = Vec::new();
    let mut cursor = xml;
    while let Some(start) = cursor.find("<entry>") {
        let Some(end_rel) = cursor[start..].find("</entry>") else {
            break;
        };
        let entry = &cursor[start + 7..start + end_rel];
        cursor = &cursor[start + end_rel + 8..];

        let raw_id = extract_xml_tag(entry, "id").unwrap_or_default();
        let arxiv_id = extract_arxiv_id(&raw_id).unwrap_or_else(|| raw_id.clone());
        let title = extract_xml_tag(entry, "title").unwrap_or_default();
        let summary = extract_xml_tag(entry, "summary").unwrap_or_default();
        let published = extract_xml_tag(entry, "published").unwrap_or_default();
        let updated = extract_xml_tag(entry, "updated").unwrap_or_default();
        let authors = extract_all_xml_tags(entry, "name");

        let mut categories = Vec::new();
        let mut c_cur = entry;
        while let Some(cpos) = c_cur.find("<category ") {
            let Some(cend) = c_cur[cpos..].find('>') else {
                break;
            };
            let tag_str = &c_cur[cpos..cpos + cend];
            if let Some(tpos) = tag_str.find("term=\"") {
                let rest = &tag_str[tpos + 6..];
                if let Some(qend) = rest.find('"') {
                    let cat = &rest[..qend];
                    if !cat.is_empty() {
                        categories.push(Value::String(cat.to_owned()));
                    }
                }
            }
            c_cur = &c_cur[cpos + cend + 1..];
        }

        if title.is_empty() && arxiv_id.is_empty() {
            continue;
        }
        let mut item = Map::new();
        item.insert("arxiv_id".to_owned(), Value::String(arxiv_id.clone()));
        item.insert("id".to_owned(), Value::String(arxiv_id.clone()));
        item.insert("title".to_owned(), Value::String(title));
        item.insert("abstract".to_owned(), Value::String(summary.clone()));
        item.insert("summary".to_owned(), Value::String(summary));
        item.insert(
            "authors".to_owned(),
            Value::Array(authors.into_iter().map(Value::String).collect()),
        );
        item.insert("published".to_owned(), Value::String(published));
        item.insert("updated".to_owned(), Value::String(updated));
        item.insert("categories".to_owned(), Value::Array(categories));
        item.insert(
            "abs_url".to_owned(),
            Value::String(format!("https://arxiv.org/abs/{arxiv_id}")),
        );
        item.insert(
            "pdf_url".to_owned(),
            Value::String(format!("https://arxiv.org/pdf/{arxiv_id}.pdf")),
        );
        results.push(item);
    }
    results
}

/// Lightweight pure-Rust PDF metadata / text extractor (page count + ASCII/literal
/// string segments + embedded JPEG image carving without external libraries).
pub(crate) fn inspect_pdf_bytes(bytes: &[u8]) -> (usize, String) {
    let mut pages = 0usize;
    for w in bytes.windows(7) {
        if w == b"/Type /" {
            // Checked below with wider window
        }
    }
    // Count `/Type /Page` (excluding `/Type /Pages`)
    let mut i = 0;
    while i + 12 <= bytes.len() {
        if &bytes[i..i + 5] == b"/Type" {
            let mut j = i + 5;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j + 5 <= bytes.len() && &bytes[j..j + 5] == b"/Page" {
                let next_b = bytes.get(j + 5).copied().unwrap_or(b' ');
                if next_b != b's' && !next_b.is_ascii_alphanumeric() {
                    pages += 1;
                }
            }
        }
        i += 1;
    }
    if pages == 0 && bytes.starts_with(b"%PDF-") {
        pages = 1;
    }

    // Extract readable parenthesized PDF text literal runs (best-effort without C libs).
    let mut text = String::new();
    let mut idx = 0;
    while idx < bytes.len() && text.len() < 120_000 {
        if bytes[idx] == b'(' {
            idx += 1;
            let mut run = String::new();
            let mut depth = 1usize;
            while idx < bytes.len() && depth > 0 {
                let b = bytes[idx];
                idx += 1;
                if b == b'\\' && idx < bytes.len() {
                    let esc = bytes[idx];
                    idx += 1;
                    match esc {
                        b'n' => run.push('\n'),
                        b'r' => run.push('\r'),
                        b't' => run.push('\t'),
                        b'(' | b')' | b'\\' => run.push(esc as char),
                        _ => {}
                    }
                    continue;
                }
                if b == b'(' {
                    depth += 1;
                } else if b == b')' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                if (0x20..=0x7e).contains(&b) {
                    run.push(b as char);
                }
            }
            let cleaned = run.trim();
            if cleaned.len() >= 3 && cleaned.chars().any(|c| c.is_ascii_alphabetic()) {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(cleaned);
            }
        } else {
            idx += 1;
        }
    }
    (pages, text)
}

/// Extract embedded JPEG (`FFD8FF..FFD9`) images from a PDF byte stream.
fn extract_embedded_jpegs(bytes: &[u8], out_dir: &Path, phash: &str) -> Vec<Value> {
    let mut images = Vec::new();
    let _ = std::fs::create_dir_all(out_dir);
    let mut pos = 0;
    let mut seq = 1usize;
    while pos + 4 < bytes.len() && images.len() < 40 {
        if bytes[pos] == 0xff && bytes[pos + 1] == 0xd8 && bytes[pos + 2] == 0xff {
            let search_end = (pos + 4 * 1024 * 1024).min(bytes.len());
            if let Some(rel_end) = bytes[pos + 3..search_end]
                .windows(2)
                .position(|w| w == [0xff, 0xd9])
            {
                let end = pos + 3 + rel_end + 2;
                let slice = &bytes[pos..end];
                if slice.len() >= 1024 {
                    let fname = format!("fig_{seq:03}.jpg");
                    let path = out_dir.join(&fname);
                    if std::fs::write(&path, slice).is_ok() {
                        images.push(json!({
                            "filename": fname,
                            "url": format!("/api/paper/images/{phash}/{fname}"),
                            "size_bytes": slice.len(),
                            "index": seq,
                        }));
                        seq += 1;
                    }
                }
                pos = end;
                continue;
            }
        }
        pos += 1;
    }
    images
}

async fn save_paper_library_entry(
    routes: &NativeRoutes,
    owner_id: i64,
    paper_id: &str,
    entry: &Map<String, Value>,
) -> Result<String, String> {
    let unavailable = || "Paper library storage is unavailable".to_owned();
    let identity = Map::from_iter([
        ("user_id".to_owned(), Value::from(owner_id)),
        ("id".to_owned(), Value::String(paper_id.to_owned())),
    ]);
    let previous = routes
        .query("paper.library.get", identity)
        .await
        .map_err(|_| unavailable())?;
    if !previous.is_null() && !previous.is_object() {
        return Err(unavailable());
    }
    let retained = if previous["paperHash"] == entry["paper_hash"] {
        &previous
    } else {
        &Value::Null
    };
    let title = retained["title"]
        .as_str()
        .filter(|title| !title.is_empty())
        .or_else(|| entry["title"].as_str())
        .unwrap_or_default()
        .to_owned();
    if retained["pdfFilename"] == entry["filename"]
        && retained["parsedText"] == entry["parsed_text"]
        && retained["pageCount"] == entry["pages"]
        && retained["images"] == entry["images"]
        && entry
            .get("arxiv_id")
            .is_none_or(|id| retained["arxivId"] == *id)
    {
        return Ok(title);
    }
    let now = now_millis();
    let payload = json!({
        "user_id":owner_id, "id":paper_id, "title":title,
        "pdf_url":entry["pdf_url"], "pdf_filename":entry["filename"], "paper_hash":entry["paper_hash"],
        "arxiv_id":entry.get("arxiv_id").and_then(Value::as_str)
            .or_else(|| retained["arxivId"].as_str()).unwrap_or_default(),
        "parsed_text":entry["parsed_text"], "parser_version":"native_pdf_parser",
        "qa_history":retained["qaHistory"].as_array().map(|_| retained["qaHistory"].to_string())
            .unwrap_or_else(|| "[]".to_owned()),
        "images":entry["images"].to_string(),
        "babel_cache":retained["babelCache"].as_object().map(|_| retained["babelCache"].to_string())
            .unwrap_or_else(|| "{}".to_owned()),
        "page_count":entry["pages"], "folder_id":previous["folderId"].as_str().unwrap_or_default(),
        "created_at":previous["createdAt"].as_i64().filter(|clock| *clock > 0).unwrap_or(now),
        "updated_at":now,
    });
    let receipt = format!(
        "paper-upload:{owner_id}:{}",
        sha256_hex(payload.to_string().as_bytes())
    );
    let Value::Object(payload) = payload else {
        unreachable!()
    };
    let saved = routes
        .command("paper.library.put", payload, Some(receipt))
        .await
        .map_err(|_| unavailable())?;
    if saved["saved"] != true {
        return Err(unavailable());
    }
    Ok(title)
}

#[allow(clippy::too_many_arguments)]
async fn ingest_pdf_bytes_into_library(
    routes: &NativeRoutes,
    owner_id: i64,
    paper_id: Option<&str>,
    pdf_bytes: Vec<u8>,
    filename: String,
    title_hint: Option<String>,
    arxiv_id: Option<String>,
    authors: Vec<String>,
    abstract_text: Option<String>,
) -> Result<Map<String, Value>, (StatusCode, String)> {
    if pdf_bytes.len() < 16 || !pdf_bytes.starts_with(b"%PDF-") {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid PDF file (missing %PDF header)".to_owned(),
        ));
    }
    let full_hash = sha256_hex(&pdf_bytes);
    let phash = full_hash[..16.min(full_hash.len())].to_owned();
    let paper_id = paper_id.unwrap_or(&phash);
    let safe_name = format!(
        "{}_{}.pdf",
        phash,
        filename
            .trim_end_matches(".pdf")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .take(48)
            .collect::<String>()
            .trim_matches('_')
    );
    let pdir = papers_dir(routes);
    let pdf_path = pdir.join(&safe_name);
    let img_dir = paper_images_dir(routes, &phash);
    let phash_clone = phash.clone();
    let pdf_len = pdf_bytes.len();
    let save_failed = || {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save the PDF".to_owned(),
        )
    };
    let (pages, text, images) =
        tokio::task::spawn_blocking(move || -> std::io::Result<(usize, String, Vec<Value>)> {
            std::fs::create_dir_all(&pdir)?;
            std::fs::write(&pdf_path, &pdf_bytes)?;
            let (pages, text) = inspect_pdf_bytes(&pdf_bytes);
            let images = extract_embedded_jpegs(&pdf_bytes, &img_dir, &phash_clone);
            Ok((pages, text, images))
        })
        .await
        .map_err(|_| save_failed())?
        .map_err(|_| save_failed())?;

    let title = title_hint
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| filename.trim_end_matches(".pdf").to_owned());
    let now = now_seconds();
    let mut out = Map::new();
    out.insert("ok".to_owned(), Value::Bool(true));
    out.insert("id".to_owned(), Value::String(paper_id.to_owned()));
    out.insert("paper_hash".to_owned(), Value::String(phash.clone()));
    out.insert("sha256".to_owned(), Value::String(full_hash));
    out.insert("filename".to_owned(), Value::String(safe_name.clone()));
    out.insert("original_filename".to_owned(), Value::String(filename));
    out.insert("title".to_owned(), Value::String(title));
    out.insert("pages".to_owned(), Value::from(pages));
    out.insert("total_pages".to_owned(), Value::from(pages));
    out.insert("size_bytes".to_owned(), Value::from(pdf_len));
    out.insert("text_length".to_owned(), Value::from(text.chars().count()));
    out.insert("text".to_owned(), Value::String(text.clone()));
    out.insert("parsed_text".to_owned(), Value::String(text));
    out.insert("images".to_owned(), Value::Array(images));
    out.insert(
        "pdf_url".to_owned(),
        Value::String(format!("/api/paper/pdf/{safe_name}")),
    );
    if let Some(aid) = arxiv_id {
        out.insert("arxiv_id".to_owned(), Value::String(aid));
    }
    if !authors.is_empty() {
        out.insert(
            "authors".to_owned(),
            Value::Array(authors.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(abs) = abstract_text {
        out.insert("abstract".to_owned(), Value::String(abs));
    }
    out.insert("created_at".to_owned(), Value::from(now));
    out.insert("updated_at".to_owned(), Value::from(now));

    let title = save_paper_library_entry(routes, owner_id, paper_id, &out)
        .await
        .map_err(|message| (StatusCode::SERVICE_UNAVAILABLE, message))?;
    out.insert("title".to_owned(), Value::String(title));
    Ok(out)
}

async fn run_paper_llm_text(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    model: Option<&str>,
    system_prompt: &str,
    user_prompt: &str,
    mut stop: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> Result<Option<(String, String)>, String> {
    let resolve = resolve_owner_provider_target(routes, owner_id, tenant, model, None, "chat");
    let target = if let Some(signal) = stop.as_deref_mut() {
        tokio::select! {
            biased;
            _ = signal.wait_for(|requested| *requested) => return Ok(None),
            result = resolve => result?,
        }
    } else {
        resolve.await?
    };
    let messages = vec![json!({"role": "user", "content": user_prompt})];
    let (url, hdrs, req_body) = build_upstream_chat_request(
        &target,
        &messages,
        Some(system_prompt),
        false,
        None,
        Some(4096),
        None,
    );
    let content =
        request_paper_chat_text(&target, url, hdrs, req_body, stop, 120, 8 * 1024 * 1024).await?;
    Ok(content.map(|text| (text, target.model_id)))
}

async fn request_paper_chat_text(
    target: &crate::routes::http_client::ResolvedProviderTarget,
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    stop: Option<&mut tokio::sync::watch::Receiver<bool>>,
    timeout_seconds: u64,
    response_limit: usize,
) -> Result<Option<String>, String> {
    let response = match stop {
        Some(signal) => {
            post_bytes_until_stopped(
                &url,
                &headers,
                body,
                timeout_seconds,
                response_limit,
                signal,
            )
            .await
        }
        None => request_bytes(
            "POST",
            &url,
            &headers,
            Some(body),
            timeout_seconds,
            false,
            response_limit,
        )
        .await
        .map(Some),
    }
    .map_err(|error| error.detail)?;
    let Some(resp) = response else {
        return Ok(None);
    };
    if !(200..300).contains(&resp.status) {
        return Err(format!("Upstream provider HTTP {}", resp.status));
    }
    let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|_| json!({}));
    let (content, _, _) = extract_completion_parts(&target.protocol, &parsed);
    Ok(Some(content))
}

#[allow(clippy::too_many_arguments)]
fn spawn_paper_background_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: String,
    kind: &'static str,
    push_channel: &'static str,
    paper_hash: String,
    model: Option<String>,
    system_prompt: &'static str,
    user_prompt: String,
    fallback_result: Value,
) -> String {
    let task_id = format!(
        "paper_{}_{}",
        kind,
        random_hex(8).unwrap_or_else(|_| format!("{}", now_millis()))
    );
    let now = now_seconds();
    let (stop, mut cancellation, finished) = if kind == "report" {
        let (requested, cancellation) = tokio::sync::watch::channel(false);
        let (finished, exited) = tokio::sync::watch::channel(false);
        (
            Some(PaperTaskStopSignal { requested, exited }),
            Some(cancellation),
            Some(finished),
        )
    } else {
        (None, None, None)
    };
    register_task(PaperTaskRecord {
        task_id: task_id.clone(),
        kind: kind.to_owned(),
        owner_user_id: owner_id,
        tenant: tenant.clone(),
        report_language: fallback_result["lang"]
            .as_str()
            .filter(|_| kind == "report")
            .map(str::to_owned),
        stop_signal: stop.clone(),
        podcast_scope: None,
        paper_hash: paper_hash.clone(),
        status: "running".to_owned(),
        progress: 0.05,
        stage: "starting".to_owned(),
        result: Value::Null,
        error: None,
        aborted: false,
        created_at: now,
        updated_at: now,
    });

    let store = routes.store_arc();
    let config_dir = routes.config_dir();
    let data_dir = routes.data_dir();
    let hub = routes.push_hub().cloned();
    let tid = task_id.clone();

    tokio::spawn(async move {
        push_paper_event(
            hub.as_ref(),
            owner_id,
            push_channel,
            &tid,
            json!({"type": "progress", "stage": "running", "progress": 0.25}),
        );
        // Resolve provider using a lightweight NativeRoutes backed by the same store/dirs.
        let bg_routes = NativeRoutes::with_store(store).with_data_dir(data_dir);
        let _ = config_dir;
        let outcome = run_paper_llm_text(
            &bg_routes,
            owner_id,
            &tenant,
            model.as_deref(),
            system_prompt,
            &user_prompt,
            cancellation.as_mut(),
        )
        .await
        .map(|response| {
            response.map(|(content, used_model)| {
                let mut report = fallback_result.as_object().cloned().unwrap_or_default();
                report.insert("content".to_owned(), Value::String(content.clone()));
                report.insert("text".to_owned(), Value::String(content));
                report.insert("model".to_owned(), Value::String(used_model));
                report.insert("paper_hash".to_owned(), Value::String(paper_hash));
                Value::Object(report)
            })
        });
        let event = finish_paper_task(&tid, outcome);
        // Retain the signal's sender even if the registry evicts this task.
        drop(stop);
        if let Some(finished) = finished {
            finished.send_replace(true);
        }
        if let Some(event) = event {
            push_paper_event(hub.as_ref(), owner_id, push_channel, &tid, event);
        }
    });

    task_id
}

async fn load_library_paper_text(routes: &NativeRoutes, owner_id: i64, paper_id: &str) -> String {
    if paper_id.is_empty() {
        return String::new();
    }
    let mut query = Map::new();
    query.insert("user_id".to_owned(), Value::from(owner_id));
    query.insert("id".to_owned(), Value::String(paper_id.to_owned()));
    routes
        .query("paper.library.get", query)
        .await
        .ok()
        .and_then(|v| {
            v.get("parsedText")
                .or_else(|| v.get("parsed_text"))
                .or_else(|| v.get("title"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned())
        })
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_paper_translate_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: String,
    obj: &Map<String, Value>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let raw_text = obj
        .get("text")
        .or_else(|| obj.get("paper_text"))
        .or_else(|| obj.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let paper_hash = obj
        .get("paper_hash")
        .or_else(|| obj.get("paper_id"))
        .or_else(|| obj.get("arxiv_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if raw_text.is_empty() && paper_hash.is_empty() {
        return v4_bad_request(method, "text or paper_hash is required", path, request_id);
    }
    let text = if raw_text.is_empty() {
        load_library_paper_text(routes, owner_id, &paper_hash).await
    } else {
        raw_text.to_owned()
    };
    let lang = obj
        .get("target_lang")
        .or_else(|| obj.get("lang"))
        .or_else(|| obj.get("language"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("zh")
        .to_owned();
    let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
    let task_id = spawn_paper_background_task(
        routes,
        owner_id,
        tenant,
        "translate",
        "paper_translate",
        paper_hash,
        model,
        "Translate the academic paper accurately into the requested language.",
        format!(
            "Target language: {lang}\n\n{}",
            text.chars().take(12_000).collect::<String>()
        ),
        json!({"target_lang": lang}),
    );
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "task_id": task_id, "status": "running" }),
        request_id,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_paper_report_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: String,
    obj: &Map<String, Value>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let paper_hash = obj
        .get("paper_hash")
        .or_else(|| obj.get("paper_id"))
        .or_else(|| obj.get("arxiv_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let raw_text = obj
        .get("text")
        .or_else(|| obj.get("paper_text"))
        .or_else(|| obj.get("content"))
        .or_else(|| obj.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if paper_hash.is_empty() && raw_text.is_empty() {
        return v4_bad_request(method, "paper_hash or text is required", path, request_id);
    }
    let text = if raw_text.is_empty() {
        load_library_paper_text(routes, owner_id, &paper_hash).await
    } else {
        raw_text.to_owned()
    };
    let lang = obj
        .get("lang")
        .or_else(|| obj.get("language"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("zh")
        .to_owned();
    let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
    let task_id = spawn_paper_background_task(
        routes,
        owner_id,
        tenant,
        "report",
        "paper_report",
        paper_hash,
        model,
        "Produce a thorough structured academic reading report in Markdown.",
        format!(
            "Language: {lang}\n\nPaper:\n{}",
            text.chars().take(12_000).collect::<String>()
        ),
        json!({"lang": lang}),
    );
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "task_id": task_id, "status": "running" }),
        request_id,
    )
}

fn arxiv_api_base() -> String {
    ARXIV_API_BASE.to_owned()
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    // Non-v4 static/media paper endpoints first (GET/HEAD)
    if matches!(method, &Method::GET | &Method::HEAD) {
        if let Some(rest) = path.strip_prefix("/api/paper/images/") {
            if let Some((raw_hash, raw_fname)) = rest.split_once('/') {
                if !raw_fname.contains('/') {
                    let phash = percent_decode_segment(raw_hash).unwrap_or_default();
                    let fname = percent_decode_segment(raw_fname).unwrap_or_default();
                    if !is_safe_segment(&phash) || !is_safe_segment(&fname) {
                        return Some(v4_bad_request(
                            method,
                            "Invalid image path",
                            path,
                            request_id,
                        ));
                    }
                    let native = paper_images_dir(routes, &phash).join(&fname);
                    let file = if native.is_file() {
                        native
                    } else if let Some(legacy) =
                        super::paper::legacy_cached_report_image(routes, &phash, &fname)
                    {
                        legacy
                    } else {
                        return Some(v4_not_found(
                            method,
                            "Paper image not found",
                            path,
                            request_id,
                        ));
                    };
                    let ct = guess_mime_type(&fname);
                    return Some(
                        serve_conditional_file(
                            method,
                            headers,
                            &file,
                            ct,
                            "public, max-age=86400",
                            &[],
                            "Paper image not found",
                            path,
                            request_id,
                        )
                        .await,
                    );
                }
            }
        }
        if let Some(raw_fname) = path.strip_prefix("/api/paper/pdf/") {
            if !raw_fname.contains('/') {
                let fname = percent_decode_segment(raw_fname).unwrap_or_default();
                if !is_safe_segment(&fname) {
                    return Some(v4_bad_request(
                        method,
                        "Invalid PDF filename",
                        path,
                        request_id,
                    ));
                }
                let file = papers_dir(routes).join(&fname);
                if !file.is_file() {
                    return Some(v4_not_found(
                        method,
                        "Paper PDF not found",
                        path,
                        request_id,
                    ));
                }
                return Some(
                    serve_conditional_file(
                        method,
                        headers,
                        &file,
                        "application/pdf",
                        "private, max-age=3600",
                        &[],
                        "Paper PDF not found",
                        path,
                        request_id,
                    )
                    .await,
                );
            }
        }
        return None;
    }

    if *method != Method::POST {
        return None;
    }

    match path {
        "/api/paper/upload" => {
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let parts = match parse_multipart(headers, body) {
                Ok(p) => p,
                Err(_) => {
                    return Some(v4_bad_request(
                        method,
                        "No PDF file provided",
                        path,
                        request_id,
                    ))
                }
            };
            let Some(file_part) = parts.iter().find(|p| p.name == "file") else {
                return Some(v4_bad_request(
                    method,
                    "No PDF file provided",
                    path,
                    request_id,
                ));
            };
            let filename = file_part
                .filename
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "paper.pdf".to_owned());
            let paper_id = match parts.iter().find(|part| part.name == "paper_id") {
                None => None,
                Some(part) => match std::str::from_utf8(&part.data) {
                    Ok(id) if super::paper::is_valid_paper_id(id) => Some(id),
                    _ => return Some(v4_bad_request(method, "Invalid paper_id", path, request_id)),
                },
            };
            match ingest_pdf_bytes_into_library(
                routes,
                owner_id,
                paper_id,
                file_part.data.clone(),
                filename,
                None,
                None,
                Vec::new(),
                None,
            )
            .await
            {
                Ok(doc) => Some(raw_json_response(
                    method,
                    StatusCode::OK,
                    &Value::Object(doc),
                )),
                Err((status, msg)) => {
                    Some(v4_status_problem(method, status, &msg, path, request_id))
                }
            }
        }
        "/api/paper/fetch-arxiv-stream" => {
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let raw_input = obj
                .get("arxiv_id")
                .or_else(|| obj.get("url"))
                .or_else(|| obj.get("input"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(arxiv_id) = extract_arxiv_id(raw_input) else {
                return Some(v4_bad_request(
                    method,
                    "Invalid arXiv ID or URL",
                    path,
                    request_id,
                ));
            };
            let (tx, rx) = mpsc::channel::<Bytes>(32);
            let store = routes.store_arc();
            let uploads = routes.uploads_dir();
            let data = routes.data_dir();
            tokio::spawn(async move {
                let padding = format!(": {}\n\n", " ".repeat(2048));
                let _ = tx.send(Bytes::from(padding)).await;
                async fn emit(tx: &mpsc::Sender<Bytes>, stage: &str, payload: Value) {
                    let frame = format!("event: {stage}\ndata: {payload}\n\n");
                    let _ = tx.send(Bytes::from(frame)).await;
                }
                emit(
                    &tx,
                    "progress",
                    json!({"stage": "metadata", "arxiv_id": arxiv_id}),
                )
                .await;
                let meta_url = format!(
                    "{}?id_list={}",
                    ARXIV_API_BASE,
                    percent_encode_component(&arxiv_id)
                );
                let meta_entry =
                    request_bytes("GET", &meta_url, &[], None, 20, true, MAX_ARXIV_XML_BYTES)
                        .await
                        .ok()
                        .filter(|r| (200..300).contains(&r.status))
                        .and_then(|r| {
                            let xml = String::from_utf8_lossy(&r.body);
                            parse_arxiv_atom_xml(&xml).into_iter().next()
                        });
                emit(
                    &tx,
                    "progress",
                    json!({"stage": "download_pdf", "arxiv_id": arxiv_id}),
                )
                .await;
                let pdf_url = format!("https://arxiv.org/pdf/{arxiv_id}.pdf");
                match request_bytes("GET", &pdf_url, &[], None, 60, true, MAX_PDF_DOWNLOAD_BYTES)
                    .await
                {
                    Ok(r) if (200..300).contains(&r.status) => {
                        let bg_routes = NativeRoutes::with_store(store)
                            .with_data_dir(data)
                            .with_uploads_dir(uploads);
                        let title = meta_entry
                            .as_ref()
                            .and_then(|m| m.get("title").and_then(Value::as_str))
                            .map(str::to_owned);
                        let abstract_t = meta_entry
                            .as_ref()
                            .and_then(|m| m.get("abstract").and_then(Value::as_str))
                            .map(str::to_owned);
                        let authors = meta_entry
                            .as_ref()
                            .and_then(|m| m.get("authors").and_then(Value::as_array))
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default();
                        match ingest_pdf_bytes_into_library(
                            &bg_routes,
                            owner_id,
                            None,
                            r.body,
                            format!("{arxiv_id}.pdf"),
                            title,
                            Some(arxiv_id.clone()),
                            authors,
                            abstract_t,
                        )
                        .await
                        {
                            Ok(doc) => {
                                emit(&tx, "done", Value::Object(doc)).await;
                            }
                            Err((_, err)) => {
                                emit(&tx, "error", json!({"error": err})).await;
                            }
                        }
                    }
                    Ok(r) => {
                        emit(
                            &tx,
                            "error",
                            json!({"error": format!("arXiv PDF HTTP {}", r.status)}),
                        )
                        .await;
                    }
                    Err(e) => {
                        emit(&tx, "error", json!({"error": e.detail})).await;
                    }
                }
            });
            Some(sse_channel_response(rx, request_id, &[]))
        }
        "/api/v4/paper/fetch-arxiv" => {
            let Some(owner_id) = require_owner_id(principal) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let raw_input = obj
                .get("arxiv_id")
                .or_else(|| obj.get("url"))
                .or_else(|| obj.get("input"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(arxiv_id) = extract_arxiv_id(raw_input) else {
                return Some(v4_bad_request(
                    method,
                    "Invalid arXiv ID or URL",
                    path,
                    request_id,
                ));
            };
            let api_base = obj
                .get("api_base")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("http://127.0.0.1") || s.starts_with("http://localhost"))
                .map(str::to_owned)
                .unwrap_or_else(arxiv_api_base);
            let meta_url = format!("{api_base}?id_list={}", percent_encode_component(&arxiv_id));
            let meta_entry =
                request_bytes("GET", &meta_url, &[], None, 20, true, MAX_ARXIV_XML_BYTES)
                    .await
                    .ok()
                    .filter(|r| (200..300).contains(&r.status))
                    .and_then(|r| {
                        let xml = String::from_utf8_lossy(&r.body);
                        parse_arxiv_atom_xml(&xml).into_iter().next()
                    });
            let pdf_url = obj
                .get("pdf_url")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("http://127.0.0.1") || s.starts_with("http://localhost"))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("https://arxiv.org/pdf/{arxiv_id}.pdf"));
            let pdf_resp =
                match request_bytes("GET", &pdf_url, &[], None, 60, true, MAX_PDF_DOWNLOAD_BYTES)
                    .await
                {
                    Ok(r) if (200..300).contains(&r.status) => r.body,
                    Ok(r) => {
                        return Some(v4_status_problem(
                            method,
                            StatusCode::BAD_GATEWAY,
                            &format!("arXiv PDF fetch returned HTTP {}", r.status),
                            path,
                            request_id,
                        ))
                    }
                    Err(e) => {
                        return Some(v4_status_problem(
                            method,
                            if e.timed_out {
                                StatusCode::GATEWAY_TIMEOUT
                            } else {
                                StatusCode::BAD_GATEWAY
                            },
                            &e.detail,
                            path,
                            request_id,
                        ))
                    }
                };
            let title = meta_entry
                .as_ref()
                .and_then(|m| m.get("title").and_then(Value::as_str))
                .map(str::to_owned);
            let abstract_t = meta_entry
                .as_ref()
                .and_then(|m| m.get("abstract").and_then(Value::as_str))
                .map(str::to_owned);
            let authors = meta_entry
                .as_ref()
                .and_then(|m| m.get("authors").and_then(Value::as_array))
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            match ingest_pdf_bytes_into_library(
                routes,
                owner_id,
                None,
                pdf_resp,
                format!("{arxiv_id}.pdf"),
                title,
                Some(arxiv_id),
                authors,
                abstract_t,
            )
            .await
            {
                Ok(doc) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &Value::Object(doc),
                    request_id,
                )),
                Err((status, msg)) => {
                    Some(v4_status_problem(method, status, &msg, path, request_id))
                }
            }
        }
        "/api/v4/paper/search-arxiv" => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let q = obj
                .get("query")
                .or_else(|| obj.get("q"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if q.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "query is required",
                    path,
                    request_id,
                ));
            }
            let max_results = obj
                .get("max_results")
                .or_else(|| obj.get("limit"))
                .and_then(Value::as_u64)
                .unwrap_or(10)
                .clamp(1, 50);
            let api_base = obj
                .get("api_base")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("http://127.0.0.1") || s.starts_with("http://localhost"))
                .map(str::to_owned)
                .unwrap_or_else(arxiv_api_base);
            let url = format!(
                "{api_base}?search_query=all:{}&start=0&max_results={max_results}",
                percent_encode_component(q)
            );
            let resp =
                match request_bytes("GET", &url, &[], None, 20, true, MAX_ARXIV_XML_BYTES).await {
                    Ok(r) if (200..300).contains(&r.status) => r,
                    Ok(r) => {
                        return Some(v4_status_problem(
                            method,
                            StatusCode::BAD_GATEWAY,
                            &format!("arXiv search returned HTTP {}", r.status),
                            path,
                            request_id,
                        ))
                    }
                    Err(e) => {
                        return Some(v4_status_problem(
                            method,
                            if e.timed_out {
                                StatusCode::GATEWAY_TIMEOUT
                            } else {
                                StatusCode::BAD_GATEWAY
                            },
                            &e.detail,
                            path,
                            request_id,
                        ))
                    }
                };
            let xml = String::from_utf8_lossy(&resp.body);
            let mut papers = parse_arxiv_atom_xml(&xml);
            // Simple title-token relevance rerank so exact matches float to top.
            let q_lower = q.to_ascii_lowercase();
            let q_tokens: Vec<&str> = q_lower.split_whitespace().collect();
            papers.sort_by(|a, b| {
                let score = |m: &Map<String, Value>| -> usize {
                    let t = m
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let exact = usize::from(t.contains(&q_lower)) * 10;
                    let hits = q_tokens.iter().filter(|tok| t.contains(**tok)).count();
                    exact + hits
                };
                score(b).cmp(&score(a))
            });
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "query": q,
                    "count": papers.len(),
                    "papers": papers.into_iter().map(Value::Object).collect::<Vec<_>>(),
                }),
                request_id,
            ))
        }
        "/api/v4/paper/extract-images" => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let filename = obj
                .get("filename")
                .or_else(|| obj.get("pdf_filename"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !is_safe_segment(filename) {
                return Some(v4_bad_request(
                    method,
                    "Valid filename is required",
                    path,
                    request_id,
                ));
            }
            let pdf_path = papers_dir(routes).join(filename);
            if !pdf_path.is_file() {
                return Some(v4_not_found(
                    method,
                    "Paper PDF not found",
                    path,
                    request_id,
                ));
            }
            let phash = obj
                .get("paper_hash")
                .and_then(Value::as_str)
                .filter(|s| is_safe_segment(s))
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    filename
                        .split('_')
                        .next()
                        .filter(|s| s.len() >= 8)
                        .unwrap_or("paper")
                        .to_owned()
                });
            let out_dir = paper_images_dir(routes, &phash);
            let phash_clone = phash.clone();
            let res = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<Value>> {
                let bytes = std::fs::read(&pdf_path)?;
                Ok(extract_embedded_jpegs(&bytes, &out_dir, &phash_clone))
            })
            .await;
            match res {
                Ok(Ok(images)) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "paper_hash": phash, "images": images, "count": images.len() }),
                    request_id,
                )),
                Ok(Err(e)) => Some(v4_internal_error(method, &e.to_string(), path, request_id)),
                Err(e) => Some(v4_internal_error(method, &e.to_string(), path, request_id)),
            }
        }
        "/api/v4/paper/reparse" => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let filename = obj
                .get("filename")
                .or_else(|| obj.get("pdf_filename"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !is_safe_segment(filename) {
                return Some(v4_bad_request(
                    method,
                    "Valid filename is required",
                    path,
                    request_id,
                ));
            }
            let pdf_path = papers_dir(routes).join(filename);
            if !pdf_path.is_file() {
                return Some(v4_not_found(
                    method,
                    "Paper PDF not found",
                    path,
                    request_id,
                ));
            }
            let res = tokio::task::spawn_blocking(move || -> std::io::Result<(usize, String)> {
                let bytes = std::fs::read(&pdf_path)?;
                Ok(inspect_pdf_bytes(&bytes))
            })
            .await;
            match res {
                Ok(Ok((pages, text))) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "filename": filename,
                        "pages": pages,
                        "text": text,
                        "text_chars": text.len(),
                        "method": "native_pdf_parser",
                    }),
                    request_id,
                )),
                Ok(Err(e)) => Some(v4_internal_error(method, &e.to_string(), path, request_id)),
                Err(e) => Some(v4_internal_error(method, &e.to_string(), path, request_id)),
            }
        }
        "/api/v4/paper/openreview/autofill" => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let raw = obj
                .get("url")
                .or_else(|| obj.get("forum_id"))
                .or_else(|| obj.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if raw.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "OpenReview URL or forum_id is required",
                    path,
                    request_id,
                ));
            }
            let forum_id = if let Ok(parsed) = url::Url::parse(raw) {
                parsed
                    .query_pairs()
                    .find(|(k, _)| k == "id")
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_else(|| raw.to_owned())
            } else {
                raw.to_owned()
            };
            let api_base = obj
                .get("api_base")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("http://127.0.0.1") || s.starts_with("http://localhost"))
                .unwrap_or("https://api2.openreview.net");
            let url = format!(
                "{}/notes?id={}",
                api_base.trim_end_matches('/'),
                percent_encode_component(&forum_id)
            );
            let resp = match request_bytes("GET", &url, &[], None, 15, true, 2 * 1024 * 1024).await
            {
                Ok(r) if (200..300).contains(&r.status) => r,
                Ok(r) => {
                    return Some(v4_status_problem(
                        method,
                        StatusCode::BAD_GATEWAY,
                        &format!("OpenReview API HTTP {}", r.status),
                        path,
                        request_id,
                    ))
                }
                Err(e) => {
                    return Some(v4_status_problem(
                        method,
                        if e.timed_out {
                            StatusCode::GATEWAY_TIMEOUT
                        } else {
                            StatusCode::BAD_GATEWAY
                        },
                        &e.detail,
                        path,
                        request_id,
                    ))
                }
            };
            let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|_| json!({}));
            let note = parsed
                .get("notes")
                .and_then(Value::as_array)
                .and_then(|a| a.first());
            let content = note
                .and_then(|n| n.get("content"))
                .and_then(Value::as_object);
            let field_val = |k: &str| -> Value {
                content
                    .and_then(|c| c.get(k))
                    .map(|v| v.get("value").cloned().unwrap_or_else(|| v.clone()))
                    .unwrap_or(Value::Null)
            };
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "forum_id": forum_id,
                    "title": field_val("title"),
                    "abstract": field_val("abstract"),
                    "authors": field_val("authors"),
                    "keywords": field_val("keywords"),
                    "venue": field_val("venue"),
                    "pdf_url": format!("https://openreview.net/pdf?id={forum_id}"),
                }),
                request_id,
            ))
        }
        "/api/v4/paper/translate/pdf" => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let paper_hash = obj
                .get("paper_hash")
                .or_else(|| obj.get("paper_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let filename = obj
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if paper_hash.is_empty() && filename.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "paper_hash or filename is required",
                    path,
                    request_id,
                ));
            }
            let target_lang = obj
                .get("target_language")
                .or_else(|| obj.get("target_lang"))
                .or_else(|| obj.get("lang"))
                .and_then(Value::as_str)
                .unwrap_or("zh")
                .to_owned();
            let text_excerpt = obj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(8000)
                .collect::<String>();
            let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
            let task_id = spawn_paper_background_task(
                routes,
                owner_id,
                tenant_id_str(Some(ctx)),
                "translate",
                "paper_translate",
                if paper_hash.is_empty() { filename.clone() } else { paper_hash.clone() },
                model,
                "You are an expert academic paper translator. Preserve formulas and citations.",
                format!("Translate the following academic paper content into {target_lang}:\n\n{text_excerpt}"),
                json!({"target_lang": target_lang, "filename": filename, "mode": "pdf"}),
            );
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "task_id": task_id, "status": "running" }),
                request_id,
            ))
        }
        "/api/v4/paper/translate/start" => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            Some(
                start_paper_translate_task(
                    routes,
                    owner_id,
                    tenant_id_str(Some(ctx)),
                    &obj,
                    method,
                    path,
                    request_id,
                )
                .await,
            )
        }
        "/api/v4/paper/report/start" => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            Some(
                start_paper_report_task(
                    routes,
                    owner_id,
                    tenant_id_str(Some(ctx)),
                    &obj,
                    method,
                    path,
                    request_id,
                )
                .await,
            )
        }
        "/api/v4/paper/qa/start" => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let question = obj
                .get("question")
                .or_else(|| obj.get("prompt"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if question.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "question is required",
                    path,
                    request_id,
                ));
            }
            let paper_hash = obj
                .get("paper_hash")
                .or_else(|| obj.get("paper_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let context = obj.get("text").and_then(Value::as_str).unwrap_or("");
            let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
            let task_id = spawn_paper_background_task(
                routes,
                owner_id,
                tenant_id_str(Some(ctx)),
                "qa",
                "paper_qa",
                paper_hash,
                model,
                "Answer questions strictly grounded in the provided academic paper.",
                format!(
                    "Question: {question}\n\nPaper context:\n{}",
                    context.chars().take(12_000).collect::<String>()
                ),
                json!({"question": question}),
            );
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "task_id": task_id, "status": "running" }),
                request_id,
            ))
        }
        "/api/v4/paper/deepen/start" => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let selection = obj
                .get("selection")
                .or_else(|| obj.get("excerpt"))
                .or_else(|| obj.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if selection.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "selection or text is required",
                    path,
                    request_id,
                ));
            }
            let paper_hash = obj
                .get("paper_hash")
                .or_else(|| obj.get("paper_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
            let task_id = spawn_paper_background_task(
                routes,
                owner_id,
                tenant_id_str(Some(ctx)),
                "deepen",
                "paper_deepen",
                paper_hash,
                model,
                "Provide a deep technical explanation and derivation of the selected passage.",
                selection.chars().take(8000).collect(),
                json!({"selection": selection}),
            );
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "task_id": task_id, "status": "running" }),
                request_id,
            ))
        }
        "/api/v4/paper/podcast/start" => {
            Some(podcast::start(routes, method, path, headers, body, principal, request_id).await)
        }
        "/api/v4/paper/video/start" => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let paper_hash = obj
                .get("paper_hash")
                .or_else(|| obj.get("paper_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let text = obj.get("text").and_then(Value::as_str).unwrap_or("").trim();
            if paper_hash.is_empty() && text.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "paper_hash or text is required",
                    path,
                    request_id,
                ));
            }
            let lang = obj
                .get("lang")
                .and_then(Value::as_str)
                .unwrap_or("zh")
                .to_owned();
            let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
            let task_id = spawn_paper_background_task(
                routes,
                owner_id,
                tenant_id_str(Some(ctx)),
                "video",
                "paper_video",
                paper_hash,
                model,
                "Create a scene-by-scene explainer video script and narration storyboard for the paper.",
                format!(
                    "Language: {lang}\n\nPaper:\n{}",
                    text.chars().take(12_000).collect::<String>()
                ),
                json!({"lang": lang}),
            );
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "task_id": task_id, "status": "running" }),
                request_id,
            ))
        }
        "/api/v4/paper/recommend" | "/api/v4/paper/recommend/start" => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let title = obj
                .get("title")
                .or_else(|| obj.get("query"))
                .or_else(|| obj.get("topic"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let paper_hash = obj
                .get("paper_hash")
                .or_else(|| obj.get("paper_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if title.is_empty() && paper_hash.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "title, query, or paper_hash is required",
                    path,
                    request_id,
                ));
            }
            if path == "/api/v4/paper/recommend/start" {
                let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
                let task_id = spawn_paper_background_task(
                    routes,
                    owner_id,
                    tenant_id_str(Some(ctx)),
                    "recommend",
                    "paper_recommend",
                    paper_hash,
                    model,
                    "Recommend related academic papers with concise rationale for each.",
                    format!("Find closely related papers for: {title}"),
                    json!({"query": title}),
                );
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "task_id": task_id, "status": "running" }),
                    request_id,
                ));
            }
            // Synchronous `/api/v4/paper/recommend` via arXiv query
            let api_base = obj
                .get("api_base")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("http://127.0.0.1") || s.starts_with("http://localhost"))
                .map(str::to_owned)
                .unwrap_or_else(arxiv_api_base);
            let q = if title.is_empty() {
                paper_hash.as_str()
            } else {
                title.as_str()
            };
            let url = format!(
                "{api_base}?search_query=all:{}&start=0&max_results=8",
                percent_encode_component(q)
            );
            let papers =
                match request_bytes("GET", &url, &[], None, 15, true, MAX_ARXIV_XML_BYTES).await {
                    Ok(r) if (200..300).contains(&r.status) => {
                        parse_arxiv_atom_xml(&String::from_utf8_lossy(&r.body))
                            .into_iter()
                            .map(Value::Object)
                            .collect::<Vec<_>>()
                    }
                    _ => Vec::new(),
                };
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "query": q, "recommendations": papers, "papers": papers }),
                request_id,
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_arxiv_id_handles_multibyte_chinese_text() {
        assert_eq!(extract_arxiv_id("hep-th/中文测试123"), None);
        assert_eq!(
            extract_arxiv_id("hep-th/9901001"),
            Some("hep-th/9901001".to_owned())
        );
        assert_eq!(
            extract_arxiv_id("2401.12345v2"),
            Some("2401.12345v2".to_owned())
        );
    }
}
