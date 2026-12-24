//! Canonical document reference projection shared by Turn admission and the resident.
use serde_json::{json, Value};

/// Extract checked opaque identities from the browser's attachment entries.
/// Every other browser-supplied field is discarded by admission.
pub fn submitted_document_ids(attachments: &Value) -> Result<Vec<&str>, &'static str> {
    if attachments.is_null() {
        return Ok(Vec::new());
    }
    let entries = attachments
        .as_array()
        .ok_or("attachments must be an array")?;
    let mut seen = std::collections::BTreeSet::new();
    entries
        .iter()
        .map(|entry| {
            let id = attachment_identity(entry).ok_or("Invalid document attachment identity")?;
            if entry["kind"] != "document" || !seen.insert(id) {
                return Err("Only distinct indexed document attachments are supported");
            }
            Ok(id)
        })
        .collect()
}

pub(crate) fn attachment_identity(entry: &Value) -> Option<&str> {
    entry["attachmentId"].as_str().filter(|id| {
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    })
}

pub fn retained_document_digest(entry: &Value) -> Option<&str> {
    retained_digest(entry, "documentDigest")
}

pub(crate) fn retained_digest<'a>(entry: &'a Value, field: &str) -> Option<&'a str> {
    entry[field]
        .as_str()
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Make the only attachment metadata the Turn stores from the authority's own row.
pub fn document_projection(id: &str, document: &Value) -> Option<Value> {
    let media: Value = serde_json::from_str(document["media_metadata_json"].as_str()?).ok()?;
    if document["id"] != id
        || media["media_kind"] != "document"
        || media["status"] != "ready"
        || document["chunk_count"].as_u64()? == 0
        || document["text_chars"].as_u64()? == 0
        || !matches!(
            document["scope"].as_str()?,
            "draft" | "attachment" | "library" | "shared"
        )
    {
        return None;
    }
    let entry = json!({
        "attachmentId":id, "kind":"document", "status":"ready",
        "name":document["name"].as_str()?, "mimeType":media["mime_type"].as_str().unwrap_or(""),
        "sizeBytes":document["size_bytes"].as_u64()?, "pages":document["pages"].as_u64()?,
        "textChars":document["text_chars"].as_u64()?, "method":document["method"].as_str()?,
        "sourceUrl":format!("/api/v4/media/attachments/{id}/source"),
        "previewUrl":format!("/api/v4/media/attachments/{id}/source?inline=1"),
        "documentDigest":document["sha256"],
    });
    retained_document_digest(&entry)?;
    Some(entry)
}

/// Only an admitted stored projection can reach this validator on regenerate.
pub fn valid_retained_documents(attachments: &Value) -> bool {
    submitted_document_ids(attachments).is_ok()
        && attachments.as_array().is_none_or(|entries| {
            entries
                .iter()
                .all(|entry| retained_document_digest(entry).is_some())
        })
}

/// A regenerate request may echo the observed IDs. The Turn keeps the stored
/// projection and only accepts an echo of the same document list.
pub fn matches_document_echo(echo: &Value, retained: &Value) -> bool {
    submitted_document_ids(echo)
        .is_ok_and(|ids| submitted_document_ids(retained).is_ok_and(|stored| ids == stored))
}

/// Prove a library source is still referenced by an owned, stored human Turn.
/// Older projections omitted the digest but stored the opaque document ID.
pub fn references_document(
    projection: &serde_json::Map<String, Value>,
    document_id: &str,
    digest: &str,
) -> bool {
    let document = projection
        .get("attachments")
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry["kind"] == "document"
                    && entry["attachmentId"] == document_id
                    && match entry.get("documentDigest") {
                        None | Some(Value::Null) => true,
                        Some(Value::String(stored)) => stored == digest,
                        _ => false,
                    }
            })
        });
    document
        || [
            ("images", "image", "imageDigest"),
            ("videos", "video", "videoDigest"),
        ]
        .into_iter()
        .any(|(field, kind, digest_field)| {
            projection
                .get(field)
                .and_then(Value::as_array)
                .is_some_and(|entries| {
                    entries.iter().any(|entry| {
                        entry["kind"] == kind
                            && entry["attachmentId"] == document_id
                            && retained_digest(entry, digest_field) == Some(digest)
                    })
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submitted_document_ids_validates_distinct_indexed_identities_and_rejects_malformed() {
        assert_eq!(
            submitted_document_ids(&Value::Null).unwrap(),
            Vec::<&str>::new()
        );
        assert_eq!(
            submitted_document_ids(&json!([
                {"attachmentId": "doc_1-a", "kind": "document"},
                {"attachmentId": "doc_2-b", "kind": "document"},
            ]))
            .unwrap(),
            vec!["doc_1-a", "doc_2-b"]
        );

        assert_eq!(
            submitted_document_ids(&json!("not-array")).unwrap_err(),
            "attachments must be an array"
        );
        assert_eq!(
            submitted_document_ids(&json!([{"attachmentId": "bad/id", "kind": "document"}]))
                .unwrap_err(),
            "Invalid document attachment identity"
        );
        assert_eq!(
            submitted_document_ids(&json!([{"attachmentId": "doc_1", "kind": "image"}]))
                .unwrap_err(),
            "Only distinct indexed document attachments are supported"
        );
        assert_eq!(
            submitted_document_ids(&json!([
                {"attachmentId": "doc_1", "kind": "document"},
                {"attachmentId": "doc_1", "kind": "document"},
            ]))
            .unwrap_err(),
            "Only distinct indexed document attachments are supported"
        );
    }

    #[test]
    fn document_projection_retained_validation_echo_and_library_references() {
        let digest = "a".repeat(64);
        let doc_row = json!({
            "id": "doc_1",
            "name": "paper.pdf",
            "size_bytes": 12345,
            "pages": 8,
            "chunk_count": 12,
            "text_chars": 4096,
            "method": "pdftotext",
            "scope": "library",
            "sha256": digest,
            "media_metadata_json": json!({"media_kind": "document", "status": "ready", "mime_type": "application/pdf"}).to_string(),
        });

        let projected = document_projection("doc_1", &doc_row).expect("valid projection");
        assert_eq!(projected["attachmentId"], "doc_1");
        assert_eq!(projected["documentDigest"], digest);
        assert_eq!(
            projected["sourceUrl"],
            "/api/v4/media/attachments/doc_1/source"
        );

        // Rejects mismatched ID, zero chunks, unready status, bad scope, or short digest.
        assert!(document_projection("doc_2", &doc_row).is_none());
        let mut zero_chunks = doc_row.clone();
        zero_chunks["chunk_count"] = json!(0);
        assert!(document_projection("doc_1", &zero_chunks).is_none());
        let mut bad_scope = doc_row;
        bad_scope["scope"] = json!("ephemeral");
        assert!(document_projection("doc_1", &bad_scope).is_none());

        let retained = json!([projected]);
        assert!(valid_retained_documents(&retained));
        assert!(!valid_retained_documents(
            &json!([{"attachmentId": "doc_1", "kind": "document"}])
        ));

        assert!(matches_document_echo(
            &json!([{"attachmentId": "doc_1", "kind": "document"}]),
            &retained
        ));
        assert!(!matches_document_echo(
            &json!([{"attachmentId": "doc_2", "kind": "document"}]),
            &retained
        ));

        // references_document matches document (exact digest or legacy null/absent digest), image, and video.
        let proj_doc = json!({"attachments": retained})
            .as_object()
            .unwrap()
            .clone();
        assert!(references_document(&proj_doc, "doc_1", &digest));
        assert!(!references_document(&proj_doc, "doc_1", &"b".repeat(64)));

        let legacy_doc = json!({
            "attachments": [{"attachmentId": "doc_1", "kind": "document"}]
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(references_document(&legacy_doc, "doc_1", &digest));

        let proj_img = json!({
            "images": [{"attachmentId": "img_1", "kind": "image", "imageDigest": digest}]
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(references_document(&proj_img, "img_1", &digest));

        let proj_vid = json!({
            "videos": [{"attachmentId": "vid_1", "kind": "video", "videoDigest": digest}]
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(references_document(&proj_vid, "vid_1", &digest));
    }
}
