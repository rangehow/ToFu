//! Store one authenticated composer document through the knowledge repository.

use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use tofu_knowledge_studio::knowledge::{chunking::chunk_document, ingest, tokenize::index_text};

use super::media::{attachment_ref, is_safe_basename, knowledge_source_root};
use super::multipart::parse_multipart;
use super::non_v4::MAX_OFFICE_XML_MEMBER_BYTES;
use super::{
    now_seconds, random_hex, sha256_hex, v4_bad_request, v4_internal_error, v4_json_response,
    v4_problem_with_code, v4_storage_problem, NativeRoutes,
};
use crate::BoxBody;

enum UploadError {
    Invalid,
    Unsupported,
    Storage(std::io::Error),
}

impl From<std::io::Error> for UploadError {
    fn from(error: std::io::Error) -> Self {
        Self::Storage(error)
    }
}

struct PreparedDocument {
    document: Value,
    source: PathBuf,
}

fn prepare_document(
    root: &Path,
    name: &str,
    bytes: &[u8],
    digest: &str,
    id: &str,
) -> Result<PreparedDocument, UploadError> {
    fs::create_dir_all(root)?;
    let mut original = tempfile::NamedTempFile::new_in(root)?;
    original.write_all(bytes)?;
    let staged = json!({"path":original.path(),"filename":name});
    let kind = ingest::op_detect_kind(&staged).map_err(|_| UploadError::Unsupported)?;
    let kind = kind.as_str().ok_or(UploadError::Invalid)?;
    let payload = json!({"path":original.path(),"kind":kind});
    let parsed = match kind {
        ".csv" | ".tsv" => ingest::op_delimited_text(&payload).map_err(|_| UploadError::Invalid)?,
        ".rtf" => ingest::op_extract_rtf(&payload).map_err(|_| UploadError::Invalid)?,
        ".docx" => {
            let text =
                ingest::extract_word_document_text(Cursor::new(bytes), MAX_OFFICE_XML_MEMBER_BYTES)
                    .map_err(|_| UploadError::Invalid)?;
            json!({"text":text,"method":"docx-local","warnings":[]})
        }
        kind if ingest::PLAIN_EXTENSIONS.contains(&kind) => {
            let (text, warnings) = ingest::decode_plaintext_bytes(bytes, usize::MAX);
            json!({"text":text,"method":"text-local","warnings":warnings})
        }
        _ => return Err(UploadError::Unsupported),
    };
    let text = parsed["text"].as_str().ok_or(UploadError::Invalid)?;
    let mut chunks = chunk_document(text);
    if chunks.is_empty() {
        return Err(UploadError::Invalid);
    }
    for chunk in &mut chunks {
        let section = chunk["section"].as_str().ok_or(UploadError::Invalid)?;
        let content = chunk["content"].as_str().ok_or(UploadError::Invalid)?;
        chunk["search_text"] = Value::String(index_text(name, section, content, None));
    }
    let stored_name = format!("{id}.source");
    let source = root.join(&stored_name);
    original.as_file().sync_all()?;
    original
        .persist_noclobber(&source)
        .map_err(|error| error.error)?;
    File::open(root)?.sync_all()?;

    let now = now_seconds();
    let mime_type = match kind {
        ".docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ".rtf" => "application/rtf",
        _ => "text/plain",
    };
    let metadata = json!({"media_kind":"document","status":"ready","mime_type":mime_type});
    Ok(PreparedDocument {
        source,
        document: json!({
            "id":id,"sha256":digest,"name":name,"stored_name":stored_name,
            "kind":kind.trim_start_matches('.'),"size_bytes":bytes.len(),"method":parsed["method"],
            "warnings_json":parsed["warnings"].to_string(),"text_chars":text.chars().count(),
            "chunk_count":chunks.len(),"pages":parsed["pages"].as_i64().unwrap_or(0),
            "scope":"draft","created_at":now,"updated_at":now,
            "media_metadata_json":metadata.to_string(),"chunks":chunks,"assets":[],
        }),
    })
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
            "Exactly one non-empty document file is required",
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
    let Some(name) = part.filename.filter(|name| {
        is_safe_basename(name) && name.chars().count() <= 240 && !name.chars().any(char::is_control)
    }) else {
        return invalid_upload();
    };
    if files.next().is_some() || part.data.is_empty() {
        return invalid_upload();
    }

    let digest = sha256_hex(&part.data);
    let lookup = json!({"user_id":owner,"sha256":digest});
    let root = knowledge_source_root(routes, owner);
    let result = |doc: &Value, duplicate| {
        let Some(doc) = doc.as_object() else {
            return v4_internal_error(
                method,
                "Attachment storage returned no document",
                path,
                request_id,
            );
        };
        let warnings: Value = doc
            .get("warnings_json")
            .and_then(Value::as_str)
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_else(|| json!([]));
        v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "attachment":attachment_ref(doc),"duplicate":duplicate,
                "method":doc.get("method"),"warnings":warnings,
            }),
            request_id,
        )
    };
    match routes
        .query(
            "knowledge.document.find_digest",
            lookup.as_object().cloned().unwrap_or_default(),
        )
        .await
    {
        Ok(Value::Null) => {}
        Ok(existing) => return result(&existing, true),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    }

    let Ok(id) = random_hex(16) else {
        return v4_internal_error(
            method,
            "Could not allocate a document identity",
            path,
            request_id,
        );
    };
    // Storage deduplicates independent uploads by owner and content digest.
    // Transport retries replay the same candidate, including its source path.
    let receipt = format!("composer-document:{id}");
    let document_id = id.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_document(&root, &name, &part.data, &digest, &document_id)
    })
    .await;
    let prepared = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(UploadError::Unsupported)) => {
            return v4_problem_with_code(
                method,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "attachment_format_unsupported",
                "This document format has no native attachment parser",
                path,
                request_id,
            )
        }
        Ok(Err(UploadError::Invalid)) => {
            return v4_bad_request(
                method,
                "No searchable text could be extracted",
                path,
                request_id,
            )
        }
        Ok(Err(UploadError::Storage(error))) => {
            return v4_internal_error(
                method,
                &format!("Could not store the document attachment: {error}"),
                path,
                request_id,
            )
        }
        Err(_) => {
            return v4_internal_error(method, "Document upload worker stopped", path, request_id)
        }
    };

    let payload = json!({"user_id":owner,"document_id":id,"document":prepared.document});
    match routes
        .command(
            "knowledge.document.create",
            payload.as_object().cloned().unwrap_or_default(),
            Some(receipt),
        )
        .await
    {
        Ok(response) => {
            let duplicate = response["document"]["id"]
                .as_str()
                .is_some_and(|stored| stored != id);
            if duplicate {
                let _ = tokio::fs::remove_file(prepared.source).await;
            }
            result(&response["document"], duplicate)
        }
        // A lost response may follow a committed row. Preserve its original file.
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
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
            "budget.docx",
            &source,
            "checksum",
            "draft",
        )
        .unwrap_or_else(|_| panic!("Word text must be prepared as a native attachment"));
        assert_eq!(std::fs::read(&prepared.source).unwrap(), source);
        assert_eq!(prepared.document["kind"], "docx");
        assert_eq!(prepared.document["method"], "docx-local");
        let content = prepared.document["chunks"][0]["content"].as_str().unwrap();
        assert!(content.contains("Cost & benefit"), "{content}");
        assert!(content.contains("Projected revenue"), "{content}");
        assert!(!content.contains("HIDDEN INSTRUCTION"), "{content}");
    }
}
