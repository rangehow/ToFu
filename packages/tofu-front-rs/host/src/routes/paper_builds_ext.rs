//! Native Rust handlers for remaining Paper Builds & Proposals endpoints
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `contracts/paper_build_v1.schema.json`):
//! - `POST` `/api/v4/paper/proposals/get`
//! - `POST` `/api/v4/paper/proposals/accept`
//! - `POST` `/api/v4/paper/proposals/reject`
//! - `POST` `/api/v4/paper/documents/source/edit`
//! - `POST` `/api/v4/paper/documents/overleaf/select`
//! - `POST` `/api/v4/paper/documents/arxiv/import`
//! - `POST` `/api/v4/paper/builds` (admits a durable task and returns its id)
//! - `GET` `/api/v4/paper/builds/tasks/{task_id}` (task status/receipt)
//! - `POST` `/api/v4/paper/builds/tasks/{task_id}/detach`
//! - `POST` `/api/v4/paper/builds/tasks/{task_id}/renew`

use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::auth::AuthContext;
use crate::routes::execution::{PaperBuildControl, PaperBuildExecutionRequest};
use crate::routes::http_client::request_bytes;
use crate::routes::multipart::{extract_zip_entry, parse_zip_directory};
use crate::routes::{
    is_strict_int, now_millis, parse_json_body, percent_decode_segment, random_hex,
    require_owner_id, sha256_hex, tenant_id_str, v4_bad_request, v4_forbidden, v4_internal_error,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_storage_problem, v4_unauthorized,
    ApiStoragePort, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_paper::build_ops::{archive_member_parts, archive_sanitize_stem, plan_arxiv_import_roots};
use tofu_paper::overleaf_ops::{
    build_overleaf_source_document, normalize_overleaf_main_file, plan_overleaf_source_mutation,
    resolve_overleaf_paper_capabilities,
};
use tofu_storage_client::contract::PAPER_BUILD_TASK_NAMESPACE;

const PAPER_SOURCE_VIEW_BYTES: usize = 262_144;
const PAPER_SOURCE_EDIT_MAX_ITEMS: usize = 20;
const PAPER_SOURCE_EDIT_TEXT_MAX_CHARS: usize = 200_000;
const PAPER_SOURCE_EDIT_DESC_MAX_CHARS: usize = 200;

const ARXIV_FETCH_TIMEOUT_SECS: u64 = 60;
const ARXIV_MAX_BYTES: usize = 64 * 1024 * 1024;
const ARXIV_MAX_FILES: usize = 2000;
const ARXIV_MAX_SKIPPED: usize = 16;
const ARXIV_MAX_CANDIDATES: usize = 16;
const ARXIV_ZIP_MAX_CD_BYTES: usize = 16 * 1024 * 1024;
const ARXIV_EPRINT_BASE_URL: &str = "https://arxiv.org/e-print";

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
    ".jpeg", ".jpg", ".ltx", ".map", ".otf", ".pdf", ".pfb", ".pgf", ".png", ".ps", ".sty", ".svg",
    ".tex", ".tfm", ".tikz", ".tsv", ".ttf", ".txt", ".vf", ".woff",
];

const PAPER_TEXT_SUFFIXES: &[&str] = &[
    ".tex", ".ltx", ".bib", ".bst", ".sty", ".cls", ".clo", ".cfg", ".def", ".fd", ".pgf", ".tikz",
    ".csv", ".tsv", ".dat", ".txt", ".enc", ".map", ".afm",
];

enum PaperBuildExtRoute {
    ProposalGet,
    ProposalAccept,
    ProposalReject,
    DocumentSourceEdit,
    OverleafSelect,
    ArxivImport,
    BuildStart,
    BuildStatus(String),
    BuildDetach(String),
    BuildRenew(String),
}

fn match_route(method: &Method, path: &str) -> Option<PaperBuildExtRoute> {
    if *method == Method::GET {
        let rest = path.strip_prefix("/api/v4/paper/builds/tasks/")?;
        if rest.is_empty() || rest.contains('/') {
            return None;
        }
        return Some(PaperBuildExtRoute::BuildStatus(percent_decode_segment(
            rest,
        )?));
    }
    if *method != Method::POST {
        return None;
    }
    match path {
        "/api/v4/paper/proposals/get" => Some(PaperBuildExtRoute::ProposalGet),
        "/api/v4/paper/proposals/accept" => Some(PaperBuildExtRoute::ProposalAccept),
        "/api/v4/paper/proposals/reject" => Some(PaperBuildExtRoute::ProposalReject),
        "/api/v4/paper/documents/source/edit" => Some(PaperBuildExtRoute::DocumentSourceEdit),
        "/api/v4/paper/documents/overleaf/select" => Some(PaperBuildExtRoute::OverleafSelect),
        "/api/v4/paper/documents/arxiv/import" => Some(PaperBuildExtRoute::ArxivImport),
        "/api/v4/paper/builds" => Some(PaperBuildExtRoute::BuildStart),
        _ => {
            let rest = path.strip_prefix("/api/v4/paper/builds/tasks/")?;
            let parts: Vec<&str> = rest.split('/').collect();
            match parts.as_slice() {
                [raw_id, "detach"] if !raw_id.is_empty() => Some(PaperBuildExtRoute::BuildDetach(
                    percent_decode_segment(raw_id)?,
                )),
                [raw_id, "renew"] if !raw_id.is_empty() => Some(PaperBuildExtRoute::BuildRenew(
                    percent_decode_segment(raw_id)?,
                )),
                _ => None,
            }
        }
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && match_route(method, path).is_some()
}

enum BuildExecution {
    Overleaf(crate::routes::execution::PaperBuildExecutionRequest),
    Local(crate::routes::execution::LocalPaperBuildExecutionRequest),
}

type PaperBuildKey = (i64, String);

#[derive(Clone, Default)]
pub(crate) struct ActivePaperBuilds(Arc<Mutex<BTreeMap<PaperBuildKey, Arc<PaperBuildControl>>>>);

struct RegisteredPaperBuild {
    registry: ActivePaperBuilds,
    key: PaperBuildKey,
    control: Arc<PaperBuildControl>,
}

impl Drop for RegisteredPaperBuild {
    fn drop(&mut self) {
        self.registry
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

impl ActivePaperBuilds {
    fn register(&self, owner: i64, task_id: &str, expiry: i64) -> RegisteredPaperBuild {
        let key = (owner, task_id.to_owned());
        let control = Arc::new(PaperBuildControl::new(task_id.to_owned(), expiry));
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), Arc::clone(&control));
        RegisteredPaperBuild {
            registry: self.clone(),
            key,
            control,
        }
    }

    fn control(&self, owner: i64, task_id: &str) -> Option<Arc<PaperBuildControl>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(owner, task_id.to_owned()))
            .cloned()
    }
}

fn task_key(owner: i64, task_id: &str) -> String {
    format!("{owner}:{task_id}")
}

fn record_payload(owner: i64, task_id: &str) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PAPER_BUILD_TASK_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(task_key(owner, task_id)));
    payload
}

fn task_write(owner: i64, task_id: &str, version: i64, value: Value) -> Map<String, Value> {
    let mut payload = record_payload(owner, task_id);
    payload.insert("expected_version".into(), json!(version));
    payload.insert("value".into(), value);
    payload
}

/// Reload after CAS conflicts so a build result and its subscriptions can advance independently.
fn revise_task(
    store: &dyn ApiStoragePort,
    owner: i64,
    task_id: &str,
    edit: impl Fn(&mut Value) -> bool,
) -> Result<Option<(Value, bool)>, RouteStorageError> {
    let key = record_payload(owner, task_id);
    loop {
        let record = store.query("record.get", &key)?;
        let mut value = record["value"].clone();
        if value["owner_user_id"].as_i64() != Some(owner) || value["task_id"] != task_id {
            return Ok(None);
        }
        if !edit(&mut value) {
            return Ok(Some((value, false)));
        }
        let version = record["version"].as_i64().ok_or_else(|| {
            RouteStorageError::new(
                "database_integrity",
                "Paper task record has no version",
                false,
                None,
                None,
            )
        })?;
        value["updated_at_ms"] = json!(now_millis());
        let payload = task_write(owner, task_id, version, value.clone());
        match store.command("record.put", &payload, None) {
            Ok(_) => return Ok(Some((value, true))),
            Err(error) if error.code == "database_conflict" => continue,
            Err(error) => return Err(error),
        }
    }
}

fn paper_task_storage_problem(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::SERVICE_UNAVAILABLE,
        "paper_runtime_unavailable",
        "The paper task store is unavailable",
        path,
        request_id,
    )
}

fn subscriber_expiry(now: i64) -> i64 {
    static SUBSCRIPTION_MS: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    now.saturating_add(*SUBSCRIPTION_MS.get_or_init(|| {
        let contract: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/paper_build_v1.schema.json"
        ))
        .expect("paper build contract");
        contract["x-resource-limits"]["subscription_seconds"]
            .as_i64()
            .expect("paper preview subscription lifetime")
            * 1000
    }))
}

async fn schedule_build(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    request_id: &str,
    owner: i64,
    subscriber_id: String,
    conversation_id: String,
    execution: BuildExecution,
) -> Result<Value, Response<BoxBody>> {
    let Some(port) = routes.task_execution().cloned() else {
        return Err(v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "paper_runtime_unavailable",
            "The resident paper build owner is unavailable",
            path,
            request_id,
        ));
    };
    static TASK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let task_id = format!(
        "pb-{}-{}",
        now_millis(),
        TASK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let now = now_millis();
    let expires_at_ms = subscriber_expiry(now);
    let initial = json!({
        "task_id": task_id,
        "owner_user_id": owner,
        "conversation_id": conversation_id,
        "subscriber_id": subscriber_id,
        "status": "queued",
        "instance": routes.paper_build_instance,
        "created_at_ms": now,
        "updated_at_ms": now,
        "expires_at_ms": expires_at_ms,
        "detached": false,
        "receipt": Value::Null,
        "document_id": Value::Null,
        "build_id": Value::Null,
        "error": Value::Null,
    });
    let registered = routes
        .active_paper_builds
        .register(owner, &task_id, expires_at_ms);
    routes
        .command("record.put", task_write(owner, &task_id, 0, initial), None)
        .await
        .map_err(|_| paper_task_storage_problem(method, path, request_id))?;
    let store = routes.store_arc();
    let settlements = routes.paper_build_settlements();
    let task = task_id.clone();
    let worker = std::thread::Builder::new().spawn(move || {
        let control = &registered.control;
        let result = match execution {
            BuildExecution::Overleaf(request) => port.run_paper_build(&request, control),
            BuildExecution::Local(request) => port.run_local_paper_build(&request, control),
        };
        if let Err(error) = revise_task(store.as_ref(), owner, &task, |record| {
            if !matches!(record["status"].as_str(), Some("queued" | "running")) {
                return false;
            }
            match &result {
                Ok(value) => {
                    record["status"] = json!("done");
                    record["receipt"] = value["receipt"].clone();
                    record["document_id"] = value["document_id"].clone();
                    record["build_id"] = value["receipt"]["build_id"].clone();
                    record["published"] = value["published"].clone();
                }
                Err(failure) => {
                    record["status"] = if failure.code == "paper_build_cancelled" {
                        json!("aborted")
                    } else {
                        json!("error")
                    };
                    record["error"] = json!(failure.detail);
                }
            }
            true
        }) {
            eprintln!("Paper build task {task} could not settle: {}", error.code);
        }
        settlements.notify_one();
    });
    if let Err(error) = worker {
        let store = routes.store_arc();
        let task = task_id.clone();
        let _ = crate::spawn_blocking(move || {
            revise_task(store.as_ref(), owner, &task, |record| {
                record["status"] = json!("error");
                record["error"] = json!(error.to_string());
                true
            })
        })
        .await;
        return Err(v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "paper_runtime_unavailable",
            "The paper compiler could not start",
            path,
            request_id,
        ));
    }
    Ok(json!({
        "task_id": task_id,
        "subscriber_id": subscriber_id,
        "status": "queued",
        "detached": false,
    }))
}

fn require_tasks_scope(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !principal.is_some_and(|p| p.has_scope("tasks")) {
        return Err(v4_forbidden(
            method,
            "Missing required scope: tasks",
            path,
            request_id,
        ));
    }
    Ok(owner)
}

fn is_hex_24(s: &str) -> bool {
    s.len() == 24 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_hex_32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn non_empty_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Clone)]
struct PaperExtErr {
    code: String,
    message: String,
}

impl PaperExtErr {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    fn from_paper(err: tofu_paper::error::PaperError) -> Self {
        Self {
            code: err
                .code
                .clone()
                .unwrap_or_else(|| "build_contract".to_owned()),
            message: err.message.clone(),
        }
    }
}

fn paper_ext_failure_response(
    method: &Method,
    err: &PaperExtErr,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    let status = match err.code.as_str() {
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
    v4_problem_with_code(method, status, &err.code, &err.message, path, request_id)
}

fn storage_ext_failure_response(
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
        return v4_internal_error(method, "Internal server error", path, request_id);
    }
    v4_problem_with_code(method, status, &err.code, &err.message, path, request_id)
}

fn paper_document_tenant_matches(routes: &NativeRoutes, principal: Option<&AuthContext>) -> bool {
    principal
        .and_then(|p| p.tenant_id.as_deref())
        .is_none_or(|tenant| {
            routes
                .store
                .bound_tofudb_tenant()
                .is_some_and(|bound_tenant| tenant == bound_tenant.to_string())
        })
}

async fn get_owned_conversation_settings(
    routes: &NativeRoutes,
    conv_id: &str,
    owner_id: i64,
) -> Result<Map<String, Value>, Result<PaperExtErr, RouteStorageError>> {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let raw = routes
        .query("conversation.get", payload)
        .await
        .map_err(Err)?;
    let Some(conv) = raw.as_object() else {
        return Err(Ok(PaperExtErr::new(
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
    Ok(settings)
}

async fn cas_update_conv_settings<F>(
    routes: &NativeRoutes,
    conv_id: &str,
    owner_id: i64,
    mut mutate: F,
) -> Result<Option<Map<String, Value>>, Result<PaperExtErr, RouteStorageError>>
where
    F: FnMut(&mut Map<String, Value>) -> Result<(), PaperExtErr>,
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

fn paper_root_dir(reference: &str) -> Result<PathBuf, PaperExtErr> {
    if reference.starts_with("remote:") {
        return Err(PaperExtErr::new(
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
                return Err(PaperExtErr::new(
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
    let resolved = std::fs::canonicalize(&norm)
        .map_err(|_| PaperExtErr::new("project_root", "Paper project directory is unavailable"))?;
    if !resolved.is_dir() {
        return Err(PaperExtErr::new(
            "project_root",
            "Paper project directory is unavailable",
        ));
    }
    Ok(resolved)
}

fn paper_safe_path(root: &Path, raw: &str) -> Result<PathBuf, PaperExtErr> {
    let rel = Path::new(raw);
    if rel.is_absolute() {
        return Err(PaperExtErr::new(
            "source_path",
            "Choose a relative path inside the owned root",
        ));
    }
    let mut candidate = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(PaperExtErr::new(
                    "source_path",
                    "Choose a relative path inside the owned root",
                ));
            }
            Component::CurDir => continue,
            Component::Normal(seg) => {
                candidate.push(seg);
                if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
                    if meta.file_type().is_symlink() {
                        return Err(PaperExtErr::new(
                            "source_path",
                            "Paper discovery does not follow symlinks",
                        ));
                    }
                }
            }
        }
    }
    let resolved = std::fs::canonicalize(&candidate)
        .map_err(|_| PaperExtErr::new("source_path", "Paper source is unavailable"))?;
    if !resolved.starts_with(root) {
        return Err(PaperExtErr::new(
            "source_path",
            "Paper source is outside the owned root",
        ));
    }
    Ok(candidate)
}

fn path_to_posix_rel(root: &Path, target: &Path) -> Result<String, PaperExtErr> {
    let rel = target
        .strip_prefix(root)
        .map_err(|_| PaperExtErr::new("source_path", "Paper source is outside the owned root"))?;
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
) -> Result<Vec<u8>, PaperExtErr> {
    let canon_root = std::fs::canonicalize(root).map_err(|_| {
        PaperExtErr::new("source_path", "Source must exist inside the project root")
    })?;
    let rel = target
        .strip_prefix(&canon_root)
        .or_else(|_| target.strip_prefix(root))
        .map_err(|_| {
            PaperExtErr::new("source_path", "Source must exist inside the project root")
        })?;
    let mut segments = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => segments.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(PaperExtErr::new(
                    "source_path",
                    "Source must exist inside the project root",
                ));
            }
        }
    }
    let Some((leaf, parents)) = segments.split_last() else {
        return Err(PaperExtErr::new(
            "source_path",
            "Paper inputs must be regular files",
        ));
    };
    #[cfg(unix)]
    let mut file = {
        use rustix::fs::{open, openat, Mode, OFlags};

        let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mut dir = open(&canon_root, dir_flags, Mode::empty()).map_err(|_| {
            PaperExtErr::new("source_path", "Source must exist inside the project root")
        })?;
        for seg in parents {
            dir = openat(&dir, *seg, dir_flags, Mode::empty())
                .map_err(|_| PaperExtErr::new("source_path", "Cannot read paper source safely"))?;
        }
        let fd = openat(&dir, *leaf, file_flags, Mode::empty())
            .map_err(|_| PaperExtErr::new("source_path", "Cannot read paper source safely"))?;
        std::fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let mut file = {
        let mut cur = canon_root;
        for seg in parents {
            cur.push(seg);
            let meta = std::fs::symlink_metadata(&cur)
                .map_err(|_| PaperExtErr::new("source_path", "Cannot read paper source safely"))?;
            if !meta.file_type().is_dir() {
                return Err(PaperExtErr::new(
                    "source_path",
                    "Cannot read paper source safely",
                ));
            }
        }
        cur.push(leaf);
        let meta = std::fs::symlink_metadata(&cur)
            .map_err(|_| PaperExtErr::new("source_path", "Cannot read paper source safely"))?;
        if !meta.file_type().is_file() {
            return Err(PaperExtErr::new(
                "source_path",
                if meta.file_type().is_symlink() {
                    "Cannot read paper source safely"
                } else {
                    "Paper inputs must be regular files"
                },
            ));
        }
        std::fs::File::open(&cur)
            .map_err(|_| PaperExtErr::new("source_path", "Cannot read paper source safely"))?
    };
    let meta = file
        .metadata()
        .map_err(|_| PaperExtErr::new("source_path", "Cannot read paper source safely"))?;
    if !meta.is_file() {
        return Err(PaperExtErr::new(
            "source_path",
            "Paper inputs must be regular files",
        ));
    }
    let mut data = Vec::new();
    if let Some(lim) = byte_limit {
        let lim_u64 = u64::try_from(lim).unwrap_or(u64::MAX);
        if meta.len() > lim_u64 {
            return Err(PaperExtErr::new(
                "source_limit",
                "Paper input exceeds the file byte limit",
            ));
        }
        file.take(lim_u64.saturating_add(1))
            .read_to_end(&mut data)
            .map_err(|_| PaperExtErr::new("source_path", "Cannot read paper source safely"))?;
        if data.len() > lim {
            return Err(PaperExtErr::new(
                "source_limit",
                "Paper input exceeds the file byte limit",
            ));
        }
    } else {
        file.read_to_end(&mut data)
            .map_err(|_| PaperExtErr::new("source_path", "Cannot read paper source safely"))?;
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

struct SourceEditSpec {
    search: String,
    replace: String,
    replace_all: bool,
}

enum SourceEditMode {
    Content(String),
    Edits(Vec<SourceEditSpec>),
}

async fn handle_document_source_edit(
    routes: &NativeRoutes,
    owner: i64,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["base_sha256", "content", "document_id", "edits", "path"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(doc_id) = parsed
        .get("document_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "build_contract",
            "document_id is required",
            path,
            request_id,
        );
    };
    let Some(file_path) = parsed
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 1024)
        .map(str::to_owned)
    else {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "build_contract",
            "path is required",
            path,
            request_id,
        );
    };
    if !is_hex_64(doc_id) {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "build_identity",
            "Invalid paper document_id",
            path,
            request_id,
        );
    }
    if file_path.starts_with('/')
        || file_path.contains('\\')
        || file_path.contains('\0')
        || file_path.split('/').any(|s| s == "..")
    {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "source_path",
            "Invalid paper source path",
            path,
            request_id,
        );
    }
    let base_sha256: Option<String> = match parsed.get("base_sha256") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if is_hex_64(s) => Some(s.clone()),
        _ => {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "build_contract",
                "Invalid paper build field: base_sha256",
                path,
                request_id,
            );
        }
    };
    let has_content = parsed.get("content").is_some_and(|v| !v.is_null());
    let has_edits = parsed.get("edits").is_some_and(|v| !v.is_null());
    if has_content == has_edits {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "build_contract",
            "Exactly one of content or edits is required",
            path,
            request_id,
        );
    }
    let edit_mode =
        if has_content {
            let Some(content) = parsed.get("content").and_then(Value::as_str) else {
                return v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "content must be a string",
                    path,
                    request_id,
                );
            };
            if content.len() > PAPER_SOURCE_VIEW_BYTES {
                return v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "source_limit",
                    "Paper source content exceeds the file byte limit",
                    path,
                    request_id,
                );
            }
            SourceEditMode::Content(content.to_owned())
        } else {
            let Some(arr) = parsed.get("edits").and_then(Value::as_array) else {
                return v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "edits must be an array",
                    path,
                    request_id,
                );
            };
            if arr.is_empty() || arr.len() > PAPER_SOURCE_EDIT_MAX_ITEMS {
                return v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "edits must contain between 1 and 20 items",
                    path,
                    request_id,
                );
            }
            let mut specs = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(obj) = item.as_object() else {
                    return v4_problem_with_code(
                        method,
                        StatusCode::BAD_REQUEST,
                        "build_contract",
                        "Each edit must be an object",
                        path,
                        request_id,
                    );
                };
                if obj.keys().any(|k| {
                    !matches!(
                        k.as_str(),
                        "search" | "replace" | "replace_all" | "description"
                    )
                }) {
                    return v4_problem_with_code(
                        method,
                        StatusCode::BAD_REQUEST,
                        "build_contract",
                        "Unexpected field in paper source edit",
                        path,
                        request_id,
                    );
                }
                let Some(search) = obj.get("search").and_then(Value::as_str).filter(|s| {
                    !s.is_empty() && s.chars().count() <= PAPER_SOURCE_EDIT_TEXT_MAX_CHARS
                }) else {
                    return v4_problem_with_code(
                        method,
                        StatusCode::BAD_REQUEST,
                        "build_contract",
                        "Each edit requires a non-empty search string",
                        path,
                        request_id,
                    );
                };
                let Some(replace) = obj
                    .get("replace")
                    .and_then(Value::as_str)
                    .filter(|s| s.chars().count() <= PAPER_SOURCE_EDIT_TEXT_MAX_CHARS)
                else {
                    return v4_problem_with_code(
                        method,
                        StatusCode::BAD_REQUEST,
                        "build_contract",
                        "Each edit requires a replace string",
                        path,
                        request_id,
                    );
                };
                let replace_all = match obj.get("replace_all") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(b)) => *b,
                    _ => {
                        return v4_problem_with_code(
                            method,
                            StatusCode::BAD_REQUEST,
                            "build_contract",
                            "replace_all must be a boolean",
                            path,
                            request_id,
                        );
                    }
                };
                match obj.get("description") {
                    None | Some(Value::Null) => {}
                    Some(Value::String(s))
                        if s.chars().count() <= PAPER_SOURCE_EDIT_DESC_MAX_CHARS => {}
                    _ => {
                        return v4_problem_with_code(
                            method,
                            StatusCode::BAD_REQUEST,
                            "build_contract",
                            "Invalid edit description",
                            path,
                            request_id,
                        );
                    }
                }
                specs.push(SourceEditSpec {
                    search: search.to_owned(),
                    replace: replace.to_owned(),
                    replace_all,
                });
            }
            SourceEditMode::Edits(specs)
        };

    let mut q = Map::new();
    q.insert("user_id".to_owned(), Value::from(owner));
    q.insert("document_id".to_owned(), Value::String(doc_id.to_owned()));
    let doc = match routes.query("paper.document.get", q).await {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => {
            return v4_problem_with_code(
                method,
                StatusCode::NOT_FOUND,
                "document_not_found",
                "Paper document not found",
                path,
                request_id,
            );
        }
        Err(err) if err.code == "database_not_found" => {
            return v4_problem_with_code(
                method,
                StatusCode::NOT_FOUND,
                "document_not_found",
                "Paper document not found",
                path,
                request_id,
            );
        }
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let source = doc
        .get("source")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if source.get("source").and_then(Value::as_str) != Some("local") {
        return paper_ext_failure_response(
            method,
            &PaperExtErr::new("source_path", "Only local paper sources can be edited here"),
            path,
            request_id,
        );
    }
    let Some(project_root) = source
        .get("project_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return paper_ext_failure_response(
            method,
            &PaperExtErr::new("source_path", "Paper document project_root is unavailable"),
            path,
            request_id,
        );
    };
    let Some(main_file) = source
        .get("main_file")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            source
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned)
    else {
        return paper_ext_failure_response(
            method,
            &PaperExtErr::new("source_path", "Paper document main_file is unavailable"),
            path,
            request_id,
        );
    };

    let edit_res = crate::spawn_blocking(move || -> Result<Value, PaperExtErr> {
        let root = paper_root_dir(&project_root)?;
        let main = paper_safe_path(&root, &main_file)?;
        let base = main
            .parent()
            .ok_or_else(|| PaperExtErr::new("source_path", "Paper source is unavailable"))?;
        let target = paper_safe_path(base, &file_path)?;
        let suffix = target
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_default();
        if !PAPER_SOURCE_SUFFIXES.contains(&suffix.as_str()) {
            return Err(PaperExtErr::new(
                "source_path",
                "File is not part of a paper source tree",
            ));
        }
        if !PAPER_TEXT_SUFFIXES.contains(&suffix.as_str()) {
            return Err(PaperExtErr::new(
                "source_binary",
                "Binary paper source; edit a text source file instead",
            ));
        }
        let current_bytes = read_paper_source_bytes(base, &target, Some(PAPER_SOURCE_VIEW_BYTES))?;
        let current_sha = sha256_hex(&current_bytes);
        if let Some(expected_sha) = base_sha256.as_deref() {
            if expected_sha != current_sha {
                return Err(PaperExtErr::new(
                    "source_conflict",
                    "Paper source changed since it was last read",
                ));
            }
        }
        let (new_text, results) = match edit_mode {
            SourceEditMode::Content(new_content) => (new_content, None),
            SourceEditMode::Edits(edits) => {
                let mut text = String::from_utf8_lossy(&current_bytes).into_owned();
                let mut results = Vec::with_capacity(edits.len());
                let mut succeeded = 0usize;
                for (index, edit) in edits.iter().enumerate() {
                    let matches = text.matches(&edit.search).count();
                    if edit.replace_all {
                        if matches == 0 {
                            results.push(json!({
                                "index": index,
                                "ok": false,
                                "error": "Search text not found in source file",
                            }));
                        } else {
                            text = text.replace(&edit.search, &edit.replace);
                            succeeded += 1;
                            results.push(json!({
                                "index": index,
                                "ok": true,
                            }));
                        }
                    } else if matches == 0 {
                        results.push(json!({
                            "index": index,
                            "ok": false,
                            "error": "Search text not found in source file",
                        }));
                    } else if matches > 1 {
                        results.push(json!({
                            "index": index,
                            "ok": false,
                            "error": format!(
                                "Search text matched {matches} times; provide more context or set replace_all"
                            ),
                        }));
                    } else {
                        text = text.replacen(&edit.search, &edit.replace, 1);
                        succeeded += 1;
                        results.push(json!({
                            "index": index,
                            "ok": true,
                        }));
                    }
                }
                if succeeded == 0 {
                    return Err(PaperExtErr::new(
                        "source_edit_failed",
                        "No edits matched the current source file",
                    ));
                }
                (text, Some(results))
            }
        };

        let new_bytes = new_text.as_bytes();
        if new_bytes.len() > PAPER_SOURCE_VIEW_BYTES {
            return Err(PaperExtErr::new(
                "source_limit",
                "Edited paper source exceeds the file byte limit",
            ));
        }
        let parent = target
            .parent()
            .ok_or_else(|| PaperExtErr::new("source_path", "Paper source is unavailable"))?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|_| {
            PaperExtErr::new("source_write", "Cannot stage paper source edit safely")
        })?;
        tmp.write_all(new_bytes).map_err(|_| {
            PaperExtErr::new("source_write", "Cannot write paper source edit safely")
        })?;
        tmp.flush().map_err(|_| {
            PaperExtErr::new("source_write", "Cannot flush paper source edit safely")
        })?;
        let target_meta = std::fs::symlink_metadata(&target)
            .map_err(|_| PaperExtErr::new("source_path", "Paper source is unavailable"))?;
        if target_meta.file_type().is_symlink() || !target_meta.file_type().is_file() {
            return Err(PaperExtErr::new(
                "source_path",
                "Paper source must be a regular file",
            ));
        }
        let _ = std::fs::set_permissions(tmp.path(), target_meta.permissions());
        tmp.persist(&target).map_err(|_| {
            PaperExtErr::new("source_write", "Cannot persist paper source edit")
        })?;

        let relative = path_to_posix_rel(base, &target)?;
        let new_sha = sha256_hex(new_bytes);
        let mut out = json!({
            "path": relative,
            "size_bytes": new_bytes.len(),
            "sha256": new_sha,
        });
        if let Some(res_list) = results {
            out["results"] = Value::Array(res_list);
        }
        Ok(out)
    })
    .await
    .unwrap_or_else(|_| {
        Err(PaperExtErr::new(
            "source_write",
            "Paper source edit task failed",
        ))
    });

    match edit_res {
        Ok(val) => v4_json_response(method, StatusCode::OK, &val, request_id),
        Err(err) => paper_ext_failure_response(method, &err, path, request_id),
    }
}

async fn handle_overleaf_select(
    routes: &NativeRoutes,
    owner: i64,
    principal: Option<&AuthContext>,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    if !paper_document_tenant_matches(routes, principal) {
        return paper_ext_failure_response(
            method,
            &PaperExtErr::new("document_not_found", "Paper conversation is unavailable"),
            path,
            request_id,
        );
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conv_id", "main_file", "mcp_server", "project_id", "source"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(conv_id) = non_empty_str(&parsed, "conv_id")
        .filter(|s| s.chars().count() <= 160)
        .map(str::to_owned)
    else {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "build_contract",
            "conv_id is required",
            path,
            request_id,
        );
    };
    let Some(project_id) = parsed
        .get("project_id")
        .and_then(Value::as_str)
        .filter(|s| is_hex_24(s))
        .map(str::to_owned)
    else {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "build_contract",
            "Invalid paper build field: project_id",
            path,
            request_id,
        );
    };
    let Some(mcp_server) = non_empty_str(&parsed, "mcp_server")
        .filter(|s| s.chars().count() <= 160)
        .map(str::to_owned)
    else {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "build_contract",
            "mcp_server is required",
            path,
            request_id,
        );
    };
    if let Some(src) = parsed.get("source") {
        if src.as_str() != Some("overleaf") {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "build_contract",
                "Invalid paper build field: source",
                path,
                request_id,
            );
        }
    }
    let main_file = match parsed.get("main_file") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= 512 => {
            match normalize_overleaf_main_file(&json!({"value": s})) {
                Ok(norm) => norm,
                Err(err) => {
                    return paper_ext_failure_response(
                        method,
                        &PaperExtErr::from_paper(err),
                        path,
                        request_id,
                    );
                }
            }
        }
        _ => {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "build_contract",
                "Invalid paper build field: main_file",
                path,
                request_id,
            );
        }
    };

    let settings = match get_owned_conversation_settings(routes, &conv_id, owner).await {
        Ok(s) => s,
        Err(Ok(perr)) => return paper_ext_failure_response(method, &perr, path, request_id),
        Err(Err(serr)) => return storage_ext_failure_response(method, &serr, path, request_id),
    };
    if !matches!(settings.get("mcpEnabled"), None | Some(Value::Bool(true))) {
        return paper_ext_failure_response(
            method,
            &PaperExtErr::new(
                "overleaf_capability",
                "MCP is disabled for this conversation",
            ),
            path,
            request_id,
        );
    }

    let (Some(port), Some(auth)) = (routes.task_execution().cloned(), principal.cloned()) else {
        return paper_ext_failure_response(
            method,
            &PaperExtErr::new(
                "overleaf_unavailable",
                "The owner Overleaf catalog is unavailable",
            ),
            path,
            request_id,
        );
    };
    let catalog = match crate::spawn_blocking(move || port.mcp_catalog_snapshot(&auth)).await {
        Ok(Some(catalog)) => catalog,
        _ => {
            return paper_ext_failure_response(
                method,
                &PaperExtErr::new(
                    "overleaf_unavailable",
                    "The owner Overleaf catalog is unavailable",
                ),
                path,
                request_id,
            );
        }
    };

    let capabilities = match resolve_overleaf_paper_capabilities(
        &Value::Object(settings.clone()),
        &catalog,
        &mcp_server,
    ) {
        Ok(caps) => caps,
        Err(err) => {
            return paper_ext_failure_response(
                method,
                &PaperExtErr::from_paper(err),
                path,
                request_id,
            );
        }
    };

    let source = json!({
        "project_id": project_id,
        "mcp_server": mcp_server,
        "main_file": main_file,
        "capabilities": capabilities,
    });
    let mut selected = match build_overleaf_source_document(&source) {
        Ok(doc) => doc,
        Err(err) => {
            return paper_ext_failure_response(
                method,
                &PaperExtErr::from_paper(err),
                path,
                request_id,
            );
        }
    };

    let cmd_id = format!(
        "paper.document.register:{}",
        random_hex(16).unwrap_or_else(|_| now_millis().to_string())
    );
    let mut reg_payload = Map::new();
    reg_payload.insert("user_id".to_owned(), Value::from(owner));
    reg_payload.insert(
        "tenant_id".to_owned(),
        Value::String(tenant_id_str(principal)),
    );
    reg_payload.insert("source".to_owned(), selected.clone());
    let registered = match routes
        .command("paper.document.register", reg_payload, Some(cmd_id))
        .await
    {
        Ok(Value::Object(obj)) => obj,
        Ok(_) => return v4_internal_error(method, "invalid register response", path, request_id),
        Err(err) => return storage_ext_failure_response(method, &err, path, request_id),
    };
    let Some(registered_doc_id) = registered
        .get("source")
        .and_then(|s| s.get("document_id"))
        .or_else(|| registered.get("document_id"))
        .and_then(Value::as_str)
        .filter(|id| is_hex_64(id))
        .map(str::to_owned)
    else {
        return v4_internal_error(method, "invalid registered document_id", path, request_id);
    };
    if let Some(obj) = selected.as_object_mut() {
        obj.insert("document_id".to_owned(), Value::String(registered_doc_id));
    }

    let source_for_cas = source.clone();
    let selected_for_cas = selected.clone();
    let updated = cas_update_conv_settings(routes, &conv_id, owner, |current| {
        let next = plan_overleaf_source_mutation(&json!({
            "action": "select",
            "current": Value::Object(current.clone()),
            "source": source_for_cas,
            "selected": selected_for_cas,
        }))
        .map_err(PaperExtErr::from_paper)?;
        let Some(next_obj) = next.as_object() else {
            return Err(PaperExtErr::new(
                "overleaf_binding",
                "Invalid Overleaf settings mutation",
            ));
        };
        *current = next_obj.clone();
        Ok(())
    })
    .await;

    match updated {
        Ok(Some(_)) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "source": source }),
            request_id,
        ),
        Ok(None) => paper_ext_failure_response(
            method,
            &PaperExtErr::new(
                "document_not_found",
                "Paper conversation is unavailable or settings changed; retry",
            ),
            path,
            request_id,
        ),
        Err(Ok(perr)) => paper_ext_failure_response(method, &perr, path, request_id),
        Err(Err(serr)) => storage_ext_failure_response(method, &serr, path, request_id),
    }
}

fn push_skipped(skipped: &mut Vec<[String; 2]>, name: &str, reason: &str) {
    if skipped.len() >= ARXIV_MAX_SKIPPED {
        return;
    }
    let name_trunc: String = name.chars().take(160).collect();
    let reason_trunc: String = reason.chars().take(160).collect();
    skipped.push([name_trunc, reason_trunc]);
}

fn validate_archive_member_path(raw: &str) -> Result<Vec<String>, &'static str> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("unsafe_path");
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err("absolute_path");
    }
    for seg in normalized.split('/') {
        if seg == ".." {
            return Err("path_traversal");
        }
        if seg.contains(':') || seg.chars().any(|c| (c as u32) < 32) {
            return Err("unsafe_path");
        }
    }
    let parts = archive_member_parts(raw).map_err(|_| "unsafe_path")?;
    if parts.is_empty()
        || parts
            .iter()
            .any(|p| p.is_empty() || p == "." || p == ".." || p.contains(':') || p.contains('/'))
    {
        return Err("unsafe_path");
    }
    Ok(parts)
}

fn create_unique_subdir(root: &Path, stem: &str) -> Result<PathBuf, PaperExtErr> {
    let base_name = if stem.is_empty() { "arxiv" } else { stem };
    for idx in 1..=1000usize {
        let name = if idx == 1 {
            base_name.to_owned()
        } else {
            format!("{base_name}-{idx}")
        };
        let candidate = root.join(&name);
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                return Err(PaperExtErr::new(
                    "source_write",
                    "Cannot create arXiv import directory",
                ));
            }
        }
    }
    Err(PaperExtErr::new(
        "source_write",
        "Too many existing arXiv import directories with this name",
    ))
}

struct OpenedArchiveMember {
    file: std::fs::File,
    #[cfg(unix)]
    parent: std::fs::File,
    #[cfg(unix)]
    leaf: String,
    #[cfg(not(unix))]
    path: PathBuf,
}

impl OpenedArchiveMember {
    fn remove(self) {
        drop(self.file);
        #[cfg(unix)]
        {
            let _ = rustix::fs::unlinkat(
                &self.parent,
                self.leaf.as_str(),
                rustix::fs::AtFlags::empty(),
            );
        }
        #[cfg(not(unix))]
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
fn open_archive_member_writer(
    dest_dir: &Path,
    parts: &[String],
) -> Result<Option<OpenedArchiveMember>, PaperExtErr> {
    use rustix::fs::{mkdirat, open, openat, statat, AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;

    let Some((leaf, parents)) = parts.split_last() else {
        return Ok(None);
    };
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir_mode =
        Mode::RUSR | Mode::WUSR | Mode::XUSR | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH;
    let mut cur = std::fs::File::from(open(dest_dir, dir_flags, Mode::empty()).map_err(|err| {
        if err == Errno::LOOP || err == Errno::NOTDIR {
            PaperExtErr::new(
                "source_write",
                "Refusing to extract into a symlink or non-directory",
            )
        } else {
            PaperExtErr::new("source_write", "Cannot open archive destination directory")
        }
    })?);
    let classify_notdir = |parent: &std::fs::File, seg: &str| {
        // On Linux, `openat(..., O_DIRECTORY | O_NOFOLLOW)` returns `ENOTDIR`
        // (not `ELOOP`) when the target is a symlink. Distinguish an ordinary
        // regular-file path collision from a symlink or special file without
        // following links.
        match statat(parent, seg, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => Ok(()),
            _ => Err(PaperExtErr::new(
                "source_write",
                "Refusing to extract through a symlink or non-directory",
            )),
        }
    };
    let open_child_dir =
        |parent: &std::fs::File, seg: &str| match openat(parent, seg, dir_flags, Mode::empty()) {
            Ok(fd) => Ok(Some(std::fs::File::from(fd))),
            Err(Errno::LOOP) => Err(PaperExtErr::new(
                "source_write",
                "Refusing to extract through a symlink",
            )),
            Err(Errno::NOTDIR) => classify_notdir(parent, seg).map(|()| None),
            Err(_) => Err(PaperExtErr::new(
                "source_write",
                "Cannot inspect archive subdirectory",
            )),
        };
    for seg in parents {
        match openat(&cur, seg.as_str(), dir_flags, Mode::empty()) {
            Ok(fd) => cur = std::fs::File::from(fd),
            Err(Errno::NOENT) => {
                match mkdirat(&cur, seg.as_str(), dir_mode) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(Errno::LOOP) => {
                        return Err(PaperExtErr::new(
                            "source_write",
                            "Refusing to extract through a symlink",
                        ));
                    }
                    Err(Errno::NOTDIR) => {
                        return classify_notdir(&cur, seg.as_str()).map(|()| None)
                    }
                    Err(_) => {
                        return Err(PaperExtErr::new(
                            "source_write",
                            "Cannot create archive subdirectory",
                        ));
                    }
                }
                let Some(next) = open_child_dir(&cur, seg.as_str())? else {
                    return Ok(None);
                };
                cur = next;
            }
            Err(Errno::LOOP) => {
                return Err(PaperExtErr::new(
                    "source_write",
                    "Refusing to extract through a symlink",
                ));
            }
            Err(Errno::NOTDIR) => return classify_notdir(&cur, seg.as_str()).map(|()| None),
            Err(_) => {
                return Err(PaperExtErr::new(
                    "source_write",
                    "Cannot inspect archive subdirectory",
                ));
            }
        }
    }
    let file_flags =
        OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file_mode = Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH;
    let file = match openat(&cur, leaf.as_str(), file_flags, file_mode) {
        Ok(fd) => std::fs::File::from(fd),
        Err(Errno::LOOP) => {
            return Err(PaperExtErr::new(
                "source_write",
                "Refusing to write extracted archive file through a symlink",
            ));
        }
        Err(Errno::ISDIR) => return Ok(None),
        Err(Errno::NXIO) => {
            return Err(PaperExtErr::new(
                "source_write",
                "Refusing to write extracted archive file to a special file",
            ));
        }
        Err(_) => {
            return Err(PaperExtErr::new(
                "source_write",
                "Cannot open extracted archive file",
            ));
        }
    };
    let meta = file
        .metadata()
        .map_err(|_| PaperExtErr::new("source_write", "Cannot inspect extracted archive file"))?;
    if !meta.is_file() {
        return Err(PaperExtErr::new(
            "source_write",
            "Refusing to write extracted archive file to a non-regular file",
        ));
    }
    if meta.len() > 0 {
        file.set_len(0).map_err(|_| {
            PaperExtErr::new("source_write", "Cannot truncate extracted archive file")
        })?;
    }
    Ok(Some(OpenedArchiveMember {
        file,
        parent: cur,
        leaf: leaf.clone(),
    }))
}

#[cfg(not(unix))]
fn open_archive_member_writer(
    dest_dir: &Path,
    parts: &[String],
) -> Result<Option<OpenedArchiveMember>, PaperExtErr> {
    let Some((leaf, parents)) = parts.split_last() else {
        return Ok(None);
    };
    let root_meta = std::fs::symlink_metadata(dest_dir).map_err(|_| {
        PaperExtErr::new("source_write", "Cannot open archive destination directory")
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(PaperExtErr::new(
            "source_write",
            "Refusing to extract into a symlink or non-directory",
        ));
    }
    let mut cur = dest_dir.to_path_buf();
    for seg in parents {
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(PaperExtErr::new(
                    "source_write",
                    "Refusing to extract through a symlink",
                ));
            }
            Ok(meta) if !meta.file_type().is_dir() => return Ok(None),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur).map_err(|_| {
                    PaperExtErr::new("source_write", "Cannot create archive subdirectory")
                })?;
            }
            Err(_) => {
                return Err(PaperExtErr::new(
                    "source_write",
                    "Cannot inspect archive subdirectory",
                ));
            }
        }
    }
    cur.push(leaf);
    if let Ok(meta) = std::fs::symlink_metadata(&cur) {
        if meta.file_type().is_symlink() {
            return Err(PaperExtErr::new(
                "source_write",
                "Refusing to write extracted archive file through a symlink",
            ));
        }
        if meta.file_type().is_dir() {
            return Ok(None);
        }
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .open(&cur)
        .map_err(|_| PaperExtErr::new("source_write", "Cannot open extracted archive file"))?;
    let meta = file
        .metadata()
        .map_err(|_| PaperExtErr::new("source_write", "Cannot inspect extracted archive file"))?;
    if !meta.is_file() {
        return Err(PaperExtErr::new(
            "source_write",
            "Refusing to write extracted archive file to a non-regular file",
        ));
    }
    if meta.len() > 0 {
        file.set_len(0).map_err(|_| {
            PaperExtErr::new("source_write", "Cannot truncate extracted archive file")
        })?;
    }
    Ok(Some(OpenedArchiveMember { file, path: cur }))
}

enum CopyBoundedError {
    Read,
    Write,
    LimitExceeded,
}

fn copy_bounded<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    max_bytes: usize,
) -> Result<usize, CopyBoundedError> {
    let mut buf = [0u8; 8192];
    let mut written = 0usize;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(written),
            Ok(n) => {
                if n > max_bytes.saturating_sub(written) {
                    return Err(CopyBoundedError::LimitExceeded);
                }
                writer
                    .write_all(&buf[..n])
                    .map_err(|_| CopyBoundedError::Write)?;
                written += n;
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(CopyBoundedError::Read),
        }
    }
}

fn write_archive_member_reader<R: Read>(
    dest_dir: &Path,
    parts: &[String],
    reader: &mut R,
    max_bytes: usize,
    read_err_code: &str,
    read_err_message: &str,
) -> Result<Option<usize>, PaperExtErr> {
    let Some(mut member) = open_archive_member_writer(dest_dir, parts)? else {
        return Ok(None);
    };
    match copy_bounded(reader, &mut member.file, max_bytes) {
        Ok(written) => Ok(Some(written)),
        Err(CopyBoundedError::LimitExceeded) => {
            member.remove();
            Err(PaperExtErr::new(
                "archive_limit",
                "Archive exceeds 64 MiB byte limit",
            ))
        }
        Err(CopyBoundedError::Read) => {
            member.remove();
            Err(PaperExtErr::new(read_err_code, read_err_message))
        }
        Err(CopyBoundedError::Write) => {
            member.remove();
            Err(PaperExtErr::new(
                "source_write",
                "Cannot write extracted archive file",
            ))
        }
    }
}

fn write_archive_member(
    dest_dir: &Path,
    parts: &[String],
    data: &[u8],
) -> Result<bool, PaperExtErr> {
    let mut cursor = Cursor::new(data);
    Ok(write_archive_member_reader(
        dest_dir,
        parts,
        &mut cursor,
        data.len(),
        "source_write",
        "Cannot write extracted archive file",
    )?
    .is_some())
}

fn looks_like_tar(bytes: &[u8]) -> bool {
    if bytes.len() >= 512 && &bytes[257..262] == b"ustar" {
        return true;
    }
    if bytes.len() < 512 {
        return false;
    }
    let mut archive = tar::Archive::new(Cursor::new(bytes));
    let Ok(mut entries) = archive.entries() else {
        return false;
    };
    matches!(entries.next(), Some(Ok(_)))
}

fn extract_tar_stream<R: Read>(
    reader: R,
    dest_dir: &Path,
    files: &mut usize,
    total_bytes: &mut usize,
    skipped: &mut Vec<[String; 2]>,
) -> Result<(), PaperExtErr> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|_| PaperExtErr::new("archive_corrupt", "Cannot read tar archive entries"))?;
    for entry_res in entries {
        let entry = entry_res
            .map_err(|_| PaperExtErr::new("archive_corrupt", "Corrupt tar archive entry"))?;
        let entry_type = entry.header().entry_type();
        let raw_name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        if entry_type.is_dir()
            || entry_type.is_pax_global_extensions()
            || entry_type.is_pax_local_extensions()
            || entry_type.is_gnu_longname()
            || entry_type.is_gnu_longlink()
        {
            continue;
        }
        if entry_type.is_symlink() {
            push_skipped(skipped, &raw_name, "symlink");
            continue;
        }
        if entry_type.is_hard_link() {
            push_skipped(skipped, &raw_name, "hardlink");
            continue;
        }
        if !entry_type.is_file() && !entry_type.is_contiguous() {
            push_skipped(skipped, &raw_name, "unsupported_type");
            continue;
        }
        let parts = match validate_archive_member_path(&raw_name) {
            Ok(p) => p,
            Err(reason) => {
                push_skipped(skipped, &raw_name, reason);
                continue;
            }
        };
        if *files >= ARXIV_MAX_FILES {
            return Err(PaperExtErr::new(
                "archive_limit",
                "Archive exceeds maximum file count",
            ));
        }
        let remaining = ARXIV_MAX_BYTES.saturating_sub(*total_bytes);
        let remaining_u64 = u64::try_from(remaining).unwrap_or(u64::MAX);
        if entry.size() > remaining_u64 {
            return Err(PaperExtErr::new(
                "archive_limit",
                "Archive exceeds 64 MiB byte limit",
            ));
        }
        let mut bounded_entry = entry.take(remaining_u64.saturating_add(1));
        let Some(written) = write_archive_member_reader(
            dest_dir,
            &parts,
            &mut bounded_entry,
            remaining,
            "archive_corrupt",
            "Failed to read tar archive entry",
        )?
        else {
            push_skipped(skipped, &raw_name, "conflict");
            continue;
        };
        *files += 1;
        *total_bytes += written;
    }
    Ok(())
}

fn extract_tar_payload(
    tar_bytes: &[u8],
    dest_dir: &Path,
    files: &mut usize,
    total_bytes: &mut usize,
    skipped: &mut Vec<[String; 2]>,
) -> Result<(), PaperExtErr> {
    extract_tar_stream(
        Cursor::new(tar_bytes),
        dest_dir,
        files,
        total_bytes,
        skipped,
    )
}

fn extract_zip_payload(
    zip_bytes: &[u8],
    dest_dir: &Path,
    files: &mut usize,
    total_bytes: &mut usize,
    skipped: &mut Vec<[String; 2]>,
) -> Result<(), PaperExtErr> {
    let entries = parse_zip_directory(zip_bytes, ARXIV_MAX_FILES * 2, ARXIV_ZIP_MAX_CD_BYTES)
        .map_err(|msg| PaperExtErr::new("archive_corrupt", msg))?;
    for entry in &entries {
        if entry.is_dir {
            continue;
        }
        let file_type = entry.posix_mode & 0o170000;
        if file_type == 0o120000 {
            push_skipped(skipped, &entry.filename, "symlink");
            continue;
        }
        if file_type != 0 && file_type != 0o100000 {
            push_skipped(skipped, &entry.filename, "unsupported_type");
            continue;
        }
        if (entry.flag_bits & 0x1) != 0 {
            push_skipped(skipped, &entry.filename, "encrypted");
            continue;
        }
        let parts = match validate_archive_member_path(&entry.filename) {
            Ok(p) => p,
            Err(reason) => {
                push_skipped(skipped, &entry.filename, reason);
                continue;
            }
        };
        if *files >= ARXIV_MAX_FILES {
            return Err(PaperExtErr::new(
                "archive_limit",
                "Archive exceeds maximum file count",
            ));
        }
        let remaining = ARXIV_MAX_BYTES.saturating_sub(*total_bytes);
        if entry.uncompressed_size > remaining {
            return Err(PaperExtErr::new(
                "archive_limit",
                "Archive exceeds 64 MiB byte limit",
            ));
        }
        let data = extract_zip_entry(zip_bytes, entry, remaining)
            .map_err(|msg| PaperExtErr::new("archive_corrupt", msg))?;
        if !write_archive_member(dest_dir, &parts, &data)? {
            push_skipped(skipped, &entry.filename, "conflict");
            continue;
        }
        *files += 1;
        *total_bytes += data.len();
    }
    Ok(())
}

fn scan_arxiv_candidates(root: &Path, dest_dir: &Path) -> Result<Vec<String>, PaperExtErr> {
    let mut candidates = Vec::new();
    let mut pending = vec![dest_dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|_| {
            PaperExtErr::new("discovery_scan", "Cannot scan extracted arXiv directory")
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|_| {
                PaperExtErr::new("discovery_scan", "Cannot scan extracted arXiv directory")
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || PAPER_DISCOVERY_SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let ft = entry.file_type().map_err(|_| {
                PaperExtErr::new("discovery_scan", "Cannot inspect extracted arXiv entry")
            })?;
            if ft.is_symlink() {
                continue;
            }
            let child = entry.path();
            if ft.is_dir() {
                pending.push(child);
            } else if ft.is_file() && is_tex_file_path(&child) {
                let bytes = read_paper_source_bytes(root, &child, Some(ARXIV_MAX_BYTES))?;
                if tex_contains_documentclass(&bytes) {
                    candidates.push(path_to_posix_rel(root, &child)?);
                }
            }
        }
    }
    candidates.sort();
    Ok(candidates)
}

struct ArxivExtractOutcome {
    rel_dir: String,
    files: usize,
    bytes: usize,
    skipped: Vec<[String; 2]>,
    candidates: Vec<String>,
}

struct ErrorFlagReader<'a, R> {
    inner: R,
    failed: &'a std::cell::Cell<bool>,
}

impl<R: Read> Read for ErrorFlagReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => Ok(n),
            Err(err) => {
                if err.kind() != std::io::ErrorKind::Interrupted {
                    self.failed.set(true);
                }
                Err(err)
            }
        }
    }
}

fn read_prefix<R: Read>(reader: &mut R, max_len: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(max_len);
    let mut chunk = [0u8; 512];
    while buf.len() < max_len {
        let want = (max_len - buf.len()).min(chunk.len());
        match reader.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(buf)
}

fn extract_arxiv_into_root(
    root: &Path,
    name_hint: &str,
    payload: &[u8],
) -> Result<ArxivExtractOutcome, PaperExtErr> {
    let stem = archive_sanitize_stem(name_hint, "arxiv");
    let dest_dir = create_unique_subdir(root, &stem)?;

    let unpack_res = (|| -> Result<(usize, usize, Vec<[String; 2]>), PaperExtErr> {
        let mut files = 0usize;
        let mut total_bytes = 0usize;
        let mut skipped = Vec::new();

        if payload.len() >= 2 && payload[0] == 0x1f && payload[1] == 0x8b {
            let max_stream_bytes = u64::try_from(ARXIV_MAX_BYTES).unwrap_or(u64::MAX);
            let stream_cap = max_stream_bytes.saturating_add(1);
            let exceeded =
                |remaining_cap: u64| stream_cap.saturating_sub(remaining_cap) > max_stream_bytes;
            let gz_failed = std::cell::Cell::new(false);
            // MultiGzDecoder decodes all RFC 1952 members under one shared byte budget
            // so a trailing gzip member cannot bypass `ARXIV_MAX_BYTES` or smuggle data.
            let mut limited = ErrorFlagReader {
                inner: flate2::read::MultiGzDecoder::new(Cursor::new(payload)),
                failed: &gz_failed,
            }
            .take(stream_cap);
            let prefix = read_prefix(&mut limited, 512).map_err(|_| {
                PaperExtErr::new(
                    "arxiv_unavailable",
                    "Failed to decompress arXiv source archive",
                )
            })?;
            if exceeded(limited.limit()) {
                return Err(PaperExtErr::new(
                    "archive_limit",
                    "Decompressed arXiv archive exceeds 64 MiB byte limit",
                ));
            }
            if prefix.is_empty() || prefix.starts_with(b"%PDF-") {
                return Err(PaperExtErr::new(
                    "arxiv_no_source",
                    "This arXiv submission does not provide a LaTeX source archive",
                ));
            }
            if looks_like_tar(&prefix) {
                let tar_res = extract_tar_stream(
                    Cursor::new(prefix).chain(&mut limited),
                    &dest_dir,
                    &mut files,
                    &mut total_bytes,
                    &mut skipped,
                );
                if exceeded(limited.limit()) {
                    return Err(PaperExtErr::new(
                        "archive_limit",
                        "Decompressed arXiv archive exceeds 64 MiB byte limit",
                    ));
                }
                if gz_failed.get() {
                    return Err(PaperExtErr::new(
                        "arxiv_unavailable",
                        "Failed to decompress arXiv source archive",
                    ));
                }
                tar_res?;
                // Drain to EOF within the same budget to verify CRC32/ISIZE and catch
                // trailing oversized or corrupt gzip members past the tar EOF marker.
                let drain_res = std::io::copy(&mut limited, &mut std::io::sink());
                if exceeded(limited.limit()) {
                    return Err(PaperExtErr::new(
                        "archive_limit",
                        "Decompressed arXiv archive exceeds 64 MiB byte limit",
                    ));
                }
                if drain_res.is_err() || gz_failed.get() {
                    return Err(PaperExtErr::new(
                        "arxiv_unavailable",
                        "Failed to decompress arXiv source archive",
                    ));
                }
            } else {
                let mut chained = Cursor::new(prefix).chain(&mut limited);
                let write_res = write_archive_member_reader(
                    &dest_dir,
                    &["main.tex".to_owned()],
                    &mut chained,
                    ARXIV_MAX_BYTES,
                    "arxiv_unavailable",
                    "Failed to decompress arXiv source archive",
                );
                if exceeded(limited.limit()) {
                    return Err(PaperExtErr::new(
                        "archive_limit",
                        "Decompressed arXiv archive exceeds 64 MiB byte limit",
                    ));
                }
                if gz_failed.get() {
                    return Err(PaperExtErr::new(
                        "arxiv_unavailable",
                        "Failed to decompress arXiv source archive",
                    ));
                }
                let Some(written) = write_res? else {
                    return Err(PaperExtErr::new(
                        "source_write",
                        "Cannot write extracted archive file",
                    ));
                };
                files = 1;
                total_bytes = written;
            }
        } else if payload.starts_with(b"PK\x03\x04") {
            extract_zip_payload(
                payload,
                &dest_dir,
                &mut files,
                &mut total_bytes,
                &mut skipped,
            )?;
        } else if looks_like_tar(payload) {
            extract_tar_payload(
                payload,
                &dest_dir,
                &mut files,
                &mut total_bytes,
                &mut skipped,
            )?;
        } else if !payload.contains(&0)
            && (payload.windows(14).any(|w| w == b"\\documentclass") || payload.contains(&b'\\'))
        {
            if !write_archive_member(&dest_dir, &["main.tex".to_owned()], payload)? {
                return Err(PaperExtErr::new(
                    "source_write",
                    "Cannot write extracted archive file",
                ));
            }
            files = 1;
            total_bytes = payload.len();
        } else {
            return Err(PaperExtErr::new(
                "arxiv_no_source",
                "arXiv did not return a recognized LaTeX source archive",
            ));
        }

        Ok((files, total_bytes, skipped))
    })();

    let (files, bytes, skipped) = match unpack_res {
        Ok(triple) => triple,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&dest_dir);
            return Err(err);
        }
    };

    let candidates = match scan_arxiv_candidates(root, &dest_dir) {
        Ok(c) => c,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&dest_dir);
            return Err(err);
        }
    };
    let rel_dir = path_to_posix_rel(root, &dest_dir)?;
    Ok(ArxivExtractOutcome {
        rel_dir,
        files,
        bytes,
        skipped,
        candidates,
    })
}

async fn handle_arxiv_import_with_base(
    routes: &NativeRoutes,
    owner: i64,
    principal: Option<&AuthContext>,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
    eprint_base_url: &str,
) -> Response<BoxBody> {
    if !paper_document_tenant_matches(routes, principal) {
        return paper_ext_failure_response(
            method,
            &PaperExtErr::new("document_not_found", "Paper conversation is unavailable"),
            path,
            request_id,
        );
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["arxiv", "conv_id", "project_root"]),
    ) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let Some(conv_id) = non_empty_str(&parsed, "conv_id")
        .filter(|s| s.chars().count() <= 160)
        .map(str::to_owned)
    else {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "build_contract",
            "conv_id is required",
            path,
            request_id,
        );
    };
    let Some(arxiv) = non_empty_str(&parsed, "arxiv")
        .filter(|s| s.chars().count() <= 160)
        .map(str::to_owned)
    else {
        return v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "build_contract",
            "arxiv is required",
            path,
            request_id,
        );
    };
    let requested_root = match parsed.get("project_root") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() && s.chars().count() <= 4096 => {
            Some(s.clone())
        }
        _ => {
            return v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "build_contract",
                "Invalid paper build field: project_root",
                path,
                request_id,
            );
        }
    };

    let settings = match get_owned_conversation_settings(routes, &conv_id, owner).await {
        Ok(s) => s,
        Err(Ok(perr)) => return paper_ext_failure_response(method, &perr, path, request_id),
        Err(Err(serr)) => return storage_ext_failure_response(method, &serr, path, request_id),
    };

    let plan_settings = settings.clone();
    let plan_arxiv = arxiv.clone();
    let plan_root = requested_root.clone();
    let planned = crate::spawn_blocking(
        move || -> Result<(String, PathBuf, String, String), PaperExtErr> {
            let plan = plan_arxiv_import_roots(&json!({
                "arxiv": plan_arxiv,
                "settings": Value::Object(plan_settings),
                "project_root": plan_root.as_deref().unwrap_or(""),
            }))
            .map_err(PaperExtErr::from_paper)?;
            let arxiv_id = plan
                .get("arxiv_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    PaperExtErr::new("arxiv_unavailable", "Not a recognizable arXiv id or URL")
                })?
                .to_owned();
            let reference = plan
                .get("reference")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    PaperExtErr::new(
                        "project_root",
                        "Attach a local project folder to this conversation first",
                    )
                })?
                .to_owned();
            let name_hint = plan
                .get("name_hint")
                .and_then(Value::as_str)
                .unwrap_or("arxiv")
                .to_owned();
            let root = paper_root_dir(&reference)?;
            Ok((arxiv_id, root, reference, name_hint))
        },
    )
    .await
    .unwrap_or_else(|_| Err(PaperExtErr::new("arxiv_unavailable", "arXiv plan failed")));

    let (arxiv_id, root, reference, name_hint) = match planned {
        Ok(tuple) => tuple,
        Err(err) => return paper_ext_failure_response(method, &err, path, request_id),
    };

    let url = format!("{}/{arxiv_id}", eprint_base_url.trim_end_matches('/'));
    let fetched = match request_bytes(
        "GET",
        &url,
        &[("User-Agent".to_owned(), "ToFu-Paper-Import/1.0".to_owned())],
        None,
        ARXIV_FETCH_TIMEOUT_SECS,
        true,
        ARXIV_MAX_BYTES,
    )
    .await
    {
        Ok(resp) => resp,
        Err(err) => {
            return v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "arxiv_unavailable",
                &format!("Could not fetch arXiv source: {}", err.detail),
                path,
                request_id,
            );
        }
    };
    if !(200..300).contains(&fetched.status) {
        return paper_ext_failure_response(
            method,
            &PaperExtErr::new(
                "arxiv_unavailable",
                format!("arXiv returned HTTP {} for {arxiv_id}", fetched.status),
            ),
            path,
            request_id,
        );
    }
    if fetched.body.starts_with(b"%PDF-") {
        return paper_ext_failure_response(
            method,
            &PaperExtErr::new(
                "arxiv_no_source",
                "This arXiv submission only provides a PDF without LaTeX source",
            ),
            path,
            request_id,
        );
    }
    if fetched.body.is_empty() {
        return paper_ext_failure_response(
            method,
            &PaperExtErr::new("arxiv_no_source", "arXiv returned an empty source archive"),
            path,
            request_id,
        );
    }

    let payload_bytes = fetched.body;
    let extracted =
        crate::spawn_blocking(move || extract_arxiv_into_root(&root, &name_hint, &payload_bytes))
            .await
            .unwrap_or_else(|_| {
                Err(PaperExtErr::new(
                    "arxiv_unavailable",
                    "arXiv extraction task failed",
                ))
            });

    let outcome = match extracted {
        Ok(outcome) => outcome,
        Err(err) => return paper_ext_failure_response(method, &err, path, request_id),
    };

    let document = if outcome.candidates.len() == 1 {
        let main_rel = &outcome.candidates[0];
        let mut doc = json!({
            "source": "local",
            "path": main_rel,
            "project_root": reference,
            "main_file": main_rel,
            "label": main_rel,
        });
        let cmd_id = format!(
            "paper.document.register:{}",
            random_hex(16).unwrap_or_else(|_| now_millis().to_string())
        );
        let mut reg_payload = Map::new();
        reg_payload.insert("user_id".to_owned(), Value::from(owner));
        reg_payload.insert(
            "tenant_id".to_owned(),
            Value::String(tenant_id_str(principal)),
        );
        reg_payload.insert("source".to_owned(), doc.clone());
        let registered = match routes
            .command("paper.document.register", reg_payload, Some(cmd_id))
            .await
        {
            Ok(Value::Object(obj)) => obj,
            Ok(_) => {
                return v4_internal_error(method, "invalid register response", path, request_id)
            }
            Err(err) => return storage_ext_failure_response(method, &err, path, request_id),
        };
        if let Some(doc_id) = registered
            .get("source")
            .and_then(|s| s.get("document_id"))
            .or_else(|| registered.get("document_id"))
            .and_then(Value::as_str)
            .filter(|id| is_hex_64(id))
            .map(str::to_owned)
        {
            if let Some(obj) = doc.as_object_mut() {
                obj.insert("document_id".to_owned(), Value::String(doc_id));
            }
        }
        let doc_for_cas = doc.clone();
        match cas_update_conv_settings(routes, &conv_id, owner, |current| {
            current.insert("paperDocument".to_owned(), doc_for_cas.clone());
            Ok(())
        })
        .await
        {
            Ok(Some(_)) => doc,
            Ok(None) => {
                return paper_ext_failure_response(
                    method,
                    &PaperExtErr::new(
                        "document_not_found",
                        "Paper conversation is unavailable or settings changed; retry",
                    ),
                    path,
                    request_id,
                );
            }
            Err(Ok(perr)) => return paper_ext_failure_response(method, &perr, path, request_id),
            Err(Err(serr)) => return storage_ext_failure_response(method, &serr, path, request_id),
        }
    } else {
        Value::Null
    };

    let mut candidates = outcome.candidates;
    candidates.truncate(ARXIV_MAX_CANDIDATES);

    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "directory": outcome.rel_dir,
            "files": outcome.files,
            "bytes": outcome.bytes,
            "skipped": outcome.skipped,
            "candidates": candidates,
            "document": document,
        }),
        request_id,
    )
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    let owner = match require_tasks_scope(method, path, principal, request_id) {
        Ok(o) => o,
        Err(resp) => return Some(resp),
    };

    match route {
        PaperBuildExtRoute::ProposalGet
        | PaperBuildExtRoute::ProposalAccept
        | PaperBuildExtRoute::ProposalReject => {
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["proposal_id", "indexes"]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let Some(pid) = non_empty_str(&parsed, "proposal_id") else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "Invalid paper build field: proposal_id",
                    path,
                    request_id,
                ));
            };
            if !is_hex_32(pid) {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "Invalid paper build field: proposal_id",
                    path,
                    request_id,
                ));
            }
            if let Some(idxs) = parsed.get("indexes") {
                if !idxs.is_null() {
                    let ok = idxs.as_array().is_some_and(|arr| {
                        arr.iter().all(|v| is_strict_int(v).is_some_and(|n| n >= 0))
                    });
                    if !ok {
                        return Some(v4_problem_with_code(
                            method,
                            StatusCode::BAD_REQUEST,
                            "build_contract",
                            "indexes must be an array of non-negative integers",
                            path,
                            request_id,
                        ));
                    }
                }
            }
            Some(v4_problem_with_code(
                method,
                StatusCode::NOT_FOUND,
                "proposal_not_found",
                "Paper edit proposal is unavailable",
                path,
                request_id,
            ))
        }
        PaperBuildExtRoute::DocumentSourceEdit => Some(
            handle_document_source_edit(routes, owner, method, path, headers, body, request_id)
                .await,
        ),
        PaperBuildExtRoute::OverleafSelect => Some(
            handle_overleaf_select(
                routes, owner, principal, method, path, headers, body, request_id,
            )
            .await,
        ),
        PaperBuildExtRoute::ArxivImport => Some(
            handle_arxiv_import_with_base(
                routes,
                owner,
                principal,
                method,
                path,
                headers,
                body,
                request_id,
                ARXIV_EPRINT_BASE_URL,
            )
            .await,
        ),
        PaperBuildExtRoute::BuildStatus(task_id) => {
            let record = match routes
                .query("record.get", record_payload(owner, &task_id))
                .await
            {
                Ok(value) => value,
                Err(error) => {
                    eprintln!(
                        "[paper_builds_ext] record.get failed owner_id={owner} task_id={task_id} request_id={request_id} detail={error:?}"
                    );
                    return Some(paper_task_storage_problem(method, path, request_id));
                }
            };
            if record.is_null() || record["value"]["owner_user_id"].as_i64() != Some(owner) {
                return Some(v4_not_found(
                    method,
                    "Paper build task not found",
                    path,
                    request_id,
                ));
            }
            let value = record["value"].clone();
            if value["instance"] == routes.paper_build_instance
                || !matches!(value["status"].as_str(), Some("queued" | "running"))
            {
                return Some(v4_json_response(method, StatusCode::OK, &value, request_id));
            }
            let store = routes.store_arc();
            let instance = routes.paper_build_instance.clone();
            let recovered = crate::spawn_blocking(move || {
                revise_task(store.as_ref(), owner, &task_id, |value| {
                    if value["instance"] == instance
                        || !matches!(value["status"].as_str(), Some("queued" | "running"))
                    {
                        return false;
                    }
                    value["status"] = json!("error");
                    value["error"] = json!("interrupted by restart");
                    value["detached"] = json!(true);
                    true
                })
            })
            .await;
            Some(match recovered {
                Ok(Ok(Some((value, _)))) => {
                    v4_json_response(method, StatusCode::OK, &value, request_id)
                }
                Ok(Ok(None)) => {
                    v4_not_found(method, "Paper build task not found", path, request_id)
                }
                _ => paper_task_storage_problem(method, path, request_id),
            })
        }
        PaperBuildExtRoute::BuildStart => {
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&[
                    "conv_id",
                    "document_id",
                    "engine",
                    "file",
                    "line",
                    "main_file",
                    "mcp_server",
                    "needle",
                    "path",
                    "project_id",
                    "project_path",
                    "project_root",
                    "request_id",
                    "source",
                    "subscriber_id",
                    "venue_year",
                ]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            for req in ["source", "conv_id", "request_id", "subscriber_id"] {
                if non_empty_str(&parsed, req).is_none() {
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::BAD_REQUEST,
                        "build_contract",
                        &format!("{req} is required"),
                        path,
                        request_id,
                    ));
                }
            }
            let source = non_empty_str(&parsed, "source").unwrap_or_default();
            if source == "local" {
                let Some(main_file) = non_empty_str(&parsed, "main_file")
                    .or_else(|| non_empty_str(&parsed, "path"))
                    .map(str::to_owned)
                else {
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::BAD_REQUEST,
                        "build_contract",
                        "main_file is required for a local paper build",
                        path,
                        request_id,
                    ));
                };
                let conv_id = non_empty_str(&parsed, "conv_id").unwrap_or_default();
                let mut conv_query = Map::new();
                conv_query.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
                conv_query.insert("user_id".to_owned(), Value::from(owner));
                conv_query.insert("derive_messages".to_owned(), Value::Bool(false));
                conv_query.insert("message_window".to_owned(), Value::from(0));
                let conversation = match routes.query("conversation.get", conv_query).await {
                    Ok(value) if !value.is_null() => value,
                    Ok(_) => {
                        return Some(v4_problem_with_code(
                            method,
                            StatusCode::NOT_FOUND,
                            "not_found",
                            "The conversation is absent or not owned",
                            path,
                            request_id,
                        ));
                    }
                    Err(error) => {
                        eprintln!(
                            "[paper_builds_ext] conversation.get failed owner_id={owner} conv_id={conv_id} request_id={request_id} detail={error:?}"
                        );
                        return Some(v4_problem_with_code(
                            method,
                            StatusCode::SERVICE_UNAVAILABLE,
                            "paper_runtime_unavailable",
                            "The paper project settings are unavailable",
                            path,
                            request_id,
                        ));
                    }
                };
                let settings = &conversation["metadata"]["settings"];
                let mut roots: Vec<std::path::PathBuf> = Vec::new();
                if let Some(root) = settings.get("projectPath").and_then(Value::as_str) {
                    if !root.starts_with("remote:") {
                        if let Ok(path) = tokio::fs::canonicalize(root).await {
                            roots.push(path);
                        }
                    }
                }
                for root in settings
                    .get("projectPaths")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if !root.starts_with("remote:") {
                        if let Ok(path) = tokio::fs::canonicalize(root).await {
                            roots.push(path);
                        }
                    }
                }
                let requested_root = non_empty_str(&parsed, "project_root")
                    .or_else(|| non_empty_str(&parsed, "project_path"));
                let project_root = match requested_root {
                    Some(raw) => match tokio::fs::canonicalize(raw).await {
                        Ok(path) if roots.iter().any(|root| root == &path) => path,
                        _ => {
                            return Some(v4_problem_with_code(
                                method,
                                StatusCode::FORBIDDEN,
                                "forbidden",
                                "The paper project is outside this conversation's owned roots",
                                path,
                                request_id,
                            ));
                        }
                    },
                    None => match roots.first() {
                        Some(root) => root.clone(),
                        None => {
                            return Some(v4_problem_with_code(
                                method,
                                StatusCode::BAD_REQUEST,
                                "build_contract",
                                "The conversation has no owned local paper project",
                                path,
                                request_id,
                            ));
                        }
                    },
                };
                let execution = crate::routes::execution::LocalPaperBuildExecutionRequest {
                    owner_user_id: owner,
                    conversation_id: conv_id.to_owned(),
                    project_root: project_root.to_string_lossy().into_owned(),
                    main_file,
                    engine: non_empty_str(&parsed, "engine")
                        .unwrap_or("auto")
                        .to_owned(),
                    label: "Local paper".to_owned(),
                };
                let subscriber = non_empty_str(&parsed, "subscriber_id")
                    .unwrap_or_default()
                    .to_owned();
                let scheduled = schedule_build(
                    routes,
                    method,
                    path,
                    request_id,
                    owner,
                    subscriber,
                    conv_id.to_owned(),
                    BuildExecution::Local(execution),
                )
                .await;
                return Some(match scheduled {
                    Ok(value) => v4_json_response(method, StatusCode::OK, &value, request_id),
                    Err(response) => response,
                });
            }
            if source != "overleaf" {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "source must be local or overleaf",
                    path,
                    request_id,
                ));
            }
            let Some(project_id) = non_empty_str(&parsed, "project_id") else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "project_id is required for an Overleaf build",
                    path,
                    request_id,
                ));
            };
            let Some(mcp_server) = non_empty_str(&parsed, "mcp_server") else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "mcp_server is required for an Overleaf build",
                    path,
                    request_id,
                ));
            };
            if !is_hex_24(project_id) {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "project_id must be a 24-character lowercase hex Overleaf ID",
                    path,
                    request_id,
                ));
            }
            if mcp_server.chars().count() > 160 {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "mcp_server is too long",
                    path,
                    request_id,
                ));
            }
            let Some(main_file) =
                non_empty_str(&parsed, "main_file").or_else(|| non_empty_str(&parsed, "path"))
            else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "main_file is required for an Overleaf build",
                    path,
                    request_id,
                ));
            };
            if main_file.chars().count() > 512 {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "main_file is too long",
                    path,
                    request_id,
                ));
            }
            let execution = PaperBuildExecutionRequest {
                owner_user_id: owner,
                conversation_id: non_empty_str(&parsed, "conv_id")
                    .unwrap_or_default()
                    .to_owned(),
                project_id: project_id.to_owned(),
                mcp_server: mcp_server.to_owned(),
                main_file: main_file.to_owned(),
            };
            let subscriber = non_empty_str(&parsed, "subscriber_id")
                .unwrap_or_default()
                .to_owned();
            let conversation = non_empty_str(&parsed, "conv_id")
                .unwrap_or_default()
                .to_owned();
            let scheduled = schedule_build(
                routes,
                method,
                path,
                request_id,
                owner,
                subscriber,
                conversation,
                BuildExecution::Overleaf(execution),
            )
            .await;
            Some(match scheduled {
                Ok(value) => v4_json_response(method, StatusCode::OK, &value, request_id),
                Err(response) => response,
            })
        }
        PaperBuildExtRoute::BuildDetach(task_id) | PaperBuildExtRoute::BuildRenew(task_id) => {
            let renew = path.ends_with("/renew");
            let parsed =
                match parse_json_body(body, headers, false, false, Some(&["subscriber_id"])) {
                    Ok(parsed) => parsed,
                    Err(message) => {
                        return Some(v4_bad_request(method, &message, path, request_id))
                    }
                };
            let Some(subscriber) = non_empty_str(&parsed, "subscriber_id").map(str::to_owned)
            else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "subscriber_id is required",
                    path,
                    request_id,
                ));
            };
            let result_field = if renew { "renewed" } else { "detached" };
            let store = routes.store_arc();
            let instance = routes.paper_build_instance.clone();
            let updated_task = task_id.clone();
            let control = routes.active_paper_builds.control(owner, &task_id);
            let result = crate::spawn_blocking(move || {
                // Hold the local lease only across this subscriber edit. A
                // final publication already in progress commits before it.
                let mut lease = control
                    .as_ref()
                    .map(|control| control.state.lock().unwrap_or_else(|e| e.into_inner()));
                let result = revise_task(store.as_ref(), owner, &updated_task, |value| {
                    if value["subscriber_id"] != subscriber || value["detached"] == true {
                        return false;
                    }
                    if renew {
                        if value["instance"] != instance
                            || !matches!(value["status"].as_str(), Some("queued" | "running"))
                            || value["expires_at_ms"]
                                .as_i64()
                                .is_none_or(|expiry| expiry <= now_millis())
                        {
                            return false;
                        }
                        value["expires_at_ms"] = json!(subscriber_expiry(now_millis()));
                    } else {
                        value["detached"] = json!(true);
                    }
                    true
                });
                if let Some((control, lease)) = control.as_ref().zip(lease.as_mut()) {
                    // A lost write receipt can still leave the subscription
                    // changed. Confirm it from the same owner-bound record.
                    let recovered;
                    let value = match &result {
                        Ok(Some((value, _))) => Some(value),
                        Err(_) => {
                            recovered = store
                                .query("record.get", &record_payload(owner, &updated_task))
                                .ok();
                            recovered.as_ref().and_then(|record| record.get("value"))
                        }
                        Ok(None) => None,
                    };
                    if let Some(value) = value.filter(|value| {
                        value["instance"] == instance
                            && value["owner_user_id"].as_i64() == Some(owner)
                            && value["task_id"] == updated_task
                    }) {
                        if let Some(expiry) = value["expires_at_ms"].as_i64() {
                            lease.expires_at_ms = expiry;
                        }
                        lease.detached |= value["detached"] == true;
                        control.changed.notify_all();
                    }
                }
                result
            })
            .await;
            Some(match result {
                Ok(Ok(Some((value, true)))) => {
                    let mut reply = json!({result_field: true, "task_id": task_id});
                    if renew {
                        reply["expires_at_ms"] = value["expires_at_ms"].clone();
                    } else {
                        reply["status"] = value["status"].clone();
                    }
                    v4_json_response(method, StatusCode::OK, &reply, request_id)
                }
                Ok(Ok(_)) => v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({result_field: false}),
                    request_id,
                ),
                _ => paper_task_storage_problem(method, path, request_id),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::execution::{TaskExecutionFailure, TaskExecutionPort};
    use http::header::CONTENT_TYPE;
    use http_body_util::BodyExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const TEST_DOC_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TEST_PROJECT_ID: &str = "91b2d3207f1f24d2bd0af343";

    fn principal() -> AuthContext {
        AuthContext {
            key_id: "k-7".into(),
            name: "user-7".into(),
            scopes: ["tasks"].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap()
    }

    fn json_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(CONTENT_TYPE, "application/json".parse().unwrap());
        h
    }

    async fn read_json(resp: Response<BoxBody>) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        (status, body)
    }

    struct PaperExtMockStore {
        doc_record: Mutex<Option<Value>>,
        settings: Mutex<Map<String, Value>>,
        registered: Mutex<Vec<Value>>,
    }

    impl PaperExtMockStore {
        fn with_doc(doc: Value) -> Self {
            Self {
                doc_record: Mutex::new(Some(doc)),
                settings: Mutex::new(Map::new()),
                registered: Mutex::new(Vec::new()),
            }
        }

        fn with_settings(settings: Map<String, Value>) -> Self {
            Self {
                doc_record: Mutex::new(None),
                settings: Mutex::new(settings),
                registered: Mutex::new(Vec::new()),
            }
        }
    }

    impl ApiStoragePort for PaperExtMockStore {
        fn query(
            &self,
            op: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match op {
                "paper.document.get" => match self.doc_record.lock().unwrap().clone() {
                    Some(v) => Ok(v),
                    None => Err(RouteStorageError::new(
                        "database_not_found",
                        "not found",
                        false,
                        None,
                        None,
                    )),
                },
                "conversation.get" => {
                    let s = self.settings.lock().unwrap().clone();
                    Ok(json!({
                        "conv_id": "conv-paper-1",
                        "metadata": { "settings": Value::Object(s) },
                    }))
                }
                other => panic!("unexpected query op: {other}"),
            }
        }

        fn command(
            &self,
            op: &str,
            payload: &Map<String, Value>,
            _idempotency_key: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            match op {
                "paper.document.register" => {
                    let mut source = payload.get("source").cloned().unwrap_or(Value::Null);
                    if let Some(obj) = source.as_object_mut() {
                        obj.insert("document_id".to_owned(), Value::String(TEST_DOC_ID.into()));
                    }
                    self.registered.lock().unwrap().push(source.clone());
                    Ok(json!({ "document_id": TEST_DOC_ID, "source": source }))
                }
                "conversation.settings.update" => {
                    let updates = payload
                        .get("updates")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    *self.settings.lock().unwrap() = updates.clone();
                    Ok(json!({ "applied": true, "settings": Value::Object(updates) }))
                }
                other => panic!("unexpected command op: {other}"),
            }
        }
    }

    struct CatalogPort {
        catalog: Option<Vec<Value>>,
    }

    impl TaskExecutionPort for CatalogPort {
        fn mcp_catalog_snapshot(&self, _principal: &AuthContext) -> Option<Vec<Value>> {
            self.catalog.clone()
        }

        fn start_task(
            &self,
            _owner_user_id: i64,
            _body: &Value,
        ) -> Result<Value, TaskExecutionFailure> {
            Err(TaskExecutionFailure::not_found("unused"))
        }

        fn abort_task(
            &self,
            _owner_user_id: i64,
            task_id: &str,
        ) -> Result<Value, TaskExecutionFailure> {
            Err(TaskExecutionFailure::not_found(task_id))
        }
    }

    fn build_valid_overleaf_catalog(server: &str) -> Vec<Value> {
        let schema: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/generated/paper_build_v1.json"
        ))
        .unwrap();
        let defs = &schema["$defs"];
        let def = |name: &Value| {
            let mut doc = defs[name.as_str().unwrap()].clone();
            doc["$defs"] = defs.clone();
            doc
        };
        schema["x-mcp-tools"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(role, spec)| {
                let tool = spec["name"].as_str().unwrap();
                json!({
                    "server_name": server,
                    "namespaced_name": format!("mcp__{server}__{tool}"),
                    "openai_def": {"function": {"parameters": def(&spec["input"])}},
                    "output_schema": def(&spec["output"]),
                    "meta": {"tofu/paper-build": {"schema_version": 1, "role": role}},
                    "read_only_hint": role == "read",
                    "annotations": {"readOnlyHint": role == "read"},
                })
            })
            .collect()
    }

    fn test_crc32_ieee(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn build_stored_zip(entries: &[(&str, &[u8], u16)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, posix_mode) in entries {
            let name_bytes = name.as_bytes();
            let crc = test_crc32_ieee(data);
            let local_off = out.len() as u32;
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // stored
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&0u16.to_le_bytes()); // mod date
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // unix + v20
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk
            cd.extend_from_slice(&0u16.to_le_bytes()); // int attr
            cd.extend_from_slice(&(u32::from(posix_mode) << 16).to_le_bytes());
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    async fn serve_single_http_response(status_line: &'static str, body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        crate::spawn_task(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 2048];
            let _ = sock.read(&mut req_buf).await;
            let header = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(header.as_bytes()).await;
            let _ = sock.write_all(&body).await;
            let _ = sock.shutdown().await;
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    #[tokio::test]
    async fn source_edit_supports_content_edits_conflict_and_binary_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let main_path = root.join("main.tex");
        let png_path = root.join("fig.png");
        let initial = "\\documentclass{article}\nalpha beta alpha\n";
        std::fs::write(&main_path, initial).unwrap();
        std::fs::write(&png_path, b"\x89PNG\r\n\x1a\n").unwrap();

        let store = Arc::new(PaperExtMockStore::with_doc(json!({
            "document_id": TEST_DOC_ID,
            "source": {
                "source": "local",
                "project_root": root.to_string_lossy(),
                "main_file": "main.tex",
            }
        })));
        let routes = NativeRoutes::with_store(store);
        let p = principal();
        let headers = json_headers();

        // 1. Conflict when base_sha256 mismatches
        let bad_sha = "0".repeat(64);
        let body = json!({
            "document_id": TEST_DOC_ID,
            "path": "main.tex",
            "base_sha256": bad_sha,
            "content": "changed\n",
        });
        let (status, val) = read_json(
            handle(
                &routes,
                &Method::POST,
                "/api/v4/paper/documents/source/edit",
                &headers,
                body.to_string().as_bytes(),
                Some(&p),
                "req-edit-conflict",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(val["code"], "source_conflict");
        assert_eq!(std::fs::read_to_string(&main_path).unwrap(), initial);

        // 2. Binary file rejected with source_binary
        let bin_body = json!({
            "document_id": TEST_DOC_ID,
            "path": "fig.png",
            "content": "not binary",
        });
        let (status, val) = read_json(
            handle(
                &routes,
                &Method::POST,
                "/api/v4/paper/documents/source/edit",
                &headers,
                bin_body.to_string().as_bytes(),
                Some(&p),
                "req-edit-bin",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(val["code"], "source_binary");

        // 3. Edits mode: all failing returns 400 without modifying file
        let fail_edits = json!({
            "document_id": TEST_DOC_ID,
            "path": "main.tex",
            "edits": [
                {"search": "alpha", "replace": "gamma"},
                {"search": "missing", "replace": "x"}
            ]
        });
        let (status, _) = read_json(
            handle(
                &routes,
                &Method::POST,
                "/api/v4/paper/documents/source/edit",
                &headers,
                fail_edits.to_string().as_bytes(),
                Some(&p),
                "req-edit-zero",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(std::fs::read_to_string(&main_path).unwrap(), initial);

        // 4. Edits mode: replace_all + partial failure records results and writes file
        let orig_sha = sha256_hex(initial.as_bytes());
        let ok_edits = json!({
            "document_id": TEST_DOC_ID,
            "path": "main.tex",
            "base_sha256": orig_sha,
            "edits": [
                {"search": "alpha", "replace": "gamma", "replace_all": true},
                {"search": "beta", "replace": "delta"},
                {"search": "absent", "replace": "z"}
            ]
        });
        let (status, val) = read_json(
            handle(
                &routes,
                &Method::POST,
                "/api/v4/paper/documents/source/edit",
                &headers,
                ok_edits.to_string().as_bytes(),
                Some(&p),
                "req-edit-ok",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let expected_after_edits = "\\documentclass{article}\ngamma delta gamma\n";
        assert_eq!(
            std::fs::read_to_string(&main_path).unwrap(),
            expected_after_edits
        );
        assert_eq!(val["data"]["path"], "main.tex");
        assert_eq!(val["data"]["size_bytes"], expected_after_edits.len());
        assert_eq!(
            val["data"]["sha256"],
            sha256_hex(expected_after_edits.as_bytes())
        );
        let results = val["data"]["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[1]["ok"], true);
        assert_eq!(results[2]["ok"], false);

        // 5. Content mode with updated base_sha256 succeeds
        let next_sha = val["data"]["sha256"].as_str().unwrap().to_owned();
        let content_body = json!({
            "document_id": TEST_DOC_ID,
            "path": "main.tex",
            "base_sha256": next_sha,
            "content": "\\documentclass{article}\nfinal\n",
        });
        let (status, val) = read_json(
            handle(
                &routes,
                &Method::POST,
                "/api/v4/paper/documents/source/edit",
                &headers,
                content_body.to_string().as_bytes(),
                Some(&p),
                "req-edit-content",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            std::fs::read_to_string(&main_path).unwrap(),
            "\\documentclass{article}\nfinal\n"
        );
        assert_eq!(
            val["data"]["sha256"],
            sha256_hex(b"\\documentclass{article}\nfinal\n")
        );
    }

    #[tokio::test]
    async fn overleaf_select_verifies_catalog_registers_and_persists() {
        let p = principal();
        let headers = json_headers();
        let req_body = json!({
            "conv_id": "conv-paper-1",
            "project_id": TEST_PROJECT_ID,
            "mcp_server": "overleaf",
            "main_file": "sections/main.tex",
            "source": "overleaf",
        });

        // 1. Without task_execution -> 503 overleaf_unavailable
        let store_no_port = Arc::new(PaperExtMockStore::with_settings(Map::new()));
        let routes_no_port = NativeRoutes::with_store(store_no_port);
        let (status, val) = read_json(
            handle(
                &routes_no_port,
                &Method::POST,
                "/api/v4/paper/documents/overleaf/select",
                &headers,
                req_body.to_string().as_bytes(),
                Some(&p),
                "req-ol-unavail",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(val["code"], "overleaf_unavailable");

        // 2. With mcpEnabled: false -> 409 overleaf_capability
        let mut disabled_settings = Map::new();
        disabled_settings.insert("mcpEnabled".into(), Value::Bool(false));
        let store_disabled = Arc::new(PaperExtMockStore::with_settings(disabled_settings));
        let routes_disabled =
            NativeRoutes::with_store(store_disabled).with_task_execution(Arc::new(CatalogPort {
                catalog: Some(build_valid_overleaf_catalog("overleaf")),
            }));
        let (status, val) = read_json(
            handle(
                &routes_disabled,
                &Method::POST,
                "/api/v4/paper/documents/overleaf/select",
                &headers,
                req_body.to_string().as_bytes(),
                Some(&p),
                "req-ol-disabled",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(val["code"], "overleaf_capability");

        // 3. Valid 3-role catalog -> 200 { source }, registered & persisted
        let store_ok = Arc::new(PaperExtMockStore::with_settings(Map::new()));
        let routes_ok = NativeRoutes::with_store(Arc::clone(&store_ok) as Arc<dyn ApiStoragePort>)
            .with_task_execution(Arc::new(CatalogPort {
                catalog: Some(build_valid_overleaf_catalog("overleaf")),
            }));
        let (status, val) = read_json(
            handle(
                &routes_ok,
                &Method::POST,
                "/api/v4/paper/documents/overleaf/select",
                &headers,
                req_body.to_string().as_bytes(),
                Some(&p),
                "req-ol-ok",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(val["data"]["source"]["project_id"], TEST_PROJECT_ID);
        assert_eq!(val["data"]["source"]["mcp_server"], "overleaf");
        assert_eq!(val["data"]["source"]["main_file"], "sections/main.tex");
        for role in ["build", "read", "release"] {
            assert!(val["data"]["source"]["capabilities"][role]["contract_hash"]
                .as_str()
                .is_some_and(is_hex_64));
        }
        assert_eq!(store_ok.registered.lock().unwrap().len(), 1);
        let saved = store_ok.settings.lock().unwrap().clone();
        assert_eq!(saved["paperDocument"]["document_id"], TEST_DOC_ID);
        assert_eq!(saved["paperOverleafSources"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn arxiv_import_unpacks_gzip_tar_filters_unsafe_entries_and_rejects_pdf() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let mut settings = Map::new();
        settings.insert(
            "projectPath".into(),
            Value::String(root.to_string_lossy().into_owned()),
        );

        // Build a gzipped tar containing main.tex, a symlink, and a ../escape.tex entry
        let main_tex = b"\\documentclass{article}\n\\begin{document}Hi\\end{document}\n";
        let mut tar_builder = tar::Builder::new(Vec::new());
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(main_tex.len() as u64);
        hdr.set_mode(0o644);
        tar_builder
            .append_data(&mut hdr, "main.tex", &main_tex[..])
            .unwrap();

        let mut sym_hdr = tar::Header::new_gnu();
        sym_hdr.set_entry_type(tar::EntryType::symlink());
        sym_hdr.set_size(0);
        sym_hdr.set_link_name("/etc/passwd").unwrap();
        tar_builder
            .append_data(&mut sym_hdr, "bad_link.tex", std::io::empty())
            .unwrap();

        let mut trav_hdr = tar::Header::new_gnu();
        let trav_name = b"../escape.tex";
        trav_hdr.as_old_mut().name[..trav_name.len()].copy_from_slice(trav_name);
        trav_hdr.set_entry_type(tar::EntryType::file());
        trav_hdr.set_size(3);
        trav_hdr.set_cksum();
        tar_builder.append(&trav_hdr, &b"bad"[..]).unwrap();

        let tar_bytes = tar_builder.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar_bytes).unwrap();
        let gz_bytes = gz.finish().unwrap();

        let base_url = serve_single_http_response("200 OK", gz_bytes).await;
        let store = Arc::new(PaperExtMockStore::with_settings(settings));
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);
        let p = principal();
        let headers = json_headers();
        let req_body = json!({
            "conv_id": "conv-paper-1",
            "arxiv": "2401.12345",
        });

        let (status, val) = read_json(
            handle_arxiv_import_with_base(
                &routes,
                7,
                Some(&p),
                &Method::POST,
                "/api/v4/paper/documents/arxiv/import",
                &headers,
                req_body.to_string().as_bytes(),
                "req-arxiv-ok",
                &base_url,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(val["data"]["files"], 1);
        assert_eq!(val["data"]["bytes"], main_tex.len());
        assert_eq!(val["data"]["candidates"].as_array().unwrap().len(), 1);
        assert_eq!(val["data"]["skipped"].as_array().unwrap().len(), 2);
        assert_eq!(val["data"]["document"]["document_id"], TEST_DOC_ID);
        assert!(!root.join("escape.tex").exists());
        assert_eq!(
            store.settings.lock().unwrap()["paperDocument"]["document_id"],
            TEST_DOC_ID
        );

        // PDF-only response rejected with arxiv_no_source
        let pdf_url = serve_single_http_response("200 OK", b"%PDF-1.5\n...".to_vec()).await;
        let (status, val) = read_json(
            handle_arxiv_import_with_base(
                &routes,
                7,
                Some(&p),
                &Method::POST,
                "/api/v4/paper/documents/arxiv/import",
                &headers,
                req_body.to_string().as_bytes(),
                "req-arxiv-pdf",
                &pdf_url,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(val["code"], "arxiv_no_source");
    }

    #[test]
    fn arxiv_extract_handles_gzip_single_tex_plain_tex_raw_tar_and_zip() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let tex = b"\\documentclass{article}\n\\begin{document}Body\\end{document}\n";

        // 1. Gzipped single .tex (not a tar)
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(tex).unwrap();
        let gz_tex = gz.finish().unwrap();
        let out_gz = extract_arxiv_into_root(&root, "arxiv-single", &gz_tex).unwrap();
        assert_eq!(out_gz.files, 1);
        assert_eq!(
            out_gz.candidates,
            vec![format!("{}/main.tex", out_gz.rel_dir)]
        );

        // 2. Plain .tex payload + collision suffix on same name_hint
        let out_plain = extract_arxiv_into_root(&root, "arxiv-single", tex).unwrap();
        assert_eq!(out_plain.files, 1);
        assert_ne!(out_plain.rel_dir, out_gz.rel_dir);
        assert_eq!(
            out_plain.candidates,
            vec![format!("{}/main.tex", out_plain.rel_dir)]
        );

        // 3. Raw uncompressed tar
        let mut raw_tar_builder = tar::Builder::new(Vec::new());
        let mut raw_hdr = tar::Header::new_gnu();
        raw_hdr.set_size(tex.len() as u64);
        raw_hdr.set_mode(0o644);
        raw_tar_builder
            .append_data(&mut raw_hdr, "draft/main.tex", &tex[..])
            .unwrap();
        let raw_tar = raw_tar_builder.into_inner().unwrap();
        let out_tar = extract_arxiv_into_root(&root, "arxiv-rawtar", &raw_tar).unwrap();
        assert_eq!(out_tar.files, 1);
        assert_eq!(
            out_tar.candidates,
            vec![format!("{}/draft/main.tex", out_tar.rel_dir)]
        );

        // 4. Stored ZIP with valid main.tex, symlink, and traversal member
        let zip_bytes = build_stored_zip(&[
            ("paper/main.tex", tex, 0o100644),
            ("paper/link.tex", b"/etc/passwd", 0o120777),
            ("../outside.tex", tex, 0o100644),
        ]);
        let out_zip = extract_arxiv_into_root(&root, "arxiv-zip", &zip_bytes).unwrap();
        assert_eq!(out_zip.files, 1);
        assert_eq!(out_zip.skipped.len(), 2);
        assert_eq!(
            out_zip.candidates,
            vec![format!("{}/paper/main.tex", out_zip.rel_dir)]
        );
        assert!(!root.join("outside.tex").exists());
    }

    #[tokio::test]
    async fn storage_errors_return_503_without_debug_formatting() {
        struct FailingPaperStore;
        impl ApiStoragePort for FailingPaperStore {
            fn query(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Err(crate::routes::RouteStorageError::new(
                    "database_unavailable",
                    format!("SECRET_PAPER_SENTINEL /srv/internal/{operation}"),
                    true,
                    None,
                    Some(operation.to_owned()),
                ))
            }
            fn command(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, crate::routes::RouteStorageError> {
                Err(crate::routes::RouteStorageError::new(
                    "database_unavailable",
                    format!("SECRET_PAPER_SENTINEL /srv/internal/{operation}"),
                    true,
                    None,
                    Some(operation.to_owned()),
                ))
            }
        }

        let routes = NativeRoutes::with_store(Arc::new(FailingPaperStore));
        let user = principal();
        let headers = json_headers();

        let status_resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/paper/builds/tasks/task-1",
            &HeaderMap::new(),
            b"",
            Some(&user),
            "req-paper-status-err",
        )
        .await
        .expect("matched build status");
        let (st, body) = read_json(status_resp).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "body={body}");
        assert_eq!(body["code"], "paper_runtime_unavailable");
        let text = body.to_string();
        assert!(!text.contains("RouteStorageError"), "leaked Debug: {text}");
        assert!(
            !text.contains("SECRET_PAPER_SENTINEL"),
            "leaked msg: {text}"
        );
        assert!(!text.contains("/srv/internal/"), "leaked path: {text}");

        let start_resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/paper/builds",
            &headers,
            br#"{"source":"local","main_file":"main.tex","conv_id":"c-1","request_id":"r-1","subscriber_id":"s-1"}"#,
            Some(&user),
            "req-paper-start-err",
        )
        .await
        .expect("matched build start");
        let (st, body) = read_json(start_resp).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "body={body}");
        assert_eq!(body["code"], "paper_runtime_unavailable");
        let text = body.to_string();
        assert!(!text.contains("RouteStorageError"), "leaked Debug: {text}");
        assert!(
            !text.contains("SECRET_PAPER_SENTINEL"),
            "leaked msg: {text}"
        );
        assert!(!text.contains("/srv/internal/"), "leaked path: {text}");
    }

    #[test]
    fn arxiv_extract_rejects_oversized_single_and_multimember_gzip_streams() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();

        // Compress ARXIV_MAX_BYTES + 1 zero bytes once in bounded chunks.
        let mut gz_over = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let chunk = [b'a'; 64 * 1024];
        let mut remaining = ARXIV_MAX_BYTES + 1;
        while remaining > 0 {
            let n = remaining.min(chunk.len());
            gz_over.write_all(&chunk[..n]).unwrap();
            remaining -= n;
        }
        let gz_over_bytes = gz_over.finish().unwrap();

        let err = match extract_arxiv_into_root(&root, "arxiv-over-single", &gz_over_bytes) {
            Ok(_) => panic!("expected oversized single-member gzip to fail"),
            Err(err) => err,
        };
        assert_eq!(err.code, "archive_limit");

        // Multi-member gzip: valid small tar member followed by an oversized member.
        let main_tex = b"\\documentclass{article}\\begin{document}ok\\end{document}\n";
        let mut tar_builder = tar::Builder::new(Vec::new());
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(main_tex.len() as u64);
        hdr.set_mode(0o644);
        tar_builder
            .append_data(&mut hdr, "main.tex", &main_tex[..])
            .unwrap();
        let tar_bytes = tar_builder.into_inner().unwrap();
        let mut gz_multi = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz_multi.write_all(&tar_bytes).unwrap();
        let mut multi_bytes = gz_multi.finish().unwrap();
        multi_bytes.extend_from_slice(&gz_over_bytes);

        let err = match extract_arxiv_into_root(&root, "arxiv-over-multi", &multi_bytes) {
            Ok(_) => panic!("expected oversized multi-member gzip to fail"),
            Err(err) => err,
        };
        assert_eq!(err.code, "archive_limit");
    }

    #[cfg(unix)]
    #[test]
    fn arxiv_write_archive_member_rejects_symlink_dest_parent_and_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        let dest = dir.path().join("dest");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&dest).unwrap();

        // Symlinked destination root directory.
        let link_dest = dir.path().join("link_dest");
        std::os::unix::fs::symlink(&outside, &link_dest).unwrap();
        assert!(write_archive_member(&link_dest, &["main.tex".to_owned()], b"evil").is_err());
        assert!(!outside.join("main.tex").exists());

        // Symlinked parent directory inside dest.
        std::os::unix::fs::symlink(&outside, dest.join("sub")).unwrap();
        assert!(
            write_archive_member(&dest, &["sub".to_owned(), "nested.tex".to_owned()], b"evil")
                .is_err()
        );
        assert!(!outside.join("nested.tex").exists());

        // Symlinked leaf file inside dest (existing target).
        let victim = outside.join("victim.tex");
        std::fs::write(&victim, b"keep").unwrap();
        std::os::unix::fs::symlink(&victim, dest.join("victim.tex")).unwrap();
        assert!(write_archive_member(&dest, &["victim.tex".to_owned()], b"evil").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");

        // Dangling symlink leaf file inside dest.
        let dangling_target = outside.join("dangling.tex");
        std::os::unix::fs::symlink(&dangling_target, dest.join("dangling.tex")).unwrap();
        assert!(write_archive_member(&dest, &["dangling.tex".to_owned()], b"evil").is_err());
        assert!(!dangling_target.exists());

        // Extracting a tar into a directory with a symlinked parent rejects instead of succeeding.
        let mut tar_builder = tar::Builder::new(Vec::new());
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(4);
        hdr.set_mode(0o644);
        tar_builder
            .append_data(&mut hdr, "sub/from_tar.tex", &b"evil"[..])
            .unwrap();
        let tar_bytes = tar_builder.into_inner().unwrap();
        let (mut files, mut total_bytes, mut skipped) = (0usize, 0usize, Vec::new());
        assert!(extract_tar_payload(
            &tar_bytes,
            &dest,
            &mut files,
            &mut total_bytes,
            &mut skipped
        )
        .is_err());
        assert!(!outside.join("from_tar.tex").exists());
    }

    #[test]
    fn read_paper_source_bytes_and_archive_writer_reject_symlinks_fifo_and_limit_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().join("root");
        let sub = root.join("sub");
        let outside = std::fs::canonicalize(dir.path()).unwrap().join("outside");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let real = root.join("main.tex");
        std::fs::write(&real, b"0123456789").unwrap();
        assert_eq!(
            read_paper_source_bytes(&root, &real, Some(10)).unwrap(),
            b"0123456789"
        );
        let over = read_paper_source_bytes(&root, &real, Some(9)).unwrap_err();
        assert_eq!(over.code, "source_limit");

        let sparse = root.join("sparse.tex");
        std::fs::File::create(&sparse)
            .unwrap()
            .set_len(1024 * 1024)
            .unwrap();
        let sparse_err = read_paper_source_bytes(&root, &sparse, Some(1024)).unwrap_err();
        assert_eq!(sparse_err.code, "source_limit");

        // None byte_limit must NOT clamp.
        let large = vec![b'x'; 300 * 1024];
        let large_path = root.join("large.tex");
        std::fs::write(&large_path, &large).unwrap();
        assert_eq!(
            read_paper_source_bytes(&root, &large_path, None)
                .unwrap()
                .len(),
            large.len()
        );

        let dir_err = read_paper_source_bytes(&root, &sub, Some(1024)).unwrap_err();
        assert_eq!(dir_err.code, "source_path");

        #[cfg(unix)]
        {
            let ext = outside.join("ext.tex");
            std::fs::write(&ext, b"secret").unwrap();
            let intra = root.join("intra.tex");
            std::os::unix::fs::symlink(&real, &intra).unwrap();
            assert_eq!(
                read_paper_source_bytes(&root, &intra, Some(1024))
                    .unwrap_err()
                    .code,
                "source_path"
            );
            let outer = root.join("outer.tex");
            std::os::unix::fs::symlink(&ext, &outer).unwrap();
            assert_eq!(
                read_paper_source_bytes(&root, &outer, Some(1024))
                    .unwrap_err()
                    .code,
                "source_path"
            );
            let linked_dir = root.join("linked_dir");
            std::os::unix::fs::symlink(&sub, &linked_dir).unwrap();
            let nested = sub.join("nested.tex");
            std::fs::write(&nested, b"hi").unwrap();
            assert_eq!(
                read_paper_source_bytes(&root, &linked_dir.join("nested.tex"), Some(1024))
                    .unwrap_err()
                    .code,
                "source_path"
            );

            let fifo = root.join("pipe.tex");
            crate::test_fs_helpers::make_fifo(&fifo);
            let r_clone = root.clone();
            let f_clone = fifo.clone();
            let code = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo,
                false,
                "read_paper_source_bytes FIFO",
                move || {
                    read_paper_source_bytes(&r_clone, &f_clone, Some(1024))
                        .unwrap_err()
                        .code
                },
            );
            assert_eq!(code, "source_path");

            // Archive writer also rejects a pre-existing FIFO without blocking.
            let dest = root.join("dest");
            std::fs::create_dir_all(&dest).unwrap();
            let fifo_leaf = dest.join("pipe_out.tex");
            crate::test_fs_helpers::make_fifo(&fifo_leaf);
            let d_clone = dest.clone();
            let rejected = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo_leaf,
                true,
                "write_archive_member FIFO",
                move || write_archive_member(&d_clone, &["pipe_out.tex".to_owned()], b"x").is_err(),
            );
            assert!(rejected);
        }
    }
}
