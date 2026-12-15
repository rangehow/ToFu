//! Native Rust handlers for upload/media-capability & VLM-parse task routes
//! (mirrors `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/images/models`
//! - `GET` / `HEAD` `/api/v4/pdf/vlm-tasks`
//! - `GET` / `HEAD` `/api/v4/pdf/vlm-parse/{task_id}`
//! - `DELETE` `/api/v4/pdf/vlm-parse/{task_id}`

use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, percent_decode_segment, query_param, require_owner_id, tenant_id_str,
    v4_bad_request, v4_conditional_read_response, v4_json_response, v4_not_found, v4_unauthorized,
    NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Compact in-memory metadata for a VLM PDF parse task. Extracted PDF text is
/// spilled to an owner-scoped file on disk (`text_path`) and loaded on demand
/// during `GET` so process RAM never retains extracted PDF payloads.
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
}

fn is_valid_vlm_task_id(task_id: &str) -> bool {
    !task_id.is_empty()
        && task_id.len() <= 128
        && task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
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

fn vlm_tasks_store() -> &'static Mutex<HashMap<String, VlmParseTask>> {
    static TASKS: OnceLock<Mutex<HashMap<String, VlmParseTask>>> = OnceLock::new();
    TASKS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn persist_and_register_vlm_task(
    uploads_dir: PathBuf,
    task_id: String,
    owner_user_id: i64,
    filename: String,
    status: String,
    pages: usize,
    text: String,
    created_at: f64,
) -> std::io::Result<VlmParseTask> {
    let text_path = vlm_task_text_path(&uploads_dir, owner_user_id, &task_id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Invalid VLM task owner or identifier",
        )
    })?;
    let write_path = text_path.clone();
    let tmp_name = format!(".{task_id}.tmp");
    crate::spawn_blocking(move || -> std::io::Result<()> {
        let parent = write_path.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid VLM task path")
        })?;
        std::fs::create_dir_all(parent)?;
        let tmp_path = parent.join(tmp_name);
        if let Err(err) = std::fs::write(&tmp_path, text.as_bytes()) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = std::fs::rename(&tmp_path, &write_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    })
    .await
    .map_err(|err| std::io::Error::other(format!("vlm persist task panicked: {err}")))??;

    let task = VlmParseTask {
        task_id: task_id.clone(),
        owner_user_id,
        filename,
        status,
        pages,
        text_path,
        created_at,
    };
    let mut guard = vlm_tasks_store().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(task_id, task.clone());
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
    let path = task.text_path.clone();
    crate::spawn_blocking(move || std::fs::read_to_string(&path))
        .await
        .map_err(|err| std::io::Error::other(format!("vlm read task panicked: {err}")))?
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    if *method == Method::DELETE {
        if let Some(raw_id) = path.strip_prefix("/api/v4/pdf/vlm-parse/") {
            return !raw_id.is_empty() && !raw_id.contains('/');
        }
    }
    false
}

pub(crate) async fn handle(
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
        let matching: Vec<VlmParseTask> = {
            let guard = vlm_tasks_store().lock().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .filter(|t| t.owner_user_id == owner_id && t.filename == filename)
                .cloned()
                .collect()
        };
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
                let found = {
                    let guard = vlm_tasks_store().lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .get(&task_id)
                        .filter(|t| t.owner_user_id == owner_id)
                        .cloned()
                };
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
                let removed = {
                    let mut guard = vlm_tasks_store().lock().unwrap_or_else(|e| e.into_inner());
                    if guard
                        .get(&task_id)
                        .is_some_and(|t| t.owner_user_id == owner_id)
                    {
                        guard.remove(&task_id)
                    } else {
                        None
                    }
                };
                return if let Some(task) = removed {
                    let remove_path = task.text_path;
                    let _ = crate::spawn_blocking(move || {
                        let _ = std::fs::remove_file(&remove_path);
                    })
                    .await;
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

    struct DummyStorage;
    impl ApiStoragePort for DummyStorage {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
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
        let routes = NativeRoutes::with_store(Arc::new(DummyStorage)).with_uploads_dir(dir.path());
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

        // Verify 0 bytes of extracted PDF text are retained inside `vlm_tasks_store()` in RAM.
        let disk_path = {
            let guard = vlm_tasks_store().lock().unwrap_or_else(|e| e.into_inner());
            let stored = guard.get(&task_id).expect("task registered");
            let debug_repr = format!("{stored:?}");
            assert!(
                !debug_repr.contains(unique_marker),
                "vlm_tasks_store() must retain 0 bytes of extracted PDF text in RAM"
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
            !vlm_tasks_store()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&task_id),
            "DELETE must remove task entry from store"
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
}
