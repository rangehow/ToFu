//! Value types shared by the engine's ports and policy modules.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::Value;
use tofu_contracts::image_attachments::ImageReference;
use tofu_contracts::video_attachments::VideoReference;

/// One tool call requested by the model, as the provider stream finished it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// The argument document exactly as the provider sent it (a JSON text).
    pub arguments: String,
}

/// One structured reasoning block. Signatures and redacted payloads are
/// provider protocol state: Anthropic requires the exact `signature` on a
/// continuation after a tool call and Gemini requires `thought_signature`, so
/// they are carried beside the visible text instead of being flattened into
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReasoningBlock {
    pub text: Option<String>,
    pub signature: Option<String>,
    pub redacted_data: Option<String>,
    pub provider_hint: Option<String>,
}

#[derive(Default)]
struct CachedBase64(std::sync::OnceLock<std::sync::Arc<str>>);

impl CachedBase64 {
    fn new() -> Self {
        Self(std::sync::OnceLock::new())
    }

    fn get_or_init(&self, encode: impl FnOnce() -> String) -> &str {
        self.0
            .get_or_init(|| std::sync::Arc::from(encode()))
            .as_ref()
    }
}

impl Clone for CachedBase64 {
    fn clone(&self) -> Self {
        let cloned = Self::new();
        if let Some(existing) = self.0.get() {
            let _ = cloned.0.set(std::sync::Arc::clone(existing));
        }
        cloned
    }
}

impl PartialEq for CachedBase64 {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for CachedBase64 {}

/// Provenance of verified media bytes attached to an in-memory [`Message`].
///
/// Defaults fail-closed to [`Self::Retained`]. Only crate-internal tool
/// staging may construct [`Self::EphemeralTool`]; replayed or
/// checkpoint-restored history always stays a `Reference`, and neither
/// `MessageImage` nor `MessageVideo` implements `serde::Deserialize`, so
/// hydration never trusts an `attachmentId` string prefix such as `tool_img_`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::engine) enum VerifiedMediaOrigin {
    /// Bytes backed by the owner's Knowledge storage; must be re-verified on
    /// every provider request so Knowledge deletion/revocation is enforced.
    #[default]
    Retained,
    /// Ephemeral bytes staged in-process by a tool during the current turn
    /// (never persisted in Knowledge); pass through without a Knowledge lookup.
    EphemeralTool,
}

#[derive(Clone, PartialEq, Eq)]
pub enum MessageImage {
    Reference(ImageReference),
    Verified(VerifiedImage),
}

#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedImage {
    reference: ImageReference,
    mime: &'static str,
    bytes: std::sync::Arc<[u8]>,
    origin: VerifiedMediaOrigin,
    encoded_data_uri: CachedBase64,
}

impl VerifiedImage {
    pub(in crate::engine) fn is_ephemeral_tool(&self) -> bool {
        self.origin == VerifiedMediaOrigin::EphemeralTool
    }
}

impl std::fmt::Debug for MessageImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageImage")
            .field("reference", self.reference())
            .finish()
    }
}

impl MessageImage {
    pub fn reference(&self) -> &ImageReference {
        match self {
            Self::Reference(reference) => reference,
            Self::Verified(image) => &image.reference,
        }
    }

    pub(in crate::engine) fn verified(
        reference: ImageReference,
        mime: &'static str,
        bytes: Vec<u8>,
    ) -> Self {
        Self::verified_with_origin(reference, mime, bytes, VerifiedMediaOrigin::Retained)
    }

    pub(in crate::engine) fn verified_ephemeral_tool(
        reference: ImageReference,
        mime: &'static str,
        bytes: Vec<u8>,
    ) -> Self {
        Self::verified_with_origin(reference, mime, bytes, VerifiedMediaOrigin::EphemeralTool)
    }

    fn verified_with_origin(
        reference: ImageReference,
        mime: &'static str,
        bytes: Vec<u8>,
        origin: VerifiedMediaOrigin,
    ) -> Self {
        Self::Verified(VerifiedImage {
            reference,
            mime,
            bytes: bytes.into(),
            origin,
            encoded_data_uri: CachedBase64::new(),
        })
    }

    pub(in crate::engine) fn is_ephemeral_tool(&self) -> bool {
        matches!(self, Self::Verified(image) if image.is_ephemeral_tool())
    }

    pub(crate) fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Reference(_) => None,
            Self::Verified(image) => Some(&image.bytes),
        }
    }

    pub(crate) fn mime(&self) -> Option<&'static str> {
        match self {
            Self::Reference(_) => None,
            Self::Verified(image) => Some(image.mime),
        }
    }

    pub(super) fn data_uri(&self) -> Option<&str> {
        match self {
            Self::Reference(_) => None,
            Self::Verified(image) => Some(image.encoded_data_uri.get_or_init(|| {
                format!(
                    "data:{};base64,{}",
                    image.mime,
                    STANDARD.encode(&image.bytes)
                )
            })),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum MessageVideo {
    Reference(VideoReference),
    Verified(VerifiedVideo),
}

#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedVideo {
    reference: VideoReference,
    mime: String,
    bytes: std::sync::Arc<[u8]>,
    origin: VerifiedMediaOrigin,
    encoded_b64: CachedBase64,
}

impl VerifiedVideo {
    pub(in crate::engine) fn is_ephemeral_tool(&self) -> bool {
        self.origin == VerifiedMediaOrigin::EphemeralTool
    }

    pub(in crate::engine) fn byte_len(&self) -> usize {
        self.bytes.len()
    }
}

impl std::fmt::Debug for MessageVideo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageVideo")
            .field("reference", self.reference())
            .finish()
    }
}

impl MessageVideo {
    pub fn reference(&self) -> &VideoReference {
        match self {
            Self::Reference(reference) => reference,
            Self::Verified(video) => &video.reference,
        }
    }

    pub(super) fn verified(reference: VideoReference, mime: String, bytes: Vec<u8>) -> Self {
        Self::verified_with_origin(reference, mime, bytes, VerifiedMediaOrigin::Retained)
    }

    #[cfg(test)]
    pub(in crate::engine) fn verified_ephemeral_tool(
        reference: VideoReference,
        mime: String,
        bytes: Vec<u8>,
    ) -> Self {
        Self::verified_with_origin(reference, mime, bytes, VerifiedMediaOrigin::EphemeralTool)
    }

    fn verified_with_origin(
        reference: VideoReference,
        mime: String,
        bytes: Vec<u8>,
        origin: VerifiedMediaOrigin,
    ) -> Self {
        Self::Verified(VerifiedVideo {
            reference,
            mime,
            bytes: bytes.into(),
            origin,
            encoded_b64: CachedBase64::new(),
        })
    }

    pub(in crate::engine) fn is_ephemeral_tool(&self) -> bool {
        matches!(self, Self::Verified(video) if video.is_ephemeral_tool())
    }

    pub(crate) fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Reference(_) => None,
            Self::Verified(video) => Some(&video.bytes),
        }
    }

    pub(super) fn inline_data(&self) -> Option<(&str, &str)> {
        match self {
            Self::Reference(_) => None,
            Self::Verified(video) => Some((
                &video.mime,
                video
                    .encoded_b64
                    .get_or_init(|| STANDARD.encode(&video.bytes)),
            )),
        }
    }
}

/// Process-local memoized token estimate for a [`Message`].
///
/// Stores `(structural_fingerprint, estimated_tokens)` so repeated
/// `estimate_messages_tokens` scans over shared `Arc<Message>` history run in
/// O(N_msgs) while cloning or in-place field mutations cannot observe stale
/// estimates and `PartialEq` compares only semantic message fields.
#[derive(Default)]
pub(crate) struct TokenEstimateCache(std::sync::OnceLock<(u64, u64)>);

impl TokenEstimateCache {
    pub(crate) fn new() -> Self {
        Self(std::sync::OnceLock::new())
    }

    pub(crate) fn get_or_compute(&self, fingerprint: u64, compute: impl FnOnce() -> u64) -> u64 {
        if let Some(&(cached_fp, cached_tokens)) = self.0.get() {
            if cached_fp == fingerprint {
                return cached_tokens;
            }
            return compute();
        }
        let tokens = compute();
        let _ = self.0.set((fingerprint, tokens));
        tokens
    }
}

impl Clone for TokenEstimateCache {
    fn clone(&self) -> Self {
        // Fresh cache on deep clone so callers that clone-and-mutate (e.g., L1
        // preview truncation) never read a stale cached token count.
        Self::new()
    }
}

impl PartialEq for TokenEstimateCache {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for TokenEstimateCache {}

impl std::fmt::Debug for TokenEstimateCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TokenEstimateCache")
            .field(&self.0.get().map(|(_, tokens)| *tokens))
            .finish()
    }
}

/// One message of the model-visible history. `content` is the text body;
/// assistant tool calls and tool results carry their call identities.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: String,
    pub images: Vec<MessageImage>,
    pub videos: Vec<MessageVideo>,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
    pub(crate) retained_user_history: Vec<Value>,
    /// Local provenance for a steer carrier. The provider encoders omit it.
    pub steer_blocks: Vec<String>,
    /// Local provenance for a durable background-command receipt carrier
    /// (injected/wake `Role::User` or `poll` `Role::Tool`). The provider
    /// encoders omit it.
    pub bg_receipt_ids: Vec<String>,
    /// Structured thinking blocks that must be replayed even when the body is
    /// rendered as an L1 skeleton.
    pub reasoning_blocks: Vec<ReasoningBlock>,
    /// This message ends a cache-stable prefix (the compiler's 1..=4 layers).
    pub cache_breakpoint: bool,
    /// Archive/rule/sub-frame projection rendered as a meta user message.
    pub is_meta: bool,
    /// Memoized result of `context::estimate_message_tokens`.
    pub(crate) estimated_tokens: TokenEstimateCache,
}

impl Default for Message {
    fn default() -> Self {
        Self::text(Role::User, "")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

impl Message {
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            images: Vec::new(),
            videos: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            reasoning_blocks: Vec::new(),
            cache_breakpoint: false,
            is_meta: false,
            retained_user_history: Vec::new(),
            steer_blocks: Vec::new(),
            bg_receipt_ids: Vec::new(),
            estimated_tokens: TokenEstimateCache::new(),
        }
    }

    pub fn tool_result(call_id: &str, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            images: Vec::new(),
            videos: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.to_string()),
            reasoning_blocks: Vec::new(),
            cache_breakpoint: false,
            is_meta: false,
            retained_user_history: Vec::new(),
            steer_blocks: Vec::new(),
            bg_receipt_ids: Vec::new(),
            estimated_tokens: TokenEstimateCache::new(),
        }
    }
}

/// How one provider request ended. Mirrors the terminal states of
/// `packages/tofu-core-rs/src/engine`: only `Completed` with a provider finish proves
/// completion; every other variant is a failure class the loop must decide.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderOutcome {
    /// The provider finished the response (`stop`, `tool_calls`, `length`).
    Completed {
        text: String,
        tool_calls: Vec<ToolCall>,
        finish_reason: String,
        usage: Value,
        /// Thinking blocks exactly as the provider streamed them.
        reasoning_blocks: Vec<ReasoningBlock>,
    },
    /// The provider refused (`content_filter` finish or a refusal error).
    /// `partial_text` is what streamed before the refusal; it is discarded.
    ContentFilter {
        partial_text: String,
        detail: String,
    },
    /// The provider rejected the prompt for exceeding its context window
    /// (HTTP 413, in-stream `PromptTooLongError`, or HTTP 400
    /// `context_length_exceeded`). The loop handles this reactively by
    /// compacting context rather than switching to a fallback model.
    ContextOverflow { detail: String },
    /// An HTTP error before or inside the stream (an in-stream 429 inside a
    /// 200 SSE body is reported here with `status = 429`).
    HttpError {
        status: u16,
        detail: String,
        partial_text: String,
    },
    /// The connection ended without a provider finish (EOF, reset, timeout).
    Dropped {
        partial_text: String,
        detail: String,
    },
    /// The request was cancelled while streaming.
    Cancelled { partial_text: String },
    /// An exception outside the provider failure taxonomy (a defect or an
    /// exhausted script): the loop settles it as an `internal` error.
    Internal { detail: String },
    /// The shared outbound route authority had no usable route before any
    /// request byte was written. This is a typed retryable availability
    /// failure, distinct from an ambiguous delivery (`Dropped`): retrying may
    /// succeed after configuration or route health changes and cannot
    /// duplicate a delivered POST.
    RouteUnavailable {
        reason: crate::engine::provider_wire::RouteAvailabilityFailure,
    },
}

/// The result of running one tool call, as the tool port reports it.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolRun {
    /// The call ran to completion; `is_error` marks a tool-level failure
    /// (the tool ran and reported an error to the model).
    Finished { output: String, is_error: bool },
    /// A typed refusal before the effect could start (admission, policy,
    /// schema). The only failure that settles as `not_started`.
    RefusedBeforeEntry { reason: String },
    /// The call entered its effect and then failed without a reliable result
    /// (panic, lost executor, transport loss). Settles as `unknown`.
    LostAfterEntry { detail: String },
    /// Cancelled; `entered` says whether the effect had started.
    Cancelled { entered: bool },
    /// The handler raised after entry. `type_name` and `detail` are the
    /// caught exception's class and text; `class` decides the effect.
    Raised {
        type_name: String,
        detail: String,
        class: RaisedClass,
    },
}

/// The recovery-relevant class of a raised handler exception.
#[derive(Debug, Clone, PartialEq)]
pub enum RaisedClass {
    /// A typed pre-execution admission refusal (`CommandAdmissionRefusal`):
    /// the effect never started.
    AdmissionRefusal,
    /// A storage error from the handler's own writes.
    Storage {
        code: String,
        transient: bool,
    },
    Other,
}

/// The side-effect class a tool declares (`docs/contracts/TOOL_EFFECT_RECOVERY.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectClass {
    /// Pure reads pay nothing: no intent, repeatable after a restart.
    ReadOnly,
    /// Any other call commits an intent with an exact storage ack before entry.
    Mutating,
}
