//! Parse and store an authenticated item for the composer or knowledge library.

use std::path::Path;

use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_knowledge_studio::knowledge::assets::{detect_image_mime_bytes, IMAGE_EXTENSIONS};
use tofu_knowledge_studio::knowledge::indexed_document::{self, ParseError};
use tofu_knowledge_studio::knowledge::store_domain::op_merged_document_scope;

use super::knowledge_source::{write_candidate, SourceCandidate};
use super::media::{attachment_ref, is_safe_basename};
use super::multipart::parse_multipart;
use super::{
    now_seconds, random_hex, sha256_hex, v4_bad_request, v4_internal_error, v4_json_response,
    v4_problem_with_code, v4_storage_problem, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;

pub(super) enum UploadError {
    Invalid,
    Unsupported,
    Source(std::io::Error),
    Storage(RouteStorageError),
    Worker,
}

impl From<std::io::Error> for UploadError {
    fn from(error: std::io::Error) -> Self {
        Self::Source(error)
    }
}

#[derive(Clone, Copy)]
pub(super) enum UploadTarget {
    Draft,
    Library,
}

impl UploadTarget {
    fn scope(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Library => "library",
        }
    }
}

struct PreparedDocument {
    document: Value,
    source: SourceCandidate,
}

fn draft_image_mime(target: UploadTarget, bytes: &[u8]) -> Option<&'static str> {
    match (target, detect_image_mime_bytes(bytes)) {
        (UploadTarget::Draft, mime @ ("image/png" | "image/jpeg" | "image/webp" | "image/gif")) => {
            Some(mime)
        }
        _ => None,
    }
}

fn prepare_document(
    data_dir: &Path,
    owner: i64,
    name: &str,
    bytes: &[u8],
    digest: &str,
    id: &str,
    target: UploadTarget,
) -> Result<PreparedDocument, UploadError> {
    let image_mime = draft_image_mime(target, bytes);
    let stored_name = format!("{id}.source");
    let mut document = Map::from_iter([
        ("id".into(), json!(id)),
        ("sha256".into(), json!(digest)),
        ("name".into(), json!(name)),
        ("stored_name".into(), json!(stored_name)),
        ("size_bytes".into(), json!(bytes.len())),
        ("scope".into(), json!(target.scope())),
        ("assets".into(), json!([])),
    ]);
    let media_metadata = if let Some(mime) = image_mime {
        document.extend([
            ("kind".into(), json!("image")),
            ("method".into(), json!("image-original")),
            ("warnings_json".into(), json!("[]")),
            ("text_chars".into(), json!(0)),
            ("chunk_count".into(), json!(0)),
            ("pages".into(), json!(0)),
            ("chunks".into(), json!([])),
        ]);
        json!({"media_kind":"image","status":"ready","mime_type":mime})
    } else {
        let parsed = indexed_document::parse(name, bytes).map_err(|error| match error {
            ParseError::Unsupported => UploadError::Unsupported,
            ParseError::Invalid => UploadError::Invalid,
        })?;
        document.extend([
            ("kind".into(), json!(parsed.kind)),
            ("method".into(), json!(parsed.method)),
            ("warnings_json".into(), json!(parsed.warnings.to_string())),
            ("text_chars".into(), json!(parsed.text_chars)),
            ("chunk_count".into(), json!(parsed.chunks.len())),
            ("pages".into(), json!(parsed.pages)),
            ("chunks".into(), json!(parsed.chunks)),
        ]);
        json!({"media_kind":"document","status":"ready","mime_type":parsed.mime_type})
    };
    document.insert(
        "media_metadata_json".into(),
        json!(media_metadata.to_string()),
    );
    let source = write_candidate(data_dir, owner, stored_name, bytes)?;
    let now = now_seconds();
    document.insert("created_at".into(), json!(now));
    document.insert("updated_at".into(), json!(now));
    Ok(PreparedDocument {
        source,
        document: Value::Object(document),
    })
}

pub(super) fn valid_document_name(name: &str) -> bool {
    is_safe_basename(name) && name.chars().count() <= 240 && !name.chars().any(char::is_control)
}

/// Store one item, reusing an existing source and index with the same digest.
pub(super) async fn store_document(
    routes: &NativeRoutes,
    owner: i64,
    name: String,
    bytes: Vec<u8>,
    target: UploadTarget,
) -> Result<(Map<String, Value>, bool), UploadError> {
    if !valid_document_name(&name) || bytes.is_empty() {
        return Err(UploadError::Invalid);
    }
    if matches!(target, UploadTarget::Draft) && draft_image_mime(target, &bytes).is_none() {
        let lower_name = name.to_ascii_lowercase();
        if IMAGE_EXTENSIONS
            .iter()
            .any(|extension| lower_name.ends_with(extension))
        {
            return Err(UploadError::Unsupported);
        }
    }
    let digest = sha256_hex(&bytes);
    let lookup = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("sha256".into(), json!(digest)),
    ]);
    let existing = routes
        .query("knowledge.document.find_digest", lookup)
        .await
        .map_err(UploadError::Storage)?;
    if let Value::Object(existing) = existing {
        return reuse_document(routes, owner, &digest, target, existing)
            .await
            .map(|document| (document, true));
    }
    if !existing.is_null() {
        return Err(UploadError::Worker);
    }
    let id = random_hex(16).map_err(|_| UploadError::Worker)?;
    let data_dir = routes.data_dir().to_path_buf();
    let prepare_id = id.clone();
    let expected_digest = digest.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_document(
            &data_dir,
            owner,
            &name,
            &bytes,
            &expected_digest,
            &prepare_id,
            target,
        )
    })
    .await
    .map_err(|_| UploadError::Worker)??;
    // A wire retry retains the exact candidate, including its original path.
    let receipt = format!("{}-document:{id}", target.scope());
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("document_id".into(), json!(id)),
        ("document".into(), prepared.document),
    ]);
    let response = match routes
        .command("knowledge.document.create", payload, Some(receipt))
        .await
    {
        Ok(response) => response,
        Err(error) => {
            // Only a definitive rejection proves that storage did not retain this candidate.
            if matches!(
                error.code.as_str(),
                "database_invalid_payload"
                    | "database_forbidden"
                    | "database_resource_exhausted"
                    | "database_unsupported"
            ) {
                prepared.source.remove().await;
            }
            return Err(UploadError::Storage(error));
        }
    };
    let document = response
        .get("document")
        .and_then(Value::as_object)
        .cloned()
        .ok_or(UploadError::Worker)?;
    let stored = document
        .get("id")
        .and_then(Value::as_str)
        .ok_or(UploadError::Worker)?;
    if stored == id {
        return Ok((document, false));
    }
    prepared.source.remove().await;
    reuse_document(routes, owner, &digest, target, document)
        .await
        .map(|document| (document, true))
}

async fn reuse_document(
    routes: &NativeRoutes,
    owner: i64,
    digest: &str,
    target: UploadTarget,
    existing: Map<String, Value>,
) -> Result<Map<String, Value>, UploadError> {
    if matches!(target, UploadTarget::Draft) {
        return Ok(existing);
    }
    let id = existing
        .get("id")
        .and_then(Value::as_str)
        .ok_or(UploadError::Worker)?;
    let scope = existing
        .get("scope")
        .and_then(Value::as_str)
        .ok_or(UploadError::Worker)?;
    let merged = op_merged_document_scope(&json!({
        "existing_scope":scope, "requested_scope":target.scope(),
    }))
    .map_err(|_| UploadError::Worker)?;
    if merged == scope {
        return Ok(existing);
    }
    let payload = Map::from_iter([
        ("user_id".into(), json!(owner)),
        ("document_id".into(), json!(id)),
        ("expected_scope".into(), json!(scope)),
        ("expected_sha256".into(), json!(digest)),
        ("updates".into(), json!({"scope":merged})),
    ]);
    let command = format!(
        "knowledge-library:{}",
        random_hex(16).map_err(|_| UploadError::Worker)?
    );
    routes
        .command("knowledge.document.patch", payload, Some(command))
        .await
        .map_err(UploadError::Storage)?
        .as_object()
        .cloned()
        .ok_or(UploadError::Worker)
}

pub(super) async fn upload(
    routes: &NativeRoutes,
    owner: i64,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Response<BoxBody> {
    let invalid_upload = || {
        v4_bad_request(
            method,
            "Exactly one non-empty attachment file is required",
            path,
            request_id,
        )
    };
    let Ok(parts) = parse_multipart(headers, body) else {
        return invalid_upload();
    };
    let mut files = parts.into_iter().filter(|part| part.name == "file");
    let Some(part) = files.next() else {
        return invalid_upload();
    };
    let Some(name) = part.filename.filter(|name| valid_document_name(name)) else {
        return invalid_upload();
    };
    if files.next().is_some() || part.data.is_empty() {
        return invalid_upload();
    }

    match store_document(routes, owner, name, part.data, UploadTarget::Draft).await {
        Ok((document, duplicate)) => {
            let warnings: Value = document
                .get("warnings_json")
                .and_then(Value::as_str)
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_else(|| json!([]));
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "attachment":attachment_ref(&document), "duplicate":duplicate,
                    "method":document.get("method"), "warnings":warnings,
                }),
                request_id,
            )
        }
        Err(UploadError::Unsupported) => v4_problem_with_code(
            method,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "attachment_format_unsupported",
            "This format has no native attachment handler",
            path,
            request_id,
        ),
        Err(UploadError::Invalid) => v4_bad_request(
            method,
            "No searchable text could be extracted",
            path,
            request_id,
        ),
        Err(UploadError::Source(error)) => v4_internal_error(
            method,
            &format!("Could not store the document attachment: {error}"),
            path,
            request_id,
        ),
        Err(UploadError::Worker) => {
            v4_internal_error(method, "Document upload worker stopped", path, request_id)
        }
        Err(UploadError::Storage(error)) => {
            v4_storage_problem(method, &error, path, request_id, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::non_v4::build_stored_zip;

    #[test]
    fn prepares_a_word_document_source_and_indexes_visible_text() {
        let body =
            br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Cost &amp; </w:t></w:r><w:r><w:t>benefit</w:t></w:r></w:p>
    <w:tbl><w:tr><w:tc><w:p><w:r><w:t>Projected revenue</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
    <w:p><w:r><w:instrText>HIDDEN INSTRUCTION</w:instrText></w:r></w:p>
  </w:body>
</w:document>"#;
        let source = build_stored_zip(&[("word/document.xml".to_owned(), body.to_vec())]);
        let directory = tempfile::tempdir().unwrap();
        let prepared = prepare_document(
            directory.path(),
            1,
            "budget.docx",
            &source,
            "checksum",
            "draft",
            UploadTarget::Draft,
        )
        .unwrap_or_else(|_| panic!("Word text must be prepared as a native attachment"));
        assert_eq!(
            std::fs::read(
                directory
                    .path()
                    .join("knowledge-files/1/sources/draft.source")
            )
            .unwrap(),
            source
        );
        assert_eq!(prepared.document["kind"], "docx");
        assert_eq!(prepared.document["method"], "docx-local");
        let content = prepared.document["chunks"][0]["content"].as_str().unwrap();
        assert!(content.contains("Cost & benefit"), "{content}");
        assert!(content.contains("Projected revenue"), "{content}");
        assert!(!content.contains("HIDDEN INSTRUCTION"), "{content}");
    }
}
