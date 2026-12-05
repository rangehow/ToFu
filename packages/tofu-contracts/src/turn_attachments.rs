//! Storage authority rules for retaining entered Knowledge sources on a Turn.

use serde_json::Value;

use crate::{document_attachments, image_attachments, video_attachments};

#[derive(Clone, Copy)]
pub enum TurnAttachmentKind {
    Document,
    Image,
    Video,
}

impl TurnAttachmentKind {
    pub const EDITABLE_MEDIA: [(&'static str, Self); 2] =
        [("images", Self::Image), ("videos", Self::Video)];

    pub fn requires_retention(self, input: &Value) -> bool {
        match self {
            Self::Document => true,
            Self::Video => true,
            Self::Image => input.as_array().is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry["kind"] == "image" && entry.get("attachmentId").is_some())
            }),
        }
    }

    pub fn submitted_ids(self, input: &Value) -> Result<Vec<&str>, &'static str> {
        match self {
            Self::Document => document_attachments::submitted_document_ids(input),
            Self::Image => image_attachments::submitted_image_ids(input),
            Self::Video => video_attachments::submitted_video_ids(input),
        }
    }

    pub fn projection(self, id: &str, record: &Value) -> Option<Value> {
        match self {
            Self::Document => document_attachments::document_projection(id, record),
            Self::Image => image_attachments::image_projection(id, record),
            Self::Video => video_attachments::video_projection(id, record),
        }
    }

    pub fn unavailable_message(self) -> &'static str {
        match self {
            Self::Document => "A submitted document attachment is unavailable",
            Self::Image => "A submitted image attachment is unavailable",
            Self::Video => "A submitted video attachment is unavailable",
        }
    }
}
