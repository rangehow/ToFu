//! Owned video references retained by the Turn and reopened by the resident.

use serde_json::{json, Value};

use crate::document_attachments::{attachment_identity, retained_digest};

pub fn submitted_video_ids(videos: &Value) -> Result<Vec<&str>, &'static str> {
    if videos.is_null() {
        return Ok(Vec::new());
    }
    videos
        .as_array()
        .ok_or("videos must be an array")?
        .iter()
        .map(|video| {
            if video["kind"] != "video" {
                return Err("Only owned video references are supported");
            }
            attachment_identity(video).ok_or("Invalid video attachment identity")
        })
        .collect()
}

pub fn valid_retained_videos(videos: &Value) -> bool {
    videos.as_array().is_some_and(|entries| {
        !entries.is_empty()
            && entries
                .iter()
                .all(|entry| VideoReference::from_projection(entry).is_some())
    })
}

/// Check the stored container before any provider receives its bytes.
pub fn sniff_video_container(head: &[u8]) -> Option<&'static str> {
    if head.len() >= 12 {
        if matches!(&head[4..8], b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free") {
            return Some("mp4");
        }
        if &head[..4] == b"RIFF" && &head[8..12] == b"AVI " {
            return Some("avi");
        }
    }
    head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3])
        .then_some("webm")
}

pub fn video_container_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "video/mp4" | "video/mov" => Some("mp4"),
        "video/webm" => Some("webm"),
        "video/avi" => Some("avi"),
        _ => None,
    }
}

pub fn video_projection(id: &str, document: &Value) -> Option<Value> {
    let media: Value = serde_json::from_str(document["media_metadata_json"].as_str()?).ok()?;
    if document["id"] != id
        || media["media_kind"] != "video"
        || media["status"] != "ready"
        || !matches!(
            document["scope"].as_str()?,
            "draft" | "attachment" | "library" | "shared"
        )
        || document["size_bytes"].as_u64()? == 0
    {
        return None;
    }
    let mime = match media["mime_type"].as_str()? {
        "video/quicktime" => "video/mov",
        "video/x-msvideo" => "video/avi",
        mime => mime,
    };
    video_container_for_mime(mime)?;
    let entry = json!({
        "attachmentId":id, "kind":"video", "status":"ready",
        "name":document["name"].as_str()?, "mimeType":mime, "sizeBytes":document["size_bytes"],
        "sourceUrl":format!("/api/v4/media/attachments/{id}/source"),
        "durationSeconds":media["duration_s"].as_f64().unwrap_or_default(),
        "width":media["width"].as_u64().unwrap_or_default(),
        "height":media["height"].as_u64().unwrap_or_default(),
        "videoDigest":document["sha256"],
    });
    retained_digest(&entry, "videoDigest")?;
    Some(entry)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoReference {
    attachment_id: String,
    digest: String,
}

impl VideoReference {
    pub fn from_projection(entry: &Value) -> Option<Self> {
        if entry["kind"] != "video" {
            return None;
        }
        Some(Self {
            attachment_id: attachment_identity(entry)?.to_owned(),
            digest: retained_digest(entry, "videoDigest")?.to_owned(),
        })
    }

    pub fn attachment_id(&self) -> &str {
        &self.attachment_id
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn checkpoint_entry(&self) -> Value {
        json!({"kind":"video", "attachmentId":self.attachment_id, "videoDigest":self.digest})
    }
}
