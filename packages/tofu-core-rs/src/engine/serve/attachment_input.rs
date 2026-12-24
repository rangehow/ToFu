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
use crate::engine::types::{Message, MessageImage, MessageVideo, ProviderOutcome, VerifiedVideo};

/// One retained Knowledge row, as hydration needs to read it.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq)]
enum RetainedRecord {
    /// The row is readable and inside a retained scope.
    Ready(Value),
    /// The row is absent, or outside `attachment`/`shared`: stale history.
    Gone,
    /// The metadata query failed: the authority could not answer, which is a
    /// transport fault rather than an absent row.
    Unavailable,
    /// The storage client is bound to another owner than this attempt: an
    /// owner-identity invariant breach.
    ForeignOwner,
}

/// Classify the storage authority's answer for one retained row.
///
/// The owner invariant and an unanswered query are not absence: an attempt
/// running under the wrong principal, or a transport fault a later attempt may
/// survive, must never be reported as a reference the owner no longer holds.
#[cfg(unix)]
fn classify_retained_record(
    client_owner: u64,
    owner: u64,
    answer: Result<Value, ()>,
) -> RetainedRecord {
    if client_owner != owner {
        return RetainedRecord::ForeignOwner;
    }
    let Ok(record) = answer else {
        return RetainedRecord::Unavailable;
    };
    if !matches!(record["scope"].as_str(), Some("attachment" | "shared")) {
        return RetainedRecord::Gone;
    }
    RetainedRecord::Ready(record)
}

/// Ask the storage authority for one retained row. The owner invariant is checked
/// before the request leaves, so a mis-bound client can never be mistaken for an
/// authority that merely could not answer.
#[cfg(unix)]
fn retained_record(client: &StorageV2Client, owner: u64, id: &str) -> RetainedRecord {
    let payload = json!({"user_id":owner,"document_id":id});
    let answer = client
        .query(
            "knowledge.document.metadata",
            payload.as_object(),
            None,
            None,
        )
        .map_err(|_| ());
    classify_retained_record(client.owner_id(), owner, answer)
}

/// The retained media kind a reference names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Image,
    Video,
}

impl MediaKind {
    fn name(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
        }
    }
}

/// Why a reference no longer names anything the owner retains. Every arm is
/// absence: a retry can never repair it, so the reference is skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stale {
    /// The metadata row is gone, outside the retained scopes
    /// (`attachment`/`shared`), or no longer projects as retained media.
    NotRetained,
    /// The row still exists but its projection describes different media than
    /// the reference the Turn retained (rewritten under the same id).
    ReferenceDrift,
    /// The retained source file cannot be opened under the owner's data root.
    SourceMissing,
}

impl Stale {
    fn phrase(self) -> &'static str {
        match self {
            Self::NotRetained => "is no longer available in the owner's Knowledge sources",
            Self::ReferenceDrift => "no longer matches the reference the Turn retained",
            Self::SourceMissing => "source file is gone from the owner's Knowledge sources",
        }
    }
}

/// Why a reference's bytes failed verification. The security invariant already
/// held (unverified bytes are never sent), but this is an integrity fault and
/// must never be reported as absence.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Corrupt {
    /// The retained size or SHA-256 no longer matches the source bytes.
    DigestMismatch {
        expected_digest: String,
        expected_size: u64,
        actual_digest: String,
        actual_size: u64,
        /// Bytes actually hashed: the read is capped at `expected_size + 1`, so a
        /// file longer than the retained size is hashed only as a prefix.
        hashed_bytes: u64,
    },
    /// The bytes do not sniff as the media type the row claims.
    ContentMismatch,
}

impl Corrupt {
    /// Short, accurate wording for the in-prompt marker.
    fn phrase(&self) -> &'static str {
        match self {
            Self::DigestMismatch { .. } => "failed verification (digest mismatch)",
            Self::ContentMismatch => "failed verification (content mismatch)",
        }
    }

    /// Log wording, naming the expected and observed digests when there are any.
    fn log_phrase(&self) -> String {
        match self {
            Self::DigestMismatch {
                expected_digest,
                expected_size,
                actual_digest,
                actual_size,
                hashed_bytes,
            } => {
                let observed = if hashed_bytes == actual_size {
                    format!("sha256 {actual_digest} / {actual_size} bytes")
                } else {
                    format!(
                        "sha256 {actual_digest} over the first {hashed_bytes} bytes of a {actual_size} byte file"
                    )
                };
                format!(
                    "{}: expected sha256 {expected_digest} / {expected_size} bytes, got {observed}",
                    self.phrase()
                )
            }
            Self::ContentMismatch => self.phrase().to_owned(),
        }
    }
}

/// Why hydration may not silently omit a reference: the Turn must settle
/// exactly as it did before stale references were skippable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fatal {
    /// The storage client is bound to another owner than this attempt: an
    /// owner-identity invariant breach, never a stale reference.
    ForeignOwner,
    /// The owner id cannot address a Knowledge data root on this host.
    UnaddressableOwner,
    /// The Knowledge metadata query failed: an authority/transport fault that a
    /// later attempt may well answer correctly.
    MetadataUnavailable,
    /// The request cannot be carried at all (the Gemini inline video budget).
    InlineBudget,
    /// This execution host cannot read owned sources. Only reachable from the
    /// non-unix resolvers and the tests that pin them.
    #[cfg_attr(unix, allow(dead_code))]
    HostCannotRead,
}

impl Fatal {
    /// The settlement detail. The adjudication failures keep the pre-skip detail
    /// verbatim so the `internal` settlement an operator sees is unchanged; the
    /// host and budget refusals keep their own long-standing detail.
    fn detail(self, kind: MediaKind) -> &'static str {
        match (self, kind) {
            (Self::InlineBudget, _) => {
                "The submitted videos exceed the Gemini inline request limit"
            }
            (Self::HostCannotRead, MediaKind::Image) => {
                "The current execution host cannot read owned images"
            }
            (Self::HostCannotRead, MediaKind::Video) => {
                "The current execution host cannot read owned videos"
            }
            (_, MediaKind::Image) => {
                "A submitted image is no longer available in the owner's Knowledge sources"
            }
            (_, MediaKind::Video) => {
                "A submitted video is no longer available in the owner's Knowledge sources"
            }
        }
    }
}

/// What hydration can do with one retained media reference.
#[derive(Debug, Clone, PartialEq)]
enum Resolution<T> {
    /// The bytes were read and verified under the current owner.
    Ready(T),
    /// The reference no longer names anything the owner retains: stale history
    /// that a retry cannot repair, so it is skipped and reported as absence.
    Stale { cause: Stale },
    /// The bytes are there but fail verification: skipped and reported as an
    /// integrity fault, never as absence.
    Corrupt { cause: Corrupt },
    /// The reference cannot be adjudicated, or the request cannot be carried:
    /// settle the Turn exactly as before.
    Fatal { reason: Fatal },
}

/// One retained reference hydration had to leave out of the hydrated request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DroppedAttachment {
    kind: MediaKind,
    attachment_id: String,
    /// 0-based index of the hydrated message that carried the reference.
    message_index: usize,
    cause: Skip,
}

/// Why an attachment was left out, as the operator and the model are told.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Skip {
    Stale(Stale),
    Corrupt(Corrupt),
}

impl Skip {
    /// Accurate wording for the in-prompt marker: absence and integrity faults
    /// must never be described with the same sentence.
    fn phrase(&self) -> String {
        match self {
            Self::Stale(cause) => cause.phrase().to_owned(),
            Self::Corrupt(cause) => cause.phrase().to_owned(),
        }
    }

    /// Log wording; integrity faults carry the digests that disagreed.
    fn log_phrase(&self) -> String {
        match self {
            Self::Stale(cause) => cause.phrase().to_owned(),
            Self::Corrupt(cause) => cause.log_phrase(),
        }
    }

    /// Absence is a warning; an integrity fault is an error.
    fn level(&self) -> &'static str {
        match self {
            Self::Stale(_) => "warning",
            Self::Corrupt(_) => "error",
        }
    }
}

impl DroppedAttachment {
    /// The marker written into the hydrated message content, so neither the
    /// model nor a later reader can mistake the Turn for one that delivered the
    /// media.
    fn marker(&self) -> String {
        format!(
            "\n\n[tofu: {} attachment {} {} and was not sent]",
            self.kind.name(),
            self.attachment_id,
            self.cause.phrase()
        )
    }

    /// The console line for this drop.
    fn log_line(&self) -> String {
        format!(
            "tofu-engine serve: {}: dropped {} attachment {} from message {} of the provider request: it {}; the Turn continues without it",
            self.cause.level(),
            self.kind.name(),
            self.attachment_id,
            self.message_index,
            self.cause.log_phrase()
        )
    }
}

/// Charge the base64-encoded byte length of one inline video against the
/// remaining Gemini inline request budget, leaving `inline_budget` unchanged on
/// overflow or exhaustion.
fn charge_inline_video_budget(inline_budget: &mut u64, raw_size: u64) -> Result<(), Fatal> {
    let Some(encoded_size) = raw_size.div_ceil(3).checked_mul(4) else {
        return Err(Fatal::InlineBudget);
    };
    let Some(remaining) = (*inline_budget).checked_sub(encoded_size) else {
        return Err(Fatal::InlineBudget);
    };
    *inline_budget = remaining;
    Ok(())
}

fn charge_ephemeral_video(
    inline_budget: &mut u64,
    video: &VerifiedVideo,
    attachment_id: &str,
    message_index: usize,
) -> Result<(), ProviderOutcome> {
    let raw_size = u64::try_from(video.byte_len()).unwrap_or(u64::MAX);
    charge_inline_video_budget(inline_budget, raw_size)
        .map_err(|reason| refuse(MediaKind::Video, reason, message_index, attachment_id))
}

fn message_needs_hydration(message: &Message) -> bool {
    message
        .images
        .iter()
        .any(|image| !image.is_ephemeral_tool())
        || message
            .videos
            .iter()
            .any(|video| !video.is_ephemeral_tool())
}

/// Return `false` when `request` can be sent borrowed without cloning or
/// querying Knowledge: every attached image and video is an in-turn
/// `EphemeralTool` `Verified` entry and the combined inline video payload fits
/// within [`GEMINI_INLINE_VIDEO_REQUEST_BYTES`].
fn request_needs_hydration(request: &ProviderRequest) -> bool {
    let mut inline_video_budget = GEMINI_INLINE_VIDEO_REQUEST_BYTES;
    for message in &request.messages {
        if message
            .images
            .iter()
            .any(|image| !image.is_ephemeral_tool())
        {
            return true;
        }
        for video in &message.videos {
            let MessageVideo::Verified(verified) = video else {
                return true;
            };
            if !verified.is_ephemeral_tool() {
                return true;
            }
            let raw_size = u64::try_from(verified.byte_len()).unwrap_or(u64::MAX);
            if charge_inline_video_budget(&mut inline_video_budget, raw_size).is_err() {
                return true;
            }
        }
    }
    false
}

/// Replace every retained media entry in `messages` with verified bytes,
/// skipping the ones the owner's Knowledge sources no longer hold or can no
/// longer verify.
///
/// In-turn `EphemeralTool` `Verified` images pass straight through untouched
/// (preserving their cached base64 encoding with zero storage lookups or drop
/// warnings), and `EphemeralTool` `Verified` videos pass through without
/// storage lookups while still charging [`GEMINI_INLINE_VIDEO_REQUEST_BYTES`].
/// Every `Reference` (regardless of `attachmentId`, including replayed history
/// or a forged `tool_img_*` id) and every `Retained` `Verified` entry is still
/// adjudicated against Knowledge so deletion/revocation remains enforced.
///
/// A skipped reference is removed from its message, marked in that message's
/// content and returned with the cause that describes it; only
/// [`Resolution::Fatal`] still settles the Turn.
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
        if !message_needs_hydration(message) {
            if cancel.is_cancelled() {
                return Err(ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                });
            }
            for video in &message.videos {
                if let MessageVideo::Verified(verified) = video {
                    charge_ephemeral_video(
                        &mut inline_video_budget,
                        verified,
                        video.reference().attachment_id(),
                        message_index,
                    )?;
                }
            }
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
            if image.is_ephemeral_tool() {
                images.push(image.clone());
                continue;
            }
            match resolve_image(image.reference()) {
                Resolution::Ready(image) => images.push(image),
                Resolution::Stale { cause } => dropped.push(DroppedAttachment {
                    kind: MediaKind::Image,
                    attachment_id: image.reference().attachment_id().to_owned(),
                    message_index,
                    cause: Skip::Stale(cause),
                }),
                Resolution::Corrupt { cause } => dropped.push(DroppedAttachment {
                    kind: MediaKind::Image,
                    attachment_id: image.reference().attachment_id().to_owned(),
                    message_index,
                    cause: Skip::Corrupt(cause),
                }),
                Resolution::Fatal { reason } => {
                    return Err(refuse(
                        MediaKind::Image,
                        reason,
                        message_index,
                        image.reference().attachment_id(),
                    ))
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
            match video {
                MessageVideo::Verified(verified) if verified.is_ephemeral_tool() => {
                    charge_ephemeral_video(
                        &mut inline_video_budget,
                        verified,
                        video.reference().attachment_id(),
                        message_index,
                    )?;
                    videos.push(video.clone());
                    continue;
                }
                _ => {}
            }
            match resolve_video(video.reference(), &mut inline_video_budget) {
                Resolution::Ready(video) => videos.push(video),
                Resolution::Stale { cause } => dropped.push(DroppedAttachment {
                    kind: MediaKind::Video,
                    attachment_id: video.reference().attachment_id().to_owned(),
                    message_index,
                    cause: Skip::Stale(cause),
                }),
                Resolution::Corrupt { cause } => dropped.push(DroppedAttachment {
                    kind: MediaKind::Video,
                    attachment_id: video.reference().attachment_id().to_owned(),
                    message_index,
                    cause: Skip::Corrupt(cause),
                }),
                Resolution::Fatal { reason } => {
                    return Err(refuse(
                        MediaKind::Video,
                        reason,
                        message_index,
                        video.reference().attachment_id(),
                    ))
                }
            }
        }
        message.videos = videos;
    }
    for entry in &dropped {
        let line = entry.log_line();
        eprintln!("{line}");
    }
    for entry in &dropped {
        let marker = entry.marker();
        Arc::make_mut(&mut messages[entry.message_index])
            .content
            .push_str(&marker);
    }
    Ok(dropped)
}

/// Refuse the whole request: name the real reason at error level next to the
/// settlement detail the operator has always seen.
fn refuse(
    kind: MediaKind,
    reason: Fatal,
    message_index: usize,
    attachment_id: &str,
) -> ProviderOutcome {
    let detail = reason.detail(kind);
    eprintln!(
        "tofu-engine serve: error: cannot hydrate {} attachment {} in message {}: {} is not stale history ({reason:?}); settling the Turn as internal: {detail}",
        kind.name(),
        attachment_id,
        message_index,
        kind.name()
    );
    ProviderOutcome::Internal {
        detail: detail.into(),
    }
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

fn resolve_request_with<'request>(
    request: &'request ProviderRequest,
    cancel: &CancelToken,
    resolve_image: impl FnMut(&ImageReference) -> Resolution<MessageImage>,
    resolve_video: impl FnMut(&VideoReference, &mut u64) -> Resolution<MessageVideo>,
) -> Result<std::borrow::Cow<'request, ProviderRequest>, ProviderOutcome> {
    if !request_needs_hydration(request) {
        return Ok(std::borrow::Cow::Borrowed(request));
    }
    let mut hydrated = request.clone();
    // `hydrate_messages` logs every skip it reports, so the line here would
    // only repeat it.
    hydrate_messages(&mut hydrated.messages, cancel, resolve_image, resolve_video)?;
    Ok(std::borrow::Cow::Owned(hydrated))
}

impl OwnedAttachmentProvider<'_> {
    fn resolve_request<'request>(
        &self,
        request: &'request ProviderRequest,
        cancel: &CancelToken,
    ) -> Result<std::borrow::Cow<'request, ProviderRequest>, ProviderOutcome> {
        resolve_request_with(
            request,
            cancel,
            |reference| self.resolve_image(reference),
            |reference, inline_budget| self.resolve_video(reference, inline_budget),
        )
    }

    #[cfg(unix)]
    fn retained_record(&self, id: &str) -> RetainedRecord {
        retained_record(self.client, self.owner, id)
    }

    #[cfg(unix)]
    fn read_verified_source(&self, record: &Value, size: u64, digest: &str) -> Resolution<Vec<u8>> {
        let Ok(owner) = i64::try_from(self.owner) else {
            return Resolution::Fatal {
                reason: Fatal::UnaddressableOwner,
            };
        };
        let Some(stored_name) = record["stored_name"].as_str() else {
            return Resolution::Stale {
                cause: Stale::SourceMissing,
            };
        };
        let Ok(file) = tofu_knowledge_studio::knowledge::source_files::open_document_source(
            self.data_root,
            owner,
            stored_name,
        ) else {
            return Resolution::Stale {
                cause: Stale::SourceMissing,
            };
        };
        verify_source_file(file, size, digest)
    }

    #[cfg(unix)]
    fn resolve_image(&self, reference: &ImageReference) -> Resolution<MessageImage> {
        resolve_image_reference(
            reference,
            |id| self.retained_record(id),
            |record, size, digest| self.read_verified_source(record, size, digest),
        )
    }

    #[cfg(not(unix))]
    fn resolve_image(&self, _reference: &ImageReference) -> Resolution<MessageImage> {
        // A host that cannot read owned sources at all is a capability gap, not
        // a stale reference: keep it fatal instead of silently sending nothing.
        Resolution::Fatal {
            reason: Fatal::HostCannotRead,
        }
    }

    #[cfg(unix)]
    fn resolve_video(
        &self,
        reference: &VideoReference,
        inline_budget: &mut u64,
    ) -> Resolution<MessageVideo> {
        resolve_video_reference(
            reference,
            |id| self.retained_record(id),
            |record, size, digest| self.read_verified_source(record, size, digest),
            inline_budget,
        )
    }

    #[cfg(not(unix))]
    fn resolve_video(
        &self,
        _reference: &VideoReference,
        _inline_budget: &mut u64,
    ) -> Resolution<MessageVideo> {
        Resolution::Fatal {
            reason: Fatal::HostCannotRead,
        }
    }
}

/// Adjudicate one retained image reference from the authority's answer and the
/// source bytes, keeping every failure on the side of the classification it
/// belongs to. The two seams are injected so the classification itself is
/// exercised directly instead of only through a live storage client.
#[cfg(unix)]
fn resolve_image_reference(
    reference: &ImageReference,
    retained: impl FnOnce(&str) -> RetainedRecord,
    read: impl FnOnce(&Value, u64, &str) -> Resolution<Vec<u8>>,
) -> Resolution<MessageImage> {
    let id = reference.attachment_id();
    let record = match retained(id) {
        RetainedRecord::Ready(record) => record,
        RetainedRecord::Gone => {
            return Resolution::Stale {
                cause: Stale::NotRetained,
            }
        }
        RetainedRecord::Unavailable => {
            return Resolution::Fatal {
                reason: Fatal::MetadataUnavailable,
            }
        }
        RetainedRecord::ForeignOwner => {
            return Resolution::Fatal {
                reason: Fatal::ForeignOwner,
            }
        }
    };
    let Some(projection) = image_projection(id, &record) else {
        return Resolution::Stale {
            cause: Stale::NotRetained,
        };
    };
    if ImageReference::from_projection(&projection).as_ref() != Some(reference) {
        return Resolution::Stale {
            cause: Stale::ReferenceDrift,
        };
    }
    let Some(size) = projection["sizeBytes"].as_u64() else {
        return Resolution::Stale {
            cause: Stale::NotRetained,
        };
    };
    let bytes = match read(&record, size, reference.digest()) {
        Resolution::Ready(bytes) => bytes,
        Resolution::Stale { cause } => return Resolution::Stale { cause },
        Resolution::Corrupt { cause } => return Resolution::Corrupt { cause },
        Resolution::Fatal { reason } => return Resolution::Fatal { reason },
    };
    let Some(mime) = tofu_tasks::message_builder::sniff_image_mime_from_bytes(&bytes) else {
        return Resolution::Corrupt {
            cause: Corrupt::ContentMismatch,
        };
    };
    if projection["mimeType"] != mime {
        return Resolution::Corrupt {
            cause: Corrupt::ContentMismatch,
        };
    }
    Resolution::Ready(MessageImage::verified(reference.clone(), mime, bytes))
}

/// Adjudicate one retained video reference, including where the inline budget is
/// charged, for the same reasons as [`resolve_image_reference`].
#[cfg(unix)]
fn resolve_video_reference(
    reference: &VideoReference,
    retained: impl FnOnce(&str) -> RetainedRecord,
    read: impl FnOnce(&Value, u64, &str) -> Resolution<Vec<u8>>,
    inline_budget: &mut u64,
) -> Resolution<MessageVideo> {
    let id = reference.attachment_id();
    let record = match retained(id) {
        RetainedRecord::Ready(record) => record,
        RetainedRecord::Gone => {
            return Resolution::Stale {
                cause: Stale::NotRetained,
            }
        }
        RetainedRecord::Unavailable => {
            return Resolution::Fatal {
                reason: Fatal::MetadataUnavailable,
            }
        }
        RetainedRecord::ForeignOwner => {
            return Resolution::Fatal {
                reason: Fatal::ForeignOwner,
            }
        }
    };
    let Some(projection) = video_projection(id, &record) else {
        return Resolution::Stale {
            cause: Stale::NotRetained,
        };
    };
    if VideoReference::from_projection(&projection).as_ref() != Some(reference) {
        return Resolution::Stale {
            cause: Stale::ReferenceDrift,
        };
    }
    let Some(size) = projection["sizeBytes"].as_u64() else {
        return Resolution::Stale {
            cause: Stale::NotRetained,
        };
    };
    let bytes = match read(&record, size, reference.digest()) {
        Resolution::Ready(bytes) => bytes,
        Resolution::Stale { cause } => return Resolution::Stale { cause },
        Resolution::Corrupt { cause } => return Resolution::Corrupt { cause },
        Resolution::Fatal { reason } => return Resolution::Fatal { reason },
    };
    let Some(mime) = projection["mimeType"].as_str() else {
        return Resolution::Stale {
            cause: Stale::NotRetained,
        };
    };
    let Some(container) = video_container_for_mime(mime) else {
        return Resolution::Stale {
            cause: Stale::NotRetained,
        };
    };
    if sniff_video_container(&bytes) != Some(container) {
        return Resolution::Corrupt {
            cause: Corrupt::ContentMismatch,
        };
    }
    // Charge the inline budget only for a video that will actually be sent, so a
    // skipped one never starves the next.
    if let Err(reason) = charge_inline_video_budget(inline_budget, size) {
        return Resolution::Fatal { reason };
    }
    Resolution::Ready(MessageVideo::verified(
        reference.clone(),
        mime.into(),
        bytes,
    ))
}

/// Compare one source file with the retained size and digest, keeping an
/// integrity fault apart from an unreadable file.
#[cfg(unix)]
fn verify_source_file(file: std::fs::File, size: u64, digest: &str) -> Resolution<Vec<u8>> {
    let Ok(metadata) = file.metadata() else {
        return Resolution::Stale {
            cause: Stale::SourceMissing,
        };
    };
    let actual_size = metadata.len();
    let mut bytes = Vec::new();
    if file
        .take(size.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Resolution::Stale {
            cause: Stale::SourceMissing,
        };
    }
    let actual_digest = format!("{:x}", Sha256::digest(&bytes));
    if actual_size != size
        || u64::try_from(bytes.len()).ok() != Some(size)
        || actual_digest != digest
    {
        return Resolution::Corrupt {
            cause: Corrupt::DigestMismatch {
                expected_digest: digest.to_owned(),
                expected_size: size,
                actual_digest,
                actual_size,
                hashed_bytes: bytes.len() as u64,
            },
        };
    }
    Resolution::Ready(bytes)
}

/// Verified image files materialized into a private attempt-scoped directory
/// for external runtimes that read local image paths (e.g. Codex `localImage`).
/// Automatically removed on drop so no copy outlives the Turn.
pub(super) struct MaterializedLocalImages {
    dir: Option<std::path::PathBuf>,
    pub(super) paths: Vec<String>,
    pub(super) dropped_markers: Vec<String>,
}

impl Drop for MaterializedLocalImages {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(unix)]
fn image_extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    }
}

/// Verify each owned image attachment through the same Knowledge owner/scope/
/// SHA-256/MIME authority as [`OwnedAttachmentProvider`] and materialize the
/// verified bytes into a `0o700` attempt-scoped scratch directory.
#[cfg(unix)]
pub(super) fn materialize_owned_local_images(
    client: &StorageV2Client,
    owner: u64,
    data_root: &Path,
    attempt_id: &str,
    images: &[MessageImage],
    cancel: &CancelToken,
) -> Result<MaterializedLocalImages, String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    if images.is_empty() {
        return Ok(MaterializedLocalImages {
            dir: None,
            paths: Vec::new(),
            dropped_markers: Vec::new(),
        });
    }
    let owner_i64 = i64::try_from(owner).map_err(|_| {
        Fatal::UnaddressableOwner
            .detail(MediaKind::Image)
            .to_owned()
    })?;
    let safe_attempt: String = attempt_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(64)
        .collect();
    let nonce = super::random_hex(8);
    let base_dir = data_root
        .join("scratch")
        .join("ext-images")
        .join(format!("u{owner}"))
        .join(format!(
            "{}-{nonce}",
            if safe_attempt.is_empty() {
                "attempt"
            } else {
                &safe_attempt
            }
        ));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder
        .create(&base_dir)
        .map_err(|e| format!("failed to prepare local image staging directory: {e}"))?;

    let mut out = MaterializedLocalImages {
        dir: Some(base_dir.clone()),
        paths: Vec::with_capacity(images.len()),
        dropped_markers: Vec::new(),
    };
    for (idx, image) in images.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err("cancelled while resolving image attachments".to_owned());
        }
        let verified = if image.is_ephemeral_tool() {
            image.clone()
        } else {
            match resolve_image_reference(
                image.reference(),
                |id| retained_record(client, owner, id),
                |record, size, digest| {
                    let Some(stored_name) = record["stored_name"].as_str() else {
                        return Resolution::Stale {
                            cause: Stale::SourceMissing,
                        };
                    };
                    let Ok(file) =
                        tofu_knowledge_studio::knowledge::source_files::open_document_source(
                            data_root,
                            owner_i64,
                            stored_name,
                        )
                    else {
                        return Resolution::Stale {
                            cause: Stale::SourceMissing,
                        };
                    };
                    verify_source_file(file, size, digest)
                },
            ) {
                Resolution::Ready(img) => img,
                Resolution::Stale { cause } => {
                    let dropped = DroppedAttachment {
                        kind: MediaKind::Image,
                        attachment_id: image.reference().attachment_id().to_owned(),
                        message_index: 0,
                        cause: Skip::Stale(cause),
                    };
                    eprintln!("{}", dropped.log_line());
                    out.dropped_markers.push(dropped.marker());
                    continue;
                }
                Resolution::Corrupt { cause } => {
                    let dropped = DroppedAttachment {
                        kind: MediaKind::Image,
                        attachment_id: image.reference().attachment_id().to_owned(),
                        message_index: 0,
                        cause: Skip::Corrupt(cause),
                    };
                    eprintln!("{}", dropped.log_line());
                    out.dropped_markers.push(dropped.marker());
                    continue;
                }
                Resolution::Fatal { reason } => {
                    return Err(reason.detail(MediaKind::Image).to_owned());
                }
            }
        };
        let Some(bytes) = verified.bytes() else {
            continue;
        };
        let ext = image_extension_for_mime(verified.mime().unwrap_or("image/png"));
        let file_path = base_dir.join(format!("img_{idx}.{ext}"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file_path)
            .map_err(|e| format!("failed to write staged local image: {e}"))?;
        file.write_all(bytes)
            .map_err(|e| format!("failed to write staged local image bytes: {e}"))?;
        if let Some(path_str) = file_path.to_str() {
            out.paths.push(path_str.to_owned());
        }
    }
    Ok(out)
}

#[cfg(not(unix))]
pub(super) fn materialize_owned_local_images(
    _client: &StorageV2Client,
    _owner: u64,
    _data_root: &Path,
    _attempt_id: &str,
    images: &[MessageImage],
    _cancel: &CancelToken,
) -> Result<MaterializedLocalImages, String> {
    if images.is_empty() {
        return Ok(MaterializedLocalImages {
            dir: None,
            paths: Vec::new(),
            dropped_markers: Vec::new(),
        });
    }
    Err(Fatal::HostCannotRead.detail(MediaKind::Image).to_owned())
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
    use tofu_storage_client::ClientConfig;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";
    const VIDEO: &[u8] = b"\0\0\0\x20ftypisom";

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

    fn message_with_images(images: Vec<ImageReference>) -> Vec<Arc<Message>> {
        let mut message = Message::text(Role::User, "look at these images");
        message.images = images.into_iter().map(MessageImage::Reference).collect();
        vec![Arc::new(message)]
    }

    fn message_with_videos(videos: Vec<VideoReference>) -> Vec<Arc<Message>> {
        let mut message = Message::text(Role::User, "look at this clip");
        message.videos = videos.into_iter().map(MessageVideo::Reference).collect();
        vec![Arc::new(message)]
    }

    /// Hydrate with every image resolving to `image` and every video to `video`.
    fn hydrate_with(
        messages: &mut [Arc<Message>],
        image: impl FnMut(&ImageReference) -> Resolution<MessageImage>,
        video: impl FnMut(&VideoReference, &mut u64) -> Resolution<MessageVideo>,
    ) -> Result<Vec<DroppedAttachment>, ProviderOutcome> {
        hydrate_messages(messages, &CancelToken::new(), image, video)
    }

    fn skip(cause: Skip) -> Resolution<MessageImage> {
        match cause {
            Skip::Stale(cause) => Resolution::Stale { cause },
            Skip::Corrupt(cause) => Resolution::Corrupt { cause },
        }
    }

    fn digest_mismatch() -> Corrupt {
        Corrupt::DigestMismatch {
            expected_digest: "b".repeat(64),
            expected_size: 4,
            actual_digest: "d".repeat(64),
            actual_size: 9,
            hashed_bytes: 5,
        }
    }

    // ---- stale references: skipped, each with truthful wording -------------

    /// A row the owner no longer retains must not settle the whole Turn: the
    /// verified sibling is still sent and the skip is visible in the request.
    #[test]
    fn a_stale_row_is_skipped_and_the_good_image_still_reaches_the_wire() {
        let good = image_reference("good-image");
        let stale = image_reference("stale-image");
        let mut messages = message_with_images(vec![stale.clone(), good.clone()]);
        let dropped = hydrate_with(
            &mut messages,
            |reference| {
                if reference == &good {
                    Resolution::Ready(verified_image(reference))
                } else {
                    Resolution::Stale {
                        cause: Stale::NotRetained,
                    }
                }
            },
            |_reference, _budget| Resolution::Stale {
                cause: Stale::NotRetained,
            },
        )
        .expect("a stale image must not settle the Turn as internal");
        assert_eq!(
            dropped,
            vec![DroppedAttachment {
                kind: MediaKind::Image,
                attachment_id: stale.attachment_id().to_owned(),
                message_index: 0,
                cause: Skip::Stale(Stale::NotRetained),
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
            message
                .content
                .contains("[tofu: image attachment stale-image is no longer available in the owner's Knowledge sources and was not sent]"),
            "the skip must be visible and truthfully worded in the hydrated request: {}",
            message.content
        );
        assert!(
            !message.content.contains("good-image"),
            "a delivered image must not be marked as dropped: {}",
            message.content
        );
        assert!(
            dropped[0]
                .log_line()
                .starts_with("tofu-engine serve: warning: dropped image attachment stale-image"),
            "absence is a warning naming the id: {}",
            dropped[0].log_line()
        );
    }

    /// A row rewritten under the same id is a different cause than absence, and
    /// the marker must say so.
    #[test]
    fn a_reference_drift_is_skipped_with_its_own_wording() {
        let mut messages = message_with_images(vec![image_reference("drifted-image")]);
        let dropped = hydrate_with(
            &mut messages,
            |_reference| Resolution::Stale {
                cause: Stale::ReferenceDrift,
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect("reference drift must not settle the Turn as internal");
        assert_eq!(
            messages[0].content,
            "look at these images\n\n[tofu: image attachment drifted-image no longer matches the reference the Turn retained and was not sent]"
        );
        assert!(!dropped[0].log_line().contains("no longer available"));
    }

    /// The row survives but its source file is gone: skipped, and named as such.
    #[test]
    fn a_missing_source_file_is_skipped_with_its_own_wording() {
        let mut messages = message_with_images(vec![image_reference("sourceless-image")]);
        hydrate_with(
            &mut messages,
            |_reference| Resolution::Stale {
                cause: Stale::SourceMissing,
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect("a missing source file must not settle the Turn as internal");
        assert_eq!(
            messages[0].content,
            "look at these images\n\n[tofu: image attachment sourceless-image source file is gone from the owner's Knowledge sources and was not sent]"
        );
    }

    /// Defined behaviour when every attachment is stale: proceed with none,
    /// still no `internal`, and every stale id is recorded.
    #[test]
    fn a_request_whose_every_image_is_stale_proceeds_with_no_image() {
        let mut messages = message_with_images(vec![
            image_reference("gone-one"),
            image_reference("gone-two"),
        ]);
        let dropped = hydrate_with(
            &mut messages,
            |_reference| Resolution::Stale {
                cause: Stale::NotRetained,
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect("an all-stale request must not settle the Turn as internal");
        assert_eq!(
            dropped
                .iter()
                .map(|entry| entry.attachment_id.as_str())
                .collect::<Vec<_>>(),
            vec!["gone-one", "gone-two"]
        );
        assert!(messages[0].images.is_empty());
        assert!(messages[0].videos.is_empty());
        assert!(
            messages[0].content.contains("gone-one") && messages[0].content.contains("gone-two"),
            "every skipped id must be named in the hydrated request: {}",
            messages[0].content
        );
    }

    /// The same stale branch exists for videos in this hydration path.
    #[test]
    fn a_stale_video_is_skipped_like_a_stale_image() {
        let mut messages = message_with_videos(vec![video_reference("stale-video")]);
        let dropped = hydrate_with(
            &mut messages,
            |_reference| unreachable!("no images"),
            |_reference, _budget| Resolution::Stale {
                cause: Stale::NotRetained,
            },
        )
        .expect("a stale video must not settle the Turn as internal");
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].kind, MediaKind::Video);
        assert_eq!(dropped[0].attachment_id, "stale-video");
        assert!(messages[0].videos.is_empty());
        assert!(messages[0].content.contains("video attachment stale-video"));
    }

    // ---- corrupt bytes: skipped, reported as an integrity fault ------------

    /// Verified-then-changed bytes are not absence: the Turn proceeds, but the
    /// marker and the log both call it a verification failure and the log names
    /// the expected and observed digests.
    #[test]
    fn corrupt_bytes_are_skipped_and_reported_as_an_integrity_fault() {
        let mut messages = message_with_images(vec![image_reference("rotten-image")]);
        let dropped = hydrate_with(
            &mut messages,
            |_reference| Resolution::Corrupt {
                cause: digest_mismatch(),
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect("corrupt bytes must not settle the Turn as internal");
        assert_eq!(
            messages[0].content,
            "look at these images\n\n[tofu: image attachment rotten-image failed verification (digest mismatch) and was not sent]"
        );
        let log = dropped[0].log_line();
        assert!(
            log.starts_with("tofu-engine serve: error: dropped image attachment rotten-image"),
            "an integrity fault is an error, not a warning: {log}"
        );
        assert!(
            log.contains(&format!(
                "expected sha256 {} / 4 bytes, got sha256 {} over the first 5 bytes of a 9 byte file",
                "b".repeat(64),
                "d".repeat(64)
            )),
            "the log must name both digests and say how much was hashed: {log}"
        );
        assert!(
            !log.contains("no longer available"),
            "corruption must never be reported as absence: {log}"
        );
    }

    /// Bytes that are not the media type the row claims are also an integrity
    /// fault, not absence.
    #[test]
    fn mismatched_content_is_skipped_and_not_called_absent() {
        let mut messages = message_with_videos(vec![video_reference("not-a-video")]);
        let dropped = hydrate_with(
            &mut messages,
            |_reference| unreachable!("no images"),
            |_reference, _budget| Resolution::Corrupt {
                cause: Corrupt::ContentMismatch,
            },
        )
        .expect("a content mismatch must not settle the Turn as internal");
        assert_eq!(
            messages[0].content,
            "look at this clip\n\n[tofu: video attachment not-a-video failed verification (content mismatch) and was not sent]"
        );
        assert!(!dropped[0].log_line().contains("no longer available"));
    }

    /// Every cause must describe itself; only real absence may say "no longer
    /// available", and only integrity faults may say "error".
    #[test]
    fn each_cause_describes_itself_truthfully() {
        let causes = [
            Skip::Stale(Stale::NotRetained),
            Skip::Stale(Stale::ReferenceDrift),
            Skip::Stale(Stale::SourceMissing),
            Skip::Corrupt(digest_mismatch()),
            Skip::Corrupt(Corrupt::ContentMismatch),
        ];
        let mut phrases = Vec::new();
        for cause in &causes {
            let entry = DroppedAttachment {
                kind: MediaKind::Image,
                attachment_id: "att-1".into(),
                message_index: 0,
                cause: cause.clone(),
            };
            let absent = cause.phrase().contains("no longer available");
            assert_eq!(
                absent,
                matches!(cause, Skip::Stale(Stale::NotRetained)),
                "only an unrereable row may be called absent: {cause:?}"
            );
            assert_eq!(
                entry.log_line().contains(": error: "),
                matches!(cause, Skip::Corrupt(_)),
                "only integrity faults log at error level: {}",
                entry.log_line()
            );
            assert!(
                entry.marker().contains("attachment att-1")
                    && entry.marker().contains("was not sent"),
                "every marker names the attachment and states it was not sent: {}",
                entry.marker()
            );
            phrases.push(cause.phrase());
        }
        let mut distinct = phrases.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(
            distinct.len(),
            phrases.len(),
            "causes must not share wording: {phrases:?}"
        );
    }

    // ---- fatal reasons: the Turn must still settle ---------------------------

    /// An owner-identity invariant breach is not staleness: it must abort.
    #[test]
    fn a_foreign_owner_still_settles_the_turn() {
        let mut messages = message_with_images(vec![image_reference("other-owners-image")]);
        let outcome = hydrate_with(
            &mut messages,
            |_reference| Resolution::Fatal {
                reason: Fatal::ForeignOwner,
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect_err("an owner-identity breach must settle the Turn");
        assert_eq!(
            outcome,
            ProviderOutcome::Internal {
                detail: "A submitted image is no longer available in the owner's Knowledge sources"
                    .into(),
            },
            "the settlement detail must stay the pre-skip one"
        );
    }

    /// An unanswerable metadata query is a transport fault a later attempt may
    /// answer, not absence: it must abort rather than look permanent.
    #[test]
    fn an_unanswerable_metadata_query_still_settles_the_turn() {
        let mut images = message_with_images(vec![image_reference("image-1")]);
        let outcome = hydrate_with(
            &mut images,
            |_reference| Resolution::Fatal {
                reason: Fatal::MetadataUnavailable,
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect_err("an unanswerable metadata query must settle the Turn");
        assert_eq!(
            outcome,
            ProviderOutcome::Internal {
                detail: "A submitted image is no longer available in the owner's Knowledge sources"
                    .into(),
            }
        );

        let mut videos = message_with_videos(vec![video_reference("video-1")]);
        let outcome = hydrate_with(
            &mut videos,
            |_reference| unreachable!("no images"),
            |_reference, _budget| Resolution::Fatal {
                reason: Fatal::MetadataUnavailable,
            },
        )
        .expect_err("an unanswerable metadata query must settle the Turn");
        assert_eq!(
            outcome,
            ProviderOutcome::Internal {
                detail: "A submitted video is no longer available in the owner's Knowledge sources"
                    .into(),
            }
        );
    }

    /// A video that is present but cannot fit the provider inline budget is not
    /// staleness: the request genuinely cannot be carried, so it stays fatal.
    #[test]
    fn a_video_that_cannot_fit_the_inline_budget_still_settles_the_turn() {
        let mut messages = message_with_videos(vec![video_reference("huge-video")]);
        let outcome = hydrate_with(
            &mut messages,
            |_reference| unreachable!("no images"),
            |_reference, _budget| Resolution::Fatal {
                reason: Fatal::InlineBudget,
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

    /// A host that cannot read owned sources is a capability gap, not staleness.
    #[test]
    fn a_host_that_cannot_read_sources_still_settles_the_turn() {
        let mut images = message_with_images(vec![image_reference("image-1")]);
        let outcome = hydrate_with(
            &mut images,
            |_reference| Resolution::Fatal {
                reason: Fatal::HostCannotRead,
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect_err("a host capability gap must settle the Turn");
        assert_eq!(
            outcome,
            ProviderOutcome::Internal {
                detail: "The current execution host cannot read owned images".into(),
            }
        );

        let mut videos = message_with_videos(vec![video_reference("video-1")]);
        let outcome = hydrate_with(
            &mut videos,
            |_reference| unreachable!("no images"),
            |_reference, _budget| Resolution::Fatal {
                reason: Fatal::HostCannotRead,
            },
        )
        .expect_err("a host capability gap must settle the Turn");
        assert_eq!(
            outcome,
            ProviderOutcome::Internal {
                detail: "The current execution host cannot read owned videos".into(),
            }
        );
    }

    // ---- invariants of the hydration loop itself ----------------------------

    /// A skipped video must not starve the next one of inline budget.
    #[test]
    fn a_skipped_video_leaves_the_inline_budget_untouched() {
        let skipped = video_reference("skipped-video");
        let good = video_reference("good-video");
        let mut messages = message_with_videos(vec![skipped, good.clone()]);
        let mut budgets = Vec::new();
        let dropped = hydrate_with(
            &mut messages,
            |_reference| unreachable!("no images"),
            |reference, budget| {
                budgets.push(*budget);
                if reference == &good {
                    *budget -= 1;
                }
                if reference == &good {
                    Resolution::Ready(MessageVideo::verified(
                        reference.clone(),
                        "video/mp4".into(),
                        b"ftyp".to_vec(),
                    ))
                } else {
                    Resolution::Stale {
                        cause: Stale::NotRetained,
                    }
                }
            },
        )
        .expect("a skipped video must not settle the Turn");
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

    /// Hydration works on copies: the session history that shares these `Arc`s
    /// must keep its references, so a retried or re-hydrated request cannot
    /// accumulate markers or lose the media it still holds.
    #[test]
    fn hydration_leaves_the_shared_history_untouched() {
        let stale = image_reference("stale-image");
        let mut messages = message_with_images(vec![stale.clone()]);
        let history = messages[0].clone();
        hydrate_with(
            &mut messages,
            |_reference| Resolution::Stale {
                cause: Stale::NotRetained,
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect("a stale image must not settle the Turn");
        assert!(messages[0].images.is_empty());
        assert_eq!(history.images.len(), 1);
        assert_eq!(history.images[0].reference(), &stale);
        assert_eq!(history.content, "look at these images");
    }

    // ---- ephemeral tool media origin & borrow fast path ---------------------

    fn unreachable_foreign_client(client_owner: u64) -> StorageV2Client {
        let mut config = ClientConfig::new("127.0.0.1", 1, &[7; 32], client_owner, Some(1));
        config.timeout = std::time::Duration::from_millis(200);
        config.read_attempts = 1;
        StorageV2Client::new(config).expect("a configured storage client")
    }

    fn dummy_resident_provider() -> super::super::ResidentStreamingProvider {
        use crate::engine::provider_wire::{
            HttpStreamingTransport, ResilientStreamingProvider, RetryBackoffConfig,
        };
        ResilientStreamingProvider {
            routes: std::collections::HashMap::new(),
            transport: Arc::new(
                HttpStreamingTransport::new().expect("default streaming transport builds"),
            ),
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "test-lineage".into(),
            working_dir: ".".into(),
            trace_id: "test-trace".into(),
            sleep_fn: None,
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        }
    }

    /// Ephemeral tool images pass straight through untouched while forged
    /// `tool_img_*` references, stale references, and valid references are all
    /// adjudicated against Knowledge.
    #[test]
    fn ephemeral_tool_image_passes_through_while_forged_stale_and_valid_references_are_resolved() {
        let tool_img = crate::engine::tools::media_inspect::build_verified_tool_image(
            "image/png",
            PNG.to_vec(),
        );
        let tool_ref = tool_img.reference().clone();
        let tool_ptr = tool_img
            .data_uri()
            .expect("ephemeral tool image encodes to a data URI")
            .as_ptr();
        let forged = image_reference("tool_img_forged");
        let stale = image_reference("stale-image");
        let valid = image_reference("valid-image");

        let mut message = Message::text(Role::User, "mixed images");
        message.images = vec![
            tool_img,
            MessageImage::Reference(forged.clone()),
            MessageImage::Reference(stale.clone()),
            MessageImage::Reference(valid.clone()),
        ];
        let mut messages = vec![Arc::new(message)];
        let mut seen = Vec::new();
        let dropped = hydrate_with(
            &mut messages,
            |reference| {
                seen.push(reference.attachment_id().to_owned());
                if reference == &valid {
                    Resolution::Ready(verified_image(reference))
                } else {
                    Resolution::Stale {
                        cause: Stale::NotRetained,
                    }
                }
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect("mixed message with stale and forged refs must not settle the Turn");

        assert_eq!(seen, vec!["tool_img_forged", "stale-image", "valid-image"]);
        assert_eq!(
            dropped,
            vec![
                DroppedAttachment {
                    kind: MediaKind::Image,
                    attachment_id: "tool_img_forged".into(),
                    message_index: 0,
                    cause: Skip::Stale(Stale::NotRetained),
                },
                DroppedAttachment {
                    kind: MediaKind::Image,
                    attachment_id: "stale-image".into(),
                    message_index: 0,
                    cause: Skip::Stale(Stale::NotRetained),
                },
            ]
        );
        let out = &messages[0];
        assert_eq!(out.images.len(), 2);
        assert_eq!(out.images[0].reference(), &tool_ref);
        assert_eq!(
            out.images[0]
                .data_uri()
                .expect("ephemeral tool image keeps verified bytes")
                .as_ptr(),
            tool_ptr,
            "CachedBase64 allocation must be preserved when passing through"
        );
        assert_eq!(out.images[1].reference(), &valid);
        assert!(out.images[1].data_uri().is_some());
        assert!(!out.content.contains(tool_ref.attachment_id()));
        assert!(out.content.contains("tool_img_forged"));
        assert!(out.content.contains("stale-image"));
        assert!(!out.content.contains("valid-image"));
    }

    /// Pre-verified images constructed with the default `Retained` origin (even
    /// if their attachment id starts with `tool_img_`) must still be re-verified
    /// and dropped when gone from Knowledge.
    #[test]
    fn retained_verified_image_is_still_reverified_and_dropped_when_gone() {
        let retained = image_reference("retained-image");
        let prefixed = image_reference("tool_img_retained_id");
        let mut message = Message::text(Role::User, "retained verified");
        message.images = vec![verified_image(&retained), verified_image(&prefixed)];
        let mut messages = vec![Arc::new(message)];
        let mut seen = Vec::new();
        let dropped = hydrate_with(
            &mut messages,
            |reference| {
                seen.push(reference.attachment_id().to_owned());
                Resolution::Stale {
                    cause: Stale::NotRetained,
                }
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect("gone retained verified images must be skipped, not fatal");

        assert_eq!(seen, vec!["retained-image", "tool_img_retained_id"]);
        assert_eq!(dropped.len(), 2);
        assert!(messages[0].images.is_empty());
    }

    /// `OwnedAttachmentProvider::resolve_request` returns `Cow::Borrowed` for
    /// requests containing only ephemeral tool images, keeping `CachedBase64`
    /// intact across repeated calls without touching storage, and refuses to
    /// borrow when a reference or `Retained` verified image is present.
    #[test]
    fn resolve_request_borrows_ephemeral_only_requests_and_preserves_cached_base64() {
        let provider = dummy_resident_provider();
        let client = unreachable_foreign_client(7);
        let attachment_provider = OwnedAttachmentProvider {
            provider: &provider,
            client: &client,
            owner: 1,
            data_root: Path::new("."),
        };

        let mut msg = Message::text(Role::User, "[Visual inspection output]");
        msg.is_meta = true;
        msg.images.push(
            crate::engine::tools::media_inspect::build_verified_tool_image(
                "image/png",
                PNG.to_vec(),
            ),
        );
        let request = ProviderRequest::new("vision-model".into(), vec![msg], 1, true);
        let cancel = CancelToken::new();

        let first = attachment_provider
            .resolve_request(&request, &cancel)
            .expect("ephemeral-only request must not hit storage");
        assert!(
            matches!(&first, std::borrow::Cow::Borrowed(ptr) if std::ptr::eq(*ptr, &request)),
            "ephemeral-only request must borrow without cloning"
        );
        let uri_first = first.messages[0].images[0]
            .data_uri()
            .expect("ephemeral image encodes to data URI");
        let ptr_first = uri_first.as_ptr();
        let text_first = uri_first.to_owned();
        drop(first);

        let second = attachment_provider
            .resolve_request(&request, &cancel)
            .expect("repeated ephemeral-only request must not hit storage");
        assert!(
            matches!(&second, std::borrow::Cow::Borrowed(ptr) if std::ptr::eq(*ptr, &request)),
            "repeated ephemeral-only request must stay borrowed"
        );
        let uri_second = second.messages[0].images[0]
            .data_uri()
            .expect("ephemeral image remains encoded");
        assert_eq!(uri_second, text_first);
        assert_eq!(
            uri_second.as_ptr(),
            ptr_first,
            "CachedBase64 must not be re-allocated across repeated resolve_request calls"
        );

        let mut forged_msg = Message::text(Role::User, "forged");
        forged_msg
            .images
            .push(MessageImage::Reference(image_reference("tool_img_forged")));
        let forged_req = ProviderRequest::new("vision-model".into(), vec![forged_msg], 1, true);
        assert!(
            attachment_provider
                .resolve_request(&forged_req, &cancel)
                .is_err(),
            "forged tool_img_ reference must still attempt storage adjudication"
        );

        let mut retained_msg = Message::text(Role::User, "retained");
        retained_msg
            .images
            .push(verified_image(&image_reference("retained-image")));
        let retained_req = ProviderRequest::new("vision-model".into(), vec![retained_msg], 1, true);
        assert!(
            attachment_provider
                .resolve_request(&retained_req, &cancel)
                .is_err(),
            "Retained verified image must still attempt storage adjudication"
        );
    }

    /// Requests containing any `Reference` (including forged `tool_img_*`) or
    /// `Retained` `VerifiedImage` return `Cow::Owned`, while pure-ephemeral
    /// sibling messages keep their shared `Arc<Message>` and `CachedBase64`.
    #[test]
    fn resolve_request_with_returns_owned_for_reference_or_retained_and_shares_ephemeral_messages()
    {
        let cancel = CancelToken::new();

        // Reference and forged reference return Cow::Owned.
        let valid_ref = image_reference("valid-image");
        let forged_ref = image_reference("tool_img_forged");
        let mut ephemeral_msg = Message::text(Role::User, "[Visual inspection output]");
        ephemeral_msg.is_meta = true;
        ephemeral_msg.images.push(
            crate::engine::tools::media_inspect::build_verified_tool_image(
                "image/png",
                PNG.to_vec(),
            ),
        );
        let mut ref_msg = Message::text(Role::User, "user attachment");
        ref_msg.images = vec![
            MessageImage::Reference(valid_ref.clone()),
            MessageImage::Reference(forged_ref.clone()),
        ];
        let request =
            ProviderRequest::new("vision-model".into(), vec![ephemeral_msg, ref_msg], 1, true);

        let mut seen = Vec::new();
        let resolved = resolve_request_with(
            &request,
            &cancel,
            |reference| {
                seen.push(reference.attachment_id().to_owned());
                if reference == &valid_ref {
                    Resolution::Ready(verified_image(reference))
                } else {
                    Resolution::Stale {
                        cause: Stale::NotRetained,
                    }
                }
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect("forged stale reference is skipped");
        let std::borrow::Cow::Owned(owned) = resolved else {
            panic!("request containing a Reference must return Cow::Owned");
        };
        assert_eq!(seen, vec!["valid-image", "tool_img_forged"]);
        assert!(
            Arc::ptr_eq(&owned.messages[0], &request.messages[0]),
            "pure-ephemeral sibling message must not be cloned by Arc::make_mut"
        );
        assert_eq!(owned.messages[1].images.len(), 1);
        assert_eq!(owned.messages[1].images[0].reference(), &valid_ref);

        // Encoding the ephemeral image on the first owned request populates the
        // shared Arc<Message> cache for the next round.
        let first_ptr = owned.messages[0].images[0]
            .data_uri()
            .expect("ephemeral image encodes")
            .as_ptr();
        drop(owned);
        let second = resolve_request_with(
            &request,
            &cancel,
            |reference| {
                if reference == &valid_ref {
                    Resolution::Ready(verified_image(reference))
                } else {
                    Resolution::Stale {
                        cause: Stale::NotRetained,
                    }
                }
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect("second round succeeds");
        assert_eq!(
            second.messages[0].images[0]
                .data_uri()
                .expect("ephemeral image remains encoded")
                .as_ptr(),
            first_ptr,
            "pure-ephemeral sibling message must reuse the same CachedBase64 allocation"
        );

        // Retained VerifiedImage also returns Cow::Owned and re-verifies.
        let retained_ref = image_reference("retained-verified");
        let mut retained_msg = Message::text(Role::User, "retained");
        retained_msg.images.push(verified_image(&retained_ref));
        let retained_req = ProviderRequest::new("vision-model".into(), vec![retained_msg], 2, true);
        let mut retained_seen = Vec::new();
        let retained_out = resolve_request_with(
            &retained_req,
            &cancel,
            |reference| {
                retained_seen.push(reference.attachment_id().to_owned());
                Resolution::Ready(verified_image(reference))
            },
            |_reference, _budget| unreachable!("no videos"),
        )
        .expect("retained verified image re-verifies");
        assert!(
            matches!(retained_out, std::borrow::Cow::Owned(_)),
            "request containing a Retained VerifiedImage must return Cow::Owned"
        );
        assert_eq!(retained_seen, vec!["retained-verified"]);
    }

    /// `Retained` verified videos are still re-verified, while `EphemeralTool`
    /// videos skip storage lookups, preserve their cached base64 payload, borrow
    /// when within `GEMINI_INLINE_VIDEO_REQUEST_BYTES`, decrement the shared
    /// budget for subsequent retained videos, and fail with `InlineBudget` when
    /// one or more ephemeral videos exceed the limit.
    #[test]
    fn retained_verified_video_is_still_reverified_and_ephemeral_video_honors_inline_budget() {
        let cancel = CancelToken::new();

        // Retained VerifiedVideo must still be re-verified.
        let retained_ref = video_reference("retained-video");
        let mut retained_msg = Message::text(Role::User, "watch");
        retained_msg.videos.push(MessageVideo::verified(
            retained_ref.clone(),
            "video/mp4".into(),
            VIDEO.to_vec(),
        ));
        let mut retained_messages = vec![Arc::new(retained_msg)];
        let mut seen = Vec::new();
        let dropped = hydrate_with(
            &mut retained_messages,
            |_reference| unreachable!("no images"),
            |reference, _budget| {
                seen.push(reference.attachment_id().to_owned());
                Resolution::Stale {
                    cause: Stale::NotRetained,
                }
            },
        )
        .expect("gone retained video is skipped");
        assert_eq!(seen, vec!["retained-video"]);
        assert_eq!(dropped.len(), 1);
        assert!(retained_messages[0].videos.is_empty());

        // Small ephemeral tool video borrows without calling storage and
        // preserves CachedBase64 across resolve_request calls.
        let provider = dummy_resident_provider();
        let client = unreachable_foreign_client(7);
        let attachment_provider = OwnedAttachmentProvider {
            provider: &provider,
            client: &client,
            owner: 1,
            data_root: Path::new("."),
        };
        let small_ref = video_reference("tool-vid-small");
        let mut small_msg = Message::text(Role::User, "clip");
        small_msg.videos.push(MessageVideo::verified_ephemeral_tool(
            small_ref.clone(),
            "video/mp4".into(),
            VIDEO.to_vec(),
        ));
        let small_req = ProviderRequest::new("gemini".into(), vec![small_msg], 1, true);
        let borrowed = attachment_provider
            .resolve_request(&small_req, &cancel)
            .expect("within-budget ephemeral video borrows without touching storage");
        assert!(matches!(
            &borrowed,
            std::borrow::Cow::Borrowed(ptr) if std::ptr::eq(*ptr, &small_req)
        ));
        let b64_ptr = borrowed.messages[0].videos[0]
            .inline_data()
            .expect("ephemeral video encodes")
            .1
            .as_ptr();
        drop(borrowed);
        let borrowed_again = attachment_provider
            .resolve_request(&small_req, &cancel)
            .expect("repeated borrow succeeds");
        assert_eq!(
            borrowed_again.messages[0].videos[0]
                .inline_data()
                .expect("ephemeral video stays encoded")
                .1
                .as_ptr(),
            b64_ptr
        );

        // Ephemeral video decrements the remaining budget seen by a subsequent
        // retained video reference, without calling resolve_video for itself.
        let retained_after = video_reference("retained-after");
        let mut mixed_msg = Message::text(Role::User, "two clips");
        mixed_msg.videos = vec![
            MessageVideo::verified_ephemeral_tool(
                small_ref.clone(),
                "video/mp4".into(),
                VIDEO.to_vec(),
            ),
            MessageVideo::Reference(retained_after.clone()),
        ];
        let mut mixed_messages = vec![Arc::new(mixed_msg)];
        let mut observed_budget = None;
        let expected_remaining =
            GEMINI_INLINE_VIDEO_REQUEST_BYTES - (VIDEO.len() as u64).div_ceil(3) * 4;
        hydrate_with(
            &mut mixed_messages,
            |_reference| unreachable!("no images"),
            |reference, budget| {
                assert_eq!(reference, &retained_after);
                observed_budget = Some(*budget);
                Resolution::Ready(MessageVideo::verified(
                    reference.clone(),
                    "video/mp4".into(),
                    VIDEO.to_vec(),
                ))
            },
        )
        .expect("mixed ephemeral + retained video within budget succeeds");
        assert_eq!(observed_budget, Some(expected_remaining));
        assert_eq!(mixed_messages[0].videos.len(), 2);

        // Exact boundary (15_000_000 raw -> 20_000_000 base64 bytes) borrows.
        let exact_raw = (GEMINI_INLINE_VIDEO_REQUEST_BYTES / 4 * 3) as usize;
        assert_eq!(
            (exact_raw as u64).div_ceil(3) * 4,
            GEMINI_INLINE_VIDEO_REQUEST_BYTES
        );
        let mut exact_msg = Message::text(Role::User, "exact");
        exact_msg.videos.push(MessageVideo::verified_ephemeral_tool(
            video_reference("tool-vid-exact"),
            "video/mp4".into(),
            vec![0u8; exact_raw],
        ));
        let exact_req = ProviderRequest::new("gemini".into(), vec![exact_msg], 1, true);
        assert!(matches!(
            attachment_provider.resolve_request(&exact_req, &cancel),
            Ok(std::borrow::Cow::Borrowed(_))
        ));

        // Multiple ephemeral videos that individually fit but together exceed
        // the budget must NOT borrow and must fail with InlineBudget (not
        // ForeignOwner, proving storage is never called).
        let half_plus = 8_000_000usize;
        let mut msg_a = Message::text(Role::User, "clip a");
        msg_a.videos.push(MessageVideo::verified_ephemeral_tool(
            video_reference("tool-vid-a"),
            "video/mp4".into(),
            vec![0u8; half_plus],
        ));
        let mut msg_b = Message::text(Role::User, "clip b");
        msg_b.videos.push(MessageVideo::verified_ephemeral_tool(
            video_reference("tool-vid-b"),
            "video/mp4".into(),
            vec![0u8; half_plus],
        ));
        let over_req = ProviderRequest::new("gemini".into(), vec![msg_a, msg_b], 1, true);
        let outcome = attachment_provider
            .resolve_request(&over_req, &cancel)
            .expect_err("combined ephemeral videos exceeding limit must be refused");
        assert_eq!(
            outcome,
            ProviderOutcome::Internal {
                detail: "The submitted videos exceed the Gemini inline request limit".into(),
            }
        );

        // Mixed message where an ephemeral video follows a reference and pushes
        // total over budget also fails with InlineBudget.
        let mut mixed_over = Message::text(Role::User, "mixed over");
        mixed_over.videos = vec![
            MessageVideo::Reference(video_reference("retained-big")),
            MessageVideo::verified_ephemeral_tool(
                video_reference("tool-vid-over"),
                "video/mp4".into(),
                vec![0u8; half_plus],
            ),
        ];
        let mut mixed_over_msgs = vec![Arc::new(mixed_over)];
        let mixed_outcome = hydrate_with(
            &mut mixed_over_msgs,
            |_reference| unreachable!("no images"),
            |reference, budget| {
                *budget = 100;
                Resolution::Ready(MessageVideo::verified(
                    reference.clone(),
                    "video/mp4".into(),
                    VIDEO.to_vec(),
                ))
            },
        )
        .expect_err("ephemeral video exceeding remaining budget must be refused");
        assert_eq!(
            mixed_outcome,
            ProviderOutcome::Internal {
                detail: "The submitted videos exceed the Gemini inline request limit".into(),
            }
        );

        // Overflow guard leaves budget untouched.
        let mut budget = 42;
        assert_eq!(
            charge_inline_video_budget(&mut budget, u64::MAX),
            Err(Fatal::InlineBudget)
        );
        assert_eq!(budget, 42);
    }

    #[cfg(unix)]
    mod unix_retained_tests {
        use super::*;

        /// The on-disk split itself: an unopenable file is stale, a file whose bytes
        /// disagree with the retained size/digest is corrupt (and says how).
        #[test]
        fn byte_verification_separates_a_short_file_from_a_wrong_digest() {
            let path = std::env::temp_dir().join(format!(
                "tofu-attachment-verify-{}-{:?}.bin",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::write(&path, b"not-the-retained-bytes")
                .expect("a scratch file under the test temp dir");
            let file = std::fs::File::open(&path).expect("the scratch file reopens");

            let resolution = verify_source_file(file, 4, &"b".repeat(64));
            std::fs::remove_file(&path).ok();

            let Resolution::Corrupt {
                cause:
                    Corrupt::DigestMismatch {
                        expected_size,
                        actual_size,
                        actual_digest,
                        hashed_bytes,
                        ..
                    },
            } = resolution
            else {
                panic!("changed bytes must be corrupt, not absent");
            };
            assert_eq!(expected_size, 4);
            assert_eq!(actual_size, b"not-the-retained-bytes".len() as u64);
            assert_eq!(hashed_bytes, 5, "one byte past the retained size");
            assert_eq!(actual_digest, format!("{:x}", Sha256::digest(b"not-t")));
        }

        /// The skip type maps back to the resolution it came from, so a resolver can
        /// be scripted with the same vocabulary the loop reports.
        #[test]
        fn a_scripted_skip_survives_the_resolution_boundary() {
            assert!(matches!(
                skip(Skip::Stale(Stale::ReferenceDrift)),
                Resolution::Stale {
                    cause: Stale::ReferenceDrift
                }
            ));
            assert!(matches!(
                skip(Skip::Corrupt(Corrupt::ContentMismatch)),
                Resolution::Corrupt {
                    cause: Corrupt::ContentMismatch
                }
            ));
        }

        // ---- the classifier itself: authority answer -> fatal / skip -------------

        fn image_record(id: &str) -> Value {
            json!({
                "id": id,
                "scope": "attachment",
                "stored_name": "stored-image.png",
                "size_bytes": PNG.len(),
                "name": "shot.png",
                "sha256": "b".repeat(64),
                "media_metadata_json": json!({
                    "media_kind":"image","status":"ready","mime_type":"image/png"
                })
                .to_string(),
            })
        }

        fn video_record(id: &str) -> Value {
            json!({
                "id": id,
                "scope": "attachment",
                "stored_name": "stored-clip.mp4",
                "size_bytes": VIDEO.len(),
                "name": "clip.mp4",
                "sha256": "c".repeat(64),
                "media_metadata_json": json!({
                    "media_kind":"video","status":"ready","mime_type":"video/mp4"
                })
                .to_string(),
            })
        }

        /// Drive the real classifier through the real resolver and the real loop, so
        /// a mutation anywhere on that path fails here.
        fn settle_image(
            messages: &mut [Arc<Message>],
            retained: RetainedRecord,
        ) -> Result<Vec<DroppedAttachment>, ProviderOutcome> {
            hydrate_with(
                messages,
                |reference| {
                    resolve_image_reference(
                        reference,
                        |_id| retained.clone(),
                        |_record, _size, _digest| {
                            unreachable!("no read before the row is classified")
                        },
                    )
                },
                |_reference, _budget| unreachable!("no videos"),
            )
        }

        /// The owner-identity invariant outranks whatever the authority answered: it
        /// must abort, and it must never surface as an absent attachment.
        #[test]
        fn a_foreign_owner_outranks_a_readable_row() {
            assert_eq!(
                classify_retained_record(7, 1, Ok(image_record("image-1"))),
                RetainedRecord::ForeignOwner
            );
            assert_eq!(
                classify_retained_record(7, 1, Err(())),
                RetainedRecord::ForeignOwner
            );
        }

        /// An unanswered query is a transport fault, not an absent row; only a row
        /// outside the retained scopes is absent.
        #[test]
        fn an_unanswered_query_is_not_an_absent_row() {
            assert_eq!(
                classify_retained_record(1, 1, Err(())),
                RetainedRecord::Unavailable
            );
            let mut draft = image_record("image-1");
            draft["scope"] = json!("draft");
            assert_eq!(
                classify_retained_record(1, 1, Ok(draft)),
                RetainedRecord::Gone
            );
            assert_eq!(
                classify_retained_record(1, 1, Ok(image_record("image-1"))),
                RetainedRecord::Ready(image_record("image-1"))
            );
        }

        /// The adapter that binds the pure classifier to the live client: the owner
        /// check must happen before any request leaves, and a request the authority
        /// cannot answer must stay `Unavailable` rather than becoming absence.
        #[test]
        fn the_client_adapter_checks_the_owner_before_it_asks() {
            let client = |owner: u64| {
                let mut config = ClientConfig::new("127.0.0.1", 1, &[7; 32], owner, Some(1));
                config.timeout = std::time::Duration::from_millis(200);
                config.read_attempts = 1;
                StorageV2Client::new(config).expect("a configured storage client")
            };
            assert_eq!(
                retained_record(&client(7), 1, "image-1"),
                RetainedRecord::ForeignOwner,
                "a client bound to another owner must never answer for this attempt"
            );
            assert_eq!(
                retained_record(&client(1), 1, "image-1"),
                RetainedRecord::Unavailable,
                "a client that cannot answer is not an absent row"
            );
        }

        /// Classifier -> resolver -> loop -> settlement: a foreign owner still aborts
        /// the Turn with the detail operators have always seen.
        #[test]
        fn a_foreign_owner_settles_the_turn_end_to_end() {
            let mut messages = message_with_images(vec![image_reference("image-1")]);
            let outcome = settle_image(&mut messages, RetainedRecord::ForeignOwner)
                .expect_err("a foreign owner must settle the Turn");
            assert_eq!(
                outcome,
                ProviderOutcome::Internal {
                    detail:
                        "A submitted image is no longer available in the owner's Knowledge sources"
                            .into(),
                }
            );
            assert!(
                messages[0].images.len() == 1 && messages[0].content == "look at these images",
                "a settlement must not leave a hydration marker behind"
            );
        }

        /// Same chain for the unanswerable query: a settlement, never a silent drop.
        #[test]
        fn an_unanswered_query_settles_the_turn_end_to_end() {
            let mut messages = message_with_images(vec![image_reference("image-1")]);
            let outcome = settle_image(&mut messages, RetainedRecord::Unavailable)
                .expect_err("an unanswerable query must settle the Turn");
            assert_eq!(
                outcome,
                ProviderOutcome::Internal {
                    detail:
                        "A submitted image is no longer available in the owner's Knowledge sources"
                            .into(),
                }
            );
        }

        /// Only the `Gone` row may become a skip on the same chain.
        #[test]
        fn a_gone_row_is_skipped_end_to_end() {
            let mut messages = message_with_images(vec![image_reference("image-1")]);
            let dropped = settle_image(&mut messages, RetainedRecord::Gone)
                .expect("a gone row must not settle the Turn");
            assert_eq!(dropped.len(), 1);
            assert_eq!(dropped[0].cause, Skip::Stale(Stale::NotRetained));
        }

        /// A row that is still retained and still matches reaches the wire, so the
        /// fatal arms above are not the whole story.
        #[test]
        fn a_retained_matching_image_reaches_the_wire() {
            let reference = image_reference("image-1");
            let resolution = resolve_image_reference(
                &reference,
                |_id| RetainedRecord::Ready(image_record("image-1")),
                |_record, size, digest| {
                    assert_eq!(size, PNG.len() as u64);
                    assert_eq!(digest, reference.digest());
                    Resolution::Ready(PNG.to_vec())
                },
            );
            let Resolution::Ready(image) = resolution else {
                panic!("a retained, matching, verified image must be sent");
            };
            assert!(image.data_uri().is_some());
        }

        /// A row rewritten under the same id is drift, and drift is a skip.
        #[test]
        fn a_row_matching_another_digest_is_drift() {
            let reference = ImageReference::from_projection(&json!({
                "kind":"image", "attachmentId":"image-1", "imageDigest":"e".repeat(64),
            }))
            .expect("a well formed retained image reference");
            assert!(matches!(
                resolve_image_reference(
                    &reference,
                    |_id| RetainedRecord::Ready(image_record("image-1")),
                    |_record, _size, _digest| unreachable!("no read for a drifted reference"),
                ),
                Resolution::Stale {
                    cause: Stale::ReferenceDrift
                }
            ));
        }

        /// A row that is no longer ready has no projection: absence, not a verdict on
        /// its bytes.
        #[test]
        fn a_row_that_is_no_longer_ready_is_absent() {
            let mut record = image_record("image-1");
            record["media_metadata_json"] = Value::String(
                json!({"media_kind":"image","status":"pending","mime_type":"image/png"})
                    .to_string(),
            );
            assert!(matches!(
                resolve_image_reference(
                    &image_reference("image-1"),
                    |_id| RetainedRecord::Ready(record),
                    |_record, _size, _digest| unreachable!("no read without a projection"),
                ),
                Resolution::Stale {
                    cause: Stale::NotRetained
                }
            ));
        }

        /// Whatever the read decides travels through unchanged: the resolver must not
        /// relabel a fault as absence on its way out.
        #[test]
        fn a_read_fault_keeps_its_own_classification() {
            let reference = image_reference("image-1");
            let cases = [
                Resolution::Stale {
                    cause: Stale::SourceMissing,
                },
                Resolution::Corrupt {
                    cause: digest_mismatch(),
                },
                Resolution::Fatal {
                    reason: Fatal::HostCannotRead,
                },
            ];
            for case in cases {
                let expected = match &case {
                    Resolution::Stale { cause } => Resolution::Stale { cause: *cause },
                    Resolution::Corrupt { cause } => Resolution::Corrupt {
                        cause: cause.clone(),
                    },
                    Resolution::Fatal { reason } => Resolution::Fatal { reason: *reason },
                    Resolution::Ready(_) => unreachable!("only faults are scripted here"),
                };
                let actual = resolve_image_reference(
                    &reference,
                    |_id| RetainedRecord::Ready(image_record("image-1")),
                    move |_record, _size, _digest| case,
                );
                assert_eq!(actual, expected, "a read fault must keep its class");
            }
        }

        /// Bytes that disagree with the declared type are an integrity fault, not
        /// absence, even though the row and the digest both looked right.
        #[test]
        fn bytes_of_another_type_are_corrupt() {
            assert_eq!(
                resolve_image_reference(
                    &image_reference("image-1"),
                    |_id| RetainedRecord::Ready(image_record("image-1")),
                    |_record, _size, _digest| Resolution::Ready(b"not an image at all".to_vec()),
                ),
                Resolution::Corrupt {
                    cause: Corrupt::ContentMismatch
                }
            );
        }

        /// The video path carries the same classification, and a video that is sent
        /// charges its own budget while a skipped one charges nothing.
        #[test]
        fn the_video_path_classifies_like_the_image_path() {
            let reference = video_reference("video-1");
            let mut budget = GEMINI_INLINE_VIDEO_REQUEST_BYTES;
            assert_eq!(
                resolve_video_reference(
                    &reference,
                    |_id| RetainedRecord::ForeignOwner,
                    |_record, _size, _digest| unreachable!("no read for a foreign owner"),
                    &mut budget,
                ),
                Resolution::Fatal {
                    reason: Fatal::ForeignOwner
                }
            );
            assert_eq!(budget, GEMINI_INLINE_VIDEO_REQUEST_BYTES);
            assert_eq!(
                resolve_video_reference(
                    &reference,
                    |_id| RetainedRecord::Gone,
                    |_record, _size, _digest| unreachable!("no read for a gone row"),
                    &mut budget,
                ),
                Resolution::Stale {
                    cause: Stale::NotRetained
                }
            );
            let Resolution::Ready(video) = resolve_video_reference(
                &reference,
                |_id| RetainedRecord::Ready(video_record("video-1")),
                |_record, _size, _digest| Resolution::Ready(VIDEO.to_vec()),
                &mut budget,
            ) else {
                panic!("a retained, matching, verified video must be sent");
            };
            assert!(video.inline_data().is_some());
            assert!(
                budget < GEMINI_INLINE_VIDEO_REQUEST_BYTES,
                "a sent video must charge the inline budget"
            );
        }

        /// The documented budget refusal is still a refusal on the same path.
        #[test]
        fn a_video_over_the_remaining_budget_is_refused_by_the_resolver() {
            let reference = video_reference("video-1");
            let mut budget = 1;
            assert_eq!(
                resolve_video_reference(
                    &reference,
                    |_id| RetainedRecord::Ready(video_record("video-1")),
                    |_record, _size, _digest| Resolution::Ready(VIDEO.to_vec()),
                    &mut budget,
                ),
                Resolution::Fatal {
                    reason: Fatal::InlineBudget
                }
            );
            assert_eq!(budget, 1, "a refusal must not consume budget");
        }
    }
}
