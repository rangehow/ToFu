//! Native Rust handlers for upload/media-capability & VLM-parse task routes
//! (mirrors `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/images/models`
//! - `GET` / `HEAD` `/api/v4/pdf/vlm-tasks`
//! - `GET` / `HEAD` `/api/v4/pdf/vlm-parse/{task_id}`
//! - `DELETE` `/api/v4/pdf/vlm-parse/{task_id}`

use crate::auth::AuthContext;
use crate::routes::{
    now_millis, now_seconds, percent_decode_segment, query_param, require_owner_id,
    sorted_json_sha256_hex, tenant_id_str, v4_bad_request, v4_conditional_read_response,
    v4_json_response, v4_not_found, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use tofu_core_utils::json_store::{open_regular_nofollow, write_private_bytes_atomic};
use tofu_storage_client::contract::PAPER_VLM_TASK_NAMESPACE;

/// Compact durable metadata for a VLM PDF parse task. Extracted PDF text is
/// spilled to an owner-scoped file on disk (`text_path`) and loaded on demand
/// during `GET` so neither RAM nor storage records retain extracted PDF text.
#[derive(Clone, Debug)]
pub(crate) struct VlmParseTask {
    pub(crate) task_id: String,
    pub(crate) owner_user_id: i64,
    pub(crate) filename: String,
    pub(crate) status: String,
    pub(crate) pages: usize,
    pub(crate) text_path: PathBuf,
    pub(crate) created_at: f64,
}

impl VlmParseTask {
    pub(crate) fn to_json_with_text(&self, text: String) -> Value {
        json!({
            "task_id": self.task_id,
            "filename": self.filename,
            "status": self.status,
            "pages": self.pages,
            "text": text,
            "created_at": self.created_at,
        })
    }

    fn to_record_value(&self) -> Value {
        json!({
            "task_id": self.task_id,
            "owner_user_id": self.owner_user_id,
            "filename": self.filename,
            "status": self.status,
            "pages": self.pages,
            "created_at": self.created_at,
        })
    }

    fn from_record_value(uploads_dir: &Path, owner_id: i64, value: &Value) -> Option<Self> {
        let task_id = value.get("task_id")?.as_str()?.to_owned();
        if value.get("owner_user_id").and_then(Value::as_i64) != Some(owner_id) {
            return None;
        }
        let text_path = vlm_task_text_path(uploads_dir, owner_id, &task_id)?;
        Some(Self {
            task_id,
            owner_user_id: owner_id,
            filename: value
                .get("filename")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            status: value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("done")
                .to_owned(),
            pages: value.get("pages").and_then(Value::as_u64).unwrap_or(0) as usize,
            text_path,
            created_at: value
                .get("created_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
        })
    }
}

fn is_valid_vlm_task_id(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id.len() <= 128
        && task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn vlm_task_key(owner_user_id: i64, task_id: &str) -> String {
    format!("{owner_user_id}:{task_id}")
}

fn vlm_task_text_path(uploads_dir: &Path, owner_user_id: i64, task_id: &str) -> Option<PathBuf> {
    if owner_user_id <= 0 || !is_valid_vlm_task_id(task_id) {
        return None;
    }
    Some(
        uploads_dir
            .join("papers")
            .join("vlm_tasks")
            .join(format!("owner_{owner_user_id}"))
            .join(format!("{task_id}.txt")),
    )
}

async fn load_vlm_task(
    routes: &NativeRoutes,
    owner_id: i64,
    task_id: &str,
) -> Option<VlmParseTask> {
    if !is_valid_vlm_task_id(task_id) {
        return None;
    }
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PAPER_VLM_TASK_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(vlm_task_key(owner_id, task_id)),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let row = routes.query("record.get", payload).await.ok()?;
    let value = row.get("value")?;
    VlmParseTask::from_record_value(&routes.uploads_dir(), owner_id, value)
}

async fn list_vlm_tasks(routes: &NativeRoutes, owner_id: i64, filename: &str) -> Vec<VlmParseTask> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PAPER_VLM_TASK_NAMESPACE.to_owned()),
    );
    payload.insert("prefix".to_owned(), Value::String(format!("{owner_id}:")));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("include_value".to_owned(), Value::Bool(true));
    payload.insert("limit".to_owned(), Value::from(1000));
    let Ok(resp) = routes.query("record.list", payload).await else {
        return Vec::new();
    };
    let uploads_dir = routes.uploads_dir();
    resp.as_array()
        .or_else(|| resp.get("items").and_then(Value::as_array))
        .or_else(|| resp.get("records").and_then(Value::as_array))
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let value = item.get("value").unwrap_or(item);
            VlmParseTask::from_record_value(&uploads_dir, owner_id, value)
        })
        .filter(|task| task.filename == filename)
        .collect()
}

/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

fn vlm_task_put_command_id(
    owner_user_id: i64,
    task_id: &str,
    now_ms: i64,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert(
        "operation".to_owned(),
        Value::String("record.put".to_owned()),
    );
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    envelope.insert("payload".to_owned(), Value::Object(payload));
    let envelope = Value::Object(envelope);
    let digest = sorted_json_sha256_hex(&envelope);
    let mut payload_out = Map::new();
    if let Value::Object(mut map) = envelope {
        if let Some(Value::Object(inner)) = map.remove("payload") {
            payload_out = inner;
        }
    }
    let candidate = format!(
        "vlm-task-put:{owner_user_id}:{task_id}:{now_ms}:{}",
        &digest[..16]
    );
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        format!("vlm-task-put:{owner_user_id}:{now_ms}:{digest}")
    };
    (payload_out, cmd_id)
}

fn vlm_task_delete_command_id(owner_id: i64, task_id: &str, now_ms: i64) -> String {
    let now_ms_str = now_ms.to_string();
    crate::routes::wire_helpers::bounded_receipt_command_id(
        "vlm-task-del",
        owner_id,
        format!("vlm-task-del:{owner_id}:{task_id}:{now_ms}"),
        &[task_id, now_ms_str.as_str()],
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn persist_and_register_vlm_task(
    routes: &NativeRoutes,
    task_id: String,
    owner_user_id: i64,
    filename: String,
    status: String,
    pages: usize,
    text: String,
    created_at: f64,
) -> std::io::Result<VlmParseTask> {
    let uploads_dir = routes.uploads_dir();
    let text_path = vlm_task_text_path(&uploads_dir, owner_user_id, &task_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Invalid VLM task owner or identifier",
        )
    })?;
    let text_path_for_write = text_path.clone();
    crate::spawn_blocking(move || {
        write_private_bytes_atomic(&text_path_for_write, text.as_bytes())
    })
    .await
    .map_err(|err| std::io::Error::other(format!("VLM task write task failed: {err}")))??;

    let task = VlmParseTask {
        task_id: task_id.clone(),
        owner_user_id,
        filename,
        status,
        pages,
        text_path: text_path.clone(),
        created_at,
    };
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(PAPER_VLM_TASK_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(vlm_task_key(owner_user_id, &task_id)),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("value".to_owned(), task.to_record_value());
    let (payload, cmd_id) = vlm_task_put_command_id(owner_user_id, &task_id, now_millis(), payload);
    if let Err(err) = routes.command("record.put", payload, Some(cmd_id)).await {
        let _ = tokio::fs::remove_file(&text_path).await;
        return Err(std::io::Error::other(format!(
            "Failed to persist durable VLM task metadata: {}",
            err.message
        )));
    }
    Ok(task)
}

async fn read_vlm_task_text(task: &VlmParseTask) -> std::io::Result<String> {
    let expected_owner_dir = format!("owner_{}", task.owner_user_id);
    let owner_dir_matches = task
        .text_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some(expected_owner_dir.as_str());
    if !owner_dir_matches || !is_valid_vlm_task_id(&task.task_id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "VLM task artifact path outside owner scope",
        ));
    }
    let text_path = task.text_path.clone();
    crate::spawn_blocking(move || {
        let mut file = open_regular_nofollow(&text_path)?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        Ok(text)
    })
    .await
    .map_err(|err| std::io::Error::other(format!("VLM task read task failed: {err}")))?
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    if *method == Method::DELETE {
        if let Some(raw_id) = path.strip_prefix("/api/v4/pdf/vlm-parse/") {
            return !raw_id.is_empty() && !raw_id.contains('/');
        }
    }
    false
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if path == "/api/v4/images/models" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner_user_id) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let tenant = tenant_id_str(principal);
        let mut models = Vec::new();
        if let Ok((catalog, _, doc)) =
            super::media_generations::compile_owner_capabilities(routes, owner_user_id, &tenant)
                .await
        {
            for cap in catalog.models.into_iter().filter(|m| {
                m.modality == tofu_contracts::generated_media_generation::MediaModality::Image
            }) {
                models.push(json!({
                    "id": cap.model_id,
                    "model": cap.model_id,
                    "creator_id": cap.creator_id,
                    "provider_id": cap.provider_id,
                    "provider_name": cap.provider_name,
                    "name": cap.display_name,
                    "modality": "image",
                    "execution_protocol": cap.execution_protocol,
                    "supports_edit": cap.supports_edit,
                    "parameters": cap.parameters,
                    "media_profile": cap.media_profile,
                    "media_pricing": cap.media_pricing,
                    "subscription_source": cap.subscription_source,
                    "pricing_estimate": cap.pricing_estimate,
                }));
            }
            // Compatibility fallback for legacy flat non-v2 test fixtures.
            if models.is_empty() && !doc.contains_key("contract_version") {
                if let Some(offerings) = doc.get("offerings").and_then(Value::as_array) {
                    for item in offerings.iter().filter_map(Value::as_object) {
                        if item.get("enabled").and_then(Value::as_bool) == Some(false) {
                            continue;
                        }
                        let is_img = item
                            .get("capabilities")
                            .and_then(Value::as_array)
                            .is_some_and(|a| a.iter().any(|c| c.as_str() == Some("image_gen")))
                            || item
                                .get("capabilities")
                                .and_then(Value::as_object)
                                .is_some_and(|m| {
                                    m.get("image_gen").and_then(Value::as_bool) == Some(true)
                                })
                            || item.get("kind").and_then(Value::as_str) == Some("image_gen");
                        if is_img {
                            let id = item
                                .get("model_id")
                                .or_else(|| item.get("wire_model"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let provider_id = item
                                .get("provider_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !id.is_empty() {
                                models.push(json!({
                                    "id": id,
                                    "model": id,
                                    "provider_id": provider_id,
                                    "name": item.get("display_name").and_then(Value::as_str).unwrap_or(id),
                                }));
                            }
                        }
                    }
                }
            }
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "models": models }),
            request_id,
        ));
    }

    if path == "/api/v4/pdf/vlm-tasks" && matches!(method, &Method::GET | &Method::HEAD) {
        let Some(owner_id) = require_owner_id(principal) else {
            return Some(v4_unauthorized(method, path, request_id));
        };
        let filename = query_param(query, "filename").unwrap_or_default();
        if filename.is_empty() {
            return Some(v4_bad_request(
                method,
                "filename parameter required",
                path,
                request_id,
            ));
        }
        let matching = list_vlm_tasks(routes, owner_id, &filename).await;
        let mut tasks = Vec::with_capacity(matching.len());
        for task in matching {
            if let Ok(text) = read_vlm_task_text(&task).await {
                tasks.push(task.to_json_with_text(text));
            }
        }
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({ "tasks": tasks }),
            request_id,
        ));
    }

    if let Some(raw_id) = path.strip_prefix("/api/v4/pdf/vlm-parse/") {
        if !raw_id.is_empty() && !raw_id.contains('/') {
            let task_id = percent_decode_segment(raw_id)?;
            if matches!(method, &Method::GET | &Method::HEAD) {
                let Some(owner_id) = require_owner_id(principal) else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                let found = load_vlm_task(routes, owner_id, &task_id).await;
                return match found {
                    Some(task) => match read_vlm_task_text(&task).await {
                        Ok(text) => Some(v4_conditional_read_response(
                            method,
                            headers,
                            &task.to_json_with_text(text),
                            request_id,
                        )),
                        Err(_) => Some(v4_not_found(method, "Task not found", path, request_id)),
                    },
                    None => Some(v4_not_found(method, "Task not found", path, request_id)),
                };
            }
            if *method == Method::DELETE {
                let Some(owner_id) = require_owner_id(principal) else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                let removed = load_vlm_task(routes, owner_id, &task_id).await;
                return if let Some(task) = removed {
                    let mut del = Map::new();
                    del.insert(
                        "namespace".to_owned(),
                        Value::String(PAPER_VLM_TASK_NAMESPACE.to_owned()),
                    );
                    del.insert(
                        "key".to_owned(),
                        Value::String(vlm_task_key(owner_id, &task_id)),
                    );
                    del.insert("user_id".to_owned(), Value::from(owner_id));
                    let cmd_id = vlm_task_delete_command_id(owner_id, &task_id, now_millis());
                    let _ = routes.command("record.delete", del, Some(cmd_id)).await;
                    let _ = tokio::fs::remove_file(&task.text_path).await;
                    Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &json!({ "deleted": true, "task_id": task_id, "at": now_seconds() }),
                        request_id,
                    ))
                } else {
                    Some(v4_not_found(method, "Task not found", path, request_id))
                };
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http::header::CONTENT_TYPE;
    use http_body_util::BodyExt;
    use serde_json::Map;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    struct InMemoryRecordStorage {
        records: std::sync::Mutex<std::collections::BTreeMap<(String, String), Value>>,
    }

    impl InMemoryRecordStorage {
        fn new() -> Self {
            Self {
                records: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            }
        }
    }

    impl ApiStoragePort for InMemoryRecordStorage {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            let guard = self.records.lock().unwrap();
            match operation {
                "record.get" => {
                    let ns = payload["namespace"].as_str().unwrap_or_default().to_owned();
                    let key = payload["key"].as_str().unwrap_or_default().to_owned();
                    Ok(guard
                        .get(&(ns, key))
                        .map(|v| json!({ "value": v, "version": 1 }))
                        .unwrap_or(Value::Null))
                }
                "record.list" => {
                    let ns = payload["namespace"].as_str().unwrap_or_default();
                    let prefix = payload["prefix"].as_str().unwrap_or_default();
                    let items: Vec<Value> = guard
                        .iter()
                        .filter(|((row_ns, row_key), _)| {
                            row_ns == ns && row_key.starts_with(prefix)
                        })
                        .map(|((_, key), v)| json!({ "key": key, "value": v, "version": 1 }))
                        .collect();
                    Ok(json!({ "items": items }))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            let mut guard = self.records.lock().unwrap();
            let ns = payload["namespace"].as_str().unwrap_or_default().to_owned();
            let key = payload["key"].as_str().unwrap_or_default().to_owned();
            match operation {
                "record.put" => {
                    guard.insert((ns, key), payload["value"].clone());
                    Ok(json!({ "version": 1 }))
                }
                "record.delete" => {
                    guard.remove(&(ns, key));
                    Ok(json!({ "deleted": true }))
                }
                _ => Ok(Value::Null),
            }
        }
    }

    fn test_auth(owner_id: i64) -> AuthContext {
        AuthContext {
            key_id: format!("k-{owner_id}"),
            name: format!("user-{owner_id}"),
            scopes: BTreeSet::from(["conversations".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_id),
            account_user_id: owner_id.to_string(),
            tenant_id: Some("default".to_owned()),
        }
    }

    fn minimal_pdf_with_text(text: &str) -> Vec<u8> {
        format!(
            "%PDF-1.4\n1 0 obj\n<< /Type /Page >>\nendobj\n2 0 obj\n<< /Length {} >>\nstream\nBT ({}) Tj ET\nendstream\nendobj\n%%EOF\n",
            text.len() + 12,
            text
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn vlm_parse_spills_pdf_text_to_disk_with_owner_isolation_and_zero_ram_retention() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(InMemoryRecordStorage::new());
        let routes = NativeRoutes::with_store(store.clone()).with_uploads_dir(dir.path());
        let owner1 = test_auth(101);
        let owner2 = test_auth(202);

        // Large distinctive extracted PDF payload (~80 KiB).
        let unique_marker = "UNIQUE_VLM_SPILL_PAYLOAD_SEGMENT_";
        let payload_text = unique_marker.repeat(2_500);
        let pdf_bytes = minimal_pdf_with_text(&payload_text);
        let (expected_pages, expected_text) =
            crate::routes::paper_pipeline::inspect_pdf_bytes(&pdf_bytes);
        assert!(
            expected_text.contains(unique_marker) && expected_text.len() >= 64 * 1024,
            "test PDF must produce a large extracted text payload, got {} bytes",
            expected_text.len()
        );

        // Build multipart POST /api/pdf/vlm-parse body.
        let boundary = "----TofuVlmSpillBoundary";
        let mut body = Vec::new();
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"spill.pdf\"\r\nContent-Type: application/pdf\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&pdf_bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let mut post_headers = HeaderMap::new();
        post_headers.insert(
            CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}")
                .parse()
                .unwrap(),
        );

        let post_resp = crate::routes::non_v4::handle(
            &routes,
            &Method::POST,
            "/api/pdf/vlm-parse",
            None,
            &post_headers,
            &body,
            Some(&owner1),
            "req-vlm-post",
        )
        .await
        .expect("POST /api/pdf/vlm-parse handled");
        assert_eq!(post_resp.status(), StatusCode::OK);
        let post_json: Value =
            serde_json::from_slice(&post_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let task_id = post_json["task_id"].as_str().unwrap().to_owned();
        assert_eq!(post_json["pages"], json!(expected_pages));

        // Verify 0 bytes of extracted PDF text are retained in the durable record metadata.
        let disk_path = {
            let stored = load_vlm_task(&routes, 101, &task_id)
                .await
                .expect("task persisted in durable storage");
            let record_json = serde_json::to_string(&stored.to_record_value()).unwrap();
            assert!(
                !record_json.contains(unique_marker),
                "durable VLM record must retain 0 bytes of extracted PDF text"
            );
            assert!(
                stored.text_path.starts_with(
                    dir.path()
                        .join("papers")
                        .join("vlm_tasks")
                        .join("owner_101")
                ),
                "text artifact must be owner-scoped under uploads/papers/vlm_tasks: {:?}",
                stored.text_path
            );
            assert!(
                stored.text_path.is_file(),
                "spilled text file must exist on disk"
            );
            stored.text_path.clone()
        };

        // Simulate a process restart (fresh NativeRoutes backed by the same durable store).
        let restarted_routes = NativeRoutes::with_store(store.clone()).with_uploads_dir(dir.path());
        let restarted_get = handle(
            &restarted_routes,
            &Method::GET,
            &format!("/api/v4/pdf/vlm-parse/{task_id}"),
            None,
            &HeaderMap::new(),
            Some(&owner1),
            "req-vlm-restarted",
        )
        .await
        .unwrap();
        assert_eq!(restarted_get.status(), StatusCode::OK);

        // Owner 1 GET /api/v4/pdf/vlm-parse/{task_id} returns byte-identical extracted text.
        let get_path = format!("/api/v4/pdf/vlm-parse/{task_id}");
        let get_resp = handle(
            &routes,
            &Method::GET,
            &get_path,
            None,
            &HeaderMap::new(),
            Some(&owner1),
            "req-vlm-get-1",
        )
        .await
        .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let get_json: Value =
            serde_json::from_slice(&get_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(
            get_json["data"]["text"].as_str(),
            Some(expected_text.as_str())
        );
        assert_eq!(get_json["data"]["pages"], json!(expected_pages));

        // Owner 1 GET /api/v4/pdf/vlm-tasks?filename=spill.pdf returns identical text.
        let list_resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/pdf/vlm-tasks",
            Some("filename=spill.pdf"),
            &HeaderMap::new(),
            Some(&owner1),
            "req-vlm-list-1",
        )
        .await
        .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_json: Value =
            serde_json::from_slice(&list_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let listed_task = list_json["data"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["task_id"].as_str() == Some(task_id.as_str()))
            .expect("task present in vlm-tasks");
        assert_eq!(listed_task["text"].as_str(), Some(expected_text.as_str()));

        // Owner 2 isolation: GET, list, and DELETE must all fail/hide and preserve Owner 1's file.
        let cross_get = handle(
            &routes,
            &Method::GET,
            &get_path,
            None,
            &HeaderMap::new(),
            Some(&owner2),
            "req-vlm-cross-get",
        )
        .await
        .unwrap();
        assert_eq!(cross_get.status(), StatusCode::NOT_FOUND);

        let cross_list = handle(
            &routes,
            &Method::GET,
            "/api/v4/pdf/vlm-tasks",
            Some("filename=spill.pdf"),
            &HeaderMap::new(),
            Some(&owner2),
            "req-vlm-cross-list",
        )
        .await
        .unwrap();
        assert_eq!(cross_list.status(), StatusCode::OK);
        let cross_list_json: Value =
            serde_json::from_slice(&cross_list.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert!(
            cross_list_json["data"]["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t["task_id"].as_str() != Some(task_id.as_str())),
            "cross-owner vlm-tasks must not leak Owner 1's task"
        );

        let cross_del = handle(
            &routes,
            &Method::DELETE,
            &get_path,
            None,
            &HeaderMap::new(),
            Some(&owner2),
            "req-vlm-cross-del",
        )
        .await
        .unwrap();
        assert_eq!(cross_del.status(), StatusCode::NOT_FOUND);
        assert!(
            disk_path.is_file(),
            "cross-owner DELETE must not delete Owner 1's disk artifact"
        );

        // Owner 1 DELETE removes both store entry and spilled file on disk.
        let del_resp = handle(
            &routes,
            &Method::DELETE,
            &get_path,
            None,
            &HeaderMap::new(),
            Some(&owner1),
            "req-vlm-del-1",
        )
        .await
        .unwrap();
        assert_eq!(del_resp.status(), StatusCode::OK);
        assert!(
            !disk_path.exists(),
            "DELETE must remove spilled text artifact"
        );
        assert!(
            load_vlm_task(&routes, 101, &task_id).await.is_none(),
            "DELETE must remove durable task metadata from store"
        );

        let after_del = handle(
            &routes,
            &Method::GET,
            &get_path,
            None,
            &HeaderMap::new(),
            Some(&owner1),
            "req-vlm-after-del",
        )
        .await
        .unwrap();
        assert_eq!(after_del.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn vlm_task_put_command_id_is_content_addressed_and_bounded() {
        let mut p1 = Map::new();
        p1.insert("namespace".into(), json!(PAPER_VLM_TASK_NAMESPACE));
        p1.insert("key".into(), json!("7:task-1"));
        p1.insert("user_id".into(), json!(7));
        p1.insert(
            "value".into(),
            json!({"task_id": "task-1", "filename": "a.pdf", "status": "running", "pages": 3}),
        );

        let mut p2 = Map::new();
        p2.insert(
            "value".into(),
            json!({"pages": 3, "status": "running", "filename": "a.pdf", "task_id": "task-1"}),
        );
        p2.insert("user_id".into(), json!(7));
        p2.insert("key".into(), json!("7:task-1"));
        p2.insert("namespace".into(), json!(PAPER_VLM_TASK_NAMESPACE));

        let ts = 1_765_967_755_118i64;
        let (ret1, id1) = vlm_task_put_command_id(7, "task-1", ts, p1.clone());
        let (_, id2) = vlm_task_put_command_id(7, "task-1", ts, p2);
        assert_eq!(ret1, p1);
        assert_eq!(id1, id2, "key insertion order must not change cmd_id");
        let suffix = id1
            .strip_prefix("vlm-task-put:7:task-1:1765967755118:")
            .expect("short cmd_id preserves prefix and appends digest");
        assert!(
            suffix.len() == 16
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );

        let mut p_changed = p1.clone();
        p_changed.insert(
            "value".into(),
            json!({"task_id": "task-1", "filename": "a.pdf", "status": "done", "pages": 3}),
        );
        let (_, id_changed) = vlm_task_put_command_id(7, "task-1", ts, p_changed);
        assert_ne!(id1, id_changed, "same-ms changed payload must differ");

        let mut p_meta = p1.clone();
        p_meta.insert("expected_version".into(), json!(1));
        let (_, id_meta) = vlm_task_put_command_id(7, "task-1", ts, p_meta);
        assert_ne!(id1, id_meta, "differing metadata must differ");

        let (_, id_other_ts) = vlm_task_put_command_id(7, "task-1", ts + 1, p1.clone());
        assert_ne!(id1, id_other_ts, "differing timestamp must differ");

        let long_task = "t".repeat(250);
        let (_, long_id1) = vlm_task_put_command_id(7, &long_task, ts, p1.clone());
        let (_, long_id2) = vlm_task_put_command_id(7, &long_task, ts, p1.clone());
        let mut p_long_diff = p1.clone();
        p_long_diff.insert("tenant_id".into(), json!(4));
        let (_, long_id_diff) = vlm_task_put_command_id(7, &long_task, ts, p_long_diff);
        assert_eq!(long_id1, long_id2);
        assert_ne!(long_id1, long_id_diff);
        assert!(long_id1.len() <= 200);
        assert!(!long_id1.as_bytes().contains(&0));

        let (_, nul_id) = vlm_task_put_command_id(7, "task\0bad", ts, p1);
        assert!(nul_id.len() <= 200);
        assert!(!nul_id.as_bytes().contains(&0));
    }

    #[test]
    fn vlm_task_delete_command_id_preserves_short_and_bounds_overflow_or_control() {
        let max_len = crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES;
        let ts = 1_765_967_755_118i64;
        assert_eq!(
            vlm_task_delete_command_id(7, "task-1", ts),
            "vlm-task-del:7:task-1:1765967755118"
        );

        let long_ascii = "t".repeat(220);
        let long_utf8 = "图".repeat(80);
        for val in [long_ascii.as_str(), long_utf8.as_str()] {
            let id7 = vlm_task_delete_command_id(7, val, ts);
            assert_eq!(id7, vlm_task_delete_command_id(7, val, ts));
            assert_ne!(id7, vlm_task_delete_command_id(8, val, ts));
            assert_ne!(id7, vlm_task_delete_command_id(7, val, ts + 1));
            assert!(id7.len() <= max_len, "{id7:?}");
            assert!(!id7.bytes().any(|b| b.is_ascii_control()), "{id7:?}");
        }

        for bad in ["task\r1", "task\n1", "task\x001"] {
            let id = vlm_task_delete_command_id(7, bad, ts);
            assert!(id.len() <= max_len, "{id:?}");
            assert!(!id.bytes().any(|b| b.is_ascii_control()), "{id:?}");
        }
    }

    #[test]
    fn vlm_task_put_command_id_hashes_ascii_control_bytes() {
        let mut payload = Map::new();
        payload.insert("namespace".into(), json!(PAPER_VLM_TASK_NAMESPACE));
        payload.insert("key".into(), json!("7:task-safe"));
        payload.insert("user_id".into(), json!(7));
        payload.insert("value".into(), json!({"task_id": "task-safe"}));
        let ts = 1_765_967_755_118i64;

        let (_, ok_id) = vlm_task_put_command_id(7, "task-safe", ts, payload.clone());
        let ok_suffix = ok_id
            .strip_prefix("vlm-task-put:7:task-safe:1765967755118:")
            .expect("valid short ASCII task_id must be preserved verbatim");
        assert_eq!(ok_suffix.len(), 16);
        assert!(ok_suffix
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

        for bad in ["task\n1", "task\r1", "task\x001", "task\x7f1"] {
            let (_, cmd_id) = vlm_task_put_command_id(7, bad, ts, payload.clone());
            assert!(cmd_id.len() <= 200, "bad={bad:?} cmd_id={cmd_id:?}");
            assert!(
                !cmd_id.bytes().any(|b| b.is_ascii_control()),
                "bad={bad:?} cmd_id={cmd_id:?}"
            );
            assert!(!cmd_id.contains(bad), "bad={bad:?} cmd_id={cmd_id:?}");
            let digest = cmd_id
                .strip_prefix("vlm-task-put:7:1765967755118:")
                .unwrap_or_else(|| panic!("bad={bad:?} must use hashed fallback, got {cmd_id:?}"));
            assert_eq!(digest.len(), 64, "bad={bad:?} cmd_id={cmd_id:?}");
            assert!(digest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        }
    }

    #[tokio::test]
    async fn vlm_task_text_rejects_symlink_and_fifo_and_allows_over_8mib() {
        let dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let outside_file = outside_dir.path().join("outside.txt");
        std::fs::write(&outside_file, "keep-secret").unwrap();

        let owner_dir = dir
            .path()
            .join("papers")
            .join("vlm_tasks")
            .join("owner_101");
        std::fs::create_dir_all(&owner_dir).unwrap();

        let make_task = |task_id: &str| VlmParseTask {
            task_id: task_id.to_owned(),
            owner_user_id: 101,
            filename: "doc.pdf".to_owned(),
            status: "done".to_owned(),
            pages: 1,
            text_path: owner_dir.join(format!("{task_id}.txt")),
            created_at: 0.0,
        };

        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;

            let store = Arc::new(InMemoryRecordStorage::new());
            let routes = NativeRoutes::with_store(store).with_uploads_dir(dir.path());
            let write_link = owner_dir.join("task-sym-write.txt");
            std::os::unix::fs::symlink(&outside_file, &write_link).unwrap();
            let err = persist_and_register_vlm_task(
                &routes,
                "task-sym-write".to_owned(),
                101,
                "doc.pdf".to_owned(),
                "done".to_owned(),
                1,
                "overwrite".to_owned(),
                0.0,
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            assert!(std::fs::symlink_metadata(&write_link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                std::fs::read_to_string(&outside_file).unwrap(),
                "keep-secret"
            );
            let stray_tmp: Vec<_> = std::fs::read_dir(&owner_dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
                .collect();
            assert!(stray_tmp.is_empty(), "stray tmp files left: {stray_tmp:?}");

            let read_link = owner_dir.join("task-sym-read.txt");
            std::os::unix::fs::symlink(&outside_file, &read_link).unwrap();
            assert!(
                read_vlm_task_text(&make_task("task-sym-read"))
                    .await
                    .is_err(),
                "read_vlm_task_text must reject symlink"
            );

            let fifo_path = owner_dir.join("task-fifo.txt");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .unwrap();
            assert!(status.success(), "mkfifo failed");
            let fifo_task = make_task("task-fifo");
            match tokio::time::timeout(
                std::time::Duration::from_secs(1),
                read_vlm_task_text(&fifo_task),
            )
            .await
            {
                Ok(res) => assert!(res.is_err(), "read_vlm_task_text must reject FIFO"),
                Err(_) => {
                    let _ = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(OFlags::NONBLOCK.bits() as i32)
                        .open(&fifo_path);
                    panic!("read_vlm_task_text blocked on FIFO");
                }
            }
        }

        // Regular OCR spill larger than MAX_FRAME_BODY_BYTES (8 MiB) must remain readable.
        let large_len = tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1;
        let large_path = owner_dir.join("task-large.txt");
        let large_text = "x".repeat(large_len);
        std::fs::write(&large_path, &large_text).unwrap();
        let read_back = read_vlm_task_text(&make_task("task-large")).await.unwrap();
        assert_eq!(read_back.len(), large_len);
    }
}
