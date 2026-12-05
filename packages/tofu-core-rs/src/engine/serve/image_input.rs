//! Resolve retained image references against the current owner's Knowledge sources.

use std::io::Read;
use std::path::Path;

use serde_json::json;
use sha2::{Digest, Sha256};
use tofu_contracts::image_attachments::{image_projection, ImageReference};
use tofu_storage_client::StorageV2Client;

use crate::engine::cancel::CancelToken;
use crate::engine::ports::{ProviderPort, ProviderRequest, StreamItem};
use crate::engine::types::{MessageImage, ProviderOutcome};

pub(super) struct OwnedImageProvider<'a> {
    pub(super) provider: &'a dyn ProviderPort,
    pub(super) client: &'a StorageV2Client,
    pub(super) owner: u64,
    pub(super) data_root: &'a Path,
}

impl ProviderPort for OwnedImageProvider<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        if !request
            .messages
            .iter()
            .any(|message| !message.images.is_empty())
        {
            return self.provider.stream(request, on_item, cancel);
        }
        let mut hydrated = request.clone();
        for message in &mut hydrated.messages {
            for image in &mut message.images {
                if cancel.is_cancelled() {
                    return ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    };
                }
                let Some(verified) = self.resolve(image.reference()) else {
                    return ProviderOutcome::Internal {
                        detail: "A submitted image is no longer available in the owner's Knowledge sources".into(),
                    };
                };
                *image = verified;
            }
        }
        self.provider.stream(&hydrated, on_item, cancel)
    }
}

impl OwnedImageProvider<'_> {
    #[cfg(unix)]
    fn resolve(&self, reference: &ImageReference) -> Option<MessageImage> {
        if self.client.owner_id() != self.owner {
            return None;
        }
        let id = reference.attachment_id();
        let payload = json!({"user_id":self.owner,"document_id":id});
        let record = self
            .client
            .query(
                "knowledge.document.metadata",
                payload.as_object(),
                None,
                None,
            )
            .ok()?;
        if !matches!(record["scope"].as_str(), Some("attachment" | "shared")) {
            return None;
        }
        let projection = image_projection(id, &record)?;
        if ImageReference::from_projection(&projection).as_ref() != Some(reference) {
            return None;
        }
        let file = tofu_knowledge_studio::knowledge::source_files::open_document_source(
            self.data_root,
            i64::try_from(self.owner).ok()?,
            record["stored_name"].as_str()?,
        )
        .ok()?;
        let size = projection["sizeBytes"].as_u64()?;
        if file.metadata().ok()?.len() != size {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(size.checked_add(1)?)
            .read_to_end(&mut bytes)
            .ok()?;
        if u64::try_from(bytes.len()).ok()? != size
            || format!("{:x}", Sha256::digest(&bytes)) != reference.digest()
        {
            return None;
        }
        let mime = tofu_tasks_handlers::conv_message_builder::sniff_image_mime_from_bytes(&bytes)?;
        if projection["mimeType"] != mime {
            return None;
        }
        Some(MessageImage::verified(reference.clone(), mime, bytes))
    }

    #[cfg(not(unix))]
    fn resolve(&self, _reference: &ImageReference) -> Option<MessageImage> {
        None
    }
}
