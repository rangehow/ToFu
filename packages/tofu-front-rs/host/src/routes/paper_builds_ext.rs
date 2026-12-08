//! Native Rust handlers for remaining Paper Builds & Proposals endpoints
//! (mirrors `routes/api_v1/paper_builds.py` + `contracts/paper_build_v1.schema.json`):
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
use std::sync::{Arc, Mutex};

use crate::auth::AuthContext;
use crate::routes::execution::{PaperBuildControl, PaperBuildExecutionRequest};
use crate::routes::{
    is_strict_int, now_millis, parse_json_body, percent_decode_segment, require_owner_id,
    v4_bad_request, v4_forbidden, v4_json_response, v4_native_route_unavailable, v4_not_found,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, ApiStoragePort, NativeRoutes,
    RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_storage_client::contract::PAPER_BUILD_TASK_NAMESPACE;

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
    json!({"namespace": PAPER_BUILD_TASK_NAMESPACE, "key": task_key(owner, task_id)})
        .as_object()
        .cloned()
        .unwrap()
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
        let _ = tokio::task::spawn_blocking(move || {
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

#[allow(clippy::result_large_err)]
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
        PaperBuildExtRoute::DocumentSourceEdit => {
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["base_sha256", "content", "document_id", "edits", "path"]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let Some(doc_id) = non_empty_str(&parsed, "document_id") else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "document_id is required",
                    path,
                    request_id,
                ));
            };
            let Some(file_path) = non_empty_str(&parsed, "path") else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "path is required",
                    path,
                    request_id,
                ));
            };
            if !is_hex_64(doc_id) {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_identity",
                    "Invalid paper document_id",
                    path,
                    request_id,
                ));
            }
            if file_path.starts_with('/') || file_path.split('/').any(|s| s == "..") {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "source_path",
                    "Invalid paper source path",
                    path,
                    request_id,
                ));
            }
            let has_content = parsed.contains_key("content") && !parsed["content"].is_null();
            let has_edits = parsed.contains_key("edits") && !parsed["edits"].is_null();
            if has_content == has_edits {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::BAD_REQUEST,
                    "build_contract",
                    "Exactly one of content or edits is required",
                    path,
                    request_id,
                ));
            }
            let mut q = Map::new();
            q.insert("user_id".to_owned(), Value::from(owner));
            q.insert("document_id".to_owned(), Value::String(doc_id.to_owned()));
            match routes.query("paper.document.get", q).await {
                Ok(Value::Null) => Some(v4_problem_with_code(
                    method,
                    StatusCode::NOT_FOUND,
                    "document_not_found",
                    "Paper document not found",
                    path,
                    request_id,
                )),
                Err(err) if err.code == "database_not_found" => Some(v4_problem_with_code(
                    method,
                    StatusCode::NOT_FOUND,
                    "document_not_found",
                    "Paper document not found",
                    path,
                    request_id,
                )),
                Ok(_) => Some(v4_native_route_unavailable(
                    method,
                    "Paper document source editing is not implemented in the native host.",
                    path,
                    request_id,
                )),
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        PaperBuildExtRoute::OverleafSelect => {
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["conv_id", "main_file", "mcp_server", "project_id", "source"]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            for req in ["conv_id", "project_id", "mcp_server"] {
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
            Some(v4_native_route_unavailable(
                method,
                "Overleaf project selection is not implemented in the native host.",
                path,
                request_id,
            ))
        }
        PaperBuildExtRoute::ArxivImport => {
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["arxiv", "conv_id", "project_root"]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            for req in ["conv_id", "arxiv"] {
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
            Some(v4_native_route_unavailable(
                method,
                "arXiv paper import is not implemented in the native host.",
                path,
                request_id,
            ))
        }
        PaperBuildExtRoute::BuildStatus(task_id) => {
            let record = match routes
                .query("record.get", record_payload(owner, &task_id))
                .await
            {
                Ok(value) => value,
                Err(error) => {
                    return Some(v4_problem_with_code(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "paper_runtime_unavailable",
                        &format!("The paper task store is unavailable: {error:?}"),
                        path,
                        request_id,
                    ));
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
            let recovered = tokio::task::spawn_blocking(move || {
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
                let conversation = match routes
                    .query(
                        "conversation.get",
                        json!({
                            "conv_id": conv_id,
                            "user_id": owner,
                            "derive_messages": false,
                            "message_window": 0,
                        })
                        .as_object()
                        .cloned()
                        .unwrap(),
                    )
                    .await
                {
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
                        return Some(v4_problem_with_code(
                            method,
                            StatusCode::SERVICE_UNAVAILABLE,
                            "paper_runtime_unavailable",
                            &format!("The paper project settings are unavailable: {error:?}"),
                            path,
                            request_id,
                        ));
                    }
                };
                let settings = &conversation["metadata"]["settings"];
                let mut roots: Vec<std::path::PathBuf> = Vec::new();
                if let Some(root) = settings.get("projectPath").and_then(Value::as_str) {
                    if !root.starts_with("remote:") {
                        if let Ok(path) = std::fs::canonicalize(root) {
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
                        if let Ok(path) = std::fs::canonicalize(root) {
                            roots.push(path);
                        }
                    }
                }
                let requested_root = non_empty_str(&parsed, "project_root")
                    .or_else(|| non_empty_str(&parsed, "project_path"));
                let project_root = match requested_root {
                    Some(raw) => match std::fs::canonicalize(raw) {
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
            let result = tokio::task::spawn_blocking(move || {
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
