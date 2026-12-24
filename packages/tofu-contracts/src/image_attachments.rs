//! Owner-resolved image references for ordinary Turns and their request history.

use serde_json::{json, Value};

pub fn submitted_image_ids(images: &Value) -> Result<Vec<&str>, &'static str> {
    if images.is_null() {
        return Ok(Vec::new());
    }
    images
        .as_array()
        .ok_or("images must be an array")?
        .iter()
        .map(|image| {
            if image["kind"] != "image" {
                return Err("Only owned image references are supported");
            }
            super::document_attachments::attachment_identity(image)
                .ok_or("Invalid image attachment identity")
        })
        .collect()
}

pub fn retained_image_digest(entry: &Value) -> Option<&str> {
    super::document_attachments::retained_digest(entry, "imageDigest")
}

pub fn valid_retained_images(images: &Value) -> bool {
    submitted_image_ids(images).is_ok_and(|ids| !ids.is_empty())
        && images.as_array().is_some_and(|entries| {
            entries
                .iter()
                .all(|entry| retained_image_digest(entry).is_some())
        })
}

/// Model history needs the exact source identity and digest from the retained Turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageReference {
    attachment_id: String,
    digest: String,
}

impl ImageReference {
    pub fn from_projection(entry: &Value) -> Option<Self> {
        let id = super::document_attachments::attachment_identity(entry)?;
        if entry["kind"] != "image" {
            return None;
        }
        Some(Self {
            attachment_id: id.to_owned(),
            digest: retained_image_digest(entry)?.to_owned(),
        })
    }

    pub fn attachment_id(&self) -> &str {
        &self.attachment_id
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn checkpoint_entry(&self) -> Value {
        json!({
            "kind":"image",
            "attachmentId":self.attachment_id,
            "imageDigest":self.digest,
        })
    }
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
        "sizeBytes":document["size_bytes"],"sourceUrl":source_url,"preview":source_url,
        "imageDigest":document["sha256"],
    });
    retained_image_digest(&entry)?;
    Some(entry)
}
