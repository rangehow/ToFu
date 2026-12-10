//! Resolve retained media references against the current owner's Knowledge sources.

use std::io::Read;
use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::image_attachments::{image_projection, ImageReference};
use tofu_contracts::video_attachments::{
    sniff_video_container, video_container_for_mime, video_projection, VideoReference,
};
use tofu_storage_client::StorageV2Client;

use crate::engine::cancel::CancelToken;
use crate::engine::ports::{ProviderPort, ProviderRequest, StreamItem};
use crate::engine::provider_wire::GEMINI_INLINE_VIDEO_REQUEST_BYTES;
use crate::engine::types::{MessageImage, MessageVideo, ProviderOutcome};

pub(super) struct OwnedAttachmentProvider<'a> {
    pub(super) provider: &'a super::ResidentStreamingProvider,
    pub(super) client: &'a StorageV2Client,
    pub(super) owner: u64,
    pub(super) data_root: &'a Path,
}

impl ProviderPort for OwnedAttachmentProvider<'_> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        match self.resolve_request(request, cancel) {
            Ok(request) => self.provider.stream(&request, on_item, cancel),
            Err(outcome) => outcome,
        }
    }

    fn stream_with_working_fact_input(
        &self,
        request: &ProviderRequest,
        input: &mut crate::engine::ports::WorkingFactWireInput<'_>,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        match self.resolve_request(request, cancel) {
            Ok(request) => self
                .provider
                .stream_with_working_fact_input(&request, input, on_item, cancel),
            Err(outcome) => outcome,
        }
    }

    fn stream_reply(
        &self,
        request: &ProviderRequest,
        facts: Option<&mut crate::engine::ports::WorkingFactWireInput<'_>>,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        match self.resolve_request(request, cancel) {
            Ok(request) => self
                .provider
                .stream_resident_reply(&request, facts, on_item, cancel),
            Err(outcome) => outcome,
        }
    }
}

impl OwnedAttachmentProvider<'_> {
    fn resolve_request<'request>(
        &self,
        request: &'request ProviderRequest,
        cancel: &CancelToken,
    ) -> Result<std::borrow::Cow<'request, ProviderRequest>, ProviderOutcome> {
        if !request
            .messages
            .iter()
            .any(|message| !message.images.is_empty() || !message.videos.is_empty())
        {
            return Ok(std::borrow::Cow::Borrowed(request));
        }
        let mut hydrated = request.clone();
        let mut inline_video_budget = GEMINI_INLINE_VIDEO_REQUEST_BYTES;
        for message in &mut hydrated.messages {
            if message.images.is_empty() && message.videos.is_empty() {
                continue;
            }
            let message = std::sync::Arc::make_mut(message);
            for image in &mut message.images {
                if cancel.is_cancelled() {
                    return Err(ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    });
                }
                *image = self.resolve_image(image.reference()).ok_or_else(|| ProviderOutcome::Internal {
                    detail: "A submitted image is no longer available in the owner's Knowledge sources".into(),
                })?;
            }
            for video in &mut message.videos {
                if cancel.is_cancelled() {
                    return Err(ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    });
                }
                *video = self
                    .resolve_video(video.reference(), &mut inline_video_budget)
                    .map_err(|detail| ProviderOutcome::Internal {
                        detail: detail.into(),
                    })?;
            }
        }
        Ok(std::borrow::Cow::Owned(hydrated))
    }

    #[cfg(unix)]
    fn retained_record(&self, id: &str) -> Option<Value> {
        if self.client.owner_id() != self.owner {
            return None;
        }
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
        Some(record)
    }

    #[cfg(unix)]
    fn read_verified_source(&self, record: &Value, size: u64, digest: &str) -> Option<Vec<u8>> {
        let file = tofu_knowledge_studio::knowledge::source_files::open_document_source(
            self.data_root,
            i64::try_from(self.owner).ok()?,
            record["stored_name"].as_str()?,
        )
        .ok()?;
        read_verified_bytes(file, size, digest)
    }

    #[cfg(unix)]
    fn resolve_image(&self, reference: &ImageReference) -> Option<MessageImage> {
        let id = reference.attachment_id();
        let record = self.retained_record(id)?;
        let projection = image_projection(id, &record)?;
        if ImageReference::from_projection(&projection).as_ref() != Some(reference) {
            return None;
        }
        let bytes = self.read_verified_source(
            &record,
            projection["sizeBytes"].as_u64()?,
            reference.digest(),
        )?;
        let mime = tofu_tasks::message_builder::sniff_image_mime_from_bytes(&bytes)?;
        if projection["mimeType"] != mime {
            return None;
        }
        Some(MessageImage::verified(reference.clone(), mime, bytes))
    }

    #[cfg(not(unix))]
    fn resolve_image(&self, _reference: &ImageReference) -> Option<MessageImage> {
        None
    }

    #[cfg(unix)]
    fn resolve_video(
        &self,
        reference: &VideoReference,
        inline_budget: &mut u64,
    ) -> Result<MessageVideo, &'static str> {
        const UNAVAILABLE: &str =
            "A submitted video is no longer available in the owner's Knowledge sources";
        const INLINE_LIMIT: &str = "The submitted videos exceed the Gemini inline request limit";
        let id = reference.attachment_id();
        let record = self.retained_record(id).ok_or(UNAVAILABLE)?;
        let projection = video_projection(id, &record).ok_or(UNAVAILABLE)?;
        if VideoReference::from_projection(&projection).as_ref() != Some(reference) {
            return Err(UNAVAILABLE);
        }
        let size = projection["sizeBytes"].as_u64().ok_or(UNAVAILABLE)?;
        let encoded_size = size.div_ceil(3).checked_mul(4).ok_or(INLINE_LIMIT)?;
        *inline_budget = inline_budget
            .checked_sub(encoded_size)
            .ok_or(INLINE_LIMIT)?;
        let bytes = self
            .read_verified_source(&record, size, reference.digest())
            .ok_or(UNAVAILABLE)?;
        let mime = projection["mimeType"].as_str().ok_or(UNAVAILABLE)?;
        let container = video_container_for_mime(mime).ok_or(UNAVAILABLE)?;
        if sniff_video_container(&bytes) != Some(container) {
            return Err(UNAVAILABLE);
        }
        Ok(MessageVideo::verified(
            reference.clone(),
            mime.into(),
            bytes,
        ))
    }

    #[cfg(not(unix))]
    fn resolve_video(
        &self,
        _reference: &VideoReference,
        _inline_budget: &mut u64,
    ) -> Result<MessageVideo, &'static str> {
        Err("The current execution host cannot read owned videos")
    }
}

#[cfg(unix)]
fn read_verified_bytes(file: std::fs::File, size: u64, digest: &str) -> Option<Vec<u8>> {
    if file.metadata().ok()?.len() != size {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(size.checked_add(1)?)
        .read_to_end(&mut bytes)
        .ok()?;
    if u64::try_from(bytes.len()).ok()? != size || format!("{:x}", Sha256::digest(&bytes)) != digest
    {
        return None;
    }
    Some(bytes)
}

/// Open and verify the image identified by an owner-bound Knowledge claim.
#[cfg(unix)]
pub fn load_claimed_knowledge_image(
    data_dir: &Path,
    owner: u64,
    claim: &Value,
) -> Option<MessageImage> {
    if claim["enrichment_status"] != "running" {
        return None;
    }
    let reference = ImageReference::from_projection(&json!({
        "kind":"image", "attachmentId":claim["id"], "imageDigest":claim["sha256"],
    }))?;
    let file = tofu_knowledge_studio::knowledge::source_files::open_asset(
        data_dir,
        i64::try_from(owner).ok()?,
        claim["stored_name"].as_str()?,
    )
    .ok()?;
    let bytes = read_verified_bytes(file, claim["size_bytes"].as_u64()?, reference.digest())?;
    let mime = tofu_tasks::message_builder::sniff_image_mime_from_bytes(&bytes)?;
    (claim["mime_type"] == mime).then(|| MessageImage::verified(reference, mime, bytes))
}
