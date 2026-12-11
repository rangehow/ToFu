//! Resolve retained media references against the current owner's Knowledge sources.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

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
use crate::engine::types::{Message, MessageImage, MessageVideo, ProviderOutcome};

/// What hydration can do with one retained media reference.
enum Resolution<T> {
    /// The bytes were read and verified under the current owner.
    Ready(T),
    /// The stored Turn names a Knowledge row or source file that no longer
    /// exists, was re-scoped, or no longer matches its retained digest. Nothing
    /// in the request can bring it back, so the reference is dropped with a
    /// visible warning instead of failing the whole Turn.
    Stale,
    /// The reference is real but this host or this request shape cannot carry
    /// it. Retrying cannot repair that either, yet it must stay a settlement
    /// rather than a silent omission.
    Fatal(&'static str),
}

/// One retained reference hydration had to leave out of the hydrated request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DroppedAttachment {
    kind: &'static str,
    attachment_id: String,
    /// 0-based index of the hydrated message that carried the reference.
    message_index: usize,
}

impl DroppedAttachment {
    /// The marker written into the hydrated message content, so neither the
    /// model nor a later reader can mistake the Turn for one that delivered the
    /// media.
    fn marker(&self) -> String {
        format!(
            "\n\n[tofu: {} attachment {} is no longer available in the owner's Knowledge sources and was not sent]",
            self.kind, self.attachment_id
        )
    }
}

/// Replace every retained reference in `messages` with verified bytes, dropping
/// the ones the owner's Knowledge sources no longer hold.
///
/// A dropped reference is removed from its message, marked in that message's
/// content and returned for the caller's log line; only [`Resolution::Fatal`]
/// still settles the Turn.
fn hydrate_messages(
    messages: &mut [Arc<Message>],
    cancel: &CancelToken,
    mut resolve_image: impl FnMut(&ImageReference) -> Resolution<MessageImage>,
    mut resolve_video: impl FnMut(&VideoReference, &mut u64) -> Resolution<MessageVideo>,
) -> Result<Vec<DroppedAttachment>, ProviderOutcome> {
    let mut inline_video_budget = GEMINI_INLINE_VIDEO_REQUEST_BYTES;
    let mut dropped = Vec::new();
    for (message_index, message) in messages.iter_mut().enumerate() {
        if message.images.is_empty() && message.videos.is_empty() {
            continue;
        }
        let message = Arc::make_mut(message);
        let mut images = Vec::with_capacity(message.images.len());
        for image in &message.images {
            if cancel.is_cancelled() {
                return Err(ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                });
            }
            match resolve_image(image.reference()) {
                Resolution::Ready(image) => images.push(image),
                Resolution::Stale => dropped.push(DroppedAttachment {
                    kind: "image",
                    attachment_id: image.reference().attachment_id().to_owned(),
                    message_index,
                }),
                Resolution::Fatal(detail) => {
                    return Err(ProviderOutcome::Internal {
                        detail: detail.into(),
                    })
                }
            }
        }
        message.images = images;
        let mut videos = Vec::with_capacity(message.videos.len());
        for video in &message.videos {
            if cancel.is_cancelled() {
                return Err(ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                });
            }
            match resolve_video(video.reference(), &mut inline_video_budget) {
                Resolution::Ready(video) => videos.push(video),
                Resolution::Stale => dropped.push(DroppedAttachment {
                    kind: "video",
                    attachment_id: video.reference().attachment_id().to_owned(),
                    message_index,
                }),
                Resolution::Fatal(detail) => {
                    return Err(ProviderOutcome::Internal {
                        detail: detail.into(),
                    })
                }
            }
        }
        message.videos = videos;
    }
    for entry in &dropped {
        let marker = entry.marker();
        Arc::make_mut(&mut messages[entry.message_index])
            .content
            .push_str(&marker);
    }
    Ok(dropped)
}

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
        let dropped = hydrate_messages(
            &mut hydrated.messages,
            cancel,
            |reference| self.resolve_image(reference),
            |reference, inline_budget| self.resolve_video(reference, inline_budget),
        )?;
        for entry in &dropped {
            eprintln!(
                "tofu-engine serve: dropped {} attachment {} from message {} of the provider request: no longer available in the owner's Knowledge sources; the Turn continues without it",
                entry.kind, entry.attachment_id, entry.message_index
            );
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
    fn resolve_image(&self, reference: &ImageReference) -> Resolution<MessageImage> {
        let id = reference.attachment_id();
        let Some(record) = self.retained_record(id) else {
            return Resolution::Stale;
        };
        let Some(projection) = image_projection(id, &record) else {
            return Resolution::Stale;
        };
        if ImageReference::from_projection(&projection).as_ref() != Some(reference) {
            return Resolution::Stale;
        }
        let Some(size) = projection["sizeBytes"].as_u64() else {
            return Resolution::Stale;
        };
        let Some(bytes) = self.read_verified_source(&record, size, reference.digest()) else {
            return Resolution::Stale;
        };
        let Some(mime) = tofu_tasks::message_builder::sniff_image_mime_from_bytes(&bytes) else {
            return Resolution::Stale;
        };
        if projection["mimeType"] != mime {
            return Resolution::Stale;
        }
        Resolution::Ready(MessageImage::verified(reference.clone(), mime, bytes))
    }

    #[cfg(not(unix))]
    fn resolve_image(&self, _reference: &ImageReference) -> Resolution<MessageImage> {
        // A host that cannot read owned sources at all is a capability gap, not
        // a stale reference: keep it fatal instead of silently sending nothing.
        Resolution::Fatal("The current execution host cannot read owned images")
    }

    #[cfg(unix)]
    fn resolve_video(
        &self,
        reference: &VideoReference,
        inline_budget: &mut u64,
    ) -> Resolution<MessageVideo> {
        const INLINE_LIMIT: &str = "The submitted videos exceed the Gemini inline request limit";
        let id = reference.attachment_id();
        let Some(record) = self.retained_record(id) else {
            return Resolution::Stale;
        };
        let Some(projection) = video_projection(id, &record) else {
            return Resolution::Stale;
        };
        if VideoReference::from_projection(&projection).as_ref() != Some(reference) {
            return Resolution::Stale;
        }
        let Some(size) = projection["sizeBytes"].as_u64() else {
            return Resolution::Stale;
        };
        let Some(encoded_size) = size.div_ceil(3).checked_mul(4) else {
            return Resolution::Fatal(INLINE_LIMIT);
        };
        let Some(remaining) = (*inline_budget).checked_sub(encoded_size) else {
            return Resolution::Fatal(INLINE_LIMIT);
        };
        *inline_budget = remaining;
        let Some(bytes) = self.read_verified_source(&record, size, reference.digest()) else {
            return Resolution::Stale;
        };
        let Some(mime) = projection["mimeType"].as_str() else {
            return Resolution::Stale;
        };
        let Some(container) = video_container_for_mime(mime) else {
            return Resolution::Stale;
        };
        if sniff_video_container(&bytes) != Some(container) {
            return Resolution::Stale;
        }
        Resolution::Ready(MessageVideo::verified(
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
    ) -> Resolution<MessageVideo> {
        Resolution::Fatal("The current execution host cannot read owned videos")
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

#[cfg(test)]
mod hydration_tests {
    use super::*;
    use crate::engine::types::Role;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";

    fn image_reference(id: &str) -> ImageReference {
        ImageReference::from_projection(&json!({
            "kind":"image", "attachmentId":id, "imageDigest":"b".repeat(64),
        }))
        .expect("a well formed retained image reference")
    }

    fn video_reference(id: &str) -> VideoReference {
        VideoReference::from_projection(&json!({
            "kind":"video", "attachmentId":id, "videoDigest":"c".repeat(64),
        }))
        .expect("a well formed retained video reference")
    }

    fn verified_image(reference: &ImageReference) -> MessageImage {
        MessageImage::verified(reference.clone(), "image/png", PNG.to_vec())
    }

    fn verified_video(reference: &VideoReference) -> MessageVideo {
        MessageVideo::verified(reference.clone(), "video/mp4".into(), b"ftyp".to_vec())
    }

    fn message_with_images(images: Vec<ImageReference>) -> Vec<Arc<Message>> {
        let mut message = Message::text(Role::User, "look at these images");
        message.images = images.into_iter().map(MessageImage::Reference).collect();
        vec![Arc::new(message)]
    }

    /// A stale reference in the history must not settle the whole Turn: the
    /// verified sibling is still sent, and the drop is visible in the request.
    #[test]
    fn a_dangling_image_is_skipped_and_the_good_image_still_reaches_the_wire() {
        let good = image_reference("good-image");
        let stale = image_reference("stale-image");
        let mut messages = message_with_images(vec![stale.clone(), good.clone()]);
        let cancel = CancelToken::new();
        let dropped = hydrate_messages(
            &mut messages,
            &cancel,
            |reference| {
                if reference == &good {
                    Resolution::Ready(verified_image(reference))
                } else {
                    Resolution::Stale
                }
            },
            |_reference, _budget| Resolution::Stale,
        )
        .expect("a dangling image must not settle the Turn as internal");
        assert_eq!(
            dropped,
            vec![DroppedAttachment {
                kind: "image",
                attachment_id: stale.attachment_id().to_owned(),
                message_index: 0,
            }]
        );
        let message = &messages[0];
        assert_eq!(
            message.images.len(),
            1,
            "only the resolvable image survives"
        );
        assert_eq!(message.images[0].reference(), &good);
        assert!(
            message.images[0].data_uri().is_some(),
            "the surviving image must carry verified bytes"
        );
        assert!(
            message.content.contains("stale-image") && message.content.contains("was not sent"),
            "the skip must be visible in the hydrated request: {}",
            message.content
        );
        assert!(
            !message.content.contains("good-image"),
            "a delivered image must not be marked as dropped: {}",
            message.content
        );
    }

    /// Defined behaviour when every attachment is dangling: proceed with none,
    /// still no `internal`, and every missing id is recorded.
    #[test]
    fn a_request_whose_every_image_is_dangling_proceeds_with_no_image() {
        let first = image_reference("gone-one");
        let second = image_reference("gone-two");
        let mut messages = message_with_images(vec![first.clone(), second.clone()]);
        let cancel = CancelToken::new();
        let dropped = hydrate_messages(
            &mut messages,
            &cancel,
            |_reference| Resolution::Stale,
            |_reference, _budget| Resolution::Stale,
        )
        .expect("an all-dangling request must not settle the Turn as internal");
        assert_eq!(
            dropped
                .iter()
                .map(|entry| entry.attachment_id.as_str())
                .collect::<Vec<_>>(),
            vec!["gone-one", "gone-two"]
        );
        let message = &messages[0];
        assert!(message.images.is_empty());
        assert!(message.videos.is_empty());
        assert!(
            message.content.contains("gone-one") && message.content.contains("gone-two"),
            "every dropped id must be named in the hydrated request: {}",
            message.content
        );
    }

    /// The same stale branch exists for videos in this hydration path.
    #[test]
    fn a_dangling_video_is_skipped_like_a_dangling_image() {
        let stale = video_reference("stale-video");
        let mut message = Message::text(Role::User, "look at this clip");
        message.videos = vec![MessageVideo::Reference(stale.clone())];
        let mut messages = vec![Arc::new(message)];
        let cancel = CancelToken::new();
        let dropped = hydrate_messages(
            &mut messages,
            &cancel,
            |_reference| Resolution::Stale,
            |_reference, _budget| Resolution::Stale,
        )
        .expect("a dangling video must not settle the Turn as internal");
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].kind, "video");
        assert_eq!(dropped[0].attachment_id, "stale-video");
        assert!(messages[0].videos.is_empty());
        assert!(messages[0].content.contains("stale-video"));
    }

    /// A video that is present but cannot fit the provider inline budget is not
    /// staleness: the request genuinely cannot be carried, so it stays fatal.
    #[test]
    fn a_video_that_cannot_fit_the_inline_budget_still_settles_the_turn() {
        let video = video_reference("huge-video");
        let mut message = Message::text(Role::User, "look at this clip");
        message.videos = vec![MessageVideo::Reference(video.clone())];
        let mut messages = vec![Arc::new(message)];
        let cancel = CancelToken::new();
        let outcome = hydrate_messages(
            &mut messages,
            &cancel,
            |_reference| Resolution::Stale,
            |_reference, _budget| {
                Resolution::Fatal("The submitted videos exceed the Gemini inline request limit")
            },
        )
        .expect_err("an inline-budget refusal must still settle the Turn");
        assert_eq!(
            outcome,
            ProviderOutcome::Internal {
                detail: "The submitted videos exceed the Gemini inline request limit".into(),
            }
        );
    }

    /// Hydration works on copies: the session history that shares these `Arc`s
    /// must keep its references, so a retried or re-hydrated request cannot
    /// accumulate markers or lose the media it still holds.
    #[test]
    fn hydration_leaves_the_shared_history_untouched() {
        let stale = image_reference("stale-image");
        let mut messages = message_with_images(vec![stale.clone()]);
        let history = messages[0].clone();
        let cancel = CancelToken::new();
        hydrate_messages(
            &mut messages,
            &cancel,
            |_reference| Resolution::Stale,
            |_reference, _budget| Resolution::Stale,
        )
        .expect("a dangling image must not settle the Turn");
        assert!(messages[0].images.is_empty());
        assert_eq!(history.images.len(), 1);
        assert_eq!(history.images[0].reference(), &stale);
        assert_eq!(history.content, "look at these images");
    }

    /// Video budget accounting stays exact: a dropped video consumes none.
    #[test]
    fn a_dropped_video_leaves_the_inline_budget_untouched() {
        let stale = video_reference("stale-video");
        let good = video_reference("good-video");
        let mut message = Message::text(Role::User, "two clips");
        message.videos = vec![
            MessageVideo::Reference(stale),
            MessageVideo::Reference(good.clone()),
        ];
        let mut messages = vec![Arc::new(message)];
        let cancel = CancelToken::new();
        let mut budgets = Vec::new();
        let dropped = hydrate_messages(
            &mut messages,
            &cancel,
            |_reference| Resolution::Stale,
            |reference, budget| {
                budgets.push(*budget);
                if reference == &good {
                    *budget -= 1;
                    Resolution::Ready(verified_video(reference))
                } else {
                    Resolution::Stale
                }
            },
        )
        .expect("one stale video must not settle the Turn");
        assert_eq!(dropped.len(), 1);
        assert_eq!(
            budgets,
            vec![
                GEMINI_INLINE_VIDEO_REQUEST_BYTES,
                GEMINI_INLINE_VIDEO_REQUEST_BYTES
            ]
        );
        assert_eq!(messages[0].videos.len(), 1);
        assert_eq!(messages[0].videos[0].reference(), &good);
    }
}
