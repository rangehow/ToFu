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
use crate::routes::database_panel::{read_regular_nofollow_bounded, BoundedReadError};
use crate::routes::execution::{HeadlessTextRequest, HeadlessTextTarget, SharedTaskExecutionPort};
use crate::routes::http_client::{
    request_bytes, resolve_owner_provider_target, sse_channel_response,
};
use crate::routes::multipart::parse_multipart;
use crate::routes::{
    guess_mime_type, now_millis, now_seconds, parse_json_body, percent_decode_segment,
    percent_encode_component, random_hex, raw_json_response, require_owner_id,
    serve_conditional_file, sha256_hex, sort_json_value, tenant_id_str, v4_bad_request,
    v4_internal_error, v4_json_response, v4_not_found, v4_status_problem, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;
use bytes::Bytes;
use http::{HeaderMap, Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tofu_storage_client::contract::PAPER_PIPELINE_TASK_NAMESPACE;
use tokio::sync::mpsc;

pub(super) mod podcast;

const MAX_ARXIV_XML_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_PDF_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;
const ARXIV_API_BASE: &str = "https://export.arxiv.org/api/query";

/// Durable paper pipeline task record stored in Storage V2 (`paper.pipeline.task.v1`)
/// with strict `(owner_user_id, tenant, task_id)` isolation.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PaperTaskRecord {
    pub(crate) task_id: String,
    pub(crate) kind: String,
    pub(crate) owner_user_id: i64,
    #[serde(default)]
    tenant: String,
    #[serde(default)]
    report_language: Option<String>,
    #[serde(default)]
    podcast_scope: Option<podcast::Scope>,
    #[serde(default)]
    pub(crate) conversation_id: Option<String>,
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
pub(super) struct PaperTaskStopSignal {
    pub(super) requested: tokio::sync::watch::Sender<bool>,
    pub(super) exited: tokio::sync::watch::Receiver<bool>,
}

pub(crate) enum PaperTaskStop {
    Confirmed,
    NotFound,
    Terminal,
    Unavailable,
}

impl PaperTaskRecord {
    pub(crate) fn to_json(&self) -> Value {
        self.to_json_with_live(self.is_live() && has_live_signal(self.owner_user_id, &self.task_id))
    }

    fn to_json_with_live(&self, worker_active: bool) -> Value {
        let mut obj = Map::new();
        obj.insert("task_id".to_owned(), Value::String(self.task_id.clone()));
        obj.insert("taskId".to_owned(), Value::String(self.task_id.clone()));
        obj.insert("kind".to_owned(), Value::String(self.kind.clone()));
        obj.insert(
            "paper_hash".to_owned(),
            Value::String(self.paper_hash.clone()),
        );
        if let Some(conv_id) = &self.conversation_id {
            obj.insert("conversation_id".to_owned(), Value::String(conv_id.clone()));
            obj.insert("conversationId".to_owned(), Value::String(conv_id.clone()));
        }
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
            obj.insert("workerActive".to_owned(), json!(worker_active));
            if let Some(report) = self.result["content"].as_str() {
                obj.insert("report".to_owned(), json!(report));
            }
        }
        if let Some(err) = &self.error {
            obj.insert("error".to_owned(), Value::String(err.clone()));
        }
        Value::Object(obj)
    }

    pub(super) fn is_live(&self) -> bool {
        matches!(self.status.as_str(), "pending" | "running") && !self.aborted
    }

    pub(super) fn is_owned_by(&self, owner_id: i64, tenant: &str) -> bool {
        self.owner_user_id == owner_id && self.tenant == tenant
    }
}

/// Process-local live cancellation signals ONLY (never retains completed tasks).
/// Durable task state lives exclusively in Storage V2 (`paper.pipeline.task.v1`).
fn active_paper_signals() -> &'static Mutex<HashMap<(i64, String), PaperTaskStopSignal>> {
    static SIGNALS: OnceLock<Mutex<HashMap<(i64, String), PaperTaskStopSignal>>> = OnceLock::new();
    SIGNALS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn has_live_signal(owner_id: i64, task_id: &str) -> bool {
    active_paper_signals()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&(owner_id, task_id.to_owned()))
}

pub(super) fn register_live_signal(owner_id: i64, task_id: &str, signal: PaperTaskStopSignal) {
    active_paper_signals()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((owner_id, task_id.to_owned()), signal);
}

pub(super) fn remove_live_signal(owner_id: i64, task_id: &str) {
    active_paper_signals()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(owner_id, task_id.to_owned()));
}

fn paper_task_record_key(owner_id: i64, task_id: &str) -> String {
    format!("{owner_id}:{task_id}")
}

fn paper_task_command_id(
    owner_id: i64,
    task_id: &str,
    timestamp_ms: i64,
    payload: &Map<String, Value>,
) -> String {
    let canonical = serde_json::to_string(&sort_json_value(&Value::Object(payload.clone())))
        .unwrap_or_default();
    let full_hex = sha256_hex(canonical.as_bytes());
    let digest = full_hex.get(..16).unwrap_or(&full_hex);
    format!("paper-task:{owner_id}:{task_id}:{timestamp_ms}:{digest}")
}

pub(super) async fn persist_paper_task(routes: &NativeRoutes, rec: &PaperTaskRecord) {
    let Ok(value) = serde_json::to_value(rec) else {
        return;
    };
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PAPER_PIPELINE_TASK_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(paper_task_record_key(rec.owner_user_id, &rec.task_id)),
    );
    payload.insert("user_id".to_owned(), Value::from(rec.owner_user_id));
    payload.insert("value".to_owned(), value);
    let cmd_id = paper_task_command_id(rec.owner_user_id, &rec.task_id, now_millis(), &payload);
    let _ = routes.command("record.put", payload, Some(cmd_id)).await;
}

pub(super) async fn load_paper_task_record(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    task_id: &str,
) -> Option<PaperTaskRecord> {
    if task_id.is_empty() {
        return None;
    }
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PAPER_PIPELINE_TASK_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(paper_task_record_key(owner_id, task_id)),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let row = routes.query("record.get", payload).await.ok()?;
    let value = row.get("value")?.clone();
    if value.is_null() {
        return None;
    }
    let rec: PaperTaskRecord = serde_json::from_value(value).ok()?;
    (rec.task_id == task_id && rec.is_owned_by(owner_id, tenant)).then_some(rec)
}

pub(super) async fn list_owner_paper_tasks(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
) -> Vec<PaperTaskRecord> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PAPER_PIPELINE_TASK_NAMESPACE.to_owned()),
    );
    payload.insert("prefix".to_owned(), Value::String(format!("{owner_id}:")));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("include_value".to_owned(), Value::Bool(true));
    payload.insert("limit".to_owned(), Value::from(1000));
    let Ok(resp) = routes.query("record.list", payload).await else {
        return Vec::new();
    };
    resp.as_array()
        .or_else(|| resp.get("items").and_then(Value::as_array))
        .or_else(|| resp.get("records").and_then(Value::as_array))
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let value = item.get("value").unwrap_or(item).clone();
            serde_json::from_value::<PaperTaskRecord>(value).ok()
        })
        .filter(|rec| rec.is_owned_by(owner_id, tenant))
        .collect()
}

pub(crate) async fn get_paper_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    task_id: &str,
) -> Option<Value> {
    load_paper_task_record(routes, owner_id, tenant, task_id)
        .await
        .map(|rec| rec.to_json())
}

pub(crate) async fn lookup_paper_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    kind: &str,
    paper_hash: &str,
) -> Option<Value> {
    list_owner_paper_tasks(routes, owner_id, tenant)
        .await
        .into_iter()
        .filter(|r| r.kind == kind && (paper_hash.is_empty() || r.paper_hash == paper_hash))
        .max_by(|a, b| a.updated_at.total_cmp(&b.updated_at))
        .map(|rec| rec.to_json())
}

pub(crate) async fn lookup_paper_report_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    paper_hash: &str,
    language: &str,
    live_only: bool,
) -> Option<Value> {
    let task = list_owner_paper_tasks(routes, owner_id, tenant)
        .await
        .into_iter()
        .filter(|task| {
            task.kind == "report"
                && task.paper_hash == paper_hash
                && task.report_language.as_deref() == Some(language)
        })
        .max_by(|left, right| {
            left.created_at
                .total_cmp(&right.created_at)
                .then_with(|| left.task_id.cmp(&right.task_id))
        })?;
    let worker_live = task.is_live() && has_live_signal(owner_id, &task.task_id);
    if live_only && !worker_live {
        return None;
    }
    Some(json!({"task_id":task.task_id,"status":task.status,"paper_hash":task.paper_hash}))
}

pub(crate) async fn abort_paper_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    task_id: &str,
) -> bool {
    let Some(mut rec) = load_paper_task_record(routes, owner_id, tenant, task_id).await else {
        return false;
    };
    if rec.podcast_scope.is_some() {
        return false;
    }
    if let Some(signal) = active_paper_signals()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(owner_id, task_id.to_owned()))
        .cloned()
    {
        signal.requested.send_replace(true);
    }
    rec.aborted = true;
    rec.status = "aborted".to_owned();
    rec.stage = "aborted".to_owned();
    rec.updated_at = now_seconds();
    persist_paper_task(routes, &rec).await;
    true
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

    fn stop_result(self, task: &PaperTaskRecord) -> Option<PaperTaskStop> {
        if !self.matches(task) {
            Some(PaperTaskStop::NotFound)
        } else if task.status == "aborted" && task.aborted {
            Some(PaperTaskStop::Confirmed)
        } else if !task.is_live() || (self == Self::Podcast && task.stage == "publishing") {
            Some(PaperTaskStop::Terminal)
        } else {
            None
        }
    }
}

pub(crate) async fn stop_paper_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    task_id: &str,
    kind: CancellablePaperKind,
) -> PaperTaskStop {
    let Some(task) = load_paper_task_record(routes, owner_id, tenant, task_id).await else {
        return PaperTaskStop::NotFound;
    };
    if let Some(result) = kind.stop_result(&task) {
        return result;
    }
    let signal = active_paper_signals()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&(owner_id, task_id.to_owned()))
        .cloned();
    if let Some(mut signal) = signal {
        signal.requested.send_replace(true);
        let _ = signal.exited.wait_for(|exited| *exited).await;
    }
    // Another stop can win between the first read and signal lookup.
    // Completion also unregisters its signal after committing the result.
    // In either case only a fresh, scoped row can tell us which one won.
    load_paper_task_record(routes, owner_id, tenant, task_id)
        .await
        .and_then(|task| kind.stop_result(&task))
        .unwrap_or(PaperTaskStop::Unavailable)
}

pub(super) async fn finish_paper_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    task_id: &str,
    stop_requested: bool,
    outcome: Result<Option<Value>, String>,
) -> Option<Value> {
    let mut task = load_paper_task_record(routes, owner_id, tenant, task_id).await?;
    if task.aborted {
        return None;
    }
    let outcome = if stop_requested {
        outcome.map(|_| None)
    } else {
        outcome
    };
    task.updated_at = now_seconds();
    let event = match outcome {
        Ok(None) => {
            task.aborted = true;
            task.status = "aborted".to_owned();
            task.stage = "aborted".to_owned();
            json!({"type":"aborted","status":"aborted"})
        }
        Ok(Some(result)) => {
            task.status = "done".to_owned();
            task.progress = 1.0;
            task.stage = "done".to_owned();
            task.result = result.clone();
            persist_domain_artifact(routes, &task, &result).await;
            json!({"type":"done","status":"done","progress":1.0,"result":result})
        }
        Err(error) => {
            task.status = "error".to_owned();
            task.stage = "error".to_owned();
            task.error = Some(error.clone());
            json!({"type":"error","status":"error","error":error})
        }
    };
    persist_paper_task(routes, &task).await;
    if let Some(conv_id) = &task.conversation_id {
        routes.notify_conv_changed(owner_id, conv_id, None, false);
    }
    Some(event)
}

async fn persist_domain_artifact(routes: &NativeRoutes, task: &PaperTaskRecord, result: &Value) {
    if task.paper_hash.is_empty() {
        return;
    }
    let content = result.get("content").and_then(Value::as_str).unwrap_or("");
    if content.is_empty() {
        return;
    }
    let model = result
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match task.kind.as_str() {
        "report" => {
            let lang = task.report_language.as_deref().unwrap_or("zh");
            let mut payload = Map::new();
            payload.insert("user_id".to_owned(), Value::from(task.owner_user_id));
            payload.insert(
                "paper_hash".to_owned(),
                Value::String(task.paper_hash.clone()),
            );
            payload.insert("lang".to_owned(), Value::String(lang.to_owned()));
            payload.insert("report".to_owned(), Value::String(content.to_owned()));
            payload.insert("model".to_owned(), Value::String(model.to_owned()));
            payload.insert(
                "meta".to_owned(),
                json!({ "task_id": task.task_id, "conversation_id": task.conversation_id }),
            );
            payload.insert("created_at".to_owned(), json!(task.created_at as i64));
            let _ = routes
                .command(
                    "paper.report.upsert",
                    payload,
                    Some(format!("paper-report-upsert:{}", task.task_id)),
                )
                .await;
        }
        "translate" => {
            let lang = result
                .get("target_lang")
                .and_then(Value::as_str)
                .unwrap_or("zh");
            let mut payload = Map::new();
            payload.insert("user_id".to_owned(), Value::from(task.owner_user_id));
            payload.insert(
                "paper_hash".to_owned(),
                Value::String(task.paper_hash.clone()),
            );
            payload.insert("lang".to_owned(), Value::String(lang.to_owned()));
            payload.insert("translated".to_owned(), Value::String(content.to_owned()));
            payload.insert("model".to_owned(), Value::String(model.to_owned()));
            payload.insert("created_at".to_owned(), json!(task.created_at as i64));
            let _ = routes
                .command(
                    "paper.translation.upsert",
                    payload,
                    Some(format!("paper-translation-upsert:{}", task.task_id)),
                )
                .await;
        }
        _ => {}
    }
}

pub(super) fn push_paper_event(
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
    tofu_paper::pdf_text::extract_pdf_text(bytes)
}

fn write_private_paper_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to overwrite non-regular paper file",
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    tofu_core_utils::json_store::write_private_bytes_atomic(path, bytes)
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
                    if write_private_paper_file(&path, slice).is_ok() {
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
    let payload = crate::routes::envelopes::json_object_map(payload);
    let saved = routes
        .command("paper.library.put", payload, Some(receipt))
        .await
        .map_err(|_| unavailable())?;
    if saved["saved"] != true {
        return Err(unavailable());
    }
    Ok(title)
}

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
        crate::spawn_blocking(move || -> std::io::Result<(usize, String, Vec<Value>)> {
            std::fs::create_dir_all(&pdir)?;
            write_private_paper_file(&pdf_path, &pdf_bytes)?;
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

pub(super) async fn execute_paper_headless_text(
    execution: Option<&SharedTaskExecutionPort>,
    owner_id: i64,
    tenant: &str,
    lineage: &str,
    target: &crate::routes::http_client::ResolvedProviderTarget,
    system_prompt: Option<&str>,
    messages: Vec<Value>,
    temperature: Option<f64>,
    max_output_tokens: Option<u64>,
    stop: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<Option<(String, String)>, String> {
    let Some(port) = execution else {
        return Err("Headless execution host is unavailable".to_owned());
    };
    let req = HeadlessTextRequest {
        tenant_id: tenant.to_owned(),
        lineage: lineage.to_owned(),
        target: HeadlessTextTarget {
            model_id: target.model_id.clone(),
            wire_model: target.wire_model.clone(),
            provider_id: target.provider_id.clone(),
            base_url: target.base_url.clone(),
            protocol: target.protocol.clone(),
            api_key: target.api_key.clone(),
            extra_headers: target.extra_headers.clone(),
        },
        system_prompt: system_prompt.map(str::to_owned),
        messages,
        temperature,
        max_output_tokens,
        cancel: stop,
    };
    match port.execute_headless_text(owner_id, req).await {
        Ok(Some(resp)) => Ok(Some((resp.text, resp.model))),
        Ok(None) => Ok(None),
        Err(err) => Err(err.detail),
    }
}

async fn run_paper_llm_text(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    kind: &str,
    model: Option<&str>,
    system_prompt: &str,
    user_prompt: &str,
    mut stop: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<Option<(String, String)>, String> {
    let resolve = resolve_owner_provider_target(routes, owner_id, tenant, model, None, "chat");
    let target = if let Some(signal) = stop.as_mut() {
        tokio::select! {
            biased;
            _ = signal.wait_for(|requested| *requested) => return Ok(None),
            result = resolve => result?,
        }
    } else {
        resolve.await?
    };
    execute_paper_headless_text(
        routes.task_execution(),
        owner_id,
        tenant,
        &format!("paper_{kind}"),
        &target,
        Some(system_prompt),
        vec![json!({"role": "user", "content": user_prompt})],
        None,
        None,
        stop,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn spawn_paper_background_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: String,
    kind: &'static str,
    push_channel: &'static str,
    paper_hash: String,
    conversation_id: Option<String>,
    model: Option<String>,
    system_prompt: impl Into<String>,
    user_prompt: String,
    fallback_result: Value,
) -> String {
    let system_prompt = system_prompt.into();
    let task_id = format!(
        "paper_{}_{}",
        kind,
        random_hex(8).unwrap_or_else(|_| format!("{}", now_millis()))
    );
    let now = now_seconds();
    let (requested, cancellation) = tokio::sync::watch::channel(false);
    let (finished, exited) = tokio::sync::watch::channel(false);
    let stop_signal = PaperTaskStopSignal { requested, exited };
    register_live_signal(owner_id, &task_id, stop_signal.clone());

    let record = PaperTaskRecord {
        task_id: task_id.clone(),
        kind: kind.to_owned(),
        owner_user_id: owner_id,
        tenant: tenant.clone(),
        report_language: fallback_result["lang"]
            .as_str()
            .filter(|_| kind == "report")
            .map(str::to_owned),
        podcast_scope: None,
        conversation_id: conversation_id.clone(),
        paper_hash: paper_hash.clone(),
        status: "running".to_owned(),
        progress: 0.05,
        stage: "starting".to_owned(),
        result: Value::Null,
        error: None,
        aborted: false,
        created_at: now,
        updated_at: now,
    };
    persist_paper_task(routes, &record).await;

    let store = routes.store_arc();
    let data_dir = routes.data_dir();
    let hub = routes.push_hub().cloned();
    let execution = routes.task_execution().cloned();
    let conv_notify = routes.clone_for_background(store, data_dir, execution);
    let tid = task_id.clone();

    crate::spawn_task(async move {
        push_paper_event(
            hub.as_ref(),
            owner_id,
            push_channel,
            &tid,
            json!({"type": "progress", "stage": "running", "progress": 0.25}),
        );
        let outcome = run_paper_llm_text(
            &conv_notify,
            owner_id,
            &tenant,
            kind,
            model.as_deref(),
            &system_prompt,
            &user_prompt,
            Some(cancellation.clone()),
        )
        .await
        .map(|response| {
            response.map(|(content, used_model)| {
                let mut report = fallback_result.as_object().cloned().unwrap_or_default();
                let content = match report
                    .get("lang")
                    .and_then(Value::as_str)
                    .filter(|lang| tofu_paper::review::is_review_lang(lang))
                {
                    Some(lang) => tofu_paper::review::finalize_review_body(
                        &content,
                        tofu_paper::review::parse_report_lang(lang, None)["ui_lang"]
                            .as_str()
                            .unwrap_or("en"),
                    ),
                    None => content,
                };
                report.insert("content".to_owned(), Value::String(content.clone()));
                report.insert("text".to_owned(), Value::String(content));
                report.insert("model".to_owned(), Value::String(used_model));
                report.insert("paper_hash".to_owned(), Value::String(paper_hash));
                Value::Object(report)
            })
        });
        let stop_requested = *stop_signal.requested.borrow();
        let event = finish_paper_task(
            &conv_notify,
            owner_id,
            &tenant,
            &tid,
            stop_requested,
            outcome,
        )
        .await;
        remove_live_signal(owner_id, &tid);
        drop(stop_signal);
        finished.send_replace(true);
        if let Some(event) = event {
            push_paper_event(hub.as_ref(), owner_id, push_channel, &tid, event);
        }
    });

    task_id
}

async fn load_library_paper_text(routes: &NativeRoutes, owner_id: i64, paper_id: &str) -> String {
    library_source(routes, owner_id, paper_id, true).await
}

async fn library_source(
    routes: &NativeRoutes,
    owner_id: i64,
    paper_id: &str,
    allow_title: bool,
) -> String {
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
                .or_else(|| if allow_title { v.get("title") } else { None })
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned())
        })
        .unwrap_or_default()
}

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
    let conversation_id = obj
        .get("conversation_id")
        .or_else(|| obj.get("conversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let task_id = spawn_paper_background_task(
        routes,
        owner_id,
        tenant,
        "translate",
        "paper_translate",
        paper_hash,
        conversation_id,
        model,
        "Translate the academic paper accurately into the requested language.",
        format!("Target language: {lang}\n\n{text}"),
        json!({"target_lang": lang}),
    )
    .await;
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "task_id": task_id, "status": "running" }),
        request_id,
    )
}

pub(crate) async fn start_paper_report_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: String,
    obj: &Map<String, Value>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let lang = obj
        .get("lang")
        .or_else(|| obj.get("language"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("zh");
    let review = tofu_paper::review::is_review_lang(lang);
    let mut paper_hash = obj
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
        .or_else(|| if review { None } else { obj.get("title") })
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if paper_hash.is_empty() && raw_text.is_empty() {
        return v4_bad_request(method, "paper_hash or text is required", path, request_id);
    }
    let text = if raw_text.is_empty() {
        library_source(routes, owner_id, &paper_hash, !review).await
    } else {
        raw_text.to_owned()
    };
    let (system, user) = if review {
        if text.is_empty() {
            return v4_bad_request(
                method,
                "No paper_text provided for review",
                path,
                request_id,
            );
        }
        paper_hash = super::paper::paper_text_hash(&text);
        let parsed = tofu_paper::review::parse_report_lang(lang, None);
        (
            tofu_paper::review::manuscript_review_prompt(
                parsed["venue"].as_str().unwrap_or("generic"),
                parsed["ui_lang"].as_str().unwrap_or("en"),
            ),
            format!("Manuscript:\n{text}"),
        )
    } else {
        (
            "Produce a thorough structured academic reading report in Markdown.".to_owned(),
            format!("Language: {lang}\n\nPaper:\n{text}"),
        )
    };
    let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
    let conversation_id = obj
        .get("conversation_id")
        .or_else(|| obj.get("conversationId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let task_id = spawn_paper_background_task(
        routes,
        owner_id,
        tenant,
        "report",
        "paper_report",
        paper_hash.clone(),
        conversation_id,
        model,
        system,
        user,
        json!({"lang": lang}),
    )
    .await;
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "task_id": task_id, "status": "running","paper_hash":paper_hash }),
        request_id,
    )
}

fn arxiv_api_base() -> String {
    ARXIV_API_BASE.to_owned()
}

fn paper_media_tenant_matches(routes: &NativeRoutes, principal: Option<&AuthContext>) -> bool {
    let tenant = tenant_id_str(principal);
    if tenant.is_empty() {
        return true;
    }
    routes
        .store
        .bound_tofudb_tenant()
        .is_some_and(|bound_tenant| tenant == bound_tenant.to_string())
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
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
                    let Some(_owner_id) = require_owner_id(principal) else {
                        return Some(v4_unauthorized(method, path, request_id));
                    };
                    if !paper_media_tenant_matches(routes, principal) {
                        return Some(v4_not_found(
                            method,
                            "Paper image not found",
                            path,
                            request_id,
                        ));
                    }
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
                    // TODO(enterprise): `data/paper_images/{phash}` and legacy
                    // `uploads/papers/images/{phash}` remain flat shared
                    // directories without a unified owner index across uploads,
                    // `extract-images`, and cached reports; scope directories
                    // and lookup records by `(tenant_id, owner_user_id)` before
                    // enabling multi-user deployments.
                    let images_root = routes.data_dir().join("paper_images");
                    let native_dir = paper_images_dir(routes, &phash);
                    let native = native_dir.join(&fname);
                    let native_ok = tokio::fs::symlink_metadata(&images_root)
                        .await
                        .is_ok_and(|m| m.file_type().is_dir())
                        && tokio::fs::symlink_metadata(&native_dir)
                            .await
                            .is_ok_and(|m| m.file_type().is_dir())
                        && tokio::fs::symlink_metadata(&native)
                            .await
                            .is_ok_and(|m| m.file_type().is_file());
                    let file = if native_ok {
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
                            "private, no-store",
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
                let Some(_owner_id) = require_owner_id(principal) else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                if !paper_media_tenant_matches(routes, principal) {
                    return Some(v4_not_found(
                        method,
                        "Paper PDF not found",
                        path,
                        request_id,
                    ));
                }
                let fname = percent_decode_segment(raw_fname).unwrap_or_default();
                if !is_safe_segment(&fname) {
                    return Some(v4_bad_request(
                        method,
                        "Invalid PDF filename",
                        path,
                        request_id,
                    ));
                }
                // TODO(enterprise): `uploads/papers/{fname}` remains a flat
                // shared directory without a filename-indexed ownership table;
                // scope directories and lookup records by
                // `(tenant_id, owner_user_id)` before enabling multi-user
                // deployments.
                let dir = papers_dir(routes);
                if !tokio::fs::symlink_metadata(&dir)
                    .await
                    .is_ok_and(|m| m.file_type().is_dir())
                {
                    return Some(v4_not_found(
                        method,
                        "Paper PDF not found",
                        path,
                        request_id,
                    ));
                }
                let file = dir.join(&fname);
                return Some(
                    serve_conditional_file(
                        method,
                        headers,
                        &file,
                        "application/pdf",
                        "private, no-store",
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
            crate::spawn_task(async move {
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
            let res = crate::spawn_blocking(move || -> Result<Vec<Value>, BoundedReadError> {
                let bytes = read_regular_nofollow_bounded(&pdf_path, MAX_PDF_DOWNLOAD_BYTES)?;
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
                Ok(Err(
                    BoundedReadError::NotFound
                    | BoundedReadError::Symlink
                    | BoundedReadError::NotRegularFile,
                )) => Some(v4_not_found(
                    method,
                    "Paper PDF not found",
                    path,
                    request_id,
                )),
                Ok(Err(BoundedReadError::TooLarge { limit })) => Some(v4_status_problem(
                    method,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &format!("Paper PDF exceeds {limit}-byte limit"),
                    path,
                    request_id,
                )),
                Ok(Err(BoundedReadError::Io(e))) => {
                    Some(v4_internal_error(method, &e.to_string(), path, request_id))
                }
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
            let res =
                crate::spawn_blocking(move || -> Result<(usize, String), BoundedReadError> {
                    let bytes = read_regular_nofollow_bounded(&pdf_path, MAX_PDF_DOWNLOAD_BYTES)?;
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
                Ok(Err(
                    BoundedReadError::NotFound
                    | BoundedReadError::Symlink
                    | BoundedReadError::NotRegularFile,
                )) => Some(v4_not_found(
                    method,
                    "Paper PDF not found",
                    path,
                    request_id,
                )),
                Ok(Err(BoundedReadError::TooLarge { limit })) => Some(v4_status_problem(
                    method,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &format!("Paper PDF exceeds {limit}-byte limit"),
                    path,
                    request_id,
                )),
                Ok(Err(BoundedReadError::Io(e))) => {
                    Some(v4_internal_error(method, &e.to_string(), path, request_id))
                }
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
            let raw_text = obj.get("text").and_then(Value::as_str).unwrap_or("").trim();
            let text_body = if raw_text.is_empty() && !paper_hash.is_empty() {
                load_library_paper_text(routes, owner_id, &paper_hash).await
            } else {
                raw_text.to_owned()
            };
            let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
            let conversation_id = obj
                .get("conversation_id")
                .or_else(|| obj.get("conversationId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let task_id = spawn_paper_background_task(
                routes,
                owner_id,
                tenant_id_str(Some(ctx)),
                "translate",
                "paper_translate",
                if paper_hash.is_empty() {
                    filename.clone()
                } else {
                    paper_hash.clone()
                },
                conversation_id,
                model,
                "You are an expert academic paper translator. Preserve formulas and citations.",
                format!("Translate the following academic paper content into {target_lang}:\n\n{text_body}"),
                json!({"target_lang": target_lang, "filename": filename, "mode": "pdf"}),
            )
            .await;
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
            let mut obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if obj.contains_key("project_id")
                && obj
                    .get("lang")
                    .or_else(|| obj.get("language"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| tofu_paper::review::is_review_lang(s.trim()))
            {
                let text = match super::paper::project_review_source(
                    routes, ctx, &obj, method, path, request_id,
                )
                .await
                {
                    Ok(text) => text,
                    Err(response) => return Some(response),
                };
                obj.insert("text".into(), Value::String(text));
            }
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
            let raw_context = obj.get("text").and_then(Value::as_str).unwrap_or("").trim();
            let context = if raw_context.is_empty() && !paper_hash.is_empty() {
                load_library_paper_text(routes, owner_id, &paper_hash).await
            } else {
                raw_context.to_owned()
            };
            let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
            let conversation_id = obj
                .get("conversation_id")
                .or_else(|| obj.get("conversationId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let task_id = spawn_paper_background_task(
                routes,
                owner_id,
                tenant_id_str(Some(ctx)),
                "qa",
                "paper_qa",
                paper_hash,
                conversation_id,
                model,
                "Answer questions strictly grounded in the provided academic paper.",
                format!("Question: {question}\n\nPaper context:\n{context}"),
                json!({"question": question}),
            )
            .await;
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
            let conversation_id = obj
                .get("conversation_id")
                .or_else(|| obj.get("conversationId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let task_id = spawn_paper_background_task(
                routes,
                owner_id,
                tenant_id_str(Some(ctx)),
                "deepen",
                "paper_deepen",
                paper_hash,
                conversation_id,
                model,
                "Provide a deep technical explanation and derivation of the selected passage.",
                selection.to_owned(),
                json!({"selection": selection}),
            )
            .await;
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
            let raw_text = obj.get("text").and_then(Value::as_str).unwrap_or("").trim();
            if paper_hash.is_empty() && raw_text.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "paper_hash or text is required",
                    path,
                    request_id,
                ));
            }
            let text = if raw_text.is_empty() && !paper_hash.is_empty() {
                load_library_paper_text(routes, owner_id, &paper_hash).await
            } else {
                raw_text.to_owned()
            };
            let lang = obj
                .get("lang")
                .and_then(Value::as_str)
                .unwrap_or("zh")
                .to_owned();
            let model = obj.get("model").and_then(Value::as_str).map(str::to_owned);
            let conversation_id = obj
                .get("conversation_id")
                .or_else(|| obj.get("conversationId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let task_id = spawn_paper_background_task(
                routes,
                owner_id,
                tenant_id_str(Some(ctx)),
                "video",
                "paper_video",
                paper_hash,
                conversation_id,
                model,
                "Create a scene-by-scene explainer video script and narration storyboard for the paper.",
                format!("Language: {lang}\n\nPaper:\n{text}"),
                json!({"lang": lang}),
            )
            .await;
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
                let conversation_id = obj
                    .get("conversation_id")
                    .or_else(|| obj.get("conversationId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let task_id = spawn_paper_background_task(
                    routes,
                    owner_id,
                    tenant_id_str(Some(ctx)),
                    "recommend",
                    "paper_recommend",
                    paper_hash,
                    conversation_id,
                    model,
                    "Recommend related academic papers with concise rationale for each.",
                    format!("Find closely related papers for: {title}"),
                    json!({"query": title}),
                )
                .await;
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

    struct StubPaperStore {
        bound_tenant: Option<u64>,
    }

    #[tokio::test]
    async fn stop_follows_the_durable_winner_when_the_signal_disappears_during_lookup() {
        struct FinishingStore {
            first: std::sync::atomic::AtomicBool,
            last: Value,
        }
        impl crate::routes::ApiStoragePort for FinishingStore {
            fn query(
                &self,
                op: &str,
                _: &Map<String, Value>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                assert_eq!(op, "record.get");
                let mut task = json!({
                    "task_id":"finishing", "kind":"report", "owner_user_id":7, "tenant":"scope",
                    "paper_hash":"paper", "progress":0.0, "result":null, "created_at":1.0,
                    "updated_at":1.0, "aborted":false, "stage":"running", "status":"running"
                });
                // First read captured a live row before the worker committed
                // its terminal state and unregistered its signal.
                if !self.first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    for (key, value) in self.last.as_object().unwrap() {
                        task[key] = value.clone();
                    }
                }
                Ok(json!({"value":task}))
            }

            fn command(
                &self,
                _: &str,
                _: &Map<String, Value>,
                _: Option<&str>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                panic!("a stop request must never overwrite the worker's terminal row");
            }
        }
        async fn stop(last: Value) -> PaperTaskStop {
            let routes = NativeRoutes::with_store(Arc::new(FinishingStore {
                first: true.into(),
                last,
            }));
            stop_paper_task(
                &routes,
                7,
                "scope",
                "finishing",
                CancellablePaperKind::Report,
            )
            .await
        }
        let aborted = json!({"status":"aborted","aborted":true});
        assert!(matches!(
            stop(aborted.clone()).await,
            PaperTaskStop::Confirmed
        ));
        assert!(matches!(
            stop(json!({"status":"done"})).await,
            PaperTaskStop::Terminal
        ));
        assert!(matches!(stop(json!({})).await, PaperTaskStop::Unavailable));
        for field in ["tenant", "task_id", "kind"] {
            let mut wrong = aborted.clone();
            wrong[field] = json!("other");
            assert!(!matches!(stop(wrong).await, PaperTaskStop::Confirmed));
        }
    }

    impl crate::routes::ApiStoragePort for StubPaperStore {
        fn bound_tofudb_tenant(&self) -> Option<u64> {
            self.bound_tenant
        }

        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
    }

    #[tokio::test]
    async fn paper_media_routes_enforce_auth_private_cache_and_reject_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let uploads_dir = tmp.path().join("uploads");
        let phash = "abcdef0123456789";
        let img_dir = data_dir.join("paper_images").join(phash);
        let pdf_dir = uploads_dir.join("papers");
        std::fs::create_dir_all(&img_dir).unwrap();
        std::fs::create_dir_all(&pdf_dir).unwrap();
        let secret = tmp.path().join("secret.bin");
        std::fs::write(&secret, b"top-secret").unwrap();
        std::fs::write(img_dir.join("fig_001.png"), b"\x89PNG\r\n\x1a\nok").unwrap();
        std::fs::write(pdf_dir.join("sample.pdf"), b"%PDF-1.7\nbody").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, img_dir.join("link.png")).unwrap();
            std::os::unix::fs::symlink(&secret, pdf_dir.join("link.pdf")).unwrap();
            std::os::unix::fs::symlink(&img_dir, data_dir.join("paper_images").join("linkedhash"))
                .unwrap();
        }

        let routes = NativeRoutes::with_store(Arc::new(StubPaperStore {
            bound_tenant: Some(42),
        }))
        .with_data_dir(&data_dir)
        .with_uploads_dir(&uploads_dir);
        let headers = HeaderMap::new();
        let open_principal = crate::auth::open_mode_admin_context(1, None).unwrap();
        let matching_tenant = crate::auth::tenant_principal_context(
            "k-match",
            "match",
            std::collections::BTreeSet::from(["agents:paper".to_owned()]),
            1,
            "acct-1",
            "42",
        )
        .unwrap();
        let wrong_tenant = crate::auth::tenant_principal_context(
            "k-wrong",
            "wrong",
            std::collections::BTreeSet::from(["agents:paper".to_owned()]),
            1,
            "acct-2",
            "99",
        )
        .unwrap();

        let img_path = format!("/api/paper/images/{phash}/fig_001.png");
        let pdf_path = "/api/paper/pdf/sample.pdf";

        // Missing principal fails closed with 401.
        for path in [img_path.as_str(), pdf_path] {
            let unauth = handle(&routes, &Method::GET, path, &headers, &[], None, "r1")
                .await
                .unwrap();
            assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "{path}");
        }

        // Open-mode local principal and matching tenant receive private, no-store.
        for principal in [&open_principal, &matching_tenant] {
            for path in [img_path.as_str(), pdf_path] {
                let resp = handle(
                    &routes,
                    &Method::GET,
                    path,
                    &headers,
                    &[],
                    Some(principal),
                    "r2",
                )
                .await
                .unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{path}");
                assert_eq!(
                    resp.headers()
                        .get(http::header::CACHE_CONTROL)
                        .and_then(|v| v.to_str().ok()),
                    Some("private, no-store"),
                    "{path}"
                );
            }
        }

        // Mismatched tenant fails closed with 404.
        for path in [img_path.as_str(), pdf_path] {
            let resp = handle(
                &routes,
                &Method::GET,
                path,
                &headers,
                &[],
                Some(&wrong_tenant),
                "r3",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
        }

        // Symlinked image, symlinked image directory, and symlinked PDF are rejected with 404.
        #[cfg(unix)]
        for path in [
            format!("/api/paper/images/{phash}/link.png"),
            "/api/paper/images/linkedhash/fig_001.png".to_owned(),
            "/api/paper/pdf/link.pdf".to_owned(),
        ] {
            let resp = handle(
                &routes,
                &Method::GET,
                &path,
                &headers,
                &[],
                Some(&open_principal),
                "r4",
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[test]
    fn paper_task_command_id_distinguishes_same_ms_payloads_and_is_canonical() {
        let mut a = Map::new();
        a.insert("status".to_owned(), json!("running"));
        a.insert("progress".to_owned(), json!(0.2));

        let mut a_reordered = Map::new();
        a_reordered.insert("progress".to_owned(), json!(0.2));
        a_reordered.insert("status".to_owned(), json!("running"));

        let mut b = Map::new();
        b.insert("status".to_owned(), json!("running"));
        b.insert("progress".to_owned(), json!(0.8));

        let id_a = paper_task_command_id(7, "task-1", 1_700_000_000_000, &a);
        let id_a_reordered = paper_task_command_id(7, "task-1", 1_700_000_000_000, &a_reordered);
        let id_b = paper_task_command_id(7, "task-1", 1_700_000_000_000, &b);

        assert_eq!(id_a, id_a_reordered);
        assert_ne!(id_a, id_b);
        assert!(id_a.starts_with("paper-task:7:task-1:1700000000000:"));
    }

    #[tokio::test]
    async fn paper_pipeline_pdf_reads_and_private_writes_reject_symlink_fifo_and_oversize() {
        use http::header::CONTENT_TYPE;
        use http::HeaderValue;
        use std::io::Write as _;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let uploads_dir = tmp.path().join("uploads");
        let pdf_dir = uploads_dir.join("papers");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&pdf_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let routes = NativeRoutes::with_store(Arc::new(StubPaperStore { bound_tenant: None }))
            .with_data_dir(&data_dir)
            .with_uploads_dir(&uploads_dir);
        let principal = crate::auth::open_mode_admin_context(1, None).unwrap();
        let mut hdr = HeaderMap::new();
        hdr.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        let sample_pdf = b"%PDF-1.4\n1 0 obj<</Type/Page>>endobj\n";
        std::fs::write(pdf_dir.join("ok.pdf"), sample_pdf).unwrap();
        let outside_pdf = outside.join("outside.pdf");
        std::fs::write(&outside_pdf, sample_pdf).unwrap();
        let big_pdf = pdf_dir.join("big.pdf");
        {
            let mut f = std::fs::File::create(&big_pdf).unwrap();
            f.write_all(sample_pdf).unwrap();
            f.set_len(MAX_PDF_DOWNLOAD_BYTES as u64 + 1).unwrap();
        }

        let call = |endpoint: &'static str, fname: &str| {
            let routes = Arc::clone(&routes);
            let hdr = hdr.clone();
            let principal = principal.clone();
            let body = serde_json::to_vec(&json!({ "filename": fname })).unwrap();
            async move {
                handle(
                    &routes,
                    &Method::POST,
                    endpoint,
                    &hdr,
                    &body,
                    Some(&principal),
                    "req-pp",
                )
                .await
                .unwrap()
                .status()
            }
        };

        for ep in ["/api/v4/paper/reparse", "/api/v4/paper/extract-images"] {
            assert_eq!(call(ep, "ok.pdf").await, StatusCode::OK, "{ep}");
            assert_eq!(call(ep, "missing.pdf").await, StatusCode::NOT_FOUND, "{ep}");
            assert_eq!(
                call(ep, "big.pdf").await,
                StatusCode::PAYLOAD_TOO_LARGE,
                "{ep}"
            );
        }

        // write_private_paper_file supports creating & overwriting regular files.
        let out_file = tmp.path().join("fig.jpg");
        write_private_paper_file(&out_file, b"v1").unwrap();
        write_private_paper_file(&out_file, b"v2").unwrap();
        assert_eq!(std::fs::read(&out_file).unwrap(), b"v2");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::symlink_metadata(&out_file)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );

            std::os::unix::fs::symlink(&outside_pdf, pdf_dir.join("link.pdf")).unwrap();
            let fifo_pdf = pdf_dir.join("pipe.pdf");
            crate::test_fs_helpers::make_fifo(&fifo_pdf);
            for ep in ["/api/v4/paper/reparse", "/api/v4/paper/extract-images"] {
                assert_eq!(call(ep, "link.pdf").await, StatusCode::NOT_FOUND, "{ep}");
                let status = crate::test_fs_helpers::run_async_no_fifo_block(
                    &fifo_pdf,
                    false,
                    ep,
                    call(ep, "pipe.pdf"),
                )
                .await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{ep}");
            }

            let victim = outside.join("victim.jpg");
            std::fs::write(&victim, b"keep").unwrap();
            let live = tmp.path().join("live.jpg");
            std::os::unix::fs::symlink(&victim, &live).unwrap();
            assert!(write_private_paper_file(&live, b"evil").is_err());
            assert_eq!(std::fs::read(&victim).unwrap(), b"keep");

            let missing = outside.join("dangling.jpg");
            let dangling = tmp.path().join("dangling.jpg");
            std::os::unix::fs::symlink(&missing, &dangling).unwrap();
            assert!(write_private_paper_file(&dangling, b"evil").is_err());
            assert!(!missing.exists());

            let fifo_out = tmp.path().join("out.jpg");
            crate::test_fs_helpers::make_fifo(&fifo_out);
            let fo = fifo_out.clone();
            let rejected = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo_out,
                true,
                "write_private_paper_file FIFO",
                move || write_private_paper_file(&fo, b"evil").is_err(),
            );
            assert!(rejected);

            // extract_embedded_jpegs refuses to overwrite a symlinked fig_001.jpg.
            let img_dir = tmp.path().join("extract_out");
            std::fs::create_dir_all(&img_dir).unwrap();
            let fig_victim = outside.join("fig_victim.jpg");
            std::fs::write(&fig_victim, b"keep-fig").unwrap();
            std::os::unix::fs::symlink(&fig_victim, img_dir.join("fig_001.jpg")).unwrap();
            let mut fake_pdf = Vec::from(&b"%PDF-1.4\n\xff\xd8\xff"[..]);
            fake_pdf.resize(fake_pdf.len() + 1200, 0x11);
            fake_pdf.extend_from_slice(&[0xff, 0xd9]);
            let extracted = extract_embedded_jpegs(&fake_pdf, &img_dir, "abcdef0123456789");
            assert!(extracted.is_empty());
            assert_eq!(std::fs::read(&fig_victim).unwrap(), b"keep-fig");
        }
    }
}
