//! Owner-resolved image references for ordinary Turns and their request history.

use serde_json::{json, Value};

pub fn submitted_image_ids(images: &Value) -> Result<Vec<&str>, &'static str> {
    super::document_attachments::submitted_ids(
        images,
        "image",
        "images must be an array",
        "Invalid image attachment identity",
        "Only distinct owned image references are supported",
    )
}

pub fn retained_image_digest(entry: &Value) -> Option<&str> {
    super::document_attachments::retained_digest(entry, "imageDigest")
}

/// Projection of the storage authority's own image record. The original is
/// addressed only by its owner, opaque ID and retained digest.
pub fn image_projection(id: &str, document: &Value) -> Option<Value> {
    let media: Value = serde_json::from_str(document["media_metadata_json"].as_str()?).ok()?;
    let mime = media["mime_type"].as_str()?;
    if document["id"] != id
        || media["media_kind"] != "image"
        || media["status"] != "ready"
        || !matches!(
            mime,
            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
        )
        || !matches!(
            document["scope"].as_str()?,
            "draft" | "attachment" | "library" | "shared"
        )
        || document["size_bytes"].as_u64()? == 0
    {
        return None;
    }
    let source_url = format!("/api/v4/media/attachments/{id}/source");
    let entry = json!({
        "attachmentId":id,"kind":"image","status":"ready",
        "name":document["name"].as_str()?,"mimeType":mime,
        "sizeBytes":document["size_bytes"],"sourceUrl":source_url,"previewUrl":source_url,
        "imageDigest":document["sha256"],
    });
    retained_image_digest(&entry)?;
    Some(entry)
}
