//! Canonical document reference projection shared by Turn admission and the resident.
use serde_json::{json, Value};

/// Extract checked opaque identities from the browser's attachment entries.
/// Every other browser-supplied field is discarded by admission.
pub fn submitted_document_ids(attachments: &Value) -> Result<Vec<&str>, &'static str> {
    submitted_ids(
        attachments,
        "document",
        "attachments must be an array",
        "Invalid document attachment identity",
        "Only distinct indexed document attachments are supported",
    )
}

pub(crate) fn submitted_ids<'a>(
    attachments: &'a Value,
    kind: &str,
    invalid_list: &'static str,
    invalid_id: &'static str,
    invalid_kind: &'static str,
) -> Result<Vec<&'a str>, &'static str> {
    if attachments.is_null() {
        return Ok(Vec::new());
    }
    let entries = attachments.as_array().ok_or(invalid_list)?;
    let mut seen = std::collections::BTreeSet::new();
    entries
        .iter()
        .map(|entry| {
            let id = entry["attachmentId"]
                .as_str()
                .filter(|id| {
                    !id.is_empty()
                        && id.len() <= 128
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                })
                .ok_or(invalid_id)?;
            if entry["kind"] != kind || !seen.insert(id) {
                return Err(invalid_kind);
            }
            Ok(id)
        })
        .collect()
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
    document || projection
        .get("images")
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry["kind"] == "image"
                    && entry["attachmentId"] == document_id
                    && super::image_attachments::retained_image_digest(entry) == Some(digest)
            })
        })
}
