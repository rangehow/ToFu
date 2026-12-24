//! Index each multipart item in the selected owner's knowledge library.
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use tofu_knowledge_studio::knowledge::store_domain::op_sanitize_display_name;

use super::knowledge::{fetch_default_status_payload, row_to_document};
use super::media::attachment_ref;
use super::media_document_upload::{store_document, UploadError, UploadTarget};
use super::multipart::parse_multipart;
use super::{v4_bad_request, v4_json_response, v4_storage_problem, NativeRoutes};
use crate::BoxBody;

pub(super) async fn upload(
    routes: &NativeRoutes,
    owner: i64,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let invalid = || v4_bad_request(method, "No files provided", path, request_id);
    let Ok(parts) = parse_multipart(headers, body) else {
        return invalid();
    };
    let uploads = parts
        .into_iter()
        .filter(|part| {
            matches!(part.name.as_str(), "files" | "file")
                && part
                    .filename
                    .as_deref()
                    .is_some_and(|name| !name.trim().is_empty())
        })
        .collect::<Vec<_>>();
    if uploads.is_empty() {
        return invalid();
    }
    let mut indexed = Vec::new();
    let mut errors = Vec::new();
    for part in uploads {
        let name = op_sanitize_display_name(&json!({"filename":part.filename}))
            .ok()
            .and_then(|value| value["display_name"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "document".into());
        match store_document(
            routes,
            owner,
            name.clone(),
            part.data,
            UploadTarget::Library,
        )
        .await
        {
            Ok((document, duplicate)) => {
                let mut projected = row_to_document(&document);
                projected["duplicate"] = Value::Bool(duplicate);
                projected["sourceUrl"] = attachment_ref(&document)["sourceUrl"].clone();
                indexed.push(projected);
            }
            Err(error) => {
                let detail = match error {
                    UploadError::Unsupported => "This document format has no native parser",
                    UploadError::Invalid => "No searchable text could be extracted",
                    UploadError::Storage(error) if error.code == "database_conflict" => {
                        "The document changed during upload"
                    }
                    _ => "Unexpected indexing failure",
                };
                errors.push(json!({"name":name,"error":detail}));
            }
        }
    }
    let mut result = match fetch_default_status_payload(routes, owner).await {
        Ok(status) => status,
        Err(error) if indexed.is_empty() => {
            return v4_storage_problem(method, &error, path, request_id, false)
        }
        Err(_) => json!({}),
    };
    result["indexed"] = Value::Array(indexed);
    result["errors"] = Value::Array(errors);
    v4_json_response(method, StatusCode::OK, &result, request_id)
}
