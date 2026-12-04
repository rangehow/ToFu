//! Rebuild an owned document's text index from its verified original source.
use std::io::Read;

use http::header::HeaderMap;
use http::{Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_knowledge_studio::knowledge::indexed_document;

use super::knowledge::{fetch_default_status_payload, row_to_document};
use super::knowledge_source::open_document_source;
use super::{
    http_idempotency_command_id, sha256_hex, v4_bad_request, v4_internal_error, v4_json_response,
    v4_not_found, v4_problem_with_code, v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;

enum SourceError {
    Unreadable,
    Changed,
    Unsupported,
    Invalid,
}

pub(super) async fn reindex(
    routes: &NativeRoutes,
    owner: i64,
    id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    request_id: &str,
) -> Response<BoxBody> {
    let query = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("document_id".into(), json!(id)),
    ]);
    let document = match routes.query("knowledge.document.metadata", query).await {
        Ok(Value::Object(row)) if row.get("id").and_then(Value::as_str) == Some(id) => row,
        Ok(_) => return v4_not_found(method, "Knowledge document not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(expected_updated_at) = document.get("updated_at").and_then(Value::as_f64) else {
        return v4_internal_error(
            method,
            "Knowledge document has no stored revision",
            path,
            request_id,
        );
    };
    let data_dir = routes.data_dir().to_path_buf();
    let prepared = tokio::task::spawn_blocking(move || {
        let filename = document
            .get("name")
            .and_then(Value::as_str)
            .ok_or(SourceError::Unreadable)?;
        let stored_name = document
            .get("stored_name")
            .and_then(Value::as_str)
            .ok_or(SourceError::Unreadable)?;
        let size = document
            .get("size_bytes")
            .and_then(Value::as_u64)
            .ok_or(SourceError::Unreadable)?;
        let digest = document
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or(SourceError::Unreadable)?;
        if document.get("asset_count").and_then(Value::as_u64) != Some(0) {
            return Err(SourceError::Unsupported);
        }
        let file = open_document_source(&data_dir, owner, stored_name)
            .map_err(|_| SourceError::Unreadable)?;
        if file.metadata().map_err(|_| SourceError::Unreadable)?.len() != size {
            return Err(SourceError::Changed);
        }
        let mut bytes = Vec::new();
        file.take(size.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| SourceError::Unreadable)?;
        if bytes.len() as u64 != size || sha256_hex(&bytes) != digest {
            return Err(SourceError::Changed);
        }
        let parsed = indexed_document::parse(filename, &bytes).map_err(|error| match error {
            indexed_document::ParseError::Unsupported => SourceError::Unsupported,
            indexed_document::ParseError::Invalid => SourceError::Invalid,
        })?;
        let mut document = document;
        let chunk_count = parsed.chunks.len();
        document.extend(Map::from_iter([
            ("kind".into(), json!(parsed.kind)),
            ("method".into(), json!(parsed.method)),
            ("warnings_json".into(), json!(parsed.warnings.to_string())),
            ("text_chars".into(), json!(parsed.text_chars)),
            ("chunk_count".into(), json!(chunk_count)),
            ("pages".into(), json!(parsed.pages)),
            ("chunks".into(), Value::Array(parsed.chunks)),
            ("assets".into(), json!([])),
        ]));
        Ok(document)
    })
    .await;
    let document = match prepared {
        Ok(Ok(document)) => document,
        Ok(Err(SourceError::Unreadable)) => {
            return v4_bad_request(
                method,
                "The original document could not be opened",
                path,
                request_id,
            );
        }
        Ok(Err(SourceError::Changed)) => {
            return v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "knowledge_source_changed",
                "The original differs from the indexed source",
                path,
                request_id,
            )
        }
        Ok(Err(SourceError::Unsupported)) => {
            return v4_bad_request(
                method,
                "The current parser cannot reindex this document format or its assets",
                path,
                request_id,
            )
        }
        Ok(Err(SourceError::Invalid)) => {
            return v4_bad_request(
                method,
                "The current parser could not index the document",
                path,
                request_id,
            );
        }
        Err(_) => {
            return v4_internal_error(method, "Knowledge indexing worker failed", path, request_id);
        }
    };
    let command_id = http_idempotency_command_id(
        "knowledge.document.reindex",
        owner,
        &format!("{id}:{}", expected_updated_at.to_bits()),
        headers,
        request_id,
    );
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("expected_updated_at".into(), json!(expected_updated_at)),
        ("document_id".into(), json!(id)),
        ("document".into(), Value::Object(document)),
    ]);
    let row = match routes
        .command("knowledge.document.replace", payload, Some(command_id))
        .await
    {
        Ok(Value::Object(row)) => row,
        Ok(_) => return v4_not_found(method, "Knowledge document not found", path, request_id),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let mut status = match fetch_default_status_payload(routes, owner).await {
        Ok(Value::Object(status)) => status,
        Ok(_) => Map::new(),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    status.insert("reindexed".into(), row_to_document(&row));
    v4_json_response(method, StatusCode::OK, &Value::Object(status), request_id)
}
