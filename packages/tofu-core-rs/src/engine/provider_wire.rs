//! Buffered and incremental streaming engine bindings for canonical requests,
//! sealed wire and the P4 parser.
//!
//! Entry points:
//! - Buffered: `prepare`, `decode`, and `WireProvider` (`ProviderPort`).
//! - Incremental streaming: `read_http1_head`, `Http1BodyReader`,
//!   `StreamingTransportPort`, `Http1LoopbackTransport`, `HttpStreamingTransport`,
//!   `ParsedHttpUrl`, `stream_decode`, and `StreamingWireProvider` (`ProviderPort`).
//!
//! Transport is explicitly injected: production bindings must supply route and
//! proxy selection from the shared network authority (`docs/NETWORK.md`); this
//! module never performs ambient env-var route selection, and its retries stay
//! bounded to the provider policy without replaying a request whose delivery is
//! unknown.
//! `Http1LoopbackTransport` enforces loopback-only socket addresses for local
//! harnesses and tests; `HttpStreamingTransport` provides outbound HTTP/1.1 and
//! HTTPS/TLS (rustls + ring + webpki-roots) incremental streaming with strict
//! certificate verification and immediate `CancelToken` socket shutdown.
//! Projects engine `Message` text, tools and owner-verified media through
//! the selected API-key protocol.
//!
//! `ProviderReport` preserves parser evidence and received bytes because engine
//! outcomes cannot represent every usage/refusal/error attribute. In particular
//! Raised has no partial text in the parser API; its bytes, not an invented
//! partial projection, are retained.

use std::collections::{HashMap, HashSet};
use std::future::{poll_fn, Future};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use bytes::{Buf, Bytes};
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{json, Value};
use tofu_core_utils::network_auth::route_health::ProbeMethod;
use tofu_core_utils::network_auth::route_service::{
    OutboundRouteService, ProbeRequest, ProxyVault, RouteProbe, RouteServiceError,
    RouteUnavailableReason,
};
use tofu_core_utils::network_auth::route_specs::{ProxyEnvironment, RoutePolicyError};
use tofu_core_utils::network_auth::sync_http::{
    merge_content_length_header, read_http_line_bounded, MAX_ERROR_BODY_BYTES, MAX_HEADER_BYTES,
};
use tofu_model_routing::health::extract_provider_error_envelope;
pub(crate) use tofu_model_routing::rate_limit::parse_rfc3339_system_time;
pub use tofu_model_routing::rate_limit::{
    parse_rate_limit_reset_from_body, parse_reset_timestamp_from_text, parse_retry_after_header,
    parse_upstream_response_meta, UpstreamQuotaSnapshot, UpstreamQuotaWindow, UpstreamResponseMeta,
};
use tofu_model_routing::rate_limit::{resolve_exact_reset_at_ms, unwrap_provider_error_message};
use tofu_storage_client::CredentialFiles;

use crate::canonical::{self, BodySpec};
use crate::route::RouteSpec;
use crate::stream::{self, FeedResult, IncrementalDelta, StreamOutcome, StreamParser};
use crate::wire::{self, Protocol, SealedRequest};

use super::cancel::{CancelGuard, CancelToken};
use super::oauth::OAuthTokenManager;
use super::ports::{ProviderPort, ProviderRequest, StreamItem};
use super::provider_adapters::{apply_vendor_adaptations, ProviderVendor};
use super::provider_routing::{OAuthRouteContext, ResolvedProviderRoute, RouteResolveErrorKind};
use super::types::{Message, ProviderOutcome, ReasoningBlock, ToolCall};

pub struct RequestOptions<'a> {
    pub protocol: Protocol,
    pub route: RouteSpec<'a>,
    pub max_tokens: u64,
    pub temperature: Option<f64>,
    pub tools: Option<&'a [Value]>,
    pub reasoning: Option<&'a Value>,
}

pub struct PreparedRequest {
    pub sealed: SealedRequest,
    pub protocol: Protocol,
    pub model: String,
    pub max_tokens: i64,
    /// Reverse map (`cloaked_tool_name -> original_tool_name`) populated when
    /// Claude OAuth payload cloaking renamed tools on the wire.
    pub claude_tool_name_map: HashMap<String, String>,
    /// Optional Responses reasoning ownership tag (`"responses"` or `"responses:<acct_fp>"`)
    /// stamped onto captured `ReasoningBlock.provider_hint` for cross-account safety.
    pub responses_account_hint: Option<String>,
}

/// Gemini limits the full inline video request, including Base64 and text.
/// https://ai.google.dev/gemini-api/docs/video-understanding
pub(super) const GEMINI_INLINE_VIDEO_REQUEST_BYTES: u64 = 20_000_000;

/// Structured prefix carried in `ProviderOutcome::Dropped::detail` when the
/// mid-stream suffix-repetition detector aborts a degenerate output loop.
pub const DEGENERATE_REPETITION_PREFIX: &str = "degenerate_stream_repetition";

/// Structured prefix carried in `ProviderOutcome::Dropped::detail` when the
/// request was already delivered (or its response stream had begun) but the
/// provider outcome is unknown. Session and fallback policy must treat this
/// as a terminal non-replayable ambiguity instead of resending the POST.
pub const DELIVERY_UNKNOWN_PREFIX: &str = "provider_delivery_unknown";

/// Whether a `ProviderOutcome::Dropped` detail carries the structured
/// delivery-unknown marker (see [`DELIVERY_UNKNOWN_PREFIX`]).
pub fn is_delivery_unknown_detail(detail: &str) -> bool {
    detail.trim_start().starts_with(DELIVERY_UNKNOWN_PREFIX)
}

/// Wrap a delivery-unknown detail with the structured non-replayable marker and
/// a single canonical message so every layer surfaces identical semantics.
pub fn delivery_unknown_outcome_detail(detail: impl Into<String>) -> String {
    let detail = detail.into();
    let detail = detail.trim();
    if is_delivery_unknown_detail(detail) {
        return detail.to_owned();
    }
    format!(
        "{DELIVERY_UNKNOWN_PREFIX}: Provider request delivery is unknown. Automatic replay stopped. {detail}"
    )
}

/// Exact evidence of a verbatim runaway suffix-repetition loop caught mid-stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuffixRepetitionHit {
    /// Smallest exact repeating period in bytes.
    pub period_bytes: usize,
    /// Number of consecutive verbatim copies covering the trailing span.
    pub repetitions: usize,
    /// Total contiguous periodic suffix length in bytes.
    pub span_bytes: usize,
}

/// Pure O(N) / bounded-memory mid-stream exact suffix-repetition detector using
/// the KMP prefix function over the reversed sliding tail window.
///
/// Detects verbatim runaway repetition loops (e.g. `"Wait, let me check... "`
/// or multi-sentence reasoning loops) regardless of SSE chunk boundaries while
/// avoiding false positives on whitespace, ASCII/Markdown borders, repeated
/// zeroes/single-character padding, normal code, and normal Markdown tables.
#[derive(Debug, Clone, Default)]
pub struct StreamingSuffixRepetitionDetector {
    window: Vec<u8>,
    bytes_since_check: usize,
}

impl StreamingSuffixRepetitionDetector {
    const WINDOW_BYTES: usize = 8192;
    const MIN_SPAN_BYTES: usize = 1024;
    const CHECK_STRIDE_BYTES: usize = 256;
    const SHORT_PERIOD_BYTES: usize = 128;
    const MIN_REPS_SHORT: usize = 8;
    const MIN_REPS_LONG: usize = 4;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.window.clear();
        self.bytes_since_check = 0;
    }

    /// Feed incremental UTF-8 bytes from one stream channel (`thinking` or `text`).
    /// Returns `Some(SuffixRepetitionHit)` as soon as a verbatim runaway suffix
    /// repetition is detected.
    pub fn feed(&mut self, chunk: &[u8]) -> Option<SuffixRepetitionHit> {
        if chunk.is_empty() {
            return None;
        }
        if chunk.len() >= Self::WINDOW_BYTES {
            self.window.clear();
            self.window
                .extend_from_slice(&chunk[chunk.len() - Self::WINDOW_BYTES..]);
            self.bytes_since_check = 0;
            return self.detect_on_window();
        }
        self.window.extend_from_slice(chunk);
        if self.window.len() > Self::WINDOW_BYTES {
            let overflow = self.window.len() - Self::WINDOW_BYTES;
            self.window.drain(..overflow);
        }
        self.bytes_since_check = self.bytes_since_check.saturating_add(chunk.len());
        if self.window.len() < Self::MIN_SPAN_BYTES
            || self.bytes_since_check < Self::CHECK_STRIDE_BYTES
        {
            return None;
        }
        self.bytes_since_check = 0;
        self.detect_on_window()
    }

    fn detect_on_window(&self) -> Option<SuffixRepetitionHit> {
        let n = self.window.len();
        if n < Self::MIN_SPAN_BYTES {
            return None;
        }
        // KMP prefix function over the reversed tail `rev[i] = window[n - 1 - i]`.
        // By the fundamental border lemma, `border = pi[i]` gives the exact
        // smallest period `period = (i + 1) - border` of `window[n - (i + 1)..n]`.
        let mut pi = vec![0usize; n];
        let mut k = 0usize;
        let mut best: Option<SuffixRepetitionHit> = None;
        for i in 1..n {
            let ch = self.window[n - 1 - i];
            while k > 0 && self.window[n - 1 - k] != ch {
                k = pi[k - 1];
            }
            if self.window[n - 1 - k] == ch {
                k += 1;
            }
            pi[i] = k;

            let len = i + 1;
            if len < Self::MIN_SPAN_BYTES || k == 0 {
                continue;
            }
            let period = len - k;
            let min_reps = if period < Self::SHORT_PERIOD_BYTES {
                Self::MIN_REPS_SHORT
            } else {
                Self::MIN_REPS_LONG
            };
            let reps = len / period;
            if reps < min_reps {
                continue;
            }
            let unit = &self.window[n - period..n];
            if !has_substantive_repetition_unit(unit) {
                continue;
            }
            best = Some(SuffixRepetitionHit {
                period_bytes: period,
                repetitions: reps,
                span_bytes: len,
            });
        }
        best
    }
}

fn has_substantive_repetition_unit(unit: &[u8]) -> bool {
    let text = String::from_utf8_lossy(unit);
    let mut first_alpha: Option<char> = None;
    let mut alpha_count = 0usize;
    for ch in text.chars() {
        if ch.is_alphabetic() {
            alpha_count += 1;
            let lower = ch.to_lowercase().next().unwrap_or(ch);
            match first_alpha {
                None => first_alpha = Some(lower),
                Some(prev) if prev != lower && alpha_count >= 2 => return true,
                _ => {}
            }
        }
    }
    false
}

/// Determine whether the active model/profile supports multimodal vision image
/// inputs. Explicit profile metadata (`vision`, `capabilities`, `input_modalities`)
/// always takes precedence; otherwise known text-only model families return
/// `false` while vision-capable and custom/local models return `true`.
pub fn model_supports_vision(model: &str, inference_profile: Option<&Value>) -> bool {
    if let Some(profile) = inference_profile {
        if let Some(explicit) = profile
            .get("vision")
            .or_else(|| profile.get("supports_vision"))
            .and_then(Value::as_bool)
        {
            return explicit;
        }
        if let Some(caps) = profile.get("capabilities").and_then(Value::as_array) {
            let has_vision = caps.iter().filter_map(Value::as_str).any(|c| {
                matches!(
                    c.trim().to_ascii_lowercase().as_str(),
                    "vision" | "image" | "images" | "multimodal"
                )
            });
            return has_vision;
        }
        if let Some(mods) = profile.get("input_modalities").and_then(Value::as_array) {
            let has_image = mods.iter().filter_map(Value::as_str).any(|m| {
                matches!(
                    m.trim().to_ascii_lowercase().as_str(),
                    "image" | "images" | "vision"
                )
            });
            return has_image;
        }
    }

    let low = model.trim().to_ascii_lowercase();
    if low.is_empty() {
        return true;
    }
    // Explicit vision/multimodal tokens override text-only family defaults.
    if low.contains("-vl")
        || low.contains("_vl")
        || low.contains("vision")
        || low.contains("omni")
        || low.contains("4v")
        || low.contains("4.5v")
        || low.contains("4.6v")
        || low.contains("pixtral")
        || low.contains("llava")
        || low.contains("internvl")
        || low.contains("minicpm-v")
    {
        return true;
    }
    // Known text-only model families that reject `image_url` payloads with HTTP 400.
    let known_text_only = low.contains("deepseek")
        || low.contains("o1-mini")
        || low.contains("o3-mini")
        || low.contains("qwen-coder")
        || low.contains("qwen2.5")
        || low.contains("qwen2-5")
        || low.contains("qwen3-coder")
        || low.contains("qwen-max")
        || low.contains("qwen-plus")
        || low.contains("qwen-turbo")
        || low.contains("qwen-long")
        || low.contains("qwen-math")
        || low.contains("codestral")
        || low.contains("devstral")
        || low.contains("llama-3.1")
        || low.contains("llama-3.3")
        || low.contains("llama3.1")
        || low.contains("llama3.3");
    !known_text_only
}

/// Returns true when a pre-flight request-preparation error reflects a
/// per-destination route/model contract incompatibility (zero bytes delivered
/// to upstream), so cross-model failover may safely skip this destination and
/// try the next healthy model instead of aborting the entire Turn.
pub fn is_route_contract_incompatibility(detail: &str) -> bool {
    detail.contains("ReasoningContractError:")
        || detail.contains("protocol_conversion:")
        || detail.contains("legacy name-based reasoning")
        || detail.contains("plugin reasoning dialect")
        || detail.contains("undeclared model ")
        || detail.contains("Cannot continue Persistent on a different account")
}

fn is_vision_unsupported_error(detail: &str) -> bool {
    let low = detail.to_ascii_lowercase();
    (low.contains("image") || low.contains("vision") || low.contains("multimodal"))
        && (low.contains("not support")
            || low.contains("unsupported")
            || low.contains("does not accept")
            || low.contains("only text")
            || low.contains("text-only")
            || low.contains("unknown variant `image_url`")
            || low.contains("invalid content type")
            || low.contains("cannot read image"))
}

fn strip_meta_tool_images(messages: &[Arc<Message>]) -> Vec<Arc<Message>> {
    messages
        .iter()
        .map(|msg| {
            if msg.is_meta && !msg.images.is_empty() {
                let mut cloned = (**msg).clone();
                let count = cloned.images.len();
                cloned.images.clear();
                if !cloned
                    .content
                    .contains("omitted: active model/provider does not support vision")
                {
                    if !cloned.content.is_empty() {
                        cloned.content.push('\n');
                    }
                    cloned.content.push_str(&format!(
                        "[{count} image(s) omitted: active model/provider does not support vision inputs]"
                    ));
                }
                Arc::new(cloned)
            } else {
                Arc::clone(msg)
            }
        })
        .collect()
}

#[cfg(test)]
mod owned_image_wire_tests {
    use base64::engine::general_purpose::STANDARD;
    use tofu_contracts::image_attachments::ImageReference;

    use super::*;
    use crate::engine::types::{Message, MessageImage, Role};

    const PNG: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    fn image_request() -> ProviderRequest {
        let reference = ImageReference::from_projection(&json!({
            "kind":"image", "attachmentId":"owned-image",
            "imageDigest":"431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460",
        }))
        .unwrap();
        let mut message = Message::text(Role::User, "Look at this image");
        message.images.push(MessageImage::verified(
            reference,
            "image/png",
            STANDARD.decode(PNG).unwrap(),
        ));
        ProviderRequest::new("fixture-model".into(), vec![message], 1, true)
    }

    #[test]
    fn owned_image_wire_projects_the_verified_bytes_for_each_protocol() {
        let request = image_request();
        let uri = format!("data:image/png;base64,{PNG}");
        let expected = [
            (
                Protocol::OpenAi,
                "/messages/0/content",
                json!([
                    {"type":"text","text":"Look at this image"},
                    {"type":"image_url","image_url":{"url":uri}},
                ]),
            ),
            (
                Protocol::Anthropic,
                "/messages/0/content",
                json!([
                    {"type":"text","text":"Look at this image"},
                    {"type":"image","source":{"type":"base64","media_type":"image/png","data":PNG}},
                ]),
            ),
            (
                Protocol::Responses,
                "/input/0/content",
                json!([
                    {"type":"input_text","text":"Look at this image"},
                    {"type":"input_image","image_url":uri},
                ]),
            ),
            (
                Protocol::Gemini,
                "/contents/0/parts",
                json!([
                    {"text":"Look at this image"},
                    {"inlineData":{"mimeType":"image/png","data":PNG}},
                ]),
            ),
        ];
        for (protocol, pointer, expected) in expected {
            let options = RequestOptions {
                protocol,
                route: RouteSpec::plain("http://127.0.0.1:1/v1", "local-key"),
                max_tokens: 64,
                temperature: None,
                tools: None,
                reasoning: None,
            };
            let prepared = prepare(&request, &options)
                .unwrap_or_else(|error| panic!("{protocol:?}: {error:?}"));
            let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
            assert_eq!(payload.pointer(pointer), Some(&expected), "{protocol:?}");
        }
    }

    #[test]
    fn owned_image_wire_refuses_unresolved_and_raw_inputs() {
        let mut request = image_request();
        let image = &mut std::sync::Arc::make_mut(&mut request.messages[0]).images[0];
        *image = MessageImage::Reference(image.reference().clone());
        for (protocol, name) in [
            (Protocol::OpenAi, "openai"),
            (Protocol::Anthropic, "anthropic"),
            (Protocol::Responses, "responses"),
            (Protocol::Gemini, "gemini"),
        ] {
            let options = RequestOptions {
                protocol,
                route: RouteSpec::plain("http://127.0.0.1:1/v1", "local-key"),
                max_tokens: 64,
                temperature: None,
                tools: None,
                reasoning: None,
            };
            let Err(error) = prepare(&request, &options) else {
                panic!("{protocol:?} accepted an unresolved image");
            };
            assert!(
                error
                    .to_string()
                    .contains("not resolved under the current owner"),
                "{error}"
            );
            let raw = json!({
                "protocol": name, "model": "fixture-model",
                "messages": [{"role":"user","content":[
                    {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{PNG}")}}
                ]}],
                "base_url":"http://127.0.0.1:1/v1","api_key":"local-key",
            });
            let raw_err = wire::prepare_request_json(&raw).unwrap_err();
            assert!(
                raw_err.to_string().contains("image") || raw_err.to_string().contains("media"),
                "{protocol:?}: unexpected wire image refusal: {raw_err}"
            );
        }
    }
}

#[cfg(test)]
mod owned_video_wire_tests {
    use base64::engine::general_purpose::STANDARD;
    use tofu_contracts::video_attachments::VideoReference;

    use super::*;
    use crate::engine::types::{Message, MessageVideo, Role};

    #[test]
    fn owned_video_wire_sends_only_verified_bytes_and_checkpoints_only_the_reference() {
        let reference = VideoReference::from_projection(&json!({
            "kind":"video", "attachmentId":"owned-video",
            "videoDigest":"431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460",
        }))
        .unwrap();
        let video = b"\0\0\0\x18ftypisom";
        let mut message = Message::text(Role::User, "Describe this video");
        message.videos.push(MessageVideo::verified(
            reference.clone(),
            "video/mp4".into(),
            video.to_vec(),
        ));
        let archive = crate::engine::checkpoint::message_json(&message);
        assert_eq!(
            archive["_ownedVideoRefs"],
            json!([reference.checkpoint_entry()])
        );
        assert!(!archive.to_string().contains(&STANDARD.encode(video)));
        let restored =
            crate::engine::recovery::parse_checkpoint_messages(&json!([archive])).unwrap();
        assert_eq!(restored[0].videos, vec![MessageVideo::Reference(reference)]);

        let mut request = ProviderRequest::new("fixture-model".into(), vec![message], 1, true);
        let mut options = RequestOptions {
            protocol: Protocol::Gemini,
            route: RouteSpec::plain("http://127.0.0.1:1/v1", "local-key"),
            max_tokens: 64,
            temperature: None,
            tools: None,
            reasoning: None,
        };
        let prepared = prepare(&request, &options).unwrap();
        let payload: Value = serde_json::from_slice(&prepared.sealed.payload).unwrap();
        assert_eq!(
            payload["contents"][0]["parts"],
            json!([
                {"text":"Describe this video"},
                {"inlineData":{"mimeType":"video/mp4","data":STANDARD.encode(video)}},
            ])
        );
        options.protocol = Protocol::OpenAi;
        let wrong_proto_err = prepare(&request, &options)
            .err()
            .expect("non-Gemini protocol must refuse video attachment");
        assert!(
            wrong_proto_err.to_string().contains("video")
                || wrong_proto_err.to_string().contains("Gemini"),
            "unexpected non-Gemini video refusal: {wrong_proto_err}"
        );
        request.messages = restored.into_iter().map(std::sync::Arc::new).collect();
        options.protocol = Protocol::Gemini;
        let unresolved_err = prepare(&request, &options)
            .err()
            .expect("unresolved video reference must be refused");
        assert!(
            unresolved_err.to_string().contains("video")
                || unresolved_err.to_string().contains("resolved")
                || unresolved_err.to_string().contains("owner"),
            "unexpected unresolved video ref refusal: {unresolved_err}"
        );
    }
}

pub fn prepare(
    request: &ProviderRequest,
    options: &RequestOptions<'_>,
) -> canonical::Result<PreparedRequest> {
    prepare_with_extras(request, options, None)
}

pub fn prepare_with_extras(
    request: &ProviderRequest,
    options: &RequestOptions<'_>,
    body_extras: Option<&serde_json::Map<String, Value>>,
) -> canonical::Result<PreparedRequest> {
    let max_tokens = i64::try_from(options.max_tokens).map_err(|_| {
        canonical::Error::Unsupported("max_tokens exceeds stream parser i64 range".into())
    })?;
    let has_videos = request
        .messages
        .iter()
        .any(|message| !message.videos.is_empty());
    if has_videos && options.protocol != Protocol::Gemini {
        return Err(canonical::Error::Unsupported(
            "Owned video inputs require a Gemini native video route".into(),
        ));
    }
    let has_media = has_videos
        || request
            .messages
            .iter()
            .any(|message| !message.images.is_empty());
    let compiler_breakpoints = request
        .messages
        .iter()
        .any(|message| message.cache_breakpoint);
    let use_cache_markers = options.protocol == Protocol::Anthropic
        && crate::route::honors_cache_markers(
            &request.model,
            options.route.inference_profile,
            options.protocol.name(),
        );
    let stable_marker =
        if options.route.extended_cache_ttl && crate::route::is_claude(&request.model) {
            json!({"type": "ephemeral", "ttl": "1h"})
        } else {
            json!({"type": "ephemeral"})
        };
    let tail_marker = json!({"type": "ephemeral"});
    let last_breakpoint_index = request
        .messages
        .iter()
        .rposition(|message| message.cache_breakpoint);
    let responses_account_hint = body_extras
        .and_then(|m| m.get("_tofuResponsesAccountHint"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let omit_encrypted_reasoning = body_extras
        .and_then(|m| m.get("_tofuOmitEncryptedReasoning"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Never carry a previous turn's deadline into a newly requested window.
    let continuing = options
        .reasoning
        .is_some_and(|r| r["thinking_depth"] == "persistent");
    let turn_start = request
        .messages
        .iter()
        .rposition(|m| m.role == super::types::Role::User && !m.is_meta)
        .unwrap_or(0);
    let mut messages = Vec::with_capacity(request.messages.len());
    for (index, message) in request.messages.iter().enumerate() {
        let mut row = json!({"role": message.role.as_str(), "content": message.content});
        if !message.images.is_empty() || !message.videos.is_empty() {
            if message.role != super::types::Role::User {
                return Err(canonical::Error::Unsupported(
                    "Only user messages can have owned media".into(),
                ));
            }
            let mut content = Vec::with_capacity(message.images.len() + message.videos.len() + 1);
            if !message.content.is_empty() {
                content.push(json!({"type":"text","text":message.content}));
            }
            for image in &message.images {
                let uri = image.data_uri().ok_or_else(|| {
                    canonical::Error::Unsupported(
                        "An input image was not resolved under the current owner".into(),
                    )
                })?;
                content.push(json!({"type":"image_url","image_url":{"url":uri}}));
            }
            for video in &message.videos {
                let (mime, data) = video.inline_data().ok_or_else(|| {
                    canonical::Error::Unsupported(
                        "An input video was not resolved under the current owner".into(),
                    )
                })?;
                content.push(json!({"type":"video_inline","mimeType":mime,"data":data}));
            }
            row["content"] = Value::Array(content);
        }
        if !message.tool_calls.is_empty() {
            row["tool_calls"] = Value::Array(
                message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        json!({
                            "id": call.id, "type": "function",
                            "function": {"name": call.name, "arguments": call.arguments}
                        })
                    })
                    .collect(),
            );
        }
        if let Some(id) = &message.tool_call_id {
            row["tool_call_id"] = json!(id);
        }
        if message.is_meta {
            row["_isMeta"] = json!(true);
        }
        if continuing && index >= turn_start && !message.tool_calls.is_empty() {
            for block in &message.reasoning_blocks {
                let Some(account) = block
                    .provider_hint
                    .as_deref()
                    .and_then(|h| h.strip_prefix(PERSISTENT_OUTPUT))
                else {
                    continue;
                };
                if omit_encrypted_reasoning
                    || account
                        != responses_account_hint
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("responses")
                {
                    return Err(canonical::Error::Unsupported("Cannot continue Persistent on a different account or without its encrypted history".into()));
                }
                let items = serde_json::from_str::<Vec<Value>>(
                    block.redacted_data.as_deref().unwrap_or_default(),
                )
                .map_err(|_| {
                    canonical::Error::Unsupported("Invalid Persistent response history".into())
                })?;
                row["_responses_reasoning_items"] = Value::Array(items);
            }
        }
        if !message.reasoning_blocks.is_empty() {
            apply_reasoning_blocks(
                &mut row,
                message,
                options.protocol,
                &request.model,
                responses_account_hint.as_deref(),
                omit_encrypted_reasoning,
            );
        }
        if message.cache_breakpoint && use_cache_markers {
            let marker = if Some(index) == last_breakpoint_index
                && message.role != super::types::Role::System
            {
                tail_marker.clone()
            } else {
                stable_marker.clone()
            };
            mark_compiler_breakpoint(&mut row, marker);
        }
        messages.push(row);
    }
    let spec = BodySpec {
        model: &request.model,
        max_tokens: options.max_tokens,
        temperature: options.temperature,
        tools: if request.allow_tools {
            options.tools
        } else {
            None
        },
        inference_profile: options.route.inference_profile,
        reasoning: options.reasoning,
    };
    let mut body = canonical::build_body_for_engine_owned(messages, &spec, has_media)?;
    if let Some(extras) = body_extras {
        for (k, v) in extras {
            if k == "tool_choice" && !request.allow_tools {
                continue;
            }
            if !request.allow_tools
                && (k.starts_with("_executable_tool")
                    || k.starts_with("_tool_search")
                    || k.starts_with("_tool_wire")
                    || k.starts_with("_tool_discovery")
                    || k.starts_with("_programmatic"))
            {
                continue;
            }
            body.insert(k.clone(), v.clone());
        }
    }
    if compiler_breakpoints || options.protocol != Protocol::Anthropic {
        // On Anthropic with four-layer compiler breakpoints, preserve those exact
        // breakpoints; on non-Anthropic protocols (OpenAI Chat, Responses, Gemini,
        // OpenCode Go), never inject or slide Anthropic-style `cache_control`
        // markers so every previously sent message stays 100% byte-immutable.
        body.insert("_tofuCompilerBreakpoints".to_owned(), json!(true));
    }
    let omit_stream_options = body
        .shift_remove("_tofuOmitStreamOptions")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let claude_oauth_cloak = body
        .shift_remove("_tofuClaudeOAuthCloak")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let _ = body.shift_remove("_tofuResponsesAccountHint");
    let _ = body.shift_remove("_tofuOmitEncryptedReasoning");
    let _legacy_metered_stream_usage = body.shift_remove("_tofuMeteredStreamUsage");
    let mut claude_tool_name_map: HashMap<String, String> = HashMap::new();
    let sealed = wire::prepare_with_payload_hook(
        body,
        options.protocol,
        &options.route,
        has_media,
        |wire_root| {
            if options.protocol == Protocol::Anthropic && claude_oauth_cloak {
                if let Ok((cloaked, reverse)) = tofu_oauth::cloaking::apply_claude_cloak(wire_root)
                {
                    *wire_root = cloaked;
                    for (k, v) in reverse {
                        if let Some(orig) = v.as_str() {
                            claude_tool_name_map.insert(k, orig.to_owned());
                        }
                    }
                }
            }
            if options.protocol == Protocol::Anthropic {
                cap_anthropic_cache_controls(wire_root, 4);
            }
            if !omit_stream_options && options.protocol == Protocol::OpenAi {
                if let Some(obj) = wire_root.as_object_mut() {
                    let is_streaming = obj.get("stream").and_then(Value::as_bool).unwrap_or(true);
                    if is_streaming && !obj.contains_key("stream_options") {
                        obj.insert("stream_options".to_owned(), json!({"include_usage": true}));
                    }
                }
            }
        },
    )?;
    if has_videos && sealed.payload.len() as u64 > GEMINI_INLINE_VIDEO_REQUEST_BYTES {
        return Err(canonical::Error::Unsupported(
            "The full Gemini inline video request exceeds the provider limit".into(),
        ));
    }
    Ok(PreparedRequest {
        sealed,
        protocol: options.protocol,
        model: request.model.clone(),
        max_tokens,
        claude_tool_name_map,
        responses_account_hint,
    })
}

/// Renders structured reasoning state into the provider's own message fields.
/// Anthropic receives native `thinking` / `redacted_thinking` blocks so a
/// continuation after a tool call keeps its signature; Gemini attaches the
/// thought signature to the first tool call it belongs to; OpenAI Responses
/// receives `reasoning` items carrying `encrypted_content` strictly scoped to
/// the same account so multi-account failover never leaks foreign encrypted state.
fn apply_reasoning_blocks(
    message: &mut Value,
    source: &Message,
    protocol: Protocol,
    model: &str,
    responses_account_hint: Option<&str>,
    omit_encrypted_reasoning: bool,
) {
    let signed_gemini = source
        .reasoning_blocks
        .iter()
        .filter(|block| {
            !block
                .provider_hint
                .as_deref()
                .is_some_and(|h| h.starts_with(PERSISTENT_OUTPUT) || h.starts_with(TOOL_CALL_EXTRA))
        })
        .find_map(|block| block.signature.clone());
    match protocol {
        Protocol::Anthropic => {
            let mut blocks = Vec::new();
            for block in &source.reasoning_blocks {
                if block.provider_hint.as_deref().is_some_and(|h| {
                    h.starts_with(PERSISTENT_OUTPUT) || h.starts_with(TOOL_CALL_EXTRA)
                }) {
                    continue;
                }
                let is_foreign_gemini = block.provider_hint.as_deref() == Some(GEMINI_SIGNATURE);
                if let Some(text) = &block.text {
                    if !text.is_empty() {
                        let mut thinking = json!({"type": "thinking", "thinking": text});
                        if !is_foreign_gemini {
                            if let Some(signature) = &block.signature {
                                thinking["signature"] = json!(signature);
                            }
                        }
                        blocks.push(thinking);
                    }
                }
                if let Some(data) = &block.redacted_data {
                    if !data.is_empty() {
                        blocks.push(json!({"type": "redacted_thinking", "data": data}));
                    }
                }
            }
            if !source.content.is_empty() {
                blocks.push(json!({"type": "text", "text": source.content}));
            }
            if !blocks.is_empty() {
                message["content"] = Value::Array(blocks);
            }
        }
        Protocol::Responses => {
            if omit_encrypted_reasoning {
                return;
            }
            let mut items = Vec::new();
            for block in &source.reasoning_blocks {
                if block.provider_hint.as_deref().is_some_and(|h| {
                    h.starts_with(PERSISTENT_OUTPUT) || h.starts_with(TOOL_CALL_EXTRA)
                }) {
                    continue;
                }
                let Some(encrypted) = block.redacted_data.as_deref().filter(|s| !s.is_empty())
                else {
                    continue;
                };
                // Enforce cross-account encrypted_content isolation: only replay
                // blobs created by Responses on the same account (or legacy untagged
                // `"responses"` blocks).
                let compatible = match (block.provider_hint.as_deref(), responses_account_hint) {
                    (None, _) | (Some("responses"), _) => true,
                    (Some(hint), Some(target_hint)) if hint == target_hint => true,
                    (Some(hint), None) if hint.starts_with("responses") => true,
                    _ => false,
                };
                if !compatible {
                    continue;
                }
                let mut item = serde_json::Map::new();
                item.insert("type".to_owned(), json!("reasoning"));
                if let Some(id) = block.signature.as_deref().filter(|s| !s.is_empty()) {
                    item.insert("id".to_owned(), json!(id));
                }
                let summary = match block.text.as_deref().filter(|s| !s.is_empty()) {
                    Some(text) => json!([{"type": "summary_text", "text": text}]),
                    None => json!([]),
                };
                item.insert("summary".to_owned(), summary);
                item.insert("encrypted_content".to_owned(), json!(encrypted));
                items.push(Value::Object(item));
            }
            if !items.is_empty() {
                message["_responses_reasoning_items"] = Value::Array(items);
            }
        }
        Protocol::Gemini => {
            attach_gemini_tool_call_extras(message, source, signed_gemini.as_deref());
        }
        _ => {
            let text: String = source
                .reasoning_blocks
                .iter()
                .filter(|block| {
                    !block.provider_hint.as_deref().is_some_and(|h| {
                        h.starts_with(PERSISTENT_OUTPUT) || h.starts_with(TOOL_CALL_EXTRA)
                    })
                })
                .filter_map(|block| block.text.as_deref())
                .collect::<Vec<_>>()
                .join("\n");
            if !text.is_empty() {
                message["reasoning_content"] = json!(text);
            }
            if protocol == Protocol::OpenAi && crate::family::is_gemini(model) {
                attach_gemini_tool_call_extras(message, source, signed_gemini.as_deref());
            }
        }
    }
}

/// Re-attaches stored per-call Gemini `extra_content` (such as
/// `google.thought_signature`) onto matching tool calls, falling back to the
/// message-level `signed_gemini` signature on the first call when absent.
fn attach_gemini_tool_call_extras(
    message: &mut Value,
    source: &Message,
    signed_gemini: Option<&str>,
) {
    let Some(Value::Array(calls)) = message.get_mut("tool_calls") else {
        return;
    };
    let mut attached_signature = false;
    for block in &source.reasoning_blocks {
        let Some(call_id) = block
            .provider_hint
            .as_deref()
            .and_then(|hint| hint.strip_prefix(TOOL_CALL_EXTRA))
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(raw) = block.redacted_data.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Ok(Value::Object(extra_obj)) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if !extra_obj.contains_key("google") {
            continue;
        }
        for call in calls.iter_mut() {
            let Some(call_obj) = call.as_object_mut() else {
                continue;
            };
            if call_obj.get("id").and_then(Value::as_str) == Some(call_id) {
                if extra_obj
                    .get("google")
                    .and_then(|g| g.get("thought_signature"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                {
                    attached_signature = true;
                }
                call_obj.insert("extra_content".to_owned(), Value::Object(extra_obj.clone()));
                break;
            }
        }
    }
    if !attached_signature {
        if let Some(signature) = signed_gemini {
            if let Some(Value::Object(first)) = calls.first_mut() {
                let mut extra = first
                    .get("extra_content")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut google = extra
                    .get("google")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                google.insert("thought_signature".to_owned(), json!(signature));
                extra.insert("google".to_owned(), Value::Object(google));
                first.insert("extra_content".to_owned(), Value::Object(extra));
            }
        }
    }
}

/// Attaches one compiler breakpoint to the last content block, never to an
/// empty `text` block. A pure tool-call assistant keeps only `tool_use`
/// blocks, so the marker lands on the final tool call.
fn mark_compiler_breakpoint(message: &mut Value, marker: Value) {
    let content = match message.get_mut("content") {
        Some(Value::Array(blocks)) => {
            if let Some(Value::Object(last)) = blocks.last_mut() {
                if last.get("type").and_then(Value::as_str) == Some("text")
                    && last
                        .get("text")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                {
                    blocks.pop();
                }
            }
            if let Some(Value::Object(last)) = blocks.last_mut() {
                last.insert("cache_control".to_owned(), marker);
            }
            return;
        }
        Some(Value::String(text)) if !text.is_empty() => Value::Array(vec![
            json!({"type": "text", "text": text, "cache_control": marker}),
        ]),
        _ => {
            // A pure tool-call assistant has no content array yet; the marker
            // is hoisted onto the last `tool_use` block by `to_anthropic`.
            message["cache_control"] = marker;
            return;
        }
    };
    message["content"] = content;
}

/// Ensures Anthropic's global `cache_control` count never exceeds
/// `max_blocks` across `tools`, `system` and `messages`. Returns whether any
/// byte changed, so callers can skip re-encoding an unchanged payload.
pub fn cap_anthropic_cache_controls(req_body: &mut serde_json::Value, max_blocks: usize) -> bool {
    let Some(root) = req_body.as_object_mut() else {
        return false;
    };
    let mut changed = false;

    // A breakpoint on an empty text block is an immediate HTTP 400. Drop the
    // marker (never the block) so a malformed compiler view still sends.
    if let Some(messages) = root.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
                continue;
            };
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && block
                        .get("text")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                    && block
                        .as_object_mut()
                        .and_then(|object| object.remove("cache_control"))
                        .is_some()
                {
                    changed = true;
                }
            }
        }
    }

    let count_controls = |root: &serde_json::Map<String, Value>| -> usize {
        let mut count = 0usize;
        for key in ["tools", "system"] {
            if let Some(blocks) = root.get(key).and_then(Value::as_array) {
                count += blocks
                    .iter()
                    .filter(|block| block.get("cache_control").is_some())
                    .count();
            }
        }
        if let Some(messages) = root.get("messages").and_then(Value::as_array) {
            for message in messages {
                if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                    count += blocks
                        .iter()
                        .filter(|block| block.get("cache_control").is_some())
                        .count();
                }
            }
        }
        count
    };

    let mut total = count_controls(root);
    if total <= max_blocks {
        return changed;
    }
    // Only when over Anthropic's ceiling: if `system` already carries a
    // cache_control marker, trim `tools` first because Anthropic caches
    // `tools` + `system` together under `system`'s breakpoint in prefix order.
    let system_has_control = root
        .get("system")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block.get("cache_control").is_some())
        });
    if system_has_control {
        if let Some(tools) = root.get_mut("tools").and_then(Value::as_array_mut) {
            for tool in tools {
                if total <= max_blocks {
                    break;
                }
                if tool
                    .as_object_mut()
                    .and_then(|object| object.remove("cache_control"))
                    .is_some()
                {
                    total -= 1;
                    changed = true;
                }
            }
        }
    }
    if total <= max_blocks {
        return changed;
    }
    if let Some(system) = root.get_mut("system").and_then(Value::as_array_mut) {
        for block in system {
            if total <= max_blocks {
                break;
            }
            if block
                .as_object_mut()
                .and_then(|object| object.remove("cache_control"))
                .is_some()
            {
                total -= 1;
                changed = true;
            }
        }
    }
    if total > max_blocks {
        if let Some(messages) = root.get_mut("messages").and_then(Value::as_array_mut) {
            for message in messages {
                if total <= max_blocks {
                    break;
                }
                if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                    for block in blocks {
                        if total <= max_blocks {
                            break;
                        }
                        if block
                            .as_object_mut()
                            .and_then(|object| object.remove("cache_control"))
                            .is_some()
                        {
                            total -= 1;
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    changed
}

/// The transport must retain bytes received before a failure and must observe
/// cancellation while blocked. It owns policy, deadlines and response framing;
/// ambiguous delivery/read failures must never cause a blind resend.
pub trait TransportPort: Send + Sync {
    fn exchange(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> TransportResponse;
}

/// Typed pre-dispatch outbound route availability failure.
///
/// Produced before any request byte is written, so it is distinct from
/// delivery-unknown transport failures and safe to retry without replaying a
/// delivered body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteAvailabilityFailure {
    /// No route is configured for this destination/scope.
    NotConfigured,
    /// Configured routes exist, but every candidate is currently unhealthy or
    /// quota-exhausted.
    AllUnhealthy,
    /// The route policy could not be evaluated.
    PolicyFailed(String),
}

impl RouteAvailabilityFailure {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NotConfigured => "not_configured",
            Self::AllUnhealthy => "all_unhealthy",
            Self::PolicyFailed(_) => "policy_failed",
        }
    }

    pub fn retryable(&self) -> bool {
        true
    }

    pub fn detail(&self) -> String {
        match self {
            Self::NotConfigured => "No outbound network route is configured".into(),
            Self::AllUnhealthy => "All configured outbound network routes are unhealthy".into(),
            Self::PolicyFailed(detail) => {
                format!("Outbound network route policy could not be evaluated: {detail}")
            }
        }
    }
}

fn route_unavailable(reason: RouteAvailabilityFailure) -> TransportFailure {
    TransportFailure::RouteUnavailable(reason)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportFailure {
    /// The request was provably not delivered to the provider (no request bytes
    /// were sent, or the request body/END_STREAM was not completed). Safe to
    /// replay on a fresh connection because the upstream cannot have a complete
    /// request to process or bill.
    NotDelivered(String),
    /// The full request body was sent but no response head/output was observed.
    /// Delivery is unknown: the upstream may have received and charged the
    /// request. Automatic replay is forbidden; callers must surface the
    /// ambiguity instead of double-sending.
    DeliveryUnknown(String),
    Cancelled,
    Internal(String),
    RouteUnavailable(RouteAvailabilityFailure),
}

impl TransportFailure {
    /// A request body was fully written but the response head was lost before
    /// any provider response bytes arrived. Delivery is unknown, so automatic
    /// replay is not safe (the upstream may have already processed/billed it).
    fn response_head_lost(detail: String) -> Self {
        Self::DeliveryUnknown(detail)
    }

    /// A request was provably not delivered (connect/proxy/TLS setup failed
    /// before any HTTP request body was sent, or the request body was not
    /// completed). Safe to replay on a fresh connection.
    fn not_delivered(detail: String) -> Self {
        Self::NotDelivered(detail)
    }

    /// Whether this failure is safe to replay automatically without risking a
    /// duplicate upstream execution/charge. Only provably-not-delivered
    /// transport failures qualify; unknown delivery never does.
    pub fn safe_to_replay_without_delivery(&self) -> bool {
        matches!(self, Self::NotDelivered(_))
    }

    pub fn detail(&self) -> &str {
        match self {
            Self::NotDelivered(detail) | Self::DeliveryUnknown(detail) | Self::Internal(detail) => {
                detail
            }
            Self::Cancelled => "cancelled",
            Self::RouteUnavailable(reason) => match reason {
                RouteAvailabilityFailure::NotConfigured => {
                    "No outbound network route is configured"
                }
                RouteAvailabilityFailure::AllUnhealthy => {
                    "All configured outbound network routes are unhealthy"
                }
                RouteAvailabilityFailure::PolicyFailed(_) => {
                    "Outbound network route policy could not be evaluated"
                }
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TransportResponse {
    /// None means no response headers arrived.
    pub status: Option<u16>,
    pub body: Vec<u8>,
    pub failure: Option<TransportFailure>,
}

/// Single-pass streaming evidence captured without buffering HTTP-200 raw SSE bodies.
#[derive(Debug, Clone, PartialEq)]
struct StreamEvidence {
    response_id: Option<String>,
    verified_openai_usage: Option<Value>,
    verified_anthropic_billing: Option<stream::VerifiedAnthropicBilling>,
}

/// Full evidence for hosts needing usage on failed/refused responses or exact
/// raised attributes (including learned limits). Not a credential-bearing request.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderReport {
    pub outcome: ProviderOutcome,
    pub parsed: Option<canonical::Result<StreamOutcome>>,
    pub response: TransportResponse,
    stream_evidence: Option<StreamEvidence>,
}

/// Rebuild the structured thinking state the stream parser recorded on the
/// finished message (Anthropic `thinking_signature`, Responses `encrypted_content`).
// The existing opaque reasoning sidecar survives checkpoint/recovery. A
// distinct tag prevents this ordered output from becoming an encrypted blob
// on other Responses accounts or a redacted_thinking block on Anthropic.
const PERSISTENT_OUTPUT: &str = "persistent-output:";
const TOOL_CALL_EXTRA: &str = "tool-call-extra:";
const GEMINI_SIGNATURE: &str = "gemini";

fn reasoning_from_finished(
    done: &stream::Finished,
    protocol: Protocol,
    responses_account_hint: Option<&str>,
) -> Vec<ReasoningBlock> {
    if let Some(output) = &done.responses_persistent_output {
        let account = responses_account_hint
            .filter(|s| !s.is_empty())
            .unwrap_or("responses");
        return vec![ReasoningBlock {
            provider_hint: Some(format!("{PERSISTENT_OUTPUT}{account}")),
            redacted_data: Some(output.to_string()),
            ..Default::default()
        }];
    }
    if !done.responses_reasoning_items.is_empty() {
        let hint = responses_account_hint
            .filter(|s| !s.is_empty())
            .unwrap_or("responses")
            .to_owned();
        let mut blocks = Vec::with_capacity(done.responses_reasoning_items.len());
        for item in &done.responses_reasoning_items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let encrypted = obj
                .get("encrypted_content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let Some(redacted_data) = encrypted else {
                continue;
            };
            let signature = obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let summary_text = obj
                .get("summary")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .filter(|s| !s.is_empty());
            blocks.push(ReasoningBlock {
                text: summary_text,
                signature,
                redacted_data: Some(redacted_data),
                provider_hint: Some(hint.clone()),
            });
        }
        if !blocks.is_empty() {
            return blocks;
        }
    }
    reasoning_from_finished_message(&done.message, protocol)
}

fn reasoning_from_finished_message(
    message: &serde_json::Map<String, Value>,
    protocol: Protocol,
) -> Vec<ReasoningBlock> {
    let text = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let message_signature = message
        .get("thinking_signature")
        .and_then(Value::as_str)
        .filter(|signature| !signature.is_empty())
        .map(str::to_owned);
    let redacted_data = message
        .get("redacted_thinking")
        .and_then(Value::as_str)
        .filter(|data| !data.is_empty())
        .map(str::to_owned);
    // Gemini thought signatures ride on individual tool calls
    // (`extra_content.google.thought_signature`). Tag the folded block with
    // `GEMINI_SIGNATURE` when the signature came from `extra_content` so
    // Anthropic failover never replays a Gemini signature as a Claude thinking
    // signature, and preserve per-call extras when multiple calls carry
    // `extra_content` so every call replays its own signature on Gemini /
    // Gemini-over-OpenAI.
    let mut extra_calls: Vec<(&str, &Value)> = Vec::new();
    let mut gemini_signature: Option<String> = None;
    let mut first_call_has_extra = false;
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (call_idx, call) in calls.iter().enumerate() {
            let Some(call_obj) = call.as_object() else {
                continue;
            };
            let Some(extra) = call_obj
                .get("extra_content")
                .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
            else {
                continue;
            };
            if call_idx == 0 {
                first_call_has_extra = true;
            }
            if gemini_signature.is_none() {
                gemini_signature = extra
                    .get("google")
                    .and_then(|g| g.get("thought_signature"))
                    .and_then(Value::as_str)
                    .filter(|sig| !sig.is_empty())
                    .map(str::to_owned);
            }
            if let Some(call_id) = call_obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                extra_calls.push((call_id, extra));
            }
        }
    }
    let from_gemini_extra = message_signature.is_none() && gemini_signature.is_some();
    let signature = message_signature.or(gemini_signature);
    let is_gemini_signature =
        signature.is_some() && (from_gemini_extra || protocol == Protocol::Gemini);
    let mut blocks = Vec::new();
    if text.is_some() || signature.is_some() || redacted_data.is_some() {
        blocks.push(ReasoningBlock {
            text,
            signature,
            redacted_data,
            provider_hint: is_gemini_signature.then(|| GEMINI_SIGNATURE.to_owned()),
        });
    }
    if extra_calls.len() > 1 || (extra_calls.len() == 1 && !first_call_has_extra) {
        for (call_id, extra) in extra_calls {
            blocks.push(ReasoningBlock {
                text: None,
                signature: None,
                redacted_data: Some(extra.to_string()),
                provider_hint: Some(format!("{TOOL_CALL_EXTRA}{call_id}")),
            });
        }
    }
    blocks
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinishReasonAction {
    /// Normal completion mapped to canonical engine finish reason (`"stop"`,
    /// `"tool_calls"`, or `"length"`).
    Complete(&'static str),
    /// Provider halted because the request/response exceeded context capacity.
    ContextOverflow,
    /// Provider refused or safety-filtered the output.
    ContentFilter,
    /// Provider closed the stream with an abnormal/interrupted upstream status
    /// (e.g. DeepSeek `insufficient_system_resource`, gateway `error`/`abort`).
    AbnormalDrop,
    /// Unrecognized finish reason outside the engine contract.
    Unsupported,
}

fn classify_finish_reason(raw: &str) -> FinishReasonAction {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return FinishReasonAction::Unsupported;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "stop" | "end_turn" | "stop_sequence" | "pause_turn" | "eos" | "completed" => {
            FinishReasonAction::Complete("stop")
        }
        "tool_calls" | "tool_use" | "function_call" => FinishReasonAction::Complete("tool_calls"),
        "length" | "max_tokens" | "max_output_tokens" => FinishReasonAction::Complete("length"),
        "model_context_window_exceeded" | "context_length_exceeded" | "context_limit" => {
            FinishReasonAction::ContextOverflow
        }
        "content_filter"
        | "refusal"
        | "sensitive"
        | "safety"
        | "recitation"
        | "blocklist"
        | "prohibited_content"
        | "spii"
        | "image_safety"
        | "image_prohibited_content"
        | "image_recitation" => FinishReasonAction::ContentFilter,
        "insufficient_system_resource"
        | "error"
        | "network_error"
        | "server_error"
        | "internal_error"
        | "upstream_error"
        | "overloaded"
        | "timeout"
        | "timed_out"
        | "abort"
        | "aborted"
        | "cancelled"
        | "canceled"
        | "failed"
        | "incomplete"
        | "unknown"
        | "other"
        | "malformed_function_call"
        | "unexpected_tool_call"
        | "too_many_tool_calls"
        | "language"
        | "no_image"
        | "image_other" => FinishReasonAction::AbnormalDrop,
        _ => FinishReasonAction::Unsupported,
    }
}

/// Bounded, key-only description of a finished message the engine cannot
/// replay losslessly. Names the offending finish reason, message keys and
/// per-call keys so the settlement log identifies the drifted field instead
/// of repeating one opaque string for three distinct gates.
fn replay_refusal_detail(done: &stream::Finished) -> String {
    let finish_reason: String = done
        .finish_reason()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(64)
        .collect();
    let mut detail = format!("unsupported engine replay metadata: finish_reason={finish_reason}");
    let message_keys: Vec<&str> = done.message.keys().map(String::as_str).collect();
    detail.push_str(&format!(" message_keys=[{}]", message_keys.join(",")));
    if let Some(calls) = done.message.get("tool_calls").and_then(Value::as_array) {
        let mut call_keys: Vec<&str> = Vec::new();
        for call in calls {
            if let Some(map) = call.as_object() {
                let bad: Vec<&str> = map
                    .keys()
                    .map(String::as_str)
                    .filter(|key| {
                        !matches!(
                            *key,
                            "id" | "type" | "function" | "extra_content" | "caller"
                        )
                    })
                    .collect();
                if !bad.is_empty() {
                    call_keys.extend(bad);
                    break;
                }
            }
        }
        if !call_keys.is_empty() {
            detail.push_str(&format!(" tool_call_keys=[{}]", call_keys.join(",")));
        }
    }
    detail
}

fn classify_http_error_outcome(status: u16, detail: String) -> ProviderOutcome {
    if status == 413 || (status == 400 && stream::errors::is_prompt_too_long_message(&detail)) {
        return ProviderOutcome::ContextOverflow { detail };
    }
    ProviderOutcome::HttpError {
        status,
        partial_text: String::new(),
        detail,
    }
}

fn map_parsed_outcome(
    parsed: &canonical::Result<StreamOutcome>,
    partial_text: String,
    allow_thinking_projection: bool,
    protocol: Protocol,
    claude_tool_name_map: &HashMap<String, String>,
    responses_account_hint: Option<&str>,
) -> ProviderOutcome {
    match parsed {
        Err(error) => ProviderOutcome::Internal {
            detail: error.to_string(),
        },
        Ok(StreamOutcome::Raised(raised)) => {
            let raised_json = raised.to_json();
            let detail = raised_json.to_string();
            if raised.class == "PromptTooLongError" {
                return ProviderOutcome::ContextOverflow { detail };
            }
            if raised.class == "ContentFilterError" {
                return ProviderOutcome::HttpError {
                    status: 450,
                    partial_text,
                    detail,
                };
            }
            if raised.class == "ModelRefusalError" {
                return ProviderOutcome::ContentFilter {
                    partial_text,
                    detail,
                };
            }
            let explicit_status = raised
                .status_code
                .and_then(|status| u16::try_from(status).ok())
                .filter(|&s| s >= 400);
            if let Some(status) = explicit_status {
                return ProviderOutcome::HttpError {
                    status,
                    detail,
                    partial_text,
                };
            }
            // SSE error frames that carry `status_code: None` or `Some(0)` (e.g.
            // `RateLimitError`, `ProviderStreamError`, `ModelRouteMissingError`)
            // must flow through the single supply classifier rather than dropping
            // into `ProviderOutcome::Internal` and aborting failover.
            let route = tofu_model_routing::resilience::RouteIdentity::default();
            let verdict = tofu_model_routing::resilience::classify_supply_signal(
                &tofu_model_routing::resilience::RawFailureSignal {
                    source: tofu_model_routing::resilience::ObservationSource::LiveSse,
                    http_status: None,
                    headers: &[],
                    error_code: Some(raised.class),
                    body_or_detail: &detail,
                    route: &route,
                    now_ms: current_unix_ms(),
                    oauth_refresh_exhausted: false,
                },
            );
            match verdict.class {
                tofu_model_routing::resilience::FailureClass::ContextOverflow => {
                    ProviderOutcome::ContextOverflow { detail }
                }
                tofu_model_routing::resilience::FailureClass::ContentPolicy => {
                    ProviderOutcome::ContentFilter {
                        partial_text,
                        detail,
                    }
                }
                _ if matches!(
                    raised.class,
                    "RateLimitError"
                        | "ModelRouteUnavailableError"
                        | "ModelRouteMissingError"
                        | "RetryableAPIError"
                        | "PermissionError_"
                        | "BadRequestError"
                        | "ProviderStreamError"
                ) || verdict.class.marks_supply_unhealthy() =>
                {
                    ProviderOutcome::HttpError {
                        status: verdict.synthesized_http_status(None),
                        detail,
                        partial_text,
                    }
                }
                _ => ProviderOutcome::Internal { detail },
            }
        }
        Ok(StreamOutcome::Finished(done)) if done.state != "provider_finished" => {
            ProviderOutcome::Dropped {
                partial_text,
                detail: format!(
                    "{} (malformed frames: {})",
                    done.state, done.malformed_frame_count
                ),
            }
        }
        Ok(StreamOutcome::Finished(done)) if done.is_model_refusal() => {
            ProviderOutcome::ContentFilter {
                partial_text,
                detail: done
                    .model_refusal
                    .as_ref()
                    .map(Value::to_string)
                    .unwrap_or_else(|| "content_filter".into()),
            }
        }
        Ok(StreamOutcome::Finished(done)) => {
            let raw_finish = done.finish_reason();
            let finish_action = classify_finish_reason(raw_finish);
            match finish_action {
                FinishReasonAction::ContextOverflow => {
                    return ProviderOutcome::ContextOverflow {
                        detail: format!("provider stopped with finish_reason={raw_finish}"),
                    };
                }
                FinishReasonAction::ContentFilter => {
                    return ProviderOutcome::ContentFilter {
                        partial_text,
                        detail: done
                            .model_refusal
                            .as_ref()
                            .map(Value::to_string)
                            .unwrap_or_else(|| raw_finish.to_owned()),
                    };
                }
                FinishReasonAction::AbnormalDrop => {
                    return ProviderOutcome::Dropped {
                        partial_text,
                        detail: format!(
                            "provider stream terminated abnormally (finish_reason={raw_finish})"
                        ),
                    };
                }
                FinishReasonAction::Complete(_) | FinishReasonAction::Unsupported => {}
            }
            let calls = done.message.get("tool_calls").and_then(Value::as_array);
            let tool_calls: Vec<ToolCall> = calls
                .into_iter()
                .flatten()
                .map(|call| {
                    let wire_name = call["function"]["name"].as_str().unwrap_or("");
                    let name = claude_tool_name_map
                        .get(wire_name)
                        .map(String::as_str)
                        .unwrap_or(wire_name)
                        .to_owned();
                    ToolCall {
                        id: call["id"].as_str().unwrap_or("").to_owned(),
                        name,
                        arguments: call["function"]["arguments"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned(),
                    }
                })
                .collect();
            // Buffered `decode` rejects provider-private reasoning metadata because
            // engine `Message` does not replay it; incremental `stream_decode`
            // projects thinking live through `StreamItem::Thinking` so reasoning
            // models (Anthropic thinking, OpenAI Responses reasoning, Chat reasoning)
            // complete cleanly. Per-call wire fields the parser already converges
            // (`extra_content` thought signatures, `caller`) are replayable by
            // construction: every protocol encoder projects `id`/`name`/
            // `arguments` and drops or re-reads them, so they never refuse.
            let key_allowed = |key: &str| {
                matches!(key, "role" | "content" | "tool_calls")
                    || (allow_thinking_projection
                        && matches!(
                            key,
                            "reasoning_content" | "thinking_signature" | "redacted_thinking"
                        ))
            };
            if matches!(finish_action, FinishReasonAction::Unsupported)
                || done.message.keys().any(|key| !key_allowed(key.as_str()))
                || calls.into_iter().flatten().any(|call| {
                    call.as_object().is_some_and(|map| {
                        map.keys().any(|key| {
                            !matches!(
                                key.as_str(),
                                "id" | "type" | "function" | "extra_content" | "caller"
                            )
                        })
                    })
                })
            {
                ProviderOutcome::Internal {
                    detail: replay_refusal_detail(done),
                }
            } else {
                let FinishReasonAction::Complete(canonical_finish) = finish_action else {
                    return ProviderOutcome::Internal {
                        detail: replay_refusal_detail(done),
                    };
                };
                if canonical_finish == "tool_calls" && tool_calls.is_empty() {
                    return ProviderOutcome::Dropped {
                        partial_text,
                        detail: format!("tool_payload_missing (finish_reason={raw_finish})"),
                    };
                }
                ProviderOutcome::Completed {
                    text: partial_text,
                    tool_calls,
                    finish_reason: canonical_finish.to_owned(),
                    usage: Value::Object(done.usage.clone()),
                    reasoning_blocks: reasoning_from_finished(
                        done,
                        protocol,
                        responses_account_hint,
                    ),
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn persistent_replays_clock_deadline_and_encrypted_items_in_order_only_on_same_account() {
    use super::types::Role;
    let profile = json!({"features":{"responses_persistent_reasoning":"supported"},
        "reasoning":{"support":"supported","wire_format":"reasoning_effort","default_effort":"medium","supported_efforts":["medium","max"]}});
    let mut route = RouteSpec::plain("https://api.openai.com/v1", "fixture");
    route.inference_profile = Some(&profile);
    let config = json!({"thinkingDepth":"persistent","thinkingEnabled":true});
    let reasoning = super::tools::surface::resolve_reasoning_config(config.as_object().unwrap());
    let tools =
        [json!({"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}})];
    let mut options = RequestOptions {
        protocol: Protocol::Responses,
        route,
        max_tokens: 512,
        temperature: None,
        tools: Some(&tools),
        reasoning: reasoning.as_ref(),
    };
    let model = "gpt-6.3-astra";
    let mut messages = vec![Message::text(Role::User, "check")];
    let extras = json!({"_tofuResponsesAccountHint":"responses:one"});
    let first = prepare_with_extras(
        &ProviderRequest::new(model.into(), messages.clone(), 1, true),
        &options,
        extras.as_object(),
    )
    .unwrap();
    let call = json!({"id":"fc_1","type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"});
    let output = json!([
        {"type":"reasoning_deadline","deadline":"2026-12-08T14:00:00Z","reason":"activated"},
        {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"},
        {"type":"current_time_reminder","current_time":"2026-12-07T14:20:00Z"},
        {"type":"clock_call","call_id":"clock_1"}, {"type":"clock_call_output","call_id":"clock_1","output":"14:20"},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Checking"}],"phase":"commentary"},
        call
    ]);
    let events = [
        json!({"type":"response.output_item.added","output_index":6,"item":call}),
        json!({"type":"response.output_item.done","output_index":6,"item":call}),
        json!({"type":"response.completed","response":{"status":"completed","output":output}}),
    ];
    let body = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>()
        .into_bytes();
    let report = decode(
        &first,
        TransportResponse {
            status: Some(200),
            body,
            failure: None,
        },
        "trace",
    );
    let ProviderOutcome::Completed {
        text,
        tool_calls,
        reasoning_blocks,
        ..
    } = report.outcome
    else {
        panic!("{:?}", report.outcome)
    };
    assert_eq!(tool_calls.len(), 1);
    let mut assistant = Message::text(Role::Assistant, text);
    assistant.tool_calls = tool_calls;
    assistant.reasoning_blocks = reasoning_blocks;
    messages.push(assistant);
    messages.push(Message::tool_result("call_1", "result"));
    let second = ProviderRequest::new(model.into(), messages, 2, true);
    let next = prepare_with_extras(&second, &options, extras.as_object()).unwrap();
    let payload: Value = serde_json::from_slice(&next.sealed.payload).unwrap();
    assert_eq!(
        payload["reasoning"]["experimental"]["persistent"]["deadline"],
        "24h"
    );
    assert_eq!(payload["tools"][1], json!({"type":"clock"}));
    let input = payload["input"].as_array().unwrap();
    assert_eq!(&input[1..input.len() - 1], output.as_array().unwrap());
    assert_eq!(input.last().unwrap()["type"], "function_call_output");
    let foreign = json!({"_tofuResponsesAccountHint":"responses:two"});
    assert!(prepare_with_extras(&second, &options, foreign.as_object()).is_err());
    let fixed = json!({"thinking_depth":"max"});
    options.reasoning = Some(&fixed);
    let normal = prepare_with_extras(&second, &options, extras.as_object()).unwrap();
    assert!(!String::from_utf8(normal.sealed.payload)
        .unwrap()
        .contains("reasoning_deadline"));
}

pub fn decode(
    request: &PreparedRequest,
    response: TransportResponse,
    trace_id: &str,
) -> ProviderReport {
    let parsed = (response.status == Some(200)).then(|| {
        stream::parse_request(
            request.protocol,
            &request.model,
            Some(request.max_tokens),
            trace_id,
            &response.body,
        )
    });
    let partial_text = match &parsed {
        Some(Ok(StreamOutcome::Finished(done))) => done
            .message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    };
    let outcome = match &response.failure {
        Some(TransportFailure::Cancelled) => ProviderOutcome::Cancelled { partial_text },
        Some(TransportFailure::NotDelivered(detail)) => ProviderOutcome::Dropped {
            partial_text,
            detail: detail.clone(),
        },
        Some(TransportFailure::DeliveryUnknown(detail)) => ProviderOutcome::Dropped {
            partial_text,
            detail: delivery_unknown_outcome_detail(detail.clone()),
        },
        Some(TransportFailure::Internal(detail)) => ProviderOutcome::Internal {
            detail: detail.clone(),
        },
        Some(TransportFailure::RouteUnavailable(reason)) => ProviderOutcome::RouteUnavailable {
            reason: reason.clone(),
        },
        None => match response.status {
            Some(status) if status != 200 => classify_http_error_outcome(
                status,
                String::from_utf8_lossy(&response.body).into_owned(),
            ),
            None => ProviderOutcome::Internal {
                detail: "transport returned neither status nor failure".into(),
            },
            Some(_) => map_parsed_outcome(
                parsed.as_ref().expect("200 response parsed"),
                partial_text,
                false,
                request.protocol,
                &request.claude_tool_name_map,
                request.responses_account_hint.as_deref(),
            ),
        },
    };
    ProviderReport {
        outcome,
        parsed,
        response,
        stream_evidence: None,
    }
}

/// Buffered adapter; the host supplies a request-scoped trace identity.
/// Use `exchange` when the full parser report is needed, not just engine policy.
pub struct WireProvider<'a, T> {
    /// The exact model admitted for this fixed route; no cross-provider fallback.
    pub model: &'a str,
    pub transport: T,
    pub options: RequestOptions<'a>,
    pub trace_id: String,
}

impl<T: TransportPort> WireProvider<'_, T> {
    pub fn exchange(
        &self,
        request: &ProviderRequest,
        cancel: &CancelToken,
    ) -> canonical::Result<ProviderReport> {
        if request.model != self.model {
            return Err(canonical::Error::Unsupported(
                "fixed-route provider cannot dispatch another model".into(),
            ));
        }
        let prepared = prepare(request, &self.options)?;
        let response = if cancel.is_cancelled() {
            TransportResponse {
                status: None,
                body: Vec::new(),
                failure: Some(TransportFailure::Cancelled),
            }
        } else {
            self.transport
                .exchange(&prepared.sealed, &self.trace_id, cancel)
        };
        let mut report = decode(&prepared, response, &self.trace_id);
        if cancel.is_cancelled() {
            let partial_text = match &report.parsed {
                Some(Ok(StreamOutcome::Finished(done))) => done
                    .message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                _ => String::new(),
            };
            report.outcome = ProviderOutcome::Cancelled { partial_text };
        }
        Ok(report)
    }
}

impl<T: TransportPort> ProviderPort for WireProvider<'_, T> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        let report = match self.exchange(request, cancel) {
            Ok(report) => report,
            Err(error) => {
                return ProviderOutcome::Internal {
                    detail: error.to_string(),
                }
            }
        };
        if let ProviderOutcome::Completed {
            text, tool_calls, ..
        } = &report.outcome
        {
            if !text.is_empty() {
                on_item(StreamItem::Text(text.clone()));
            }
            for call in tool_calls {
                if cancel.is_cancelled() {
                    return ProviderOutcome::Cancelled {
                        partial_text: text.clone(),
                    };
                }
                on_item(StreamItem::ToolCall(call.clone()));
            }
            if cancel.is_cancelled() {
                return ProviderOutcome::Cancelled {
                    partial_text: text.clone(),
                };
            }
        }
        report.outcome
    }
}

// ── Incremental HTTP/1.1 streaming transport and provider ────────────────────

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Deterministically classify an HTTP error as upstream quota exhaustion (monthly/daily
/// plan quota exhausted, billing hard limit, credit balance depleted) as opposed to a
/// short-lived burst rate limit.
///
/// Delegates to the single shared authority in `tofu_model_routing::health`.
pub fn is_quota_exhausted_http_error(status: u16, detail: &str) -> bool {
    tofu_model_routing::health::is_quota_exhausted_http_error(status, detail)
}

fn next_utc_midnight_ms(now_ms: u64) -> u64 {
    const DAY_MS: u64 = 86_400_000;
    ((now_ms / DAY_MS) + 1).saturating_mul(DAY_MS)
}

/// Parsed HTTP/1.1 response status and framing metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct Http1ResponseHead {
    pub status: u16,
    pub chunked: bool,
    pub content_length: Option<u64>,
    pub retry_after_secs: Option<u64>,
    pub response_meta: UpstreamResponseMeta,
}

/// Read an HTTP/1.1 response status line and headers (skipping any `100 Continue`
/// interim header blocks) without buffering body bytes past the header boundary.
pub fn read_http1_head<R: BufRead>(reader: &mut R) -> io::Result<Http1ResponseHead> {
    read_http1_head_with_connection(reader).map(|(head, _)| head)
}

/// Exact byte length of an RFC 9112 CRLF line terminator (`\r\n`).
const HTTP1_CRLF_BYTES: usize = 2;

fn read_http1_head_with_connection<R: BufRead>(
    reader: &mut R,
) -> io::Result<(Http1ResponseHead, bool)> {
    let mut remaining = MAX_HEADER_BYTES;
    loop {
        let mut status_line = String::new();
        let read = read_http_line_bounded(reader, &mut status_line, remaining)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before HTTP response status line",
            ));
        }
        remaining = remaining.checked_sub(read).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP response headers exceeded maximum length",
            )
        })?;
        let trimmed = status_line.trim_end_matches(['\r', '\n']);
        let mut parts = trimmed.split_whitespace();
        let version = parts.next().unwrap_or("");
        if !version.starts_with("HTTP/1.") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid HTTP status line: {trimmed}"),
            ));
        }
        let is_http10 = version == "HTTP/1.0";
        let status: u16 = parts
            .next()
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid HTTP status code: {trimmed}"),
                )
            })?;
        let mut chunked = false;
        let mut content_length: Option<u64> = None;
        let mut saw_close = false;
        let mut saw_keep_alive = false;
        let mut captured_headers: Vec<(String, String)> = Vec::new();
        loop {
            let mut line = String::new();
            let n = read_http_line_bounded(reader, &mut line, remaining)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before end of HTTP response headers",
                ));
            }
            remaining = remaining.checked_sub(n).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP response headers exceeded maximum length",
                )
            })?;
            let header = line.trim_end_matches(['\r', '\n']);
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                let name = name.trim();
                let value = value.trim();
                if name.eq_ignore_ascii_case("transfer-encoding") {
                    if value
                        .split(',')
                        .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
                    {
                        chunked = true;
                    }
                } else if name.eq_ignore_ascii_case("content-length") {
                    merge_content_length_header(&mut content_length, value)?;
                } else if name.eq_ignore_ascii_case("connection")
                    || name.eq_ignore_ascii_case("proxy-connection")
                {
                    for token in value.split(',') {
                        let t = token.trim();
                        if t.eq_ignore_ascii_case("close") {
                            saw_close = true;
                        } else if t.eq_ignore_ascii_case("keep-alive") {
                            saw_keep_alive = true;
                        }
                    }
                } else if name.eq_ignore_ascii_case("retry-after")
                    || name.as_bytes().get(..8).is_some_and(|prefix| {
                        prefix.eq_ignore_ascii_case(b"x-codex-")
                            || prefix.eq_ignore_ascii_case(b"x-rateli")
                            || prefix.eq_ignore_ascii_case(b"ratelimi")
                            || prefix.eq_ignore_ascii_case(b"anthropi")
                    })
                {
                    captured_headers.push((name.to_owned(), value.to_owned()));
                }
            }
        }
        if (100..200).contains(&status) && status != 101 {
            continue;
        }
        let (retry_after_secs, response_meta) = parse_upstream_response_meta(
            captured_headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str())),
            current_unix_ms(),
        );
        let connection_close = saw_close || (is_http10 && !saw_keep_alive);
        return Ok((
            Http1ResponseHead {
                status,
                chunked,
                content_length: if chunked { None } else { content_length },
                retry_after_secs,
                response_meta,
            },
            connection_close,
        ));
    }
}

enum BodyFraming {
    Chunked {
        remaining_in_chunk: usize,
        need_crlf: bool,
        eof: bool,
    },
    ContentLength(u64),
    CloseDelimited,
}

/// Incremental HTTP/1.1 body reader decoding `Transfer-Encoding: chunked`,
/// `Content-Length`, or close-delimited bodies without waiting for EOF.
pub struct Http1BodyReader<R: BufRead> {
    reader: R,
    framing: BodyFraming,
    line_buf: String,
}

fn consume_crlf_into<R: BufRead>(reader: &mut R, line_buf: &mut String) -> io::Result<()> {
    line_buf.clear();
    let n = read_http_line_bounded(reader, line_buf, HTTP1_CRLF_BYTES)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "chunked HTTP body truncated before chunk terminator",
        ));
    }
    if line_buf != "\r\n" && line_buf != "\n" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed HTTP chunk terminator",
        ));
    }
    Ok(())
}

fn consume_trailers_into<R: BufRead>(reader: &mut R, line_buf: &mut String) -> io::Result<()> {
    let mut remaining = MAX_HEADER_BYTES;
    loop {
        line_buf.clear();
        let n = read_http_line_bounded(reader, line_buf, remaining)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "chunked HTTP body truncated before trailer terminator",
            ));
        }
        remaining = remaining.checked_sub(n).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP chunk trailers exceeded maximum length",
            )
        })?;
        if line_buf == "\r\n" || line_buf == "\n" {
            return Ok(());
        }
    }
}

impl<R: BufRead> Http1BodyReader<R> {
    pub fn new(reader: R, head: &Http1ResponseHead) -> Self {
        let framing = if head.chunked {
            BodyFraming::Chunked {
                remaining_in_chunk: 0,
                need_crlf: false,
                eof: false,
            }
        } else if let Some(len) = head.content_length {
            BodyFraming::ContentLength(len)
        } else {
            BodyFraming::CloseDelimited
        };
        Self {
            reader,
            framing,
            line_buf: String::new(),
        }
    }

    fn is_reusable_eof(&self) -> bool {
        matches!(
            self.framing,
            BodyFraming::ContentLength(0) | BodyFraming::Chunked { eof: true, .. }
        )
    }

    fn into_inner_reader(self) -> R {
        self.reader
    }
}

impl<R: BufRead> Read for Http1BodyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let reader = &mut self.reader;
        let line_buf = &mut self.line_buf;
        match &mut self.framing {
            BodyFraming::CloseDelimited => reader.read(buf),
            BodyFraming::ContentLength(remaining) => {
                if *remaining == 0 {
                    return Ok(0);
                }
                let limit = usize::try_from(*remaining)
                    .unwrap_or(usize::MAX)
                    .min(buf.len());
                let n = reader.read(&mut buf[..limit])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Content-Length body truncated",
                    ));
                }
                *remaining -= n as u64;
                Ok(n)
            }
            BodyFraming::Chunked {
                remaining_in_chunk,
                need_crlf,
                eof,
            } => {
                if *eof {
                    return Ok(0);
                }
                if *remaining_in_chunk == 0 {
                    if *need_crlf {
                        *need_crlf = false;
                        consume_crlf_into(reader, line_buf)?;
                    }
                    line_buf.clear();
                    let n = read_http_line_bounded(reader, line_buf, MAX_HEADER_BYTES)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "chunked HTTP body truncated before next chunk size",
                        ));
                    }
                    let hex_token = line_buf
                        .trim_end_matches(['\r', '\n'])
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim();
                    let size = usize::from_str_radix(hex_token, 16).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid HTTP chunk size: {hex_token:?}"),
                        )
                    })?;
                    if size == 0 {
                        consume_trailers_into(reader, line_buf)?;
                        *eof = true;
                        return Ok(0);
                    }
                    *remaining_in_chunk = size;
                    *need_crlf = true;
                }
                let limit = (*remaining_in_chunk).min(buf.len());
                let n = reader.read(&mut buf[..limit])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "chunked HTTP body truncated mid-chunk",
                    ));
                }
                *remaining_in_chunk -= n;
                Ok(n)
            }
        }
    }
}

/// An opened streaming HTTP response body ready for incremental reads.
pub struct StreamingHttpBody {
    pub status: u16,
    pub retry_after_secs: Option<u64>,
    pub response_meta: UpstreamResponseMeta,
    pub reader: Box<dyn Read + Send>,
}

/// Streaming transport port: opens one live response body without buffering to
/// EOF. Production callers inject the shared network authority (`docs/NETWORK.md`);
/// only a provably `NotDelivered` failure is eligible for provider retry: a
/// request that finished writing and then lost the connection before any
/// response head is `DeliveryUnknown` and is never reissued, and response/read
/// failures after a head must never cause a blind resend.
pub trait StreamingTransportPort: Send + Sync {
    /// Whether provider policy may issue a new request after a transient HTTP response.
    fn allows_response_retry(&self) -> bool {
        true
    }

    /// Best-effort hook invoked when an upstream returns a proven geo-block
    /// HTTP rejection (zero emitted deltas, pre-execution). Returns `true`
    /// only when the transport actively switched to a different proxy route/node
    /// so the caller may issue one fresh attempt.
    fn heal_geo_blocked(&self, _url: &str) -> bool {
        false
    }

    fn open_stream(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure>;
}

struct GuardedReader<R> {
    inner: R,
    _guard: CancelGuard,
}

impl<R: Read> Read for GuardedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

fn reject_header_injection(field: &str, value: &str) -> Result<(), TransportFailure> {
    if value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(TransportFailure::Internal(format!(
            "invalid control character in HTTP {field}"
        )));
    }
    Ok(())
}

fn encode_http1_post_headers(
    target: &str,
    host_header: &str,
    request: &SealedRequest,
    trace_id: &str,
) -> Result<Vec<u8>, TransportFailure> {
    encode_http1_post_headers_mode(target, host_header, request, trace_id, false, None, false)
}

fn encode_http1_post_headers_mode(
    target: &str,
    host_header: &str,
    request: &SealedRequest,
    trace_id: &str,
    keep_alive: bool,
    proxy_authorization: Option<&str>,
    proxy_connection_keep_alive: bool,
) -> Result<Vec<u8>, TransportFailure> {
    reject_header_injection("request target", target)?;
    reject_header_injection("Host header", host_header)?;
    reject_header_injection("trace_id", trace_id)?;
    if let Some(auth) = proxy_authorization {
        reject_header_injection("Proxy-Authorization header", auth)?;
    }
    let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
    let mut headers = Vec::with_capacity(256);
    let _ = write!(
        headers,
        "POST {target} HTTP/1.1\r\nHost: {host_header}\r\nConnection: {conn_hdr}\r\nContent-Length: {}\r\n",
        request.payload.len()
    );
    if proxy_connection_keep_alive {
        let _ = write!(headers, "Proxy-Connection: {conn_hdr}\r\n");
    }
    if let Some(auth) = proxy_authorization {
        let _ = write!(headers, "Proxy-Authorization: {auth}\r\n");
    }
    let mut has_trace = false;
    for (name, value) in &request.headers {
        reject_header_injection("header name", name)?;
        reject_header_injection("header value", value)?;
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("proxy-authorization")
            || name.eq_ignore_ascii_case("proxy-connection")
        {
            continue;
        }
        if name.eq_ignore_ascii_case("x-request-id") {
            has_trace = true;
        }
        let _ = write!(headers, "{name}: {value}\r\n");
    }
    if !has_trace && !trace_id.is_empty() {
        let _ = write!(headers, "X-Request-Id: {trace_id}\r\n");
    }
    headers.extend_from_slice(b"\r\n");
    Ok(headers)
}

fn write_all_vectored_pair<W: Write>(
    stream: &mut W,
    mut head: &[u8],
    mut body: &[u8],
) -> io::Result<()> {
    while !head.is_empty() || !body.is_empty() {
        let written = if !head.is_empty() && !body.is_empty() {
            let bufs = [io::IoSlice::new(head), io::IoSlice::new(body)];
            stream.write_vectored(&bufs)
        } else if !head.is_empty() {
            stream.write(head)
        } else {
            stream.write(body)
        };
        match written {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole HTTP request",
                ));
            }
            Ok(n) => {
                if n <= head.len() {
                    head = &head[n..];
                } else {
                    let rem = n - head.len();
                    head = &[];
                    body = &body[rem..];
                }
            }
            Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    stream.flush()
}

fn write_and_open_http1_stream<S: Read + Write + Send + 'static>(
    mut stream: S,
    headers: &[u8],
    body: &[u8],
    guard: CancelGuard,
    cancel: &CancelToken,
) -> Result<StreamingHttpBody, TransportFailure> {
    if let Err(err) = write_all_vectored_pair(&mut stream, headers, body) {
        return Err(if cancel.is_cancelled() {
            TransportFailure::Cancelled
        } else {
            TransportFailure::response_head_lost(format!("request write failed: {err}"))
        });
    }
    let mut reader = BufReader::new(stream);
    let head = match read_http1_head(&mut reader) {
        Ok(head) => head,
        Err(err) => {
            return Err(if cancel.is_cancelled() {
                TransportFailure::Cancelled
            } else {
                TransportFailure::response_head_lost(format!("response head failed: {err}"))
            });
        }
    };
    let body_reader = Http1BodyReader::new(reader, &head);
    Ok(StreamingHttpBody {
        status: head.status,
        retry_after_secs: head.retry_after_secs,
        response_meta: head.response_meta,
        reader: Box::new(GuardedReader {
            inner: body_reader,
            _guard: guard,
        }),
    })
}

/// Supported wire schemes for [`HttpStreamingTransport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpScheme {
    Http,
    Https,
}

/// Parsed HTTP or HTTPS endpoint URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHttpUrl {
    pub scheme: HttpScheme,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl ParsedHttpUrl {
    pub fn parse(url: &str) -> Result<Self, TransportFailure> {
        let (scheme, rest) = if let Some(rest) = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("HTTPS://"))
        {
            (HttpScheme::Https, rest)
        } else if let Some(rest) = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("HTTP://"))
        {
            (HttpScheme::Http, rest)
        } else {
            return Err(TransportFailure::Internal(format!(
                "unsupported provider URL scheme: {url}"
            )));
        };
        if rest.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(TransportFailure::Internal(
                "provider URL contains control characters or whitespace".into(),
            ));
        }
        let (authority, path) = match rest.find(['/', '?']) {
            Some(idx) => {
                let tail = &rest[idx..];
                let path = if tail.starts_with('/') {
                    tail.to_owned()
                } else {
                    format!("/{tail}")
                };
                (&rest[..idx], path)
            }
            None => (rest, "/".to_owned()),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(TransportFailure::Internal(format!(
                "invalid provider URL authority: {url}"
            )));
        }
        let default_port = match scheme {
            HttpScheme::Http => 80,
            HttpScheme::Https => 443,
        };
        let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
            let Some((ipv6, tail)) = stripped.split_once(']') else {
                return Err(TransportFailure::Internal(format!(
                    "unterminated IPv6 host in URL: {url}"
                )));
            };
            if ipv6.is_empty() {
                return Err(TransportFailure::Internal(format!(
                    "empty IPv6 host in URL: {url}"
                )));
            }
            let port = if tail.is_empty() {
                default_port
            } else if let Some(port_str) = tail.strip_prefix(':') {
                port_str
                    .parse::<u16>()
                    .ok()
                    .filter(|&p| p > 0)
                    .ok_or_else(|| {
                        TransportFailure::Internal(format!("invalid port in URL: {url}"))
                    })?
            } else {
                return Err(TransportFailure::Internal(format!(
                    "invalid IPv6 authority in URL: {url}"
                )));
            };
            (ipv6.to_owned(), port)
        } else if let Some((h, port_str)) = authority.rsplit_once(':') {
            let port = port_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| TransportFailure::Internal(format!("invalid port in URL: {url}")))?;
            if h.is_empty() || h.contains(':') {
                return Err(TransportFailure::Internal(format!(
                    "invalid host in URL: {url}"
                )));
            }
            (h.to_owned(), port)
        } else {
            (authority.to_owned(), default_port)
        };
        Ok(Self {
            scheme,
            host,
            port,
            path,
        })
    }

    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn host_header(&self) -> String {
        let is_default = matches!(
            (self.scheme, self.port),
            (HttpScheme::Http, 80) | (HttpScheme::Https, 443)
        );
        if is_default {
            if self.host.contains(':') {
                format!("[{}]", self.host)
            } else {
                self.host.clone()
            }
        } else {
            self.authority()
        }
    }
}

#[derive(Clone)]
enum ProxyProtocol {
    Http {
        authorization: Option<String>,
    },
    Socks5 {
        username: Option<String>,
        password: Option<String>,
    },
}

/// Parsed outbound proxy endpoint. Credentials are intentionally omitted from `Debug`.
#[derive(Clone)]
struct ParsedProxy {
    host: String,
    port: u16,
    protocol: ProxyProtocol,
    // Include proxy scheme and credentials without retaining a URL in either pool.
    pool_identity: [u8; 32],
}

impl std::fmt::Debug for ParsedProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedProxy")
            .field("host", &self.host)
            .field("port", &self.port)
            .field(
                "scheme",
                &match self.protocol {
                    ProxyProtocol::Http { .. } => "http",
                    ProxyProtocol::Socks5 { .. } => "socks5h",
                },
            )
            .finish()
    }
}

fn percent_decode_userinfo(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl ParsedProxy {
    fn parse_http(raw: &str) -> Result<Self, TransportFailure> {
        let parsed = Self::parse(raw)?;
        if !matches!(parsed.protocol, ProxyProtocol::Http { .. }) {
            return Err(TransportFailure::Internal(
                "HTTP proxy URL must use the http:// scheme".into(),
            ));
        }
        Ok(parsed)
    }

    fn parse(raw: &str) -> Result<Self, TransportFailure> {
        use sha2::{Digest, Sha256};
        let trimmed = raw.trim();
        let url = url::Url::parse(trimmed)
            .map_err(|err| TransportFailure::Internal(format!("invalid proxy URL: {err}")))?;
        let host = url
            .host_str()
            .ok_or_else(|| TransportFailure::Internal("proxy URL missing host".into()))?
            .trim_matches(&['[', ']'][..])
            .to_owned();
        if host.is_empty() {
            return Err(TransportFailure::Internal(
                "proxy URL has empty host".into(),
            ));
        }
        let port = match url.port() {
            Some(p) if p > 0 => p,
            Some(_) => {
                return Err(TransportFailure::Internal(
                    "proxy URL port must be non-zero".into(),
                ))
            }
            None => match url.scheme() {
                "http" => 80,
                "socks5" | "socks5h" => 1080,
                other => {
                    return Err(TransportFailure::Internal(format!(
                        "unsupported proxy URL scheme: {other}"
                    )))
                }
            },
        };
        let protocol = match url.scheme() {
            "http" => {
                let authorization = if url.username().is_empty() && url.password().is_none() {
                    None
                } else {
                    let user = percent_decode_userinfo(url.username());
                    let pass = percent_decode_userinfo(url.password().unwrap_or_default());
                    Some(format!(
                        "Basic {}",
                        BASE64_STANDARD.encode(format!("{user}:{pass}").as_bytes())
                    ))
                };
                ProxyProtocol::Http { authorization }
            }
            "socks5" | "socks5h" => {
                let (username, password) = if url.username().is_empty() && url.password().is_none()
                {
                    (None, None)
                } else {
                    (
                        Some(percent_decode_userinfo(url.username())),
                        Some(percent_decode_userinfo(url.password().unwrap_or_default())),
                    )
                };
                ProxyProtocol::Socks5 { username, password }
            }
            other => {
                return Err(TransportFailure::Internal(format!(
                    "unsupported proxy URL scheme: {other}"
                )));
            }
        };
        Ok(Self {
            host,
            port,
            protocol,
            pool_identity: Sha256::digest(url.as_str().as_bytes()).into(),
        })
    }

    fn http_authorization(&self) -> Option<&str> {
        match &self.protocol {
            ProxyProtocol::Http { authorization } => authorization.as_deref(),
            ProxyProtocol::Socks5 { .. } => None,
        }
    }

    fn is_http(&self) -> bool {
        matches!(self.protocol, ProxyProtocol::Http { .. })
    }
}

enum DialFailure {
    Cancelled,
    ProxyAuth(TransportFailure),
    Network(TransportFailure),
    Internal(TransportFailure),
}

impl From<DialFailure> for TransportFailure {
    fn from(value: DialFailure) -> Self {
        match value {
            DialFailure::Cancelled => TransportFailure::Cancelled,
            DialFailure::ProxyAuth(e) | DialFailure::Network(e) | DialFailure::Internal(e) => e,
        }
    }
}

fn establish_http_connect_tunnel(
    stream: &mut TcpStream,
    authority: &str,
    proxy_authorization: Option<&str>,
    cancel: &CancelToken,
) -> Result<(), DialFailure> {
    reject_header_injection("CONNECT authority", authority).map_err(DialFailure::Internal)?;
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = proxy_authorization {
        reject_header_injection("Proxy-Authorization header", auth)
            .map_err(DialFailure::Internal)?;
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    req.push_str("\r\n");
    if let Err(err) = stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
    {
        return Err(if cancel.is_cancelled() {
            DialFailure::Cancelled
        } else {
            DialFailure::Network(TransportFailure::not_delivered(format!(
                "proxy CONNECT write failed: {err}"
            )))
        });
    }
    // Read response header byte-by-byte until `\r\n\r\n` so zero post-CONNECT
    // TLS ServerHello bytes are ever buffered ahead of rustls.
    let mut head_bytes = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    const MAX_CONNECT_HEAD_BYTES: usize = 16 * 1024;
    loop {
        match stream.read(&mut byte) {
            Ok(0) => {
                return Err(if cancel.is_cancelled() {
                    DialFailure::Cancelled
                } else {
                    DialFailure::Network(TransportFailure::not_delivered(
                        "proxy closed connection during CONNECT".into(),
                    ))
                });
            }
            Ok(_) => {
                head_bytes.push(byte[0]);
                if head_bytes.len() > MAX_CONNECT_HEAD_BYTES {
                    return Err(DialFailure::Network(TransportFailure::not_delivered(
                        "proxy CONNECT response header exceeded bound".into(),
                    )));
                }
                if head_bytes.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            Err(err) => {
                return Err(if cancel.is_cancelled() {
                    DialFailure::Cancelled
                } else {
                    DialFailure::Network(TransportFailure::not_delivered(format!(
                        "proxy CONNECT read failed: {err}"
                    )))
                });
            }
        }
    }
    let mut cursor = io::Cursor::new(head_bytes);
    let head = read_http1_head(&mut cursor).map_err(|err| {
        DialFailure::Network(TransportFailure::not_delivered(format!(
            "proxy CONNECT response malformed: {err}"
        )))
    })?;
    if head.status == 407 {
        return Err(DialFailure::ProxyAuth(TransportFailure::not_delivered(
            "proxy CONNECT refused with HTTP 407".into(),
        )));
    }
    if !(200..300).contains(&head.status) {
        return Err(DialFailure::Network(TransportFailure::not_delivered(
            format!("proxy CONNECT refused with HTTP {}", head.status),
        )));
    }
    Ok(())
}

fn establish_socks5_tunnel(
    stream: &mut TcpStream,
    target_host: &str,
    target_port: u16,
    username: Option<&str>,
    password: Option<&str>,
    cancel: &CancelToken,
) -> Result<(), DialFailure> {
    let map_io = |phase: &str, err: io::Error| {
        if cancel.is_cancelled() {
            DialFailure::Cancelled
        } else {
            DialFailure::Network(TransportFailure::not_delivered(format!(
                "SOCKS5 {phase} failed: {err}"
            )))
        }
    };
    let has_auth = username.is_some() || password.is_some();
    let greeting: &[u8] = if has_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream
        .write_all(greeting)
        .and_then(|()| stream.flush())
        .map_err(|err| map_io("greeting write", err))?;
    let mut resp = [0u8; 2];
    stream
        .read_exact(&mut resp)
        .map_err(|err| map_io("greeting read", err))?;
    if resp[0] != 0x05 {
        return Err(DialFailure::Network(TransportFailure::not_delivered(
            "SOCKS5 proxy returned unsupported protocol version".into(),
        )));
    }
    match resp[1] {
        0x00 => {}
        0x02 => {
            if !has_auth {
                return Err(DialFailure::ProxyAuth(TransportFailure::not_delivered(
                    "SOCKS5 proxy requested username/password auth when none was offered".into(),
                )));
            }
            let user = username.unwrap_or_default().as_bytes();
            let pass = password.unwrap_or_default().as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(DialFailure::ProxyAuth(TransportFailure::not_delivered(
                    "SOCKS5 credentials exceed RFC 1929 255-byte bound".into(),
                )));
            }
            let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
            auth.push(0x01);
            auth.push(user.len() as u8);
            auth.extend_from_slice(user);
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass);
            stream
                .write_all(&auth)
                .and_then(|()| stream.flush())
                .map_err(|err| map_io("auth write", err))?;
            let mut auth_resp = [0u8; 2];
            stream
                .read_exact(&mut auth_resp)
                .map_err(|err| map_io("auth read", err))?;
            if auth_resp[0] != 0x01 || auth_resp[1] != 0x00 {
                return Err(DialFailure::ProxyAuth(TransportFailure::not_delivered(
                    "SOCKS5 proxy authentication rejected".into(),
                )));
            }
        }
        0xff => {
            return Err(DialFailure::ProxyAuth(TransportFailure::not_delivered(
                "SOCKS5 proxy rejected offered auth methods".into(),
            )));
        }
        other => {
            return Err(DialFailure::Network(TransportFailure::not_delivered(
                format!("SOCKS5 proxy selected unsupported auth method 0x{other:02x}"),
            )));
        }
    }
    let host_bytes = target_host.as_bytes();
    if host_bytes.is_empty() || host_bytes.len() > 255 {
        return Err(DialFailure::Internal(TransportFailure::Internal(
            "SOCKS5 target hostname length out of range".into(),
        )));
    }
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&target_port.to_be_bytes());
    stream
        .write_all(&req)
        .and_then(|()| stream.flush())
        .map_err(|err| map_io("connect write", err))?;
    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .map_err(|err| map_io("connect read", err))?;
    if head[0] != 0x05 || head[1] != 0x00 {
        return Err(DialFailure::Network(TransportFailure::not_delivered(
            format!("SOCKS5 CONNECT rejected with reply code 0x{:02x}", head[1]),
        )));
    }
    let tail_len = match head[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .map_err(|err| map_io("bind domain len read", err))?;
            usize::from(len[0]) + 2
        }
        other => {
            return Err(DialFailure::Network(TransportFailure::not_delivered(
                format!("SOCKS5 CONNECT returned invalid address type 0x{other:02x}"),
            )));
        }
    };
    let mut discard = vec![0u8; tail_len];
    stream
        .read_exact(&mut discard)
        .map_err(|err| map_io("connect tail read", err))?;
    Ok(())
}

fn connect_tcp_bounded(
    host: &str,
    port: u16,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "destination resolved to no socket addresses",
        ));
    }
    let deadline = Instant::now() + timeout;
    let mut last_err = None;
    for (idx, addr) in addrs.iter().enumerate() {
        if cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let remaining_addrs = (addrs.len() - idx) as u32;
        let step_budget = remaining
            .checked_div(remaining_addrs)
            .filter(|d| !d.is_zero())
            .unwrap_or(remaining);
        match TcpStream::connect_timeout(addr, step_budget) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "connect timed out")))
}

fn connect_tcp_with_cancel(
    host: &str,
    port: u16,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<TcpStream, DialFailure> {
    connect_tcp_with_cancel_using(host, port, timeout, cancel, |h, p, t, c| {
        connect_tcp_bounded(&h, p, t, || c.is_cancelled())
    })
}

fn connect_tcp_with_cancel_using(
    host: &str,
    port: u16,
    timeout: Duration,
    cancel: &CancelToken,
    dial: impl FnOnce(String, u16, Duration, CancelToken) -> io::Result<TcpStream> + Send + 'static,
) -> Result<TcpStream, DialFailure> {
    if cancel.is_cancelled() {
        return Err(DialFailure::Cancelled);
    }
    if timeout.is_zero() {
        return Err(DialFailure::Network(TransportFailure::not_delivered(
            "connect failed: timed out".into(),
        )));
    }
    let deadline = Instant::now() + timeout;
    let host_owned = host.to_owned();
    let cancel_bg = cancel.clone();
    let task = super::tools::command_background::JoinableTask::spawn(move || {
        dial(host_owned, port, timeout, cancel_bg)
    });
    let Some(result) = task.join_with_cancel_or_deadline(
        Some(deadline),
        Duration::ZERO,
        cancel,
        "provider_wire",
        "tcp_connect",
    ) else {
        return Err(if cancel.is_cancelled() {
            DialFailure::Cancelled
        } else {
            DialFailure::Network(TransportFailure::not_delivered(
                "connect failed: timed out".into(),
            ))
        });
    };
    match result {
        Ok(stream) => {
            if cancel.is_cancelled() {
                let _ = stream.shutdown(Shutdown::Both);
                Err(DialFailure::Cancelled)
            } else {
                Ok(stream)
            }
        }
        Err(err) => Err(if cancel.is_cancelled() {
            DialFailure::Cancelled
        } else {
            DialFailure::Network(TransportFailure::not_delivered(format!(
                "connect failed: {err}"
            )))
        }),
    }
}

fn target_is_loopback(host: &str) -> bool {
    let normalized = host
        .trim()
        .trim_matches(&['[', ']'][..])
        .to_ascii_lowercase();
    normalized == "localhost"
        || normalized
            .parse::<IpAddr>()
            .is_ok_and(tofu_contracts::net::is_loopback_or_mapped)
}

struct EngineProxyVault(CredentialFiles);

impl ProxyVault for EngineProxyVault {
    fn resolve(&self, name: &str) -> Option<String> {
        let name = name.trim().to_ascii_lowercase();
        if name.starts_with("channel.") || name.starts_with("skill.") {
            return None;
        }
        self.0.read_vault_entry(&name).ok().flatten()
    }
}

struct EngineRouteProbe {
    tls: Arc<rustls::ClientConfig>,
}

impl RouteProbe for EngineRouteProbe {
    fn probe(&self, request: ProbeRequest) -> Option<u16> {
        if request.cancelled() {
            return None;
        }
        let target = ParsedHttpUrl::parse(request.url.as_str()).ok()?;
        let proxy = match &request.proxy_url {
            Some(url) => Some(ParsedProxy::parse(url.as_str()).ok()?),
            None => None,
        };
        let (connect_host, connect_port) = match &proxy {
            Some(p) => (p.host.as_str(), p.port),
            None => (target.host.as_str(), target.port),
        };
        let mut stream =
            connect_tcp_bounded(connect_host, connect_port, request.connect_timeout, || {
                request.cancelled()
            })
            .ok()?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(request.read_timeout));
        let _ = stream.set_write_timeout(Some(request.read_timeout));
        if request.cancelled() {
            return None;
        }
        let cancel = CancelToken::new();
        if let Some(ref p) = proxy {
            match &p.protocol {
                ProxyProtocol::Http { authorization } => {
                    if target.scheme == HttpScheme::Https
                        && establish_http_connect_tunnel(
                            &mut stream,
                            &target.authority(),
                            authorization.as_deref(),
                            &cancel,
                        )
                        .is_err()
                    {
                        return None;
                    }
                }
                ProxyProtocol::Socks5 { username, password } => {
                    if establish_socks5_tunnel(
                        &mut stream,
                        &target.host,
                        target.port,
                        username.as_deref(),
                        password.as_deref(),
                        &cancel,
                    )
                    .is_err()
                    {
                        return None;
                    }
                }
            }
        }
        if request.cancelled() {
            return None;
        }
        let mut pooled = match target.scheme {
            HttpScheme::Http => PooledTransportStream::Plain(stream),
            HttpScheme::Https => {
                let server_name = ServerName::try_from(target.host.clone()).ok()?;
                let conn =
                    rustls::ClientConnection::new(Arc::clone(&self.tls), server_name).ok()?;
                let mut tls_stream = rustls::StreamOwned::new(conn, stream);
                while tls_stream.conn.is_handshaking() {
                    if request.cancelled() {
                        return None;
                    }
                    tls_stream.conn.complete_io(&mut tls_stream.sock).ok()?;
                }
                PooledTransportStream::Tls(Box::new(tls_stream))
            }
        };
        let request_target = if target.scheme == HttpScheme::Http
            && proxy.as_ref().is_some_and(ParsedProxy::is_http)
        {
            request.url.as_str()
        } else {
            target.path.as_str()
        };
        let proxy_auth_hdr = if target.scheme == HttpScheme::Http {
            proxy
                .as_ref()
                .and_then(ParsedProxy::http_authorization)
                .map(|a| format!("Proxy-Authorization: {a}\r\n"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let host_header = target.host_header();
        let wire = match request.method {
            ProbeMethod::Head => format!(
                "HEAD {request_target} HTTP/1.1\r\nHost: {host_header}\r\n{proxy_auth_hdr}Connection: close\r\n\r\n"
            ),
            ProbeMethod::SubscriptionPost => format!(
                "POST {request_target} HTTP/1.1\r\nHost: {host_header}\r\n{proxy_auth_hdr}Content-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        };
        pooled.write_all(wire.as_bytes()).ok()?;
        pooled.flush().ok()?;
        let mut reader = BufReader::new(pooled);
        let head = read_http1_head(&mut reader).ok()?;
        if request.cancelled() {
            return None;
        }
        Some(head.status)
    }
}

fn engine_backoff_jitter(delay: Duration) -> Duration {
    let mut buf = [0u8; 8];
    #[cfg(unix)]
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    #[cfg(not(unix))]
    let ok = false;
    let factor = if ok {
        let value = u64::from_le_bytes(buf);
        0.8 + 0.4 * (value as f64 / u64::MAX as f64)
    } else {
        1.0
    };
    delay.mul_f64(factor)
}

fn generate_route_report_key() -> [u8; 32] {
    let mut key = [0u8; 32];
    #[cfg(unix)]
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut key).is_ok() {
            return key;
        }
    }
    use sha2::{Digest, Sha256};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let digest = Sha256::digest(format!("tofu-engine-route:{}:{nanos}", std::process::id()));
    key.copy_from_slice(&digest[..32]);
    key
}

/// The streaming client and OAuth refresher must consult the same owner policy.
/// Keep connections and route feedback with the host that owns this binding.
#[derive(Clone)]
pub struct OwnerProviderNetwork {
    pub transport: Arc<HttpStreamingTransport>,
    pub routes: Arc<OutboundRouteService>,
}

impl OwnerProviderNetwork {
    pub fn new(owner_id: u64, config_dir: PathBuf) -> Result<Self, TransportFailure> {
        if owner_id == 0 {
            return Err(TransportFailure::Internal(
                "provider network requires an owner".into(),
            ));
        }
        let routes = build_engine_route_service(owner_id, config_dir)?;
        let transport = HttpStreamingTransport::new()?.with_route_service_scope(
            owner_id,
            Arc::clone(&routes),
            "subscription",
        );
        Ok(Self {
            transport: Arc::new(transport),
            routes,
        })
    }
}

/// One connection pool per owner and network policy directory, shared by
/// normal model calls and lazy compaction for the lifetime of this factory.
#[derive(Default)]
pub struct ProviderNetworks(Mutex<HashMap<(u64, PathBuf), OwnerProviderNetwork>>);

impl ProviderNetworks {
    pub fn get(
        &self,
        owner: u64,
        config_dir: PathBuf,
    ) -> Result<OwnerProviderNetwork, TransportFailure> {
        let mut networks = self.0.lock().unwrap_or_else(|err| err.into_inner());
        match networks.entry((owner, config_dir)) {
            std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.get().clone()),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let network = OwnerProviderNetwork::new(owner, entry.key().1.clone())?;
                Ok(entry.insert(network).clone())
            }
        }
    }
}

/// The standalone runner, memory tools, and paper panel tools receive the data
/// root instead of the server's policy directory. Keep the owner in the cache key.
pub(crate) fn model_transport_for_data_root(
    owner: u64,
    root: &std::path::Path,
) -> Result<Arc<HttpStreamingTransport>, TransportFailure> {
    static NETWORKS: OnceLock<ProviderNetworks> = OnceLock::new();
    let subdir = root.join("config");
    let dir = if subdir.is_dir() {
        subdir
    } else {
        root.to_path_buf()
    };
    NETWORKS
        .get_or_init(ProviderNetworks::default)
        .get(owner, dir)
        .map(|network| network.transport)
}

/// Build the shared `OutboundRouteService` for `tofu-engine` using the owner's
/// `server_config.json`, captured proxy environment, vault credentials, and
/// Mihomo exhaustion healer (`docs/NETWORK.md`).
pub fn build_engine_route_service(
    owner_id: u64,
    config_dir: PathBuf,
) -> Result<Arc<OutboundRouteService>, TransportFailure> {
    build_engine_route_service_with_env(owner_id, config_dir, ProxyEnvironment::capture())
}

/// Testable variant accepting an explicit `ProxyEnvironment`.
pub fn build_engine_route_service_with_env(
    owner_id: u64,
    config_dir: PathBuf,
    environment: ProxyEnvironment,
) -> Result<Arc<OutboundRouteService>, TransportFailure> {
    let default_tls = HttpStreamingTransport::default_tls_config()?;
    // `EngineRouteProbe` writes raw HTTP/1.1 HEAD/POST probes over `rustls::StreamOwned`,
    // so pin its ALPN strictly to `http/1.1` while keeping `h2` enabled for streaming transport.
    let mut probe_tls = (*default_tls).clone();
    probe_tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tls = Arc::new(probe_tls);
    let vault = EngineProxyVault(CredentialFiles::in_config_dir(&config_dir));
    let service = OutboundRouteService::new(
        owner_id,
        config_dir,
        environment,
        Vec::new(),
        Arc::new(vault),
        Arc::new(EngineRouteProbe { tls }),
        generate_route_report_key(),
        engine_backoff_jitter,
    );
    service.set_exhaustion_hook(Arc::new(|url| {
        let outcome =
            tofu_core_utils::network_auth::mihomo_healer::heal_discovered_controller_for_url(url);
        if !matches!(
            outcome,
            tofu_core_utils::network_auth::mihomo_healer::HealOutcome::NoAction { .. }
        ) {
            eprintln!("tofu-engine network auto-heal ({url}): {outcome:?}");
        }
    }));
    Ok(service)
}

#[derive(Clone)]
struct EngineRouteBinding {
    owner_id: u64,
    service: Arc<OutboundRouteService>,
    scope: Option<&'static str>,
}

const KEEP_ALIVE_IDLE_TTL: Duration = Duration::from_secs(45);
const KEEP_ALIVE_MAX_IDLE_TOTAL: usize = 16;
const KEEP_ALIVE_MAX_PER_ORIGIN: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct KeepAliveKey {
    scheme: HttpScheme,
    host: String,
    port: u16,
    proxy: Option<[u8; 32]>,
}

enum PooledTransportStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl PooledTransportStream {
    fn socket(&self) -> &TcpStream {
        match self {
            Self::Plain(tcp) => tcp,
            Self::Tls(tls) => tls.get_ref(),
        }
    }
}

impl Read for PooledTransportStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.read(buf),
            Self::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for PooledTransportStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.write(buf),
            Self::Tls(tls) => tls.write(buf),
        }
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.write_vectored(bufs),
            Self::Tls(tls) => tls.write_vectored(bufs),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(tcp) => tcp.flush(),
            Self::Tls(tls) => tls.flush(),
        }
    }
}

#[derive(Default)]
struct KeepAlivePool {
    idle: HashMap<KeepAliveKey, Vec<(PooledTransportStream, Instant)>>,
}

impl KeepAlivePool {
    fn pop(&mut self, key: &KeepAliveKey) -> Option<PooledTransportStream> {
        let now = Instant::now();
        let list = self.idle.get_mut(key)?;
        while let Some((stream, stored_at)) = list.pop() {
            if now.saturating_duration_since(stored_at) <= KEEP_ALIVE_IDLE_TTL {
                return Some(stream);
            }
        }
        None
    }

    fn put(&mut self, key: KeepAliveKey, stream: PooledTransportStream) {
        let now = Instant::now();
        self.idle.retain(|_, entries| {
            entries.retain(|(_, ts)| now.saturating_duration_since(*ts) <= KEEP_ALIVE_IDLE_TTL);
            !entries.is_empty()
        });
        let total: usize = self.idle.values().map(Vec::len).sum();
        if total >= KEEP_ALIVE_MAX_IDLE_TOTAL {
            return;
        }
        let entries = self.idle.entry(key).or_default();
        if entries.len() < KEEP_ALIVE_MAX_PER_ORIGIN {
            entries.push((stream, now));
        }
    }
}

struct PooledBodyReader {
    inner: Option<Http1BodyReader<BufReader<PooledTransportStream>>>,
    _guard: CancelGuard,
    reusable: bool,
    cancel: CancelToken,
    pool_key: KeepAliveKey,
    pool: Arc<Mutex<KeepAlivePool>>,
}

impl Read for PooledBodyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.as_mut() {
            Some(reader) => reader.read(buf),
            None => Ok(0),
        }
    }
}

impl Drop for PooledBodyReader {
    fn drop(&mut self) {
        if !self.reusable || self.cancel.is_cancelled() {
            return;
        }
        let Some(body) = self.inner.take() else {
            return;
        };
        if !body.is_reusable_eof() {
            return;
        }
        let buf_reader = body.into_inner_reader();
        if !buf_reader.buffer().is_empty() {
            return;
        }
        let stream = buf_reader.into_inner();
        if let Ok(mut pool) = self.pool.lock() {
            pool.put(self.pool_key.clone(), stream);
        }
    }
}

/// Pure-Rust PEM `CERTIFICATE` block loader for enterprise `SSL_CERT_FILE`,
/// `SSL_CERT_DIR`, and standard OS CA bundles alongside `webpki-roots`.
pub fn append_pem_certificates_to_store(pem: &str, roots: &mut rustls::RootCertStore) -> usize {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut added = 0usize;
    let mut rest = pem;
    while let Some(start_idx) = rest.find(BEGIN) {
        let after_begin = &rest[start_idx + BEGIN.len()..];
        let Some(end_idx) = after_begin.find(END) else {
            break;
        };
        let b64_block: String = after_begin[..end_idx]
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if let Ok(der) = BASE64_STANDARD.decode(b64_block.as_bytes()) {
            if roots.add(CertificateDer::from(der)).is_ok() {
                added += 1;
            }
        }
        rest = &after_begin[end_idx + END.len()..];
    }
    added
}

fn load_extra_ca_roots(roots: &mut rustls::RootCertStore) {
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        if !path.trim().is_empty() {
            if let Ok(pem) = std::fs::read_to_string(path.trim()) {
                append_pem_certificates_to_store(&pem, roots);
            }
        }
    }
    if let Ok(dir) = std::env::var("SSL_CERT_DIR") {
        if let Ok(entries) = std::fs::read_dir(dir.trim()) {
            for entry in entries.flatten().take(256) {
                let p = entry.path();
                if p.is_file() {
                    if let Ok(pem) = std::fs::read_to_string(&p) {
                        append_pem_certificates_to_store(&pem, roots);
                    }
                }
            }
        }
    }
    // Load standard system CA bundles so corporate/enterprise roots installed
    // into the OS trust store work seamlessly without overriding `webpki-roots`.
    for bundle in [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/cert.pem",
    ] {
        if let Ok(pem) = std::fs::read_to_string(bundle) {
            if append_pem_certificates_to_store(&pem, roots) > 0 {
                break;
            }
        }
    }
}

// ── Outbound HTTP/2 ALPN multiplexing reactor & single-flight pool ──────────

fn h2_io_handle() -> &'static tokio::runtime::Handle {
    static HANDLE: OnceLock<tokio::runtime::Handle> = OnceLock::new();
    HANDLE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("tofu-h2-io".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .build()
                    .expect("tofu-h2-io runtime");
                let _ = tx.send(rt.handle().clone());
                rt.block_on(std::future::pending::<()>());
            })
            .expect("spawn tofu-h2-io thread");
        rx.recv().expect("tofu-h2-io handle")
    })
}

enum H2Slot {
    Dialing {
        dial_id: u64,
    },
    Ready {
        conn_id: u64,
        send: h2::client::SendRequest<Bytes>,
    },
    Http1Only,
}

#[derive(Default)]
struct H2Pool {
    slots: Mutex<HashMap<KeepAliveKey, H2Slot>>,
    changed: Condvar,
    next_id: AtomicU64,
}

enum H2Acquire {
    Ready {
        conn_id: u64,
        send: h2::client::SendRequest<Bytes>,
    },
    ClaimedDial(H2DialGuard),
    Http1Only,
}

struct H2DialGuard {
    pool: Arc<H2Pool>,
    key: KeepAliveKey,
    dial_id: u64,
    finished: bool,
}

impl H2DialGuard {
    fn dial_id(&self) -> u64 {
        self.dial_id
    }

    fn finish_h2(mut self, send: h2::client::SendRequest<Bytes>) -> u64 {
        self.finished = true;
        let conn_id = self.dial_id;
        let mut slots = self.pool.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.insert(self.key.clone(), H2Slot::Ready { conn_id, send });
        self.pool.changed.notify_all();
        conn_id
    }

    fn finish_http1(mut self) {
        self.finished = true;
        let mut slots = self.pool.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.insert(self.key.clone(), H2Slot::Http1Only);
        self.pool.changed.notify_all();
    }
}

impl Drop for H2DialGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut slots = self.pool.slots.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            slots.get(&self.key),
            Some(H2Slot::Dialing { dial_id }) if *dial_id == self.dial_id
        ) {
            slots.remove(&self.key);
            self.pool.changed.notify_all();
        }
    }
}

impl H2Pool {
    fn acquire_or_claim_dial(
        self: &Arc<Self>,
        key: &KeepAliveKey,
        cancel: &CancelToken,
    ) -> Result<H2Acquire, TransportFailure> {
        let wake_pool = Arc::clone(self);
        let _cancel_guard = cancel.on_cancel(move || {
            let _lock = wake_pool.slots.lock().unwrap_or_else(|e| e.into_inner());
            wake_pool.changed.notify_all();
        });
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if cancel.is_cancelled() {
                return Err(TransportFailure::Cancelled);
            }
            match slots.get(key) {
                Some(H2Slot::Http1Only) => return Ok(H2Acquire::Http1Only),
                Some(H2Slot::Ready { conn_id, send }) => {
                    return Ok(H2Acquire::Ready {
                        conn_id: *conn_id,
                        send: send.clone(),
                    });
                }
                Some(H2Slot::Dialing { .. }) => {
                    slots = self.changed.wait(slots).unwrap_or_else(|e| e.into_inner());
                }
                None => {
                    let dial_id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
                    slots.insert(key.clone(), H2Slot::Dialing { dial_id });
                    return Ok(H2Acquire::ClaimedDial(H2DialGuard {
                        pool: Arc::clone(self),
                        key: key.clone(),
                        dial_id,
                        finished: false,
                    }));
                }
            }
        }
    }

    fn evict_if_conn(&self, key: &KeepAliveKey, conn_id: u64) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            slots.get(key),
            Some(H2Slot::Ready { conn_id: current, .. }) if *current == conn_id
        ) {
            slots.remove(key);
            self.changed.notify_all();
        }
    }
}

enum AlpnDialOutcome {
    H2(h2::client::SendRequest<Bytes>),
    Http1(PooledTransportStream),
}

#[derive(Debug)]
enum H2SendError {
    StaleBeforeSend(String),
    /// The HTTP/2 stream closed while the request body was still incomplete
    /// (END_STREAM was never sent). The peer could not have dispatched an
    /// incomplete request, so the POST may be retried on a fresh connection.
    /// The server/proxy closed or reset the H2 stream before the request body
    /// finished transmitting; safe to retry on HTTP/1.1 since the full request
    /// body was never delivered.
    ClosedBeforeBodyComplete(#[allow(dead_code)] String),
    Cancelled,
    /// The connection or stream closed after the request body was sent but
    /// before any response head arrived. Delivery is unknown: the pooled
    /// connection is evicted and the caller classifies this as
    /// `TransportFailure::DeliveryUnknown`, so the identical request is never
    /// reissued.
    Dropped(String),
    Internal(String),
}

enum H2SendStep {
    Response(Result<http::Response<h2::RecvStream>, h2::Error>),
    Capacity(Option<Result<usize, h2::Error>>),
}

/// Pull-on-read synchronous `Read` adapter over one HTTP/2 `RecvStream`.
/// Releases HTTP/2 flow-control capacity immediately on each consumed chunk,
/// uses zero queue-size knobs, and cancels strictly this single stream via
/// `RST_STREAM(CANCEL)` on cancel or early drop without affecting sibling streams.
struct H2BodyReader {
    pull_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    chunk_rx: std::sync::mpsc::Receiver<io::Result<Bytes>>,
    current: Bytes,
    eof: bool,
    cancel: CancelToken,
    _cancel_guard: CancelGuard,
}

impl Read for H2BodyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        while self.current.is_empty() {
            if self.eof {
                return Ok(0);
            }
            let Some(pull_tx) = self.pull_tx.as_ref() else {
                self.eof = true;
                return Ok(0);
            };
            if pull_tx.send(()).is_err() {
                self.eof = true;
                return Ok(0);
            }
            match self.chunk_rx.recv() {
                Ok(Ok(bytes)) if bytes.is_empty() => {
                    self.eof = true;
                    self.pull_tx = None;
                    return Ok(0);
                }
                Ok(Ok(bytes)) => {
                    self.current = bytes;
                }
                Ok(Err(err)) => {
                    self.eof = true;
                    self.pull_tx = None;
                    return Err(err);
                }
                Err(_) => {
                    self.eof = true;
                    self.pull_tx = None;
                    if self.cancel.is_cancelled() {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                    }
                    return Ok(0);
                }
            }
        }
        let n = buf.len().min(self.current.len());
        buf[..n].copy_from_slice(&self.current[..n]);
        self.current.advance(n);
        Ok(n)
    }
}

fn build_h2_post_request(
    target: &ParsedHttpUrl,
    request: &SealedRequest,
    trace_id: &str,
) -> Result<http::Request<()>, TransportFailure> {
    let uri = format!("https://{}{}", target.host_header(), target.path);
    let mut builder = http::Request::builder()
        .method(http::Method::POST)
        .uri(&uri);
    let mut has_accept = false;
    let mut has_trace = false;
    let mut has_content_type = false;
    for (name, value) in &request.headers {
        let lower = name.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host"
                | "connection"
                | "keep-alive"
                | "proxy-connection"
                | "transfer-encoding"
                | "upgrade"
                | "te"
                | "content-length"
        ) {
            continue;
        }
        if lower == "accept" {
            has_accept = true;
        } else if lower == "x-tofu-trace-id" {
            has_trace = true;
        } else if lower == "content-type" {
            has_content_type = true;
        }
        let hname = http::header::HeaderName::from_bytes(lower.as_bytes()).map_err(|err| {
            TransportFailure::Internal(format!("invalid HTTP/2 header name {name:?}: {err}"))
        })?;
        let hval = http::header::HeaderValue::from_str(value).map_err(|err| {
            TransportFailure::Internal(format!("invalid HTTP/2 header value for {name:?}: {err}"))
        })?;
        builder = builder.header(hname, hval);
    }
    if !has_content_type {
        builder = builder.header(http::header::CONTENT_TYPE, "application/json");
    }
    if !has_accept {
        builder = builder.header(http::header::ACCEPT, "text/event-stream, application/json");
    }
    if !trace_id.is_empty() && !has_trace {
        let hval = http::header::HeaderValue::from_str(trace_id).map_err(|err| {
            TransportFailure::Internal(format!("invalid trace_id header value: {err}"))
        })?;
        builder = builder.header("x-tofu-trace-id", hval);
    }
    builder = builder.header(http::header::CONTENT_LENGTH, request.payload.len());
    builder
        .body(())
        .map_err(|err| TransportFailure::Internal(format!("build HTTP/2 request failed: {err}")))
}

/// Race an arbitrary async operation against `CancelToken` using pure std
/// `poll_fn` + `tokio::sync::Notify` (zero proc-macro deps, race-free wakeup).
async fn race_cancel<F: Future>(
    notify: &tokio::sync::Notify,
    cancel: &CancelToken,
    fut: F,
) -> Option<F::Output> {
    let mut notified = std::pin::pin!(notify.notified());
    let mut fut = std::pin::pin!(fut);
    poll_fn(|cx| {
        if cancel.is_cancelled() {
            return std::task::Poll::Ready(None);
        }
        if notified.as_mut().poll(cx).is_ready() || cancel.is_cancelled() {
            return std::task::Poll::Ready(None);
        }
        match fut.as_mut().poll(cx) {
            std::task::Poll::Ready(val) => std::task::Poll::Ready(Some(val)),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    })
    .await
}

fn send_on_h2(
    send: h2::client::SendRequest<Bytes>,
    target: &ParsedHttpUrl,
    request: &SealedRequest,
    trace_id: &str,
    cancel: &CancelToken,
) -> Result<StreamingHttpBody, H2SendError> {
    if cancel.is_cancelled() {
        return Err(H2SendError::Cancelled);
    }
    let http_req = match build_h2_post_request(target, request, trace_id) {
        Ok(req) => req,
        Err(TransportFailure::Internal(detail)) => return Err(H2SendError::Internal(detail)),
        Err(TransportFailure::Cancelled) => return Err(H2SendError::Cancelled),
        Err(TransportFailure::NotDelivered(detail))
        | Err(TransportFailure::DeliveryUnknown(detail)) => {
            return Err(H2SendError::Dropped(detail))
        }
        Err(TransportFailure::RouteUnavailable(reason)) => {
            return Err(H2SendError::Internal(reason.detail()))
        }
    };
    let payload = Bytes::copy_from_slice(&request.payload);
    let cancel_notify = Arc::new(tokio::sync::Notify::new());
    let cancel_for_cb = Arc::clone(&cancel_notify);
    let cancel_guard = cancel.on_cancel(move || cancel_for_cb.notify_waiters());
    if cancel.is_cancelled() {
        return Err(H2SendError::Cancelled);
    }

    let (head_tx, head_rx) = std::sync::mpsc::channel();
    let cancel_task = Arc::clone(&cancel_notify);
    let cancel_token_task = cancel.clone();
    let cancel_clone = cancel.clone();
    h2_io_handle().spawn(async move {
        let Some(ready_res) = race_cancel(&cancel_task, &cancel_token_task, send.ready()).await
        else {
            let _ = head_tx.send(Err(H2SendError::Cancelled));
            return;
        };
        let mut ready_send = match ready_res {
            Ok(s) => s,
            Err(err) => {
                let _ = head_tx.send(Err(H2SendError::StaleBeforeSend(err.to_string())));
                return;
            }
        };
        let (response_fut, mut send_stream) =
            match ready_send.send_request(http_req, payload.is_empty()) {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = head_tx.send(Err(H2SendError::StaleBeforeSend(err.to_string())));
                    return;
                }
            };
        let mut response_fut = Box::pin(response_fut);
        let mut early_response = None;
        let mut body_complete = payload.is_empty();
        if !payload.is_empty() {
            let mut remaining = payload;
            while !remaining.is_empty() {
                send_stream.reserve_capacity(remaining.len());
                let step = race_cancel(
                    &cancel_task,
                    &cancel_token_task,
                    poll_fn(|cx| {
                        // A peer may answer before the request body finishes —
                        // e.g. a gateway rejecting an oversized or rate-limited
                        // upload. Per RFC 9113 §8.1 it then resets the request
                        // stream (usually NO_ERROR), which closes the send half.
                        // Poll the response head before send capacity so that
                        // finalized reply wins over that reset instead of being
                        // misreported as an uncertain delivery failure.
                        if let std::task::Poll::Ready(resp) = response_fut.as_mut().poll(cx) {
                            return std::task::Poll::Ready(H2SendStep::Response(resp));
                        }
                        match send_stream.poll_capacity(cx) {
                            std::task::Poll::Ready(cap) => {
                                std::task::Poll::Ready(H2SendStep::Capacity(cap))
                            }
                            std::task::Poll::Pending => std::task::Poll::Pending,
                        }
                    }),
                )
                .await;
                let Some(step) = step else {
                    send_stream.send_reset(h2::Reason::CANCEL);
                    let _ = head_tx.send(Err(H2SendError::Cancelled));
                    return;
                };
                let cap = match step {
                    H2SendStep::Response(resp) => {
                        early_response = Some(resp);
                        break;
                    }
                    H2SendStep::Capacity(cap) => match cap {
                        Some(Ok(n)) => n,
                        Some(Err(err)) => {
                            // Still inside the upload loop: END_STREAM has not
                            // been sent, so the peer cannot have dispatched this
                            // request. Safe to retry on a fresh connection.
                            let _ =
                                head_tx.send(Err(H2SendError::ClosedBeforeBodyComplete(format!(
                                    "h2 send capacity failed before request body completed: {err}"
                                ))));
                            return;
                        }
                        None => {
                            let _ = head_tx.send(Err(H2SendError::ClosedBeforeBodyComplete(
                                "h2 send stream closed before request body completed".into(),
                            )));
                            return;
                        }
                    },
                };
                if cap == 0 {
                    continue;
                }
                let chunk = remaining.split_to(cap.min(remaining.len()));
                let end = remaining.is_empty();
                if let Err(err) = send_stream.send_data(chunk, end) {
                    let _ = head_tx.send(Err(H2SendError::ClosedBeforeBodyComplete(format!(
                        "h2 request body write failed before END_STREAM was sent: {err}"
                    ))));
                    return;
                }
                if end {
                    body_complete = true;
                }
            }
        }
        let resp_res = match early_response {
            Some(resp_res) => resp_res,
            None => {
                let Some(resp_res) =
                    race_cancel(&cancel_task, &cancel_token_task, response_fut.as_mut()).await
                else {
                    send_stream.send_reset(h2::Reason::CANCEL);
                    let _ = head_tx.send(Err(H2SendError::Cancelled));
                    return;
                };
                resp_res
            }
        };
        let response = match resp_res {
            Ok(resp) => resp,
            Err(err) => {
                let _ = head_tx.send(Err(if body_complete {
                    // The full request body was buffered/sent, but no response
                    // head or provider output arrived. Delivery is unknown, so
                    // evict this connection and let the caller classify it as
                    // `DeliveryUnknown` instead of reissuing the request.
                    H2SendError::Dropped(format!("h2 response head failed: {err}"))
                } else {
                    H2SendError::ClosedBeforeBodyComplete(format!(
                        "h2 response head failed before request body completed: {err}"
                    ))
                }));
                return;
            }
        };
        let status = response.status().as_u16();
        let (retry_after_secs, response_meta) = parse_upstream_response_meta(
            response
                .headers()
                .iter()
                .filter_map(|(k, v)| v.to_str().ok().map(|vs| (k.as_str(), vs))),
            current_unix_ms(),
        );
        let mut recv_stream = response.into_body();
        let (pull_tx, mut pull_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (chunk_tx, chunk_rx) = std::sync::mpsc::channel::<io::Result<Bytes>>();
        let cancel_body = Arc::clone(&cancel_task);
        let cancel_token_body = cancel_token_task.clone();
        tokio::spawn(async move {
            while pull_rx.recv().await.is_some() {
                loop {
                    let Some(next) =
                        race_cancel(&cancel_body, &cancel_token_body, recv_stream.data()).await
                    else {
                        drop(recv_stream);
                        let _ = chunk_tx
                            .send(Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")));
                        return;
                    };
                    match next {
                        Some(Ok(bytes)) if bytes.is_empty() => continue,
                        Some(Ok(bytes)) => {
                            let _ = recv_stream.flow_control().release_capacity(bytes.len());
                            if chunk_tx.send(Ok(bytes)).is_err() {
                                return;
                            }
                            break;
                        }
                        Some(Err(err)) => {
                            let _ = chunk_tx
                                .send(Err(io::Error::other(format!("h2 body read failed: {err}"))));
                            return;
                        }
                        None => {
                            let _ = chunk_tx.send(Ok(Bytes::new()));
                            return;
                        }
                    }
                }
            }
        });
        let _ = head_tx.send(Ok((
            status,
            retry_after_secs,
            response_meta,
            pull_tx,
            chunk_rx,
        )));
    });

    match head_rx.recv() {
        Ok(Ok((status, retry_after_secs, response_meta, pull_tx, chunk_rx))) => {
            Ok(StreamingHttpBody {
                status,
                retry_after_secs,
                response_meta,
                reader: Box::new(H2BodyReader {
                    pull_tx: Some(pull_tx),
                    chunk_rx,
                    current: Bytes::new(),
                    eof: false,
                    cancel: cancel_clone,
                    _cancel_guard: cancel_guard,
                }),
            })
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Err(if cancel.is_cancelled() {
            H2SendError::Cancelled
        } else {
            H2SendError::Dropped("h2 transport task terminated unexpectedly".into())
        }),
    }
}

/// Real outbound HTTP/1.1, HTTP/2 (ALPN), and HTTPS/TLS incremental streaming
/// transport (`rustls` + `ring` + Mozilla `webpki-roots` + enterprise
/// `SSL_CERT_FILE`/OS CAs) with per-origin HTTP/2 stream multiplexing and
/// HTTP/1.1 Keep-Alive connection pooling.
///
/// Enforces strict TLS certificate and hostname verification by default,
/// observes `CancelToken` via immediate per-stream `RST_STREAM(CANCEL)` (HTTP/2)
/// or socket shutdown (HTTP/1.1), accepts an explicit proxy route from the
/// caller (no ambient env-var route selection), and never performs blind retries
/// after response headers or bytes are observed.
#[derive(Clone)]
pub struct HttpStreamingTransport {
    tls: Arc<rustls::ClientConfig>,
    /// Identical TLS trust/protocol configuration pinned to `["http/1.1"]` ALPN
    /// so HTTP/1.1 connections (including automatic HTTP/2 -> HTTP/1.1 fallback
    /// after `ClosedBeforeBodyComplete`) never negotiate `h2` on an HTTP/1.1 wire.
    tls_http1: Arc<rustls::ClientConfig>,
    proxy: Option<ParsedProxy>,
    route_service: Option<EngineRouteBinding>,
    environment: Option<ProxyEnvironment>,
    healed_proxies: Arc<Mutex<HashMap<String, ParsedProxy>>>,
    pool: Arc<Mutex<KeepAlivePool>>,
    h2_pool: Arc<H2Pool>,
}

impl HttpStreamingTransport {
    /// Build a shared default `rustls::ClientConfig` trusting Mozilla roots
    /// (`webpki-roots`) plus enterprise `SSL_CERT_FILE`/`SSL_CERT_DIR` and OS
    /// CA bundles over safe TLS 1.2 / 1.3 versions using `ring` with ALPN
    /// preference `["h2", "http/1.1"]`.
    pub fn default_tls_config() -> Result<Arc<rustls::ClientConfig>, TransportFailure> {
        static DEFAULT: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
        DEFAULT
            .get_or_init(|| {
                let mut roots = rustls::RootCertStore::empty();
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                load_extra_ca_roots(&mut roots);
                Self::build_tls_config(roots).map_err(|e| format!("{e:?}"))
            })
            .clone()
            .map_err(TransportFailure::Internal)
    }

    fn build_tls_config(
        roots: rustls::RootCertStore,
    ) -> Result<Arc<rustls::ClientConfig>, TransportFailure> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| TransportFailure::Internal(format!("TLS config failed: {err}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }

    /// Create a direct outbound HTTP/HTTPS streaming transport with Mozilla + OS/enterprise roots.
    pub fn new() -> Result<Self, TransportFailure> {
        Ok(Self::with_tls_config(Self::default_tls_config()?))
    }

    /// Standalone callers without a Settings directory explicitly inject
    /// the shared resolver. Resolve bypass and scheme for every destination.
    pub(super) fn with_environment(
        environment: ProxyEnvironment,
    ) -> Result<Self, TransportFailure> {
        Ok(Self {
            environment: Some(environment),
            ..Self::new()?
        })
    }

    /// Create an outbound transport verifying TLS peers against an explicit `RootCertStore`.
    pub fn with_root_certificates(roots: rustls::RootCertStore) -> Result<Self, TransportFailure> {
        Ok(Self::with_tls_config(Self::build_tls_config(roots)?))
    }

    /// Create an outbound transport with a caller-supplied `rustls::ClientConfig`.
    pub fn with_tls_config(tls: Arc<rustls::ClientConfig>) -> Self {
        let mut http1_cfg = (*tls).clone();
        http1_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Self {
            tls,
            tls_http1: Arc::new(http1_cfg),
            proxy: None,
            route_service: None,
            environment: None,
            healed_proxies: Arc::new(Mutex::new(HashMap::new())),
            pool: Arc::new(Mutex::new(KeepAlivePool::default())),
            h2_pool: Arc::new(H2Pool::default()),
        }
    }

    /// Route outbound connections through an explicitly injected HTTP proxy
    /// (`http://[user:pass@]host:port`), using HTTP `CONNECT` tunneling for `https://` targets.
    pub fn with_http_proxy(mut self, proxy_url: &str) -> Result<Self, TransportFailure> {
        let parsed = ParsedProxy::parse_http(proxy_url)?;
        self.proxy = Some(parsed);
        Ok(self)
    }

    /// Attach the shared outbound network route authority (`docs/NETWORK.md`)
    /// so external requests automatically use admitted proxy/direct routes.
    pub fn with_route_service(mut self, owner_id: u64, service: Arc<OutboundRouteService>) -> Self {
        self.route_service = Some(EngineRouteBinding {
            owner_id,
            service,
            scope: None,
        });
        self
    }

    /// Attach the shared outbound network route authority with an explicit
    /// policy scope (e.g. `"subscription"` for OAuth token exchanges).
    pub fn with_route_service_scope(
        mut self,
        owner_id: u64,
        service: Arc<OutboundRouteService>,
        scope: &'static str,
    ) -> Self {
        self.route_service = Some(EngineRouteBinding {
            owner_id,
            service,
            scope: Some(scope),
        });
        self
    }

    fn connect_tcp_and_proxy_tunnel(
        &self,
        target: &ParsedHttpUrl,
        proxy: Option<&ParsedProxy>,
        cancel: &CancelToken,
    ) -> Result<(TcpStream, CancelGuard), DialFailure> {
        self.connect_tcp_and_proxy_tunnel_with_timeout(
            target,
            proxy,
            super::tools::web::DEFAULT_HTTP_TIMEOUT,
            cancel,
        )
    }

    fn connect_tcp_and_proxy_tunnel_with_timeout(
        &self,
        target: &ParsedHttpUrl,
        proxy: Option<&ParsedProxy>,
        connect_timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<(TcpStream, CancelGuard), DialFailure> {
        if cancel.is_cancelled() {
            return Err(DialFailure::Cancelled);
        }
        let deadline = Instant::now() + connect_timeout;
        let (connect_host, connect_port) = match proxy {
            Some(proxy) => (proxy.host.as_str(), proxy.port),
            None => (target.host.as_str(), target.port),
        };
        let mut stream =
            connect_tcp_with_cancel(connect_host, connect_port, connect_timeout, cancel)?;
        let _ = stream.set_nodelay(true);
        let cancel_socket = stream.try_clone().map_err(|err| {
            DialFailure::Internal(TransportFailure::Internal(format!(
                "socket clone failed: {err}"
            )))
        })?;
        let guard = cancel.on_cancel(move || {
            let _ = cancel_socket.shutdown(Shutdown::Both);
        });
        if cancel.is_cancelled() {
            return Err(DialFailure::Cancelled);
        }
        if let Some(proxy) = proxy {
            let needs_tunnel = match &proxy.protocol {
                ProxyProtocol::Http { .. } => target.scheme == HttpScheme::Https,
                ProxyProtocol::Socks5 { .. } => true,
            };
            if needs_tunnel {
                let tunnel_timeout = deadline.saturating_duration_since(Instant::now());
                if tunnel_timeout.is_zero() {
                    return Err(if cancel.is_cancelled() {
                        DialFailure::Cancelled
                    } else {
                        DialFailure::Network(TransportFailure::not_delivered(
                            "connect failed: timed out before proxy tunnel".into(),
                        ))
                    });
                }
                let _ = stream.set_read_timeout(Some(tunnel_timeout));
                let _ = stream.set_write_timeout(Some(tunnel_timeout));
                let tunnel_res = match &proxy.protocol {
                    ProxyProtocol::Http { authorization } => establish_http_connect_tunnel(
                        &mut stream,
                        &target.authority(),
                        authorization.as_deref(),
                        cancel,
                    ),
                    ProxyProtocol::Socks5 { username, password } => establish_socks5_tunnel(
                        &mut stream,
                        &target.host,
                        target.port,
                        username.as_deref(),
                        password.as_deref(),
                        cancel,
                    ),
                };
                let _ = stream.set_read_timeout(None);
                let _ = stream.set_write_timeout(None);
                tunnel_res?;
            }
        }
        if cancel.is_cancelled() {
            return Err(DialFailure::Cancelled);
        }
        Ok((stream, guard))
    }

    fn dial_https_alpn_with_proxy(
        &self,
        target: &ParsedHttpUrl,
        proxy: Option<&ParsedProxy>,
        pool_key: &KeepAliveKey,
        conn_id: u64,
        cancel: &CancelToken,
    ) -> Result<AlpnDialOutcome, DialFailure> {
        let (std_tcp, _tcp_guard) = self.connect_tcp_and_proxy_tunnel(target, proxy, cancel)?;
        let server_name = ServerName::try_from(target.host.clone()).map_err(|err| {
            DialFailure::Internal(TransportFailure::Internal(format!(
                "invalid TLS server name: {err}"
            )))
        })?;
        std_tcp.set_nonblocking(true).map_err(|err| {
            DialFailure::Internal(TransportFailure::Internal(format!(
                "set_nonblocking failed: {err}"
            )))
        })?;
        let tls = Arc::clone(&self.tls);
        let h2_pool = Arc::clone(&self.h2_pool);
        let key_owned = pool_key.clone();
        let cancel_notify = Arc::new(tokio::sync::Notify::new());
        let cancel_cb = Arc::clone(&cancel_notify);
        let _async_guard = cancel.on_cancel(move || cancel_cb.notify_waiters());
        if cancel.is_cancelled() {
            return Err(DialFailure::Cancelled);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel_token_dial = cancel.clone();
        h2_io_handle().spawn(async move {
            let tokio_tcp = match tokio::net::TcpStream::from_std(std_tcp) {
                Ok(s) => s,
                Err(err) => {
                    let _ = tx.send(Err(DialFailure::Internal(TransportFailure::Internal(
                        format!("tokio TcpStream conversion failed: {err}"),
                    ))));
                    return;
                }
            };
            let connector = tokio_rustls::TlsConnector::from(tls);
            let Some(tls_res) = race_cancel(
                &cancel_notify,
                &cancel_token_dial,
                connector.connect(server_name, tokio_tcp),
            )
            .await
            else {
                let _ = tx.send(Err(DialFailure::Cancelled));
                return;
            };
            let tls_stream = match tls_res {
                Ok(s) => s,
                Err(err) => {
                    let _ = tx.send(Err(DialFailure::Network(TransportFailure::not_delivered(
                        format!("TLS handshake failed: {err}"),
                    ))));
                    return;
                }
            };
            let negotiated_h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2");
            if negotiated_h2 {
                let Some(h2_res) = race_cancel(
                    &cancel_notify,
                    &cancel_token_dial,
                    h2::client::Builder::new().handshake::<_, Bytes>(tls_stream),
                )
                .await
                else {
                    let _ = tx.send(Err(DialFailure::Cancelled));
                    return;
                };
                match h2_res {
                    Ok((send_req, h2_conn)) => {
                        tokio::spawn(async move {
                            let _ = h2_conn.await;
                            h2_pool.evict_if_conn(&key_owned, conn_id);
                        });
                        let _ = tx.send(Ok(AlpnDialOutcome::H2(send_req)));
                    }
                    Err(err) => {
                        let _ =
                            tx.send(Err(DialFailure::Network(TransportFailure::not_delivered(
                                format!("HTTP/2 handshake failed: {err}"),
                            ))));
                    }
                }
            } else {
                let (tokio_tcp, client_conn) = tls_stream.into_inner();
                let std_tcp = match tokio_tcp.into_std() {
                    Ok(s) => s,
                    Err(err) => {
                        let _ = tx.send(Err(DialFailure::Internal(TransportFailure::Internal(
                            format!("tokio into_std failed: {err}"),
                        ))));
                        return;
                    }
                };
                if let Err(err) = std_tcp.set_nonblocking(false) {
                    let _ = tx.send(Err(DialFailure::Internal(TransportFailure::Internal(
                        format!("restore blocking socket failed: {err}"),
                    ))));
                    return;
                }
                let pooled = PooledTransportStream::Tls(Box::new(rustls::StreamOwned::new(
                    client_conn,
                    std_tcp,
                )));
                let _ = tx.send(Ok(AlpnDialOutcome::Http1(pooled)));
            }
        });
        match rx.recv() {
            Ok(outcome) => outcome,
            Err(_) => Err(if cancel.is_cancelled() {
                DialFailure::Cancelled
            } else {
                DialFailure::Network(TransportFailure::not_delivered(
                    "ALPN dial task terminated unexpectedly".into(),
                ))
            }),
        }
    }

    fn dial_fresh_with_proxy(
        &self,
        target: &ParsedHttpUrl,
        proxy: Option<&ParsedProxy>,
        cancel: &CancelToken,
    ) -> Result<(PooledTransportStream, CancelGuard), DialFailure> {
        let (stream, guard) = self.connect_tcp_and_proxy_tunnel(target, proxy, cancel)?;
        let pooled = match target.scheme {
            HttpScheme::Http => PooledTransportStream::Plain(stream),
            HttpScheme::Https => {
                let server_name = ServerName::try_from(target.host.clone()).map_err(|err| {
                    DialFailure::Internal(TransportFailure::Internal(format!(
                        "invalid TLS server name: {err}"
                    )))
                })?;
                let conn = rustls::ClientConnection::new(Arc::clone(&self.tls_http1), server_name)
                    .map_err(|err| {
                        DialFailure::Internal(TransportFailure::Internal(format!(
                            "TLS connection init failed: {err}"
                        )))
                    })?;
                let mut tls_stream = rustls::StreamOwned::new(conn, stream);
                while tls_stream.conn.is_handshaking() {
                    if let Err(err) = tls_stream.conn.complete_io(&mut tls_stream.sock) {
                        return Err(if cancel.is_cancelled() {
                            DialFailure::Cancelled
                        } else {
                            DialFailure::Network(TransportFailure::not_delivered(format!(
                                "TLS handshake failed: {err}"
                            )))
                        });
                    }
                }
                PooledTransportStream::Tls(Box::new(tls_stream))
            }
        };
        Ok((pooled, guard))
    }

    fn take_idle_http1(&self, key: &KeepAliveKey) -> Option<PooledTransportStream> {
        loop {
            let mut stream = self.pool.lock().ok()?.pop(key)?;
            // A peer may close after a complete response. Probe outside the pool
            // lock and through TLS so close_notify and buffered plaintext count.
            // Only WouldBlock means idle. EOF, errors or unsolicited bytes make
            // this socket unusable before we commit the next POST to it.
            stream.socket().set_nonblocking(true).ok()?;
            let probe = stream.read(&mut [0]);
            stream.socket().set_nonblocking(false).ok()?;
            if matches!(probe, Err(err) if err.kind() == io::ErrorKind::WouldBlock) {
                return Some(stream);
            }
        }
    }

    fn send_on_stream(
        &self,
        mut stream: PooledTransportStream,
        headers: &[u8],
        body: &[u8],
        guard: CancelGuard,
        cancel: &CancelToken,
        pool_key: KeepAliveKey,
        reusable_route: bool,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        if let Err(err) = write_all_vectored_pair(&mut stream, headers, body) {
            return Err(if cancel.is_cancelled() {
                TransportFailure::Cancelled
            } else {
                TransportFailure::response_head_lost(format!("request write failed: {err}"))
            });
        }
        let mut reader = BufReader::new(stream);
        let (head, connection_close) = match read_http1_head_with_connection(&mut reader) {
            Ok(pair) => pair,
            Err(err) => {
                return Err(if cancel.is_cancelled() {
                    TransportFailure::Cancelled
                } else {
                    TransportFailure::response_head_lost(format!("response head failed: {err}"))
                });
            }
        };
        let body_reader = Http1BodyReader::new(reader, &head);
        Ok(StreamingHttpBody {
            status: head.status,
            retry_after_secs: head.retry_after_secs,
            response_meta: head.response_meta,
            reader: Box::new(PooledBodyReader {
                inner: Some(body_reader),
                _guard: guard,
                reusable: !connection_close && reusable_route,
                cancel: cancel.clone(),
                pool_key,
                pool: Arc::clone(&self.pool),
            }),
        })
    }

    fn open_stream_with_proxy(
        &self,
        target: &ParsedHttpUrl,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
        proxy: Option<&ParsedProxy>,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        let pool_key = KeepAliveKey {
            scheme: target.scheme,
            host: target.host.clone(),
            port: target.port,
            proxy: proxy.map(|p| p.pool_identity),
        };
        let keep_alive = true;

        // 0. For HTTPS origins when ALPN offers `h2`, prefer multiplexed HTTP/2
        //    over a single shared TLS/proxy connection per `KeepAliveKey`.
        //    Transparently falls back to HTTP/1.1 keep-alive if ALPN selects
        //    `http/1.1` (or no ALPN) without redoing the TLS handshake.
        let mut fallback_tls_stream: Option<PooledTransportStream> = None;
        if target.scheme == HttpScheme::Https && self.tls.alpn_protocols.iter().any(|p| p == b"h2")
        {
            for attempt in 0..2 {
                match self.h2_pool.acquire_or_claim_dial(&pool_key, cancel)? {
                    H2Acquire::Http1Only => break,
                    H2Acquire::Ready { conn_id, send } => {
                        match send_on_h2(send, target, request, trace_id, cancel) {
                            Ok(body) => return Ok(body),
                            Err(H2SendError::StaleBeforeSend(_)) => {
                                self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                continue;
                            }
                            Err(H2SendError::ClosedBeforeBodyComplete(_)) => {
                                self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                if attempt == 0 {
                                    continue;
                                }
                                // Fall back to HTTP/1.1 on the same route instead
                                // of failing when the peer/proxy closes H2 before
                                // request body completion.
                                break;
                            }
                            Err(H2SendError::Cancelled) => return Err(TransportFailure::Cancelled),
                            Err(H2SendError::Dropped(detail)) => {
                                self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                return Err(TransportFailure::response_head_lost(detail));
                            }
                            Err(H2SendError::Internal(detail)) => {
                                return Err(TransportFailure::Internal(detail));
                            }
                        }
                    }
                    H2Acquire::ClaimedDial(dial_guard) => {
                        let conn_id = dial_guard.dial_id();
                        match self
                            .dial_https_alpn_with_proxy(target, proxy, &pool_key, conn_id, cancel)
                            .map_err(TransportFailure::from)?
                        {
                            AlpnDialOutcome::H2(send) => {
                                let _ = dial_guard.finish_h2(send.clone());
                                match send_on_h2(send, target, request, trace_id, cancel) {
                                    Ok(body) => return Ok(body),
                                    Err(H2SendError::StaleBeforeSend(detail)) => {
                                        self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                        return Err(TransportFailure::not_delivered(detail));
                                    }
                                    Err(H2SendError::ClosedBeforeBodyComplete(_)) => {
                                        self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                        if attempt == 0 {
                                            continue;
                                        }
                                        // Both H2 attempts closed before body
                                        // completion; fall back to HTTP/1.1 on
                                        // the same route instead of failing.
                                        break;
                                    }
                                    Err(H2SendError::Cancelled) => {
                                        return Err(TransportFailure::Cancelled);
                                    }
                                    Err(H2SendError::Dropped(detail)) => {
                                        self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                        return Err(TransportFailure::response_head_lost(detail));
                                    }
                                    Err(H2SendError::Internal(detail)) => {
                                        return Err(TransportFailure::Internal(detail));
                                    }
                                }
                            }
                            AlpnDialOutcome::Http1(pooled_tls) => {
                                dial_guard.finish_http1();
                                fallback_tls_stream = Some(pooled_tls);
                                break;
                            }
                        }
                    }
                }
            }
        }

        let is_http_proxy = proxy.is_some_and(ParsedProxy::is_http);
        let plain_via_http_proxy = target.scheme == HttpScheme::Http && is_http_proxy;
        let request_target = if plain_via_http_proxy {
            request.url.as_str()
        } else {
            target.path.as_str()
        };
        let proxy_authorization = if target.scheme == HttpScheme::Http {
            proxy.and_then(ParsedProxy::http_authorization)
        } else {
            None
        };
        let headers = encode_http1_post_headers_mode(
            request_target,
            &target.host_header(),
            request,
            trace_id,
            keep_alive,
            proxy_authorization,
            plain_via_http_proxy,
        )?;

        if let Some(stream) = fallback_tls_stream {
            let cancel_socket = stream
                .socket()
                .try_clone()
                .map_err(|err| TransportFailure::Internal(format!("socket clone failed: {err}")))?;
            let guard = cancel.on_cancel(move || {
                let _ = cancel_socket.shutdown(Shutdown::Both);
            });
            if cancel.is_cancelled() {
                return Err(TransportFailure::Cancelled);
            }
            return self.send_on_stream(
                stream,
                &headers,
                &request.payload,
                guard,
                cancel,
                pool_key,
                keep_alive,
            );
        }

        // 1. Try reusing a warm keep-alive TCP/TLS (or proxied tunnel) connection from the pool.
        if let Some(stream) = self.take_idle_http1(&pool_key) {
            if let Ok(cancel_socket) = stream.socket().try_clone() {
                let guard = cancel.on_cancel(move || {
                    let _ = cancel_socket.shutdown(Shutdown::Both);
                });
                if cancel.is_cancelled() {
                    return Err(TransportFailure::Cancelled);
                }
                // Once a pooled POST enters write_all, a lost response is ambiguous.
                return self.send_on_stream(
                    stream,
                    &headers,
                    &request.payload,
                    guard,
                    cancel,
                    pool_key,
                    true,
                );
            }
        }

        // 2. Dial a fresh TCP (+ optional proxy tunnel + TLS) connection.
        let (stream, guard) = self
            .dial_fresh_with_proxy(target, proxy, cancel)
            .map_err(TransportFailure::from)?;
        self.send_on_stream(
            stream,
            &headers,
            &request.payload,
            guard,
            cancel,
            pool_key,
            keep_alive,
        )
    }
}

impl StreamingTransportPort for HttpStreamingTransport {
    fn heal_geo_blocked(&self, url: &str) -> bool {
        // An explicitly scoped route can only use its admitted proxy set.
        if self.proxy.is_some()
            || self
                .route_service
                .as_ref()
                .is_none_or(|binding| binding.scope.is_some())
        {
            return false;
        }
        let outcome =
            tofu_core_utils::network_auth::mihomo_healer::heal_geo_blocked_controller_for_url(url);
        match &outcome {
            tofu_core_utils::network_auth::mihomo_healer::HealOutcome::EgressBypassInjected {
                listener_url,
                ..
            } => {
                if let (Ok(target), Ok(parsed_proxy)) =
                    (ParsedHttpUrl::parse(url), ParsedProxy::parse(listener_url))
                {
                    let origin = format!(
                        "{}://{}",
                        match target.scheme {
                            HttpScheme::Http => "http",
                            HttpScheme::Https => "https",
                        },
                        target.host_header()
                    );
                    if let Ok(mut guard) = self.healed_proxies.lock() {
                        guard.insert(origin, parsed_proxy);
                    }
                }
                eprintln!("tofu-engine geo-block auto-heal ({url}): {outcome:?}");
                true
            }
            tofu_core_utils::network_auth::mihomo_healer::HealOutcome::NodeRotated { .. } => {
                eprintln!("tofu-engine geo-block auto-heal ({url}): {outcome:?}");
                true
            }
            _ => false,
        }
    }

    fn open_stream(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        if cancel.is_cancelled() {
            return Err(TransportFailure::Cancelled);
        }
        let target = ParsedHttpUrl::parse(&request.url)?;
        if let Some(ref proxy) = self.proxy {
            return self.open_stream_with_proxy(&target, request, trace_id, cancel, Some(proxy));
        }
        if self
            .route_service
            .as_ref()
            .is_some_and(|binding| binding.scope.is_none())
        {
            let origin_key = format!(
                "{}://{}",
                match target.scheme {
                    HttpScheme::Http => "http",
                    HttpScheme::Https => "https",
                },
                target.host_header()
            );
            let cached = self
                .healed_proxies
                .lock()
                .ok()
                .and_then(|map| map.get(&origin_key).cloned());
            if let Some(healed_proxy) = cached {
                match self.open_stream_with_proxy(
                    &target,
                    request,
                    trace_id,
                    cancel,
                    Some(&healed_proxy),
                ) {
                    Ok(body) => return Ok(body),
                    Err(TransportFailure::Cancelled) => return Err(TransportFailure::Cancelled),
                    Err(error) => {
                        // Future requests will readmit. This one may already have been written.
                        if let Ok(mut guard) = self.healed_proxies.lock() {
                            guard.remove(&origin_key);
                        }
                        return Err(error);
                    }
                }
            }
        }
        let Some(ref binding) = self.route_service else {
            let proxy = if let Some(environment) = &self.environment {
                let url = url::Url::parse(&request.url)
                    .map_err(|_| TransportFailure::Internal("invalid model destination".into()))?;
                environment
                    .resolve_proxy(&url)
                    .map_err(|err| {
                        TransportFailure::Internal(format!("invalid proxy policy: {err:?}"))
                    })?
                    .map(|url| ParsedProxy::parse(url.as_str()))
                    .transpose()?
            } else {
                None
            };
            return self.open_stream_with_proxy(&target, request, trace_id, cancel, proxy.as_ref());
        };

        let mut route_params = serde_json::Map::new();
        route_params.insert("url".to_owned(), json!(request.url));
        if let Some(scope) = binding.scope {
            route_params.insert("scope".to_owned(), json!(scope));
        }
        let candidates = match binding.service.dispatch(
            binding.owner_id,
            "network.route_candidates",
            &Value::Object(route_params),
        ) {
            Ok(Value::Array(items)) if !items.is_empty() => items,
            Ok(Value::Array(_)) => {
                return Err(route_unavailable(RouteAvailabilityFailure::AllUnhealthy));
            }
            Ok(_) => {
                return Err(route_unavailable(RouteAvailabilityFailure::PolicyFailed(
                    "route candidates reply is not an array".into(),
                )));
            }
            Err(RouteServiceError::Policy(RoutePolicyError::SettingsUnavailable))
                if target_is_loopback(&target.host) =>
            {
                return self.open_stream_with_proxy(&target, request, trace_id, cancel, None);
            }
            Err(RouteServiceError::Policy(RoutePolicyError::SettingsUnavailable)) => {
                return Err(route_unavailable(RouteAvailabilityFailure::NotConfigured));
            }
            Err(RouteServiceError::Policy(err)) => {
                return Err(route_unavailable(RouteAvailabilityFailure::PolicyFailed(
                    format!("{err:?}"),
                )));
            }
            Err(RouteServiceError::RouteUnavailable(reason)) => {
                return Err(route_unavailable(match reason {
                    RouteUnavailableReason::NotConfigured => {
                        RouteAvailabilityFailure::NotConfigured
                    }
                    RouteUnavailableReason::AllUnhealthy => RouteAvailabilityFailure::AllUnhealthy,
                }));
            }
            Err(err) => {
                return Err(route_unavailable(RouteAvailabilityFailure::PolicyFailed(
                    format!("{err:?}"),
                )));
            }
        };

        let mut last_err: Option<TransportFailure> = None;
        for entry in candidates {
            if cancel.is_cancelled() {
                return Err(TransportFailure::Cancelled);
            }
            let started = Instant::now();
            // The signed ticket binds the original URL, route ID and exact proxy.
            // Never log the entry, which may contain vault credentials.
            let report = |failure: Option<&str>| {
                let payload = json!({
                    "url": request.url,
                    "route_id": entry["route_id"],
                    "route": entry,
                    "ok": failure.is_none(),
                    "failure": failure,
                    "latency_ms": started.elapsed().as_secs_f64() * 1000.0,
                });
                if let Err(error) =
                    binding
                        .service
                        .dispatch(binding.owner_id, "network.report", &payload)
                {
                    eprintln!("tofu-engine network report rejected: {error:?}");
                }
            };
            let received = |body: &StreamingHttpBody| {
                let auth_failed = body.status == 407 && entry["mode"] == "proxy";
                report(auth_failed.then_some("proxy_authentication"));
            };
            let proxy = match entry.get("proxy_url").and_then(Value::as_str) {
                Some(raw) if !raw.trim().is_empty() => match ParsedProxy::parse(raw) {
                    Ok(p) => Some(p),
                    Err(err) => {
                        report(Some("network"));
                        last_err = Some(err);
                        continue;
                    }
                },
                _ => None,
            };
            let is_http_proxy = proxy.as_ref().is_some_and(ParsedProxy::is_http);
            let plain_via_http_proxy = target.scheme == HttpScheme::Http && is_http_proxy;
            let request_target = if plain_via_http_proxy {
                request.url.as_str()
            } else {
                target.path.as_str()
            };
            let proxy_authorization = if target.scheme == HttpScheme::Http {
                proxy.as_ref().and_then(ParsedProxy::http_authorization)
            } else {
                None
            };
            let keep_alive = true;
            let headers = encode_http1_post_headers_mode(
                request_target,
                &target.host_header(),
                request,
                trace_id,
                keep_alive,
                proxy_authorization,
                plain_via_http_proxy,
            )?;
            let pool_key = KeepAliveKey {
                scheme: target.scheme,
                host: target.host.clone(),
                port: target.port,
                proxy: proxy.as_ref().map(|p| p.pool_identity),
            };

            // 0. Prefer multiplexed HTTP/2 over ALPN on admitted HTTPS routes (direct
            //    or proxied) before falling back to HTTP/1.1 keep-alive.
            let mut fallback_tls_stream: Option<PooledTransportStream> = None;
            let mut route_failed_advance = false;
            if target.scheme == HttpScheme::Https
                && self.tls.alpn_protocols.iter().any(|p| p == b"h2")
            {
                for attempt in 0..2 {
                    match self.h2_pool.acquire_or_claim_dial(&pool_key, cancel)? {
                        H2Acquire::Http1Only => break,
                        H2Acquire::Ready { conn_id, send } => {
                            match send_on_h2(send, &target, request, trace_id, cancel) {
                                Ok(body) => {
                                    received(&body);
                                    return Ok(body);
                                }
                                Err(H2SendError::StaleBeforeSend(_)) => {
                                    self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                    continue;
                                }
                                Err(H2SendError::ClosedBeforeBodyComplete(_)) => {
                                    self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                    if attempt == 0 {
                                        continue;
                                    }
                                    // Fall back cleanly to HTTP/1.1 on this same
                                    // admitted route without advancing routes or
                                    // penalizing route health.
                                    break;
                                }
                                Err(H2SendError::Cancelled) => {
                                    return Err(TransportFailure::Cancelled);
                                }
                                Err(H2SendError::Dropped(detail)) => {
                                    self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                    report(Some("network"));
                                    return Err(TransportFailure::response_head_lost(detail));
                                }
                                Err(H2SendError::Internal(detail)) => {
                                    return Err(TransportFailure::Internal(detail));
                                }
                            }
                        }
                        H2Acquire::ClaimedDial(dial_guard) => {
                            let conn_id = dial_guard.dial_id();
                            match self.dial_https_alpn_with_proxy(
                                &target,
                                proxy.as_ref(),
                                &pool_key,
                                conn_id,
                                cancel,
                            ) {
                                Ok(AlpnDialOutcome::H2(send)) => {
                                    let _ = dial_guard.finish_h2(send.clone());
                                    match send_on_h2(send, &target, request, trace_id, cancel) {
                                        Ok(body) => {
                                            received(&body);
                                            return Ok(body);
                                        }
                                        Err(H2SendError::StaleBeforeSend(detail)) => {
                                            self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                            report(Some("network"));
                                            last_err =
                                                Some(TransportFailure::not_delivered(detail));
                                            route_failed_advance = true;
                                            break;
                                        }
                                        Err(H2SendError::ClosedBeforeBodyComplete(_)) => {
                                            self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                            if attempt == 0 {
                                                continue;
                                            }
                                            // Both H2 attempts closed before body
                                            // completion; fall back to HTTP/1.1 on
                                            // this same admitted route.
                                            break;
                                        }
                                        Err(H2SendError::Cancelled) => {
                                            return Err(TransportFailure::Cancelled);
                                        }
                                        Err(H2SendError::Dropped(detail)) => {
                                            self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                            report(Some("network"));
                                            return Err(TransportFailure::response_head_lost(
                                                detail,
                                            ));
                                        }
                                        Err(H2SendError::Internal(detail)) => {
                                            return Err(TransportFailure::Internal(detail));
                                        }
                                    }
                                }
                                Ok(AlpnDialOutcome::Http1(pooled_tls)) => {
                                    dial_guard.finish_http1();
                                    fallback_tls_stream = Some(pooled_tls);
                                    break;
                                }
                                Err(DialFailure::Cancelled) => {
                                    return Err(TransportFailure::Cancelled);
                                }
                                Err(DialFailure::ProxyAuth(err)) => {
                                    report(Some("proxy_authentication"));
                                    last_err = Some(err);
                                    route_failed_advance = true;
                                    break;
                                }
                                Err(DialFailure::Network(err)) => {
                                    report(Some("network"));
                                    last_err = Some(err);
                                    route_failed_advance = true;
                                    break;
                                }
                                Err(DialFailure::Internal(err)) => return Err(err),
                            }
                        }
                    }
                }
            }
            if route_failed_advance {
                continue;
            }

            // Reuse keep-alive stream for direct and proxied routes keyed by
            // (scheme, host, port, proxy identity). Only redial before writing.
            if fallback_tls_stream.is_none() {
                if let Some(stream) = self.take_idle_http1(&pool_key) {
                    if let Ok(cancel_socket) = stream.socket().try_clone() {
                        let guard = cancel.on_cancel(move || {
                            let _ = cancel_socket.shutdown(Shutdown::Both);
                        });
                        if cancel.is_cancelled() {
                            return Err(TransportFailure::Cancelled);
                        }
                        match self.send_on_stream(
                            stream,
                            &headers,
                            &request.payload,
                            guard,
                            cancel,
                            pool_key.clone(),
                            true,
                        ) {
                            Ok(body) => {
                                received(&body);
                                return Ok(body);
                            }
                            Err(TransportFailure::Cancelled) => {
                                return Err(TransportFailure::Cancelled);
                            }
                            Err(error) => {
                                report(Some("network"));
                                return Err(error);
                            }
                        }
                    }
                }
            }

            // Only proven pre-write connection-setup failures advance to another route.
            let (stream, guard) = if let Some(stream) = fallback_tls_stream {
                let cancel_socket = stream.socket().try_clone().map_err(|err| {
                    TransportFailure::Internal(format!("socket clone failed: {err}"))
                })?;
                let guard = cancel.on_cancel(move || {
                    let _ = cancel_socket.shutdown(Shutdown::Both);
                });
                if cancel.is_cancelled() {
                    return Err(TransportFailure::Cancelled);
                }
                (stream, guard)
            } else {
                match self.dial_fresh_with_proxy(&target, proxy.as_ref(), cancel) {
                    Ok(pair) => pair,
                    Err(DialFailure::Cancelled) => return Err(TransportFailure::Cancelled),
                    Err(DialFailure::ProxyAuth(err)) => {
                        report(Some("proxy_authentication"));
                        last_err = Some(err);
                        continue;
                    }
                    Err(DialFailure::Network(err)) => {
                        report(Some("network"));
                        last_err = Some(err);
                        continue;
                    }
                    Err(DialFailure::Internal(err)) => return Err(err),
                }
            };

            // Once bytes are written on an established stream, never replay on another route.
            match self.send_on_stream(
                stream,
                &headers,
                &request.payload,
                guard,
                cancel,
                pool_key,
                keep_alive,
            ) {
                Ok(body) => {
                    received(&body);
                    return Ok(body);
                }
                Err(TransportFailure::Cancelled) => return Err(TransportFailure::Cancelled),
                Err(err) => {
                    report(Some("network"));
                    return Err(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            TransportFailure::not_delivered("all admitted outbound network routes failed".into())
        }))
    }
}

/// Loopback-only HTTP/1.1 streaming transport for local harnesses and tests.
/// Refuses non-loopback targets so it can never bypass `docs/NETWORK.md`.
pub struct Http1LoopbackTransport {
    addr: SocketAddr,
}

impl Http1LoopbackTransport {
    pub fn new(addr: SocketAddr) -> Result<Self, TransportFailure> {
        if !addr.ip().is_loopback() {
            return Err(TransportFailure::Internal(
                "Http1LoopbackTransport accepts loopback addresses only".into(),
            ));
        }
        Ok(Self { addr })
    }
}

fn request_path_and_host(url: &str, fallback_addr: SocketAddr) -> (String, String) {
    let without_scheme = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    match without_scheme.find('/') {
        Some(idx) => {
            let host = &without_scheme[..idx];
            let path = &without_scheme[idx..];
            (
                path.to_owned(),
                if host.is_empty() {
                    fallback_addr.to_string()
                } else {
                    host.to_owned()
                },
            )
        }
        None => ("/".to_owned(), fallback_addr.to_string()),
    }
}

impl StreamingTransportPort for Http1LoopbackTransport {
    fn open_stream(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        if cancel.is_cancelled() {
            return Err(TransportFailure::Cancelled);
        }
        let stream = TcpStream::connect(self.addr)
            .map_err(|err| TransportFailure::not_delivered(format!("connect failed: {err}")))?;
        let _ = stream.set_nodelay(true);
        let cancel_socket = stream
            .try_clone()
            .map_err(|err| TransportFailure::Internal(format!("socket clone failed: {err}")))?;
        let guard = cancel.on_cancel(move || {
            let _ = cancel_socket.shutdown(Shutdown::Both);
        });
        if cancel.is_cancelled() {
            return Err(TransportFailure::Cancelled);
        }
        let (path, host) = request_path_and_host(&request.url, self.addr);
        let headers = encode_http1_post_headers(&path, &host, request, trace_id)?;
        write_and_open_http1_stream(stream, &headers, &request.payload, guard, cancel)
    }
}

fn dispatch_delta(
    delta: IncrementalDelta,
    claude_tool_name_map: &HashMap<String, String>,
    on_item: &mut dyn FnMut(StreamItem),
    cancel: &CancelToken,
) {
    if cancel.is_cancelled() {
        return;
    }
    match delta {
        IncrementalDelta::Text(text) => {
            if !text.is_empty() {
                on_item(StreamItem::Text(text));
            }
        }
        IncrementalDelta::Thinking(thinking) => {
            if !thinking.is_empty() {
                on_item(StreamItem::Thinking(thinking));
            }
        }
        IncrementalDelta::ToolCall {
            id,
            name,
            arguments,
        } => {
            let restored_name = claude_tool_name_map.get(&name).cloned().unwrap_or(name);
            on_item(StreamItem::ToolCall(ToolCall {
                id,
                name: restored_name,
                arguments,
            }));
        }
    }
}

/// Incremental OpenAI Chat billing observer that feeds each `\n`/`\r\n`/`\r`-delimited
/// line directly into `tofu_contracts::direct_model_pricing::OpenAiChatUsage`
/// without buffering HTTP-200 raw SSE response bytes, bounded by `MAX_SSE_EVENT_BYTES`.
#[derive(Default)]
struct OpenAiBillingStreamObserver {
    utf8_pending: Vec<u8>,
    line_buf: String,
    pending_cr: bool,
    invalidated: bool,
    inner: tofu_contracts::direct_model_pricing::OpenAiChatUsage,
}

impl OpenAiBillingStreamObserver {
    fn feed_bytes(&mut self, bytes: &[u8]) {
        if self.invalidated || bytes.is_empty() {
            return;
        }
        let mut combined;
        let slice = if self.utf8_pending.is_empty() {
            bytes
        } else {
            combined = std::mem::take(&mut self.utf8_pending);
            combined.extend_from_slice(bytes);
            &combined
        };
        let mut cursor = slice;
        while !cursor.is_empty() {
            match std::str::from_utf8(cursor) {
                Ok(text) => {
                    self.feed_str(text);
                    cursor = &[];
                }
                Err(error) => {
                    let valid_len = error.valid_up_to();
                    if valid_len > 0 {
                        if let Ok(valid) = std::str::from_utf8(&cursor[..valid_len]) {
                            self.feed_str(valid);
                        }
                    }
                    match error.error_len() {
                        Some(_) => {
                            self.invalidated = true;
                            self.line_buf.clear();
                            return;
                        }
                        None => {
                            self.utf8_pending.extend_from_slice(&cursor[valid_len..]);
                            return;
                        }
                    }
                }
            }
        }
    }

    fn feed_str(&mut self, text: &str) {
        if self.invalidated || text.is_empty() {
            return;
        }
        let bytes = text.as_bytes();
        let mut pos = 0usize;
        if self.pending_cr {
            self.pending_cr = false;
            if bytes[0] == b'\n' {
                pos = 1;
            }
        }
        while pos < bytes.len() {
            match memchr::memchr2(b'\n', b'\r', &bytes[pos..]) {
                Some(rel) => {
                    let idx = pos + rel;
                    let seg = &text[pos..idx];
                    if self.line_buf.len().saturating_add(seg.len())
                        > crate::stream::MAX_SSE_EVENT_BYTES
                    {
                        self.invalidated = true;
                        self.line_buf.clear();
                        return;
                    }
                    if self.line_buf.is_empty() {
                        self.inner.observe(seg);
                    } else {
                        self.line_buf.push_str(seg);
                        self.inner.observe(self.line_buf.as_str());
                        self.line_buf.clear();
                    }
                    if bytes[idx] == b'\r' {
                        if idx + 1 < bytes.len() {
                            if bytes[idx + 1] == b'\n' {
                                pos = idx + 2;
                            } else {
                                pos = idx + 1;
                            }
                        } else {
                            self.pending_cr = true;
                            pos = idx + 1;
                        }
                    } else {
                        pos = idx + 1;
                    }
                }
                None => {
                    let rem = &text[pos..];
                    if self.line_buf.len().saturating_add(rem.len())
                        > crate::stream::MAX_SSE_EVENT_BYTES
                    {
                        self.invalidated = true;
                        self.line_buf.clear();
                        return;
                    }
                    self.line_buf.push_str(rem);
                    break;
                }
            }
        }
    }

    fn finish(mut self, terminal_reason: &str) -> Option<Value> {
        if self.invalidated || !self.utf8_pending.is_empty() {
            return None;
        }
        if !self.line_buf.is_empty() {
            self.inner.observe(self.line_buf.as_str());
            self.line_buf.clear();
        }
        self.inner.finish(terminal_reason)
    }
}

/// Incrementally read a streaming HTTP body, feeding arrived bytes directly into
/// the P4 [`StreamParser`] and emitting `StreamItem` deltas before upstream EOF.
///
/// HTTP 200 streaming responses do NOT buffer raw SSE bytes; verified billing
/// usage and `response_id` are captured incrementally during the single pass.
/// Non-200 error responses retain at most [`MAX_ERROR_BODY_BYTES`] bytes for
/// classification and stop reading immediately once the cap is reached.
pub fn stream_decode(
    request: &PreparedRequest,
    mut stream: StreamingHttpBody,
    trace_id: &str,
    on_item: &mut dyn FnMut(StreamItem),
    cancel: &CancelToken,
) -> ProviderReport {
    let status = stream.status;
    let mut buf = [0u8; 4096];

    if status != 200 {
        let mut body = Vec::new();
        loop {
            if cancel.is_cancelled() {
                return ProviderReport {
                    outcome: ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    },
                    parsed: None,
                    response: TransportResponse {
                        status: Some(status),
                        body,
                        failure: Some(TransportFailure::Cancelled),
                    },
                    stream_evidence: None,
                };
            }
            let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
            if remaining == 0 {
                break;
            }
            let max_read = buf.len().min(remaining);
            match stream.reader.read(&mut buf[..max_read]) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&buf[..n.min(max_read)]),
                Err(err) => {
                    if cancel.is_cancelled() {
                        return ProviderReport {
                            outcome: ProviderOutcome::Cancelled {
                                partial_text: String::new(),
                            },
                            parsed: None,
                            response: TransportResponse {
                                status: Some(status),
                                body,
                                failure: Some(TransportFailure::Cancelled),
                            },
                            stream_evidence: None,
                        };
                    }
                    let detail = err.to_string();
                    return ProviderReport {
                        outcome: ProviderOutcome::Dropped {
                            partial_text: String::new(),
                            detail: delivery_unknown_outcome_detail(detail.clone()),
                        },
                        parsed: None,
                        response: TransportResponse {
                            status: Some(status),
                            body,
                            failure: Some(TransportFailure::DeliveryUnknown(detail)),
                        },
                        stream_evidence: None,
                    };
                }
            }
        }
        drop(stream);
        let detail = String::from_utf8_lossy(&body).into_owned();
        return ProviderReport {
            outcome: classify_http_error_outcome(status, detail),
            parsed: None,
            response: TransportResponse {
                status: Some(status),
                body,
                failure: None,
            },
            stream_evidence: None,
        };
    }

    let mut parser = StreamParser::new(
        request.protocol,
        &request.model,
        Some(request.max_tokens),
        trace_id,
    );
    let mut openai_billing =
        (request.protocol == Protocol::OpenAi).then(OpenAiBillingStreamObserver::default);
    let mut stream_done = false;
    let mut feed_error: Option<canonical::Error> = None;

    let mut pending_text = String::new();
    let mut pending_thinking = String::new();
    let mut text_rep_detector = StreamingSuffixRepetitionDetector::new();
    let mut thinking_rep_detector = StreamingSuffixRepetitionDetector::new();
    let mut repetition_abort: Option<(&'static str, SuffixRepetitionHit)> = None;
    let flush_pending = |pending_text: &mut String,
                         pending_thinking: &mut String,
                         on_item: &mut dyn FnMut(StreamItem),
                         cancel: &CancelToken| {
        if !pending_thinking.is_empty() {
            let chunk = std::mem::take(pending_thinking);
            if !cancel.is_cancelled() {
                on_item(StreamItem::Thinking(chunk));
            }
        }
        if !pending_text.is_empty() {
            let chunk = std::mem::take(pending_text);
            if !cancel.is_cancelled() {
                on_item(StreamItem::Text(chunk));
            }
        }
    };

    loop {
        if cancel.is_cancelled() {
            let partial_text = parser.partial_text().to_owned();
            let response_id = parser.response_id().map(str::to_owned);
            if let Some(usage) = parser.partial_usage() {
                on_item(StreamItem::Usage(usage));
            }
            return ProviderReport {
                outcome: ProviderOutcome::Cancelled { partial_text },
                parsed: None,
                response: TransportResponse {
                    status: Some(status),
                    body: Vec::new(),
                    failure: Some(TransportFailure::Cancelled),
                },
                stream_evidence: Some(StreamEvidence {
                    response_id,
                    verified_openai_usage: None,
                    verified_anthropic_billing: None,
                }),
            };
        }
        match stream.reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(observer) = openai_billing.as_mut() {
                    observer.feed_bytes(&buf[..n]);
                }
                if stream_done {
                    parser.feed_trailing(&buf[..n]);
                    continue;
                }
                let feed_outcome = parser.feed(&buf[..n], &mut |delta| {
                    if cancel.is_cancelled() || repetition_abort.is_some() {
                        return;
                    }
                    match delta {
                        IncrementalDelta::Text(text) => {
                            if text.is_empty() {
                                return;
                            }
                            if let Some(hit) = text_rep_detector.feed(text.as_bytes()) {
                                repetition_abort = Some(("text", hit));
                                return;
                            }
                            if !pending_thinking.is_empty() {
                                let chunk = std::mem::take(&mut pending_thinking);
                                on_item(StreamItem::Thinking(chunk));
                            }
                            pending_text.push_str(&text);
                        }
                        IncrementalDelta::Thinking(thinking) => {
                            if thinking.is_empty() {
                                return;
                            }
                            if let Some(hit) = thinking_rep_detector.feed(thinking.as_bytes()) {
                                repetition_abort = Some(("thinking", hit));
                                return;
                            }
                            if !pending_text.is_empty() {
                                let chunk = std::mem::take(&mut pending_text);
                                on_item(StreamItem::Text(chunk));
                            }
                            pending_thinking.push_str(&thinking);
                        }
                        other => {
                            if matches!(other, IncrementalDelta::ToolCall { .. }) {
                                text_rep_detector.reset();
                                thinking_rep_detector.reset();
                            }
                            flush_pending(
                                &mut pending_text,
                                &mut pending_thinking,
                                on_item,
                                cancel,
                            );
                            dispatch_delta(other, &request.claude_tool_name_map, on_item, cancel);
                        }
                    }
                });
                if let Some((channel, hit)) = repetition_abort.take() {
                    let partial_text = parser.partial_text().to_owned();
                    let response_id = parser.response_id().map(str::to_owned);
                    if let Some(usage) = parser.partial_usage() {
                        on_item(StreamItem::Usage(usage));
                    }
                    drop(stream);
                    let detail = format!(
                        "{DEGENERATE_REPETITION_PREFIX}: channel={channel} period_bytes={} repetitions={} span_bytes={}",
                        hit.period_bytes, hit.repetitions, hit.span_bytes
                    );
                    return ProviderReport {
                        outcome: ProviderOutcome::Dropped {
                            partial_text,
                            detail: detail.clone(),
                        },
                        parsed: None,
                        response: TransportResponse {
                            status: Some(status),
                            body: Vec::new(),
                            failure: Some(TransportFailure::DeliveryUnknown(detail)),
                        },
                        stream_evidence: Some(StreamEvidence {
                            response_id,
                            verified_openai_usage: None,
                            verified_anthropic_billing: None,
                        }),
                    };
                }
                flush_pending(&mut pending_text, &mut pending_thinking, on_item, cancel);
                match feed_outcome {
                    Ok(FeedResult::Continue) => {}
                    Ok(FeedResult::Done) => {
                        stream_done = true;
                    }
                    Ok(FeedResult::Raised(_)) => {
                        break;
                    }
                    Err(error) => {
                        feed_error = Some(error);
                        break;
                    }
                }
            }
            Err(err) => {
                let partial_text = parser.partial_text().to_owned();
                let response_id = parser.response_id().map(str::to_owned);
                if cancel.is_cancelled() {
                    if let Some(usage) = parser.partial_usage() {
                        on_item(StreamItem::Usage(usage));
                    }
                    return ProviderReport {
                        outcome: ProviderOutcome::Cancelled { partial_text },
                        parsed: None,
                        response: TransportResponse {
                            status: Some(status),
                            body: Vec::new(),
                            failure: Some(TransportFailure::Cancelled),
                        },
                        stream_evidence: Some(StreamEvidence {
                            response_id,
                            verified_openai_usage: None,
                            verified_anthropic_billing: None,
                        }),
                    };
                }
                let detail = err.to_string();
                return ProviderReport {
                    outcome: ProviderOutcome::Dropped {
                        partial_text,
                        detail: delivery_unknown_outcome_detail(detail.clone()),
                    },
                    parsed: None,
                    response: TransportResponse {
                        status: Some(status),
                        body: Vec::new(),
                        failure: Some(TransportFailure::DeliveryUnknown(detail)),
                    },
                    stream_evidence: Some(StreamEvidence {
                        response_id,
                        verified_openai_usage: None,
                        verified_anthropic_billing: None,
                    }),
                };
            }
        }
    }

    if let Some(error) = feed_error {
        let detail = error.to_string();
        let response_id = parser.response_id().map(str::to_owned);
        return ProviderReport {
            outcome: ProviderOutcome::Internal { detail },
            parsed: Some(Err(error)),
            response: TransportResponse {
                status: Some(status),
                body: Vec::new(),
                failure: None,
            },
            stream_evidence: Some(StreamEvidence {
                response_id,
                verified_openai_usage: None,
                verified_anthropic_billing: None,
            }),
        };
    }
    if cancel.is_cancelled() {
        let partial_text = parser.partial_text().to_owned();
        let response_id = parser.response_id().map(str::to_owned);
        if let Some(usage) = parser.partial_usage() {
            on_item(StreamItem::Usage(usage));
        }
        return ProviderReport {
            outcome: ProviderOutcome::Cancelled { partial_text },
            parsed: None,
            response: TransportResponse {
                status: Some(status),
                body: Vec::new(),
                failure: Some(TransportFailure::Cancelled),
            },
            stream_evidence: Some(StreamEvidence {
                response_id,
                verified_openai_usage: None,
                verified_anthropic_billing: None,
            }),
        };
    }

    let (parsed, meta) = match parser.finish_with_meta(&mut |delta| {
        dispatch_delta(delta, &request.claude_tool_name_map, on_item, cancel)
    }) {
        Ok((outcome, meta)) => (Ok(outcome), meta),
        Err(err) => (Err(err), stream::StreamFinishMeta::default()),
    };
    let (partial_text, finished_usage) = match &parsed {
        Ok(StreamOutcome::Finished(done)) => (
            done.message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            (!done.usage.is_empty()).then(|| Value::Object(done.usage.clone())),
        ),
        _ => (String::new(), None),
    };
    let outcome = if cancel.is_cancelled() {
        if let Some(usage) = finished_usage {
            on_item(StreamItem::Usage(usage));
        }
        ProviderOutcome::Cancelled { partial_text }
    } else {
        map_parsed_outcome(
            &parsed,
            partial_text,
            true,
            request.protocol,
            &request.claude_tool_name_map,
            request.responses_account_hint.as_deref(),
        )
    };
    let verified_openai_usage = match (&outcome, openai_billing) {
        (ProviderOutcome::Completed { finish_reason, .. }, Some(observer)) => {
            observer.finish(finish_reason)
        }
        _ => None,
    };
    ProviderReport {
        outcome,
        parsed: Some(parsed),
        response: TransportResponse {
            status: Some(status),
            body: Vec::new(),
            failure: None,
        },
        stream_evidence: Some(StreamEvidence {
            response_id: meta.response_id,
            verified_openai_usage,
            verified_anthropic_billing: meta.verified_anthropic_billing,
        }),
    }
}

/// True incremental streaming adapter implementing [`ProviderPort`].
/// Emits text and tool-call deltas to `on_item` as bytes arrive over the
/// transport, before upstream closes or pauses subsequent chunks.
pub struct StreamingWireProvider<'a, T> {
    /// The exact model admitted for this fixed route; no cross-provider fallback.
    pub model: &'a str,
    pub transport: T,
    pub options: RequestOptions<'a>,
    pub trace_id: String,
}

impl<T: StreamingTransportPort> StreamingWireProvider<'_, T> {
    pub fn exchange_streaming(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> canonical::Result<ProviderReport> {
        if request.model != self.model {
            return Err(canonical::Error::Unsupported(
                "fixed-route provider cannot dispatch another model".into(),
            ));
        }
        let prepared = prepare(request, &self.options)?;
        if cancel.is_cancelled() {
            return Ok(ProviderReport {
                outcome: ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                },
                parsed: None,
                response: TransportResponse {
                    status: None,
                    body: Vec::new(),
                    failure: Some(TransportFailure::Cancelled),
                },
                stream_evidence: None,
            });
        }
        match self
            .transport
            .open_stream(&prepared.sealed, &self.trace_id, cancel)
        {
            Ok(stream) => Ok(stream_decode(
                &prepared,
                stream,
                &self.trace_id,
                on_item,
                cancel,
            )),
            Err(failure) => {
                let outcome = match &failure {
                    TransportFailure::Cancelled => ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    },
                    TransportFailure::NotDelivered(detail) => ProviderOutcome::Dropped {
                        partial_text: String::new(),
                        detail: detail.clone(),
                    },
                    TransportFailure::DeliveryUnknown(detail) => ProviderOutcome::Dropped {
                        partial_text: String::new(),
                        detail: delivery_unknown_outcome_detail(detail.clone()),
                    },
                    TransportFailure::Internal(detail) => ProviderOutcome::Internal {
                        detail: detail.clone(),
                    },
                    TransportFailure::RouteUnavailable(reason) => {
                        ProviderOutcome::RouteUnavailable {
                            reason: reason.clone(),
                        }
                    }
                };
                Ok(ProviderReport {
                    outcome,
                    parsed: None,
                    response: TransportResponse {
                        status: None,
                        body: Vec::new(),
                        failure: Some(failure),
                    },
                    stream_evidence: None,
                })
            }
        }
    }
}

impl<T: StreamingTransportPort> ProviderPort for StreamingWireProvider<'_, T> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        match self.exchange_streaming(request, on_item, cancel) {
            Ok(report) => report.outcome,
            Err(error) => ProviderOutcome::Internal {
                detail: error.to_string(),
            },
        }
    }
}

impl<T: StreamingTransportPort + ?Sized> StreamingTransportPort for Arc<T> {
    fn allows_response_retry(&self) -> bool {
        (**self).allows_response_retry()
    }

    fn heal_geo_blocked(&self, url: &str) -> bool {
        (**self).heal_geo_blocked(url)
    }

    fn open_stream(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        (**self).open_stream(request, trace_id, cancel)
    }
}

// ── Bounded transient HTTP 429/5xx retry & multi-endpoint failover ──────────

/// HTTP status codes considered transiently retryable when ZERO output has been
/// emitted to the caller (`408`, `429`, `500`, `502`, `503`, `504`, `529`).
pub fn is_transient_http_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

/// Bounded retry and exponential backoff budget for transient upstream errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryBackoffConfig {
    /// Additional retry passes after the initial attempt across ranked endpoints.
    pub max_retries_per_endpoint: u32,
    /// Hard ceiling across all endpoints and retries for a single provider request.
    pub max_total_attempts: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for RetryBackoffConfig {
    fn default() -> Self {
        Self {
            max_retries_per_endpoint: 2,
            max_total_attempts: 6,
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(8),
        }
    }
}

impl RetryBackoffConfig {
    pub fn backoff_for_retry(&self, retry_index: u32, retry_after_secs: Option<u64>) -> Duration {
        let shift = retry_index.min(16);
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        let exp = self
            .initial_backoff
            .saturating_mul(factor)
            .min(self.max_backoff);
        match retry_after_secs {
            Some(secs) => exp.max(Duration::from_secs(secs)).min(self.max_backoff),
            None => exp,
        }
    }
}

/// One resolved, authorized upstream provider endpoint for a logical model.
#[derive(Clone)]
pub struct WireEndpointTarget {
    pub wire_model_id: String,
    pub base_url: String,
    pub api_key: String,
    pub protocol: Protocol,
    pub extra_headers: Vec<(String, String)>,
    pub inference_profile: Option<Value>,
    pub max_tokens: u64,
    pub provider_id: String,
    pub credential_id: String,
    pub key_tail: String,
    /// Canonical subscription pool identifier (`"codex"`, `"claude"`, `"kimi"`, `"gemini"`,
    /// `"opencode_go"`, etc.) when billed against a subscription instead of pay-per-token API.
    pub subscription_provider: String,
    /// Stable linked subscription/OAuth account identifier (isolated in circuit/quota pool).
    pub account_id: String,
    /// Safe human-readable account label/alias (never tokens/secrets).
    pub account_label: String,
    /// Present for OAuth routes so HTTP 401 triggers singleflight forced refresh + 1x retry.
    pub oauth_context: Option<OAuthRouteContext>,
}

impl Default for WireEndpointTarget {
    fn default() -> Self {
        Self {
            wire_model_id: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            protocol: Protocol::OpenAi,
            extra_headers: Vec::new(),
            inference_profile: None,
            max_tokens: 4096,
            provider_id: String::new(),
            credential_id: String::new(),
            key_tail: String::new(),
            subscription_provider: String::new(),
            account_id: String::new(),
            account_label: String::new(),
            oauth_context: None,
        }
    }
}

impl std::fmt::Debug for WireEndpointTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireEndpointTarget")
            .field("wire_model_id", &self.wire_model_id)
            .field("base_url", &self.base_url)
            .field("api_key", &"[redacted]")
            .field("protocol", &self.protocol)
            .field("max_tokens", &self.max_tokens)
            .field("provider_id", &self.provider_id)
            .field("credential_id", &self.credential_id)
            .field("key_tail", &self.key_tail)
            .field("subscription_provider", &self.subscription_provider)
            .field("account_id", &self.account_id)
            .finish()
    }
}

fn safe_key_tail(raw_key: &str, oauth_bearer: bool) -> String {
    if oauth_bearer {
        return String::new();
    }
    let trimmed = raw_key.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() < 8 {
        return String::new();
    }
    chars[chars.len() - 4..].iter().collect()
}

impl WireEndpointTarget {
    /// Convert a storage-resolved route into a wire endpoint target, preserving
    /// vendor defaults, OAuth bearer authentication, and keyless local-serve semantics.
    pub fn from_resolved(resolved: ResolvedProviderRoute, default_max_tokens: u64) -> Self {
        let mut extra_headers = resolved.extra_headers;
        for &(name, value) in resolved.vendor.default_headers() {
            if !extra_headers
                .iter()
                .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
            {
                extra_headers.push((name.to_owned(), value.to_owned()));
            }
        }
        let key_tail = safe_key_tail(&resolved.api_key, resolved.oauth_bearer);
        let api_key = if resolved.oauth_bearer {
            // Send OAuth token strictly as `Authorization: Bearer <token>` and
            // omit API-key-only headers (`x-api-key`, `x-goog-api-key`).
            let bearer = format!("Bearer {}", resolved.api_key);
            if let Some(slot) = extra_headers
                .iter_mut()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            {
                slot.1 = bearer;
            } else {
                extra_headers.push(("Authorization".to_owned(), bearer));
            }
            String::new()
        } else {
            resolved.api_key
        };
        Self {
            wire_model_id: resolved.wire_model_id,
            base_url: resolved.base_url,
            api_key,
            protocol: resolved.dialect.to_protocol(),
            extra_headers,
            inference_profile: resolved.inference_profile,
            max_tokens: resolved.max_output_tokens.unwrap_or(default_max_tokens),
            provider_id: resolved.provider_id,
            credential_id: resolved.credential_id,
            key_tail,
            subscription_provider: resolved.subscription_provider,
            account_id: resolved.account_id,
            account_label: resolved.account_label,
            oauth_context: resolved.oauth_context,
        }
    }

    /// Account-isolated endpoint identity so a 429/401 on Account A never poisons Account B.
    pub fn endpoint_key(&self) -> String {
        let base = format!(
            "{}|{}|{}",
            self.protocol.name(),
            self.base_url.trim_end_matches('/'),
            self.wire_model_id
        );
        if self.credential_id.is_empty() && self.account_id.is_empty() {
            base
        } else {
            format!("{base}|{}|{}", self.credential_id, self.account_id)
        }
    }

    /// Credential/account-scoped circuit key shared across every model served by
    /// the same upstream credential/account (e.g. a Bailian Token Plan key whose
    /// monthly quota applies across all models on that credential). Matches
    /// `tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id`.
    pub fn credential_scope_key(&self) -> String {
        if self.credential_id.is_empty() && self.account_id.is_empty() {
            String::new()
        } else {
            tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id(
                &self.provider_id,
                &self.credential_id,
                &self.account_id,
            )
        }
    }

    /// Build the canonical [`tofu_model_routing::resilience::RouteIdentity`]
    /// for blast-radius failure classification and [`SupplyHealthAuthority`] evaluation.
    pub fn to_route_identity(
        &self,
        logical_model_id: &str,
        routing_revision: u64,
    ) -> tofu_model_routing::resilience::RouteIdentity {
        let model = if logical_model_id.trim().is_empty() {
            self.wire_model_id.clone()
        } else {
            logical_model_id.trim().to_owned()
        };
        tofu_model_routing::resilience::RouteIdentity {
            provider_id: self.provider_id.clone(),
            connection_id: self.base_url.trim_end_matches('/').to_owned(),
            deployment_id: self.endpoint_key(),
            credential_id: self.credential_id.clone(),
            account_id: self.account_id.clone(),
            logical_model_id: model,
            wire_model_id: self.wire_model_id.clone(),
            routing_revision,
            external_runtime: None,
            is_codex_chatgpt_account: self.is_codex_endpoint(),
        }
    }

    fn is_codex_endpoint(&self) -> bool {
        self.base_url
            .to_ascii_lowercase()
            .contains("chatgpt.com/backend-api/codex")
            || self.provider_id.eq_ignore_ascii_case("oauth_codex")
            || self.subscription_provider.eq_ignore_ascii_case("codex")
    }

    fn is_claude_oauth_endpoint(&self) -> bool {
        self.protocol == Protocol::Anthropic
            && (self.provider_id.eq_ignore_ascii_case("oauth_claude")
                || self.subscription_provider.eq_ignore_ascii_case("claude")
                || self
                    .extra_headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("x-claude-code-session-id")))
    }

    fn responses_account_hint(&self) -> Option<String> {
        if self.protocol != Protocol::Responses {
            return None;
        }
        let scope = if !self.account_id.trim().is_empty() {
            self.account_id.trim()
        } else if !self.credential_id.trim().is_empty() {
            self.credential_id.trim()
        } else {
            return Some("responses".to_owned());
        };
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(scope.as_bytes()));
        Some(format!("responses:{}", &digest[..16]))
    }

    fn bearer_token(&self) -> String {
        self.extra_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .and_then(|(_, v)| {
                v.strip_prefix("Bearer ")
                    .or_else(|| v.strip_prefix("bearer "))
                    .map(str::trim)
            })
            .unwrap_or("")
            .to_owned()
    }

    fn with_refreshed_oauth_token(&self, token: &super::oauth::OAuthTokenRecord) -> Self {
        let mut next = self.clone();
        let identity = token.model_headers();
        next.extra_headers.retain(|(name, _)| {
            !name.eq_ignore_ascii_case("authorization")
                && !identity
                    .iter()
                    .any(|(field, _)| name.eq_ignore_ascii_case(field))
        });
        next.extra_headers.push((
            "Authorization".to_owned(),
            format!("Bearer {}", token.access_token),
        ));
        next.extra_headers.extend(identity);
        next
    }
}

/// Circuit breaker state for one upstream provider endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug, Clone)]
struct EndpointCircuit {
    consecutive_failures: u32,
    opened_at_ms: Option<u64>,
    last_failure_ms: u64,
    /// Exact protocol rate-limit/quota reset timestamp (unix ms) returned by upstream
    /// (`Retry-After`, `x-codex-*-reset-*`, `anthropic-ratelimit-*`, 429 `resets_at`,
    /// or body reset prose like `"12-24 16:00:00 UTC"`).
    /// Never populated from client-invented magic constants (AGENTS.md Principle 5).
    exact_reset_until_ms: Option<u64>,
    /// True when upstream explicitly declared quota exhaustion (`402` or
    /// `insufficient_quota`); such circuits are never probed before their reset.
    quota_exhausted: bool,
    /// Bounded upstream failure detail recorded when quota exhausted.
    exhausted_detail: Option<String>,
    /// Latest observed upstream quota snapshot for this endpoint/account.
    quota: Option<UpstreamQuotaSnapshot>,
}

/// Callback invoked whenever a credential/endpoint trips due to upstream quota
/// exhaustion, receiving `(owner_user_id, target, reset_until_ms, detail)` so
/// the host can persist exact `cooled_until_ms` into the owner's durable
/// `SupplyHealthLedger`.
pub type QuotaExhaustedObserver = Arc<dyn Fn(u64, &WireEndpointTarget, u64, &str) + Send + Sync>;

/// Host observer invoked when a previously quota-exhausted target recovers via
/// a real upstream HTTP 200 so durable `SupplyHealthLedger` clears in lockstep.
pub type SupplyRecoveryObserver = Arc<dyn Fn(u64, &WireEndpointTarget) + Send + Sync>;

/// Thread-safe per-endpoint circuit breaker, exact-reset quota pool, and per-lineage
/// sticky affinity coordinator shared across Turns in `tofu-engine serve`.
///
/// Design invariants:
/// - Opens an endpoint after `failure_threshold` consecutive transient 5xx/dropped
///   failures, OR immediately (across both endpoint and credential/account scope)
///   until the upstream's **exact protocol reset timestamp** when a 429/402/403
///   quota exhaustion or 100%-exhausted quota header reports a reset time (zero
///   magic cooldown constants, AGENTS.md Principle 5).
/// - Keeps each conversation (`lineage`) sticky to its healthy account to maximize
///   upstream KV Prompt Cache hit rate, failing over in 0 ms to the next healthy
///   account when the sticky account cools down or returns 429/401/402.
/// - Tracks the latest `x-codex-turn-state` per `(lineage, endpoint_key)`.
pub struct ProviderCircuitBreaker {
    failure_threshold: u32,
    cooldown_ms: u64,
    endpoints: Mutex<HashMap<(u64, String), EndpointCircuit>>,
    lineage_affinity: Mutex<HashMap<String, String>>,
    codex_turn_states: Mutex<HashMap<(String, String), String>>,
    clock_ms: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    quota_observer: Mutex<Option<QuotaExhaustedObserver>>,
    recovery_observer: Mutex<Option<SupplyRecoveryObserver>>,
    authority: Arc<tofu_model_routing::resilience::SupplyHealthAuthority>,
}

impl ProviderCircuitBreaker {
    pub fn new(failure_threshold: u32, cooldown: Duration) -> Arc<Self> {
        Arc::new(Self {
            failure_threshold: failure_threshold.max(1),
            cooldown_ms: cooldown.as_millis() as u64,
            endpoints: Mutex::new(HashMap::new()),
            lineage_affinity: Mutex::new(HashMap::new()),
            codex_turn_states: Mutex::new(HashMap::new()),
            clock_ms: None,
            quota_observer: Mutex::new(None),
            recovery_observer: Mutex::new(None),
            authority: Arc::new(tofu_model_routing::resilience::SupplyHealthAuthority::new()),
        })
    }

    pub fn with_clock(
        failure_threshold: u32,
        cooldown: Duration,
        clock_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Arc<Self> {
        let authority = Arc::new(
            tofu_model_routing::resilience::SupplyHealthAuthority::with_clock(Arc::clone(
                &clock_ms,
            )),
        );
        Arc::new(Self {
            failure_threshold: failure_threshold.max(1),
            cooldown_ms: cooldown.as_millis() as u64,
            endpoints: Mutex::new(HashMap::new()),
            lineage_affinity: Mutex::new(HashMap::new()),
            codex_turn_states: Mutex::new(HashMap::new()),
            clock_ms: Some(clock_ms),
            quota_observer: Mutex::new(None),
            recovery_observer: Mutex::new(None),
            authority,
        })
    }

    /// Underlying unified [`tofu_model_routing::resilience::SupplyHealthAuthority`]
    /// shared across native HTTP, External CLI, Swarm, Compaction, and control RPCs.
    pub fn authority(&self) -> Arc<tofu_model_routing::resilience::SupplyHealthAuthority> {
        Arc::clone(&self.authority)
    }

    /// Ingest a cross-process or operator [`SupplyObservation`] into both the
    /// unified [`SupplyHealthAuthority`] and this breaker's legacy endpoint map
    /// so UI resets, routing revision changes, and live OAuth plan quotas take
    /// effect immediately with zero split-brain.
    pub fn ingest_observation(
        &self,
        tenant_id: &str,
        owner_user_id: u64,
        obs: tofu_model_routing::resilience::SupplyObservation,
    ) -> usize {
        use tofu_model_routing::resilience::SupplyObservation;
        match &obs {
            SupplyObservation::OperatorReset {
                scope,
                legacy_supply_id,
                ..
            } => {
                let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(target_scope) = scope {
                    let canonical = target_scope.canonical_id();
                    let provider = target_scope.provider_id().to_owned();
                    map.retain(|(entry_owner, key), _| {
                        if *entry_owner != owner_user_id {
                            return true;
                        }
                        !(key == &canonical
                            || (!provider.is_empty()
                                && key.starts_with(&format!("cred:{provider}:"))))
                    });
                } else if let Some(legacy) = legacy_supply_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let provider_prefix = legacy
                        .strip_prefix("provider:")
                        .map(|p| format!("cred:{}:", p.trim()));
                    map.retain(|(entry_owner, key), _| {
                        if *entry_owner != owner_user_id {
                            return true;
                        }
                        if key == legacy {
                            return false;
                        }
                        if let Some(ref prefix) = provider_prefix {
                            if key.starts_with(prefix) {
                                return false;
                            }
                        }
                        true
                    });
                } else {
                    map.retain(|(entry_owner, _), _| *entry_owner != owner_user_id);
                }
            }
            SupplyObservation::OAuthPlanQuota {
                provider_id,
                credential_id,
                account_id,
                used_percent,
                resets_at_ms,
                has_credits_override,
                detail,
                observed_at_ms,
            } => {
                let cred_key =
                    tofu_resource_fabric::supply::SupplyHealthLedger::credential_supply_id(
                        provider_id,
                        credential_id,
                        account_id,
                    );
                if !has_credits_override && *used_percent >= 100.0 {
                    if let Some(reset_ms) = resets_at_ms.filter(|&ms| ms > *observed_at_ms) {
                        self.hydrate_quota_exhausted_for_owner(
                            owner_user_id,
                            &cred_key,
                            reset_ms,
                            detail.as_deref().unwrap_or("OAuth plan quota exhausted"),
                        );
                    }
                } else {
                    let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
                    map.remove(&(owner_user_id, cred_key));
                }
            }
            _ => {}
        }
        self.authority
            .ingest_observation(tenant_id, owner_user_id, obs)
    }

    /// Attach or replace a host observer notified when any target hits upstream
    /// quota exhaustion (used to persist into owner-scoped `SupplyHealthLedger`).
    pub fn set_quota_observer(&self, observer: Option<QuotaExhaustedObserver>) {
        *self
            .quota_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = observer;
    }

    /// Attach or replace a host observer notified when a previously exhausted
    /// target succeeds with HTTP 200 (used to clear stale durable
    /// `SupplyHealthLedger` rows in lockstep with in-memory recovery).
    pub fn set_recovery_observer(&self, observer: Option<SupplyRecoveryObserver>) {
        *self
            .recovery_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = observer;
    }

    pub fn now_ms(&self) -> u64 {
        match &self.clock_ms {
            Some(f) => f(),
            None => current_unix_ms(),
        }
    }

    /// Legacy unattributed delegate (`owner_user_id = 0`).
    /// Prefer [`Self::state_for_owner`] so distinct owners stay isolated.
    pub fn state(&self, endpoint_key: &str) -> CircuitState {
        self.state_for_owner(0, endpoint_key)
    }

    pub fn state_for_owner(&self, owner_user_id: u64, endpoint_key: &str) -> CircuitState {
        let now = self.now_ms();
        let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get(&(owner_user_id, endpoint_key.to_owned())) else {
            return CircuitState::Closed;
        };
        if let Some(reset_until) = entry.exact_reset_until_ms {
            return if now < reset_until {
                CircuitState::Open
            } else {
                CircuitState::HalfOpen
            };
        }
        let Some(opened_at) = entry.opened_at_ms else {
            return CircuitState::Closed;
        };
        if now.saturating_sub(opened_at) >= self.cooldown_ms {
            CircuitState::HalfOpen
        } else {
            CircuitState::Open
        }
    }

    /// Combined circuit state for one target checking both its model-endpoint key
    /// and its shared credential/account scope key (legacy unattributed delegate,
    /// `owner_user_id = 0`).
    pub fn state_for_target(&self, target: &WireEndpointTarget) -> CircuitState {
        self.state_for_target_for_owner(0, target)
    }

    /// Combined circuit state for one owner's target checking both its
    /// model-endpoint key and its shared credential/account scope key.
    pub fn state_for_target_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
    ) -> CircuitState {
        let ep_state = self.state_for_owner(owner_user_id, &target.endpoint_key());
        if ep_state == CircuitState::Open {
            return CircuitState::Open;
        }
        let cred_key = target.credential_scope_key();
        if !cred_key.is_empty() {
            let cred_state = self.state_for_owner(owner_user_id, &cred_key);
            if cred_state == CircuitState::Open {
                return CircuitState::Open;
            }
            if ep_state == CircuitState::HalfOpen || cred_state == CircuitState::HalfOpen {
                return CircuitState::HalfOpen;
            }
        }
        let route = target.to_route_identity("", 0);
        match self
            .authority
            .evaluate_route("", owner_user_id, &route, 0, self.now_ms())
        {
            tofu_model_routing::resilience::RouteAvailability::Unavailable { .. } => {
                CircuitState::Open
            }
            tofu_model_routing::resilience::RouteAvailability::HalfOpenReady { .. } => {
                CircuitState::HalfOpen
            }
            tofu_model_routing::resilience::RouteAvailability::Healthy => ep_state,
        }
    }

    /// Returns `true` when at least one target in `targets` is currently
    /// `Closed` or `HalfOpen` (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn has_available_target(&self, targets: &[WireEndpointTarget]) -> bool {
        self.has_available_target_for_owner(0, targets)
    }

    /// Returns `true` when at least one target in `targets` is currently
    /// `Closed` or `HalfOpen` (not cooling down) for `owner_user_id`.
    pub fn has_available_target_for_owner(
        &self,
        owner_user_id: u64,
        targets: &[WireEndpointTarget],
    ) -> bool {
        targets
            .iter()
            .any(|t| self.state_for_target_for_owner(owner_user_id, t) != CircuitState::Open)
    }

    /// If `target` (or its shared credential/account scope) is currently `Open`,
    /// returns `(reset_until_ms, is_exact_upstream_reset, is_quota_exhausted, detail)`
    /// (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn target_open_until(
        &self,
        target: &WireEndpointTarget,
    ) -> Option<(u64, bool, bool, Option<String>)> {
        self.target_open_until_for_owner(0, target)
    }

    /// If `target` (or its shared credential/account scope) is currently `Open`
    /// for `owner_user_id`, returns
    /// `(reset_until_ms, is_exact_upstream_reset, is_quota_exhausted, detail)`.
    pub fn target_open_until_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
    ) -> Option<(u64, bool, bool, Option<String>)> {
        let now = self.now_ms();
        let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let mut best: Option<(u64, bool, bool, Option<String>)> = None;
        let cred_key = target.credential_scope_key();
        for key in [target.endpoint_key(), cred_key] {
            if key.is_empty() {
                continue;
            }
            let Some(entry) = map.get(&(owner_user_id, key)) else {
                continue;
            };
            let candidate = if let Some(reset) = entry.exact_reset_until_ms.filter(|&ms| ms > now) {
                Some((
                    reset,
                    true,
                    entry.quota_exhausted,
                    entry.exhausted_detail.clone(),
                ))
            } else if let Some(opened_at) = entry.opened_at_ms {
                let until = opened_at.saturating_add(self.cooldown_ms);
                (until > now).then(|| {
                    (
                        until,
                        false,
                        entry.quota_exhausted,
                        entry.exhausted_detail.clone(),
                    )
                })
            } else {
                None
            };
            if let Some(cand) = candidate {
                if best.as_ref().is_none_or(|prev| cand.0 > prev.0) {
                    best = Some(cand);
                }
            }
        }
        best
    }

    /// Return all currently active credential/account-scoped (`cred:...`)
    /// `Open` entries as `(supply_id, reset_until_ms, is_quota_exhausted, detail)`
    /// (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn active_credential_cooldowns(&self) -> Vec<(String, u64, bool, String)> {
        self.active_credential_cooldowns_for_owner(0)
    }

    /// Return all currently active credential/account-scoped (`cred:...`)
    /// `Open` entries for `owner_user_id` as
    /// `(supply_id, reset_until_ms, is_quota_exhausted, detail)`.
    pub fn active_credential_cooldowns_for_owner(
        &self,
        owner_user_id: u64,
    ) -> Vec<(String, u64, bool, String)> {
        let now = self.now_ms();
        let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for ((entry_owner, key), entry) in map.iter() {
            if *entry_owner != owner_user_id || !key.starts_with("cred:") {
                continue;
            }
            let until = if let Some(reset) = entry.exact_reset_until_ms.filter(|&ms| ms > now) {
                Some(reset)
            } else {
                entry
                    .opened_at_ms
                    .map(|opened| opened.saturating_add(self.cooldown_ms))
                    .filter(|&ms| ms > now)
            };
            if let Some(reset_ms) = until {
                out.push((
                    key.clone(),
                    reset_ms,
                    entry.quota_exhausted,
                    entry.exhausted_detail.clone().unwrap_or_default(),
                ));
            }
        }
        out
    }

    /// If the target (or its credential/account scope) is currently open due to
    /// exact-reset quota exhaustion, returns `(reset_until_ms, detail)`
    /// (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn target_quota_exhausted_until(
        &self,
        target: &WireEndpointTarget,
    ) -> Option<(u64, Option<String>)> {
        self.target_quota_exhausted_until_for_owner(0, target)
    }

    /// If the target (or its credential/account scope) is currently open for
    /// `owner_user_id` due to exact-reset quota exhaustion, returns
    /// `(reset_until_ms, detail)`.
    pub fn target_quota_exhausted_until_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
    ) -> Option<(u64, Option<String>)> {
        let now = self.now_ms();
        let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let mut best: Option<(u64, Option<String>)> = None;
        let cred_key = target.credential_scope_key();
        for key in [target.endpoint_key(), cred_key] {
            if key.is_empty() {
                continue;
            }
            if let Some(entry) = map.get(&(owner_user_id, key)) {
                if let Some(reset) = entry.exact_reset_until_ms.filter(|&ms| ms > now) {
                    if entry.quota_exhausted && best.as_ref().is_none_or(|(prev, _)| reset > *prev)
                    {
                        best = Some((reset, entry.exhausted_detail.clone()));
                    }
                }
            }
        }
        best
    }

    /// Hydrate an active exact-reset quota exhaustion from durable storage
    /// (`SupplyHealthLedger`) so process restarts preserve multi-day resets
    /// (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn hydrate_quota_exhausted(
        &self,
        credential_scope_key: &str,
        reset_until_ms: u64,
        detail: &str,
    ) {
        self.hydrate_quota_exhausted_for_owner(0, credential_scope_key, reset_until_ms, detail);
    }

    /// Hydrate an active exact-reset quota exhaustion for `owner_user_id` from
    /// durable storage (`SupplyHealthLedger`) so restarts preserve multi-day resets.
    pub fn hydrate_quota_exhausted_for_owner(
        &self,
        owner_user_id: u64,
        credential_scope_key: &str,
        reset_until_ms: u64,
        detail: &str,
    ) {
        let now = self.now_ms();
        if credential_scope_key.is_empty()
            || reset_until_ms <= now
            || tofu_model_routing::health::is_misclassified_transient_rate_limit_detail(detail)
        {
            return;
        }
        let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .entry((owner_user_id, credential_scope_key.to_owned()))
            .or_insert(EndpointCircuit {
                consecutive_failures: 1,
                opened_at_ms: Some(now),
                last_failure_ms: now,
                exact_reset_until_ms: Some(reset_until_ms),
                quota_exhausted: true,
                exhausted_detail: None,
                quota: None,
            });
        entry.quota_exhausted = true;
        entry.exact_reset_until_ms = Some(
            entry
                .exact_reset_until_ms
                .map_or(reset_until_ms, |prev| prev.max(reset_until_ms)),
        );
        if !detail.is_empty() {
            let normalized =
                unwrap_provider_error_message(detail).unwrap_or_else(|| detail.trim().to_owned());
            entry.exhausted_detail = Some(normalized.chars().take(400).collect());
        }
        drop(map);
        if let Some(scope) =
            tofu_model_routing::resilience::authority::parse_legacy_supply_id(credential_scope_key)
        {
            self.authority.ingest_observation(
                "",
                owner_user_id,
                tofu_model_routing::resilience::SupplyObservation::Failure {
                    scope,
                    class: tofu_model_routing::resilience::FailureClass::QuotaExhausted,
                    horizon: tofu_model_routing::resilience::OutageHorizon::KnownResetAt {
                        reset_at_ms: reset_until_ms,
                        is_quota_window: true,
                    },
                    source: tofu_model_routing::resilience::ObservationSource::LiveHttp,
                    upstream_code: Some("insufficient_quota".to_owned()),
                    detail: (!detail.is_empty()).then(|| detail.to_owned()),
                    persist_durable: true,
                    observed_at_ms: now,
                },
            );
        }
    }

    /// Record upstream quota exhaustion (`402` or `429/403 insufficient_quota`) on
    /// BOTH the endpoint key and the shared credential/account scope key until
    /// the exact upstream reset timestamp (falling back to UTC midnight only
    /// when upstream omits a reset time). Notifies any attached durable observer.
    pub fn record_quota_exhausted(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
        exact_reset_at_ms: Option<u64>,
        detail: &str,
        quota: Option<UpstreamQuotaSnapshot>,
    ) -> u64 {
        let now = self.now_ms();
        let reset_until = exact_reset_at_ms
            .filter(|&ms| ms > now)
            .unwrap_or_else(|| next_utc_midnight_ms(now));
        let normalized_detail =
            unwrap_provider_error_message(detail).unwrap_or_else(|| detail.trim().to_owned());
        let bounded_detail: String = normalized_detail.chars().take(400).collect();
        let ep_key = target.endpoint_key();
        let cred_key = target.credential_scope_key();
        {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            for key in [ep_key, cred_key] {
                if key.is_empty() {
                    continue;
                }
                let entry = map.entry((owner_user_id, key)).or_insert(EndpointCircuit {
                    consecutive_failures: 0,
                    opened_at_ms: Some(now),
                    last_failure_ms: now,
                    exact_reset_until_ms: None,
                    quota_exhausted: true,
                    exhausted_detail: None,
                    quota: None,
                });
                entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                entry.opened_at_ms = Some(now);
                entry.last_failure_ms = now;
                entry.quota_exhausted = true;
                entry.exact_reset_until_ms = Some(
                    entry
                        .exact_reset_until_ms
                        .map_or(reset_until, |prev| prev.max(reset_until)),
                );
                if !bounded_detail.is_empty() {
                    entry.exhausted_detail = Some(bounded_detail.clone());
                }
                if quota.is_some() {
                    entry.quota = quota.clone();
                }
            }
        }
        let observer = self
            .quota_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let route = target.to_route_identity("", 0);
        let auth_scope = if route.has_credential_identity() {
            route.credential_scope()
        } else {
            route.deployment_scope()
        };
        let verdict = tofu_model_routing::resilience::FailureVerdict {
            class: tofu_model_routing::resilience::FailureClass::QuotaExhausted,
            scope: auth_scope,
            horizon: tofu_model_routing::resilience::OutageHorizon::KnownResetAt {
                reset_at_ms: reset_until,
                is_quota_window: true,
            },
            persist_durable: true,
            upstream_code: Some("insufficient_quota".to_owned()),
            reset_at_ms: Some(reset_until),
            quota_snapshot: quota,
            detail: bounded_detail.clone(),
        };
        self.authority.record_verdict(
            "",
            owner_user_id,
            &verdict,
            tofu_model_routing::resilience::ObservationSource::LiveHttp,
            now,
        );
        if let Some(obs) = observer {
            obs(owner_user_id, target, reset_until, &bounded_detail);
        }
        reset_until
    }

    /// Legacy unattributed delegate (`owner_user_id = 0`).
    pub fn record_success(&self, endpoint_key: &str) {
        self.record_success_for_owner(0, endpoint_key);
    }

    pub fn record_success_for_owner(&self, owner_user_id: u64, endpoint_key: &str) {
        let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&(owner_user_id, endpoint_key.to_owned()));
    }

    /// Legacy unattributed delegate (`owner_user_id = 0`).
    pub fn record_success_for_target(&self, target: &WireEndpointTarget) {
        self.record_success_for_target_for_owner(0, target);
    }

    pub fn record_success_for_target_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
    ) {
        let now = self.now_ms();
        let ep_key = target.endpoint_key();
        let cred_key = target.credential_scope_key();
        let route = target.to_route_identity("", 0);
        let was_exhausted = {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let ep_ex = map
                .remove(&(owner_user_id, ep_key.clone()))
                .is_some_and(|e| e.quota_exhausted);
            let cred_ex = !cred_key.is_empty()
                && map
                    .remove(&(owner_user_id, cred_key))
                    .is_some_and(|e| e.quota_exhausted);
            ep_ex || cred_ex
        } || matches!(
            self.authority
                .evaluate_route("", owner_user_id, &route, 0, now),
            tofu_model_routing::resilience::RouteAvailability::Unavailable {
                status: tofu_model_routing::resilience::ScopeHealthStatus::Exhausted,
                ..
            } | tofu_model_routing::resilience::RouteAvailability::HalfOpenReady { .. }
        );
        self.authority.record_route_success(
            "",
            owner_user_id,
            &route,
            &ep_key,
            "",
            "",
            false,
            &UpstreamResponseMeta::default(),
            now,
        );
        if was_exhausted {
            let observer = self
                .recovery_observer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(obs) = observer {
                obs(owner_user_id, target);
            }
        }
    }

    /// Record a completed HTTP 200 response for `target`, clearing both the
    /// endpoint/credential breaker entries AND [`SupplyHealthAuthority`] in
    /// lockstep, recording telemetry/sticky lineage affinity, and notifying
    /// `recovery_observer` when recovering from a previously exhausted state
    /// (unless response headers proactively declare a 100%-exhausted window).
    pub fn record_target_success_with_telemetry_for_owner(
        &self,
        owner_user_id: u64,
        target: &WireEndpointTarget,
        lineage: &str,
        lineage_model_key: &str,
        bind_sticky_affinity: bool,
        meta: &UpstreamResponseMeta,
    ) -> Option<Value> {
        let now = self.now_ms();
        let ep_key = target.endpoint_key();
        let cred_key = target.credential_scope_key();
        let route = target.to_route_identity("", 0);
        let proactive_exhausted = meta.quota.as_ref().is_some_and(|q| {
            !q.has_credits_override && q.exhausted_reset_at_ms.is_some_and(|ms| ms > now)
        });
        let was_exhausted = {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let ep_ex = map
                .get(&(owner_user_id, ep_key.clone()))
                .is_some_and(|e| e.quota_exhausted);
            let cred_ex = if !cred_key.is_empty() && !proactive_exhausted {
                map.remove(&(owner_user_id, cred_key.clone()))
                    .is_some_and(|e| e.quota_exhausted)
            } else {
                !cred_key.is_empty()
                    && map
                        .get(&(owner_user_id, cred_key.clone()))
                        .is_some_and(|e| e.quota_exhausted)
            };
            ep_ex || cred_ex
        } || matches!(
            self.authority
                .evaluate_route("", owner_user_id, &route, 0, now),
            tofu_model_routing::resilience::RouteAvailability::Unavailable {
                status: tofu_model_routing::resilience::ScopeHealthStatus::Exhausted,
                ..
            } | tofu_model_routing::resilience::RouteAvailability::HalfOpenReady { .. }
        );
        let projected_quota = self.record_success_with_telemetry_for_owner(
            owner_user_id,
            &ep_key,
            lineage,
            lineage_model_key,
            bind_sticky_affinity,
            meta,
        );
        self.authority.record_route_success(
            "",
            owner_user_id,
            &route,
            &ep_key,
            lineage,
            lineage_model_key,
            bind_sticky_affinity,
            meta,
            now,
        );
        if was_exhausted && !proactive_exhausted {
            let observer = self
                .recovery_observer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(obs) = observer {
                obs(owner_user_id, target);
            }
        }
        projected_quota
    }

    /// Record a successful response along with sticky lineage affinity (for
    /// multi-account subscription pools), latest `x-codex-turn-state`, and exact
    /// upstream quota telemetry (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn record_success_with_telemetry(
        &self,
        endpoint_key: &str,
        lineage: &str,
        lineage_model_key: &str,
        bind_sticky_affinity: bool,
        meta: &UpstreamResponseMeta,
    ) -> Option<Value> {
        self.record_success_with_telemetry_for_owner(
            0,
            endpoint_key,
            lineage,
            lineage_model_key,
            bind_sticky_affinity,
            meta,
        )
    }

    /// Record a successful response for `owner_user_id` along with sticky lineage
    /// affinity (for multi-account subscription pools), latest `x-codex-turn-state`,
    /// and exact upstream quota telemetry. Returns a formatted `_subscription_quota`
    /// JSON snapshot (including exact observed delta against this account's previous
    /// reading) when upstream reported quota windows.
    pub fn record_success_with_telemetry_for_owner(
        &self,
        owner_user_id: u64,
        endpoint_key: &str,
        lineage: &str,
        lineage_model_key: &str,
        bind_sticky_affinity: bool,
        meta: &UpstreamResponseMeta,
    ) -> Option<Value> {
        let now = self.now_ms();
        if bind_sticky_affinity && !lineage_model_key.is_empty() {
            self.lineage_affinity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(lineage_model_key.to_owned(), endpoint_key.to_owned());
        }
        if !lineage.is_empty() {
            if let Some(ref ts) = meta.codex_turn_state {
                if !ts.is_empty() {
                    self.codex_turn_states
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert((lineage.to_owned(), endpoint_key.to_owned()), ts.clone());
                }
            }
        }
        let key = (owner_user_id, endpoint_key.to_owned());
        let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let prev_quota = map.get(&key).and_then(|e| e.quota.clone());
        let mut projected_quota: Option<Value> = None;
        if let Some(ref quota) = meta.quota {
            projected_quota = project_subscription_quota_json(quota, prev_quota.as_ref());
            let exact_reset = quota
                .exhausted_reset_at_ms
                .filter(|&ms| !quota.has_credits_override && ms > now);
            map.insert(
                key,
                EndpointCircuit {
                    consecutive_failures: 0,
                    opened_at_ms: None,
                    last_failure_ms: 0,
                    exact_reset_until_ms: exact_reset,
                    quota_exhausted: exact_reset.is_some(),
                    exhausted_detail: None,
                    quota: Some(quota.clone()),
                },
            );
        } else {
            map.remove(&key);
        }
        projected_quota
    }

    /// Look up the latest `x-codex-turn-state` echoed by ChatGPT Codex for `(lineage, endpoint_key)`.
    pub fn codex_turn_state(&self, lineage: &str, endpoint_key: &str) -> Option<String> {
        if lineage.is_empty() {
            return None;
        }
        self.codex_turn_states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(lineage.to_owned(), endpoint_key.to_owned()))
            .cloned()
    }

    /// Record an upstream HTTP 429 / quota exhaustion for one account/endpoint
    /// (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn record_rate_limit(
        &self,
        endpoint_key: &str,
        exact_reset_at_ms: Option<u64>,
        quota: Option<UpstreamQuotaSnapshot>,
    ) -> CircuitState {
        self.record_rate_limit_for_owner(0, endpoint_key, exact_reset_at_ms, quota)
    }

    /// Record an upstream HTTP 429 / quota exhaustion for one owner's account/endpoint.
    /// When the upstream protocol supplies an exact reset timestamp (`exact_reset_at_ms`),
    /// cools down ONLY this owner's account until that exact timestamp (zero magic constants).
    pub fn record_rate_limit_for_owner(
        &self,
        owner_user_id: u64,
        endpoint_key: &str,
        exact_reset_at_ms: Option<u64>,
        quota: Option<UpstreamQuotaSnapshot>,
    ) -> CircuitState {
        let now = self.now_ms();
        let exact_reset = exact_reset_at_ms.filter(|&ms| ms > now);
        if let Some(reset_ms) = exact_reset {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map
                .entry((owner_user_id, endpoint_key.to_owned()))
                .or_insert(EndpointCircuit {
                    consecutive_failures: 0,
                    opened_at_ms: None,
                    last_failure_ms: now,
                    exact_reset_until_ms: None,
                    quota_exhausted: false,
                    exhausted_detail: None,
                    quota: None,
                });
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            entry.last_failure_ms = now;
            entry.exact_reset_until_ms = Some(
                entry
                    .exact_reset_until_ms
                    .map_or(reset_ms, |prev| prev.max(reset_ms)),
            );
            if quota.is_some() {
                entry.quota = quota;
            }
            CircuitState::Open
        } else {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map
                .entry((owner_user_id, endpoint_key.to_owned()))
                .or_insert(EndpointCircuit {
                    consecutive_failures: 0,
                    opened_at_ms: None,
                    last_failure_ms: now,
                    exact_reset_until_ms: None,
                    quota_exhausted: false,
                    exhausted_detail: None,
                    quota: None,
                });
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            entry.last_failure_ms = now;
            // Open immediately on HTTP 429/529 using the breaker's existing
            // `cooldown_ms` contract (no extra failure-threshold round-trips
            // against a rate-limited endpoint when a healthy sibling exists).
            entry.opened_at_ms = Some(now);
            if let Some(q) = quota {
                entry.quota = Some(q);
            }
            if self.cooldown_ms > 0 {
                CircuitState::Open
            } else {
                CircuitState::HalfOpen
            }
        }
    }

    /// Legacy unattributed delegate (`owner_user_id = 0`).
    pub fn record_transient_failure(&self, endpoint_key: &str) -> CircuitState {
        self.record_transient_failure_for_owner(0, endpoint_key)
    }

    pub fn record_transient_failure_for_owner(
        &self,
        owner_user_id: u64,
        endpoint_key: &str,
    ) -> CircuitState {
        let now = self.now_ms();
        let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map
            .entry((owner_user_id, endpoint_key.to_owned()))
            .or_insert(EndpointCircuit {
                consecutive_failures: 0,
                opened_at_ms: None,
                last_failure_ms: now,
                exact_reset_until_ms: None,
                quota_exhausted: false,
                exhausted_detail: None,
                quota: None,
            });
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        entry.last_failure_ms = now;
        if entry.consecutive_failures >= self.failure_threshold {
            entry.opened_at_ms = Some(now);
            CircuitState::Open
        } else {
            CircuitState::Closed
        }
    }

    /// Return endpoints that are `Closed` or `HalfOpen`; if EVERY endpoint is
    /// `Open`, fall back to probing the earliest-resetting (or oldest-failed)
    /// endpoint so recovery never stalls (legacy unattributed delegate,
    /// `owner_user_id = 0`).
    pub fn select_available<'a>(
        &self,
        targets: &'a [WireEndpointTarget],
    ) -> Vec<&'a WireEndpointTarget> {
        self.select_available_for_owner(0, targets)
    }

    /// Return endpoints that are `Closed` or `HalfOpen` for `owner_user_id`; if
    /// EVERY endpoint is `Open`, fall back to probing the earliest-resetting
    /// (or oldest-failed) non-exhausted endpoint so recovery never stalls.
    pub fn select_available_for_owner<'a>(
        &self,
        owner_user_id: u64,
        targets: &'a [WireEndpointTarget],
    ) -> Vec<&'a WireEndpointTarget> {
        self.select_available_for_lineage_for_owner(owner_user_id, targets, "")
    }

    /// Lineage-aware selection (legacy unattributed delegate, `owner_user_id = 0`).
    pub fn select_available_for_lineage<'a>(
        &self,
        targets: &'a [WireEndpointTarget],
        lineage_model_key: &str,
    ) -> Vec<&'a WireEndpointTarget> {
        self.select_available_for_lineage_for_owner(0, targets, lineage_model_key)
    }

    /// Lineage-aware selection scoped to `owner_user_id`: keeps each conversation
    /// sticky to its healthy account to maximize KV Prompt Cache hits, while
    /// instantaneously failing over to the healthiest sibling account when the
    /// sticky account is cooled.
    pub fn select_available_for_lineage_for_owner<'a>(
        &self,
        owner_user_id: u64,
        targets: &'a [WireEndpointTarget],
        lineage_model_key: &str,
    ) -> Vec<&'a WireEndpointTarget> {
        if targets.is_empty() {
            return Vec::new();
        }
        let mut available: Vec<(usize, &'a WireEndpointTarget)> = targets
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                self.state_for_target_for_owner(owner_user_id, t) != CircuitState::Open
            })
            .collect();
        if available.is_empty() {
            let now = self.now_ms();
            let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let is_hard_exhausted = |t: &WireEndpointTarget| -> bool {
                let cred_key = t.credential_scope_key();
                [t.endpoint_key(), cred_key].into_iter().any(|k| {
                    !k.is_empty()
                        && map.get(&(owner_user_id, k)).is_some_and(|e| {
                            e.quota_exhausted
                                && e.exact_reset_until_ms.is_some_and(|reset| reset > now)
                        })
                })
            };
            // Never dispatch into endpoints whose upstream explicitly declared
            // quota exhaustion with a future reset timestamp: fail fast so
            // cross-model failover engages immediately with zero wasted wire calls.
            return targets
                .iter()
                .filter(|t| !is_hard_exhausted(t))
                .min_by_key(|t| {
                    let entry = map.get(&(owner_user_id, t.endpoint_key()));
                    let reset = entry
                        .and_then(|c| c.exact_reset_until_ms)
                        .unwrap_or(u64::MAX);
                    let last = entry.map(|c| c.last_failure_ms).unwrap_or(0);
                    (reset, last)
                })
                .into_iter()
                .collect();
        }
        if available.len() > 1 {
            let sticky_key = if !lineage_model_key.is_empty() {
                self.lineage_affinity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(lineage_model_key)
                    .cloned()
            } else {
                None
            };
            let map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            available.sort_by(|(idx_a, a), (idx_b, b)| {
                let key_a = a.endpoint_key();
                let key_b = b.endpoint_key();
                let sticky_a = sticky_key.as_deref() == Some(key_a.as_str());
                let sticky_b = sticky_key.as_deref() == Some(key_b.as_str());
                if sticky_a != sticky_b {
                    return if sticky_a {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    };
                }
                let used_a = map
                    .get(&(owner_user_id, key_a))
                    .and_then(|e| e.quota.as_ref())
                    .and_then(|q| q.max_used_percent);
                let used_b = map
                    .get(&(owner_user_id, key_b))
                    .and_then(|e| e.quota.as_ref())
                    .and_then(|q| q.max_used_percent);
                match (used_a, used_b) {
                    (Some(ua), Some(ub)) if (ua - ub).abs() > f64::EPSILON => ua.total_cmp(&ub),
                    _ => idx_a.cmp(idx_b),
                }
            });
        }
        available.into_iter().map(|(_, t)| t).collect()
    }
}

/// Merge route/deployment/credential headers into a sealed request without
/// clobbering transport framing headers (`host`, `content-length`, `connection`,
/// `content-type`).
pub fn merge_extra_headers(sealed: &mut SealedRequest, extra_headers: &[(String, String)]) {
    for (name, value) in extra_headers {
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("content-type")
        {
            continue;
        }
        if let Some(slot) = sealed
            .headers
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            slot.1 = value.clone();
        } else {
            sealed.headers.push((name.clone(), value.clone()));
        }
    }
}

/// Sleep for `duration`, waking immediately if `cancel` is triggered.
/// Returns `true` if the full sleep elapsed, `false` if cancelled.
pub fn interruptible_sleep(duration: Duration, cancel: &CancelToken) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    if duration.is_zero() {
        return true;
    }
    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let wake_state = Arc::clone(&state);
    let _guard = cancel.on_cancel(move || {
        let (lock, cv) = &*wake_state;
        let mut cancelled = lock.lock().unwrap_or_else(|e| e.into_inner());
        *cancelled = true;
        cv.notify_all();
    });
    let (lock, cv) = &*state;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard || cancel.is_cancelled() {
        return false;
    }
    let (guard, _) = cv
        .wait_timeout(guard, duration)
        .unwrap_or_else(|e| e.into_inner());
    !(*guard || cancel.is_cancelled())
}

type SleepHook = Arc<dyn Fn(Duration, &CancelToken) -> bool + Send + Sync>;

impl ProviderReport {
    /// Provider-assigned response / message identifier captured during streaming.
    pub fn response_id(&self) -> Option<&str> {
        self.stream_evidence
            .as_ref()
            .and_then(|e| e.response_id.as_deref())
    }

    /// Extract the unmodified usage object from a confirmed physical Chat exchange.
    /// A compatibility outcome alone cannot prove that its stream had an
    /// explicit terminal frame or that its provider usage was unambiguous.
    pub fn verified_openai_chat_usage(&self, protocol: Protocol) -> Option<Value> {
        let ProviderOutcome::Completed { finish_reason, .. } = &self.outcome else {
            return None;
        };
        if protocol != Protocol::OpenAi
            || self.response.status != Some(200)
            || self.response.failure.is_some()
        {
            return None;
        }
        if let Some(evidence) = &self.stream_evidence {
            return evidence.verified_openai_usage.clone();
        }
        let mut usage = tofu_contracts::direct_model_pricing::OpenAiChatUsage::default();
        for line in std::str::from_utf8(&self.response.body).ok()?.lines() {
            usage.observe(line);
        }
        usage.finish(finish_reason)
    }

    /// Extract native usage from one confirmed Anthropic Messages exchange.
    pub fn verified_anthropic_messages_usage(&self, expected_model: &str) -> Option<Value> {
        let ProviderOutcome::Completed { finish_reason, .. } = &self.outcome else {
            return None;
        };
        if self.response.status != Some(200) || self.response.failure.is_some() {
            return None;
        }
        if let Some(evidence) = &self.stream_evidence {
            return evidence
                .verified_anthropic_billing
                .as_ref()?
                .match_usage(expected_model, finish_reason);
        }
        stream::verified_anthropic_stream_usage(&self.response.body, expected_model, finish_reason)
    }
}

pub use super::ports::MeteredChatEvidence;

struct MeteredChatDispatch<'evidence, 'authorize> {
    evidence: &'evidence mut MeteredChatEvidence,
    authorize: Option<&'authorize mut dyn FnMut() -> Result<(), String>>,
}

// ── Gemini explicit Context Caching (`POST .../v1beta/cachedContents`) ───────

/// Documented Google Gemini API explicit `cachedContents` minimum token floors
/// (`https://ai.google.dev/gemini-api/docs/caching`), NOT a client tuning knob.
/// Returns `None` for models without documented explicit `cachedContents` support.
pub fn gemini_explicit_cache_min_tokens(
    model: &str,
    inference_profile: Option<&Value>,
) -> Option<usize> {
    if let Some(profile) = inference_profile {
        if let Some(caching) = profile
            .get("caching")
            .or_else(|| profile.get("prompt_caching"))
            .and_then(Value::as_object)
        {
            if caching.get("explicit").and_then(Value::as_str) == Some("unsupported") {
                return None;
            }
            if let Some(floor) = caching
                .get("explicit_min_tokens")
                .or_else(|| caching.get("min_tokens"))
                .and_then(Value::as_u64)
            {
                return (floor > 0).then_some(floor as usize);
            }
        }
    }
    let normalized = model
        .trim()
        .strip_prefix("models/")
        .unwrap_or(model.trim())
        .to_ascii_lowercase();
    if normalized.starts_with("gemini-3") {
        Some(4_096)
    } else if normalized.starts_with("gemini-2.5-flash") {
        Some(1_024)
    } else if normalized.starts_with("gemini-2") {
        Some(2_048)
    } else if normalized.starts_with("gemini-1.5") {
        Some(32_768)
    } else {
        None
    }
}

fn is_official_gemini_api_host(base_url: &str) -> bool {
    ParsedHttpUrl::parse(base_url).is_ok_and(|u| {
        u.host
            .eq_ignore_ascii_case("generativelanguage.googleapis.com")
    })
}

/// Exact number of Gemini `contents` entries produced up through the last
/// non-system message carrying `cache_breakpoint == true` (mirroring `wire::to_gemini`
/// consecutive `Role::Tool` merging into one `functionResponse` entry).
fn count_gemini_archived_prefix_contents(messages: &[Arc<Message>]) -> usize {
    let mut total_contents = 0usize;
    let mut last_was_tool_group = false;
    let mut breakpoint_contents = 0usize;
    for (idx, msg) in messages.iter().enumerate() {
        match msg.role {
            super::types::Role::System => continue,
            super::types::Role::User | super::types::Role::Assistant => {
                total_contents += 1;
                last_was_tool_group = false;
            }
            super::types::Role::Tool => {
                if !last_was_tool_group {
                    total_contents += 1;
                    last_was_tool_group = true;
                }
            }
        }
        if msg.cache_breakpoint {
            let splits_tool_group = msg.role == super::types::Role::Tool
                && messages
                    .get(idx + 1)
                    .is_some_and(|next| next.role == super::types::Role::Tool);
            if !splits_tool_group {
                breakpoint_contents = total_contents;
            }
        }
    }
    breakpoint_contents.min(total_contents.saturating_sub(1))
}

#[derive(Debug, Clone)]
struct GeminiCachedEntry {
    name: String,
    expire_time: SystemTime,
}

/// Process-local exact-expiration cache of active Gemini explicit
/// `cachedContents` resources keyed by SHA-256 over `(model, systemInstruction,
/// tools, archived_prefix)`, plus `(endpoint, model, prefix_key)` negative
/// failure memoization so failing `POST cachedContents` calls never stall
/// subsequent rounds synchronously.
pub struct GeminiExplicitCacheRegistry {
    entries: Mutex<HashMap<String, GeminiCachedEntry>>,
    failed_creates: Mutex<std::collections::HashSet<(String, String, String)>>,
    in_flight: Mutex<std::collections::HashSet<(String, String, String)>>,
    allow_custom_host: bool,
}

impl GeminiExplicitCacheRegistry {
    /// Production global registry (strictly restricted to official
    /// `generativelanguage.googleapis.com` routes).
    pub fn global() -> &'static Arc<Self> {
        static GLOBAL: OnceLock<Arc<GeminiExplicitCacheRegistry>> = OnceLock::new();
        GLOBAL.get_or_init(|| {
            Arc::new(Self {
                entries: Mutex::new(HashMap::new()),
                failed_creates: Mutex::new(std::collections::HashSet::new()),
                in_flight: Mutex::new(std::collections::HashSet::new()),
                allow_custom_host: false,
            })
        })
    }

    /// Isolated test registry permitting loopback mock Gemini endpoints.
    pub fn for_test() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(HashMap::new()),
            failed_creates: Mutex::new(std::collections::HashSet::new()),
            in_flight: Mutex::new(std::collections::HashSet::new()),
            allow_custom_host: true,
        })
    }

    fn allows_host(&self, base_url: &str) -> bool {
        self.allow_custom_host || is_official_gemini_api_host(base_url)
    }

    pub fn is_create_failed(&self, endpoint: &str, model: &str, prefix_key: &str) -> bool {
        self.failed_creates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(endpoint.to_owned(), model.to_owned(), prefix_key.to_owned()))
    }

    pub fn record_create_failure(&self, endpoint: &str, model: &str, prefix_key: &str) {
        self.failed_creates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((endpoint.to_owned(), model.to_owned(), prefix_key.to_owned()));
    }

    fn try_begin_create(&self, key: &(String, String, String)) -> bool {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone())
    }

    fn finish_create(&self, key: &(String, String, String)) {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }

    pub fn get_live(&self, key: &str, now: SystemTime) -> Option<String> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries.get(key)?;
        if now < entry.expire_time {
            Some(entry.name.clone())
        } else {
            entries.remove(key);
            None
        }
    }

    pub fn insert(&self, key: String, name: String, expire_time: SystemTime) {
        let now = SystemTime::now();
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, v| now < v.expire_time);
        entries.insert(key, GeminiCachedEntry { name, expire_time });
    }

    pub fn evict(&self, key: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.remove(key);
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// On-demand route resolver for declared fallback models. Keeps Turn startup
/// O(1) by deferring `model_routing.secret.get`, Fernet decryption, and OAuth
/// token refreshes for unused fallback models until a primary failure actually
/// selects one.
pub trait LazyFallbackRouteResolver: Send + Sync {
    /// Returns `true` when at least one declared fallback model other than
    /// `current_model` currently has a healthy (non-`Open`) candidate.
    fn has_healthy_alternate_model(
        &self,
        current_model: &str,
        circuit_breaker: Option<&ProviderCircuitBreaker>,
        owner_user_id: u64,
    ) -> bool;

    /// Ranked unique provider identifiers of currently healthy (non-`Open`)
    /// targets for `model`, using zero-secret probe metadata when available so
    /// candidate selection avoids decrypting secrets for unchosen models.
    fn healthy_providers(
        &self,
        model: &str,
        circuit_breaker: Option<&ProviderCircuitBreaker>,
        owner_user_id: u64,
    ) -> Option<Vec<String>> {
        let targets = self.resolve_targets(model)?;
        Some(collect_healthy_providers(
            &targets,
            circuit_breaker,
            owner_user_id,
        ))
    }

    /// Materialize and cache runnable endpoints for `model` on demand.
    fn resolve_targets(&self, model: &str) -> Option<Vec<WireEndpointTarget>>;
}

pub(crate) fn collect_healthy_providers(
    targets: &[WireEndpointTarget],
    circuit_breaker: Option<&ProviderCircuitBreaker>,
    owner_user_id: u64,
) -> Vec<String> {
    let mut out = Vec::new();
    for target in targets {
        if circuit_breaker.is_some_and(|cb| {
            cb.state_for_target_for_owner(owner_user_id, target) == CircuitState::Open
        }) {
            continue;
        }
        let id = if target.provider_id.is_empty() {
            target.endpoint_key()
        } else {
            target.provider_id.clone()
        };
        if !out.iter().any(|existing| existing == &id) {
            out.push(id);
        }
    }
    out
}

/// Multi-endpoint streaming provider adapter with bounded transient HTTP
/// 429/5xx retry and failover across ranked endpoints.
///
/// Safety invariants:
/// - Never resends or fails over after ANY text, thinking, or tool-call delta
///   has been delivered to `on_item` (zero duplicate streaming).
/// - Fails fast on non-retryable HTTP status codes (`400`, `401`, `403`, `404`,
///   `422`, `450`), content filter refusals, and cancellation.
/// - Respects `Retry-After` headers (clamped to `retry.max_backoff`) and wakes
///   immediately when `cancel` fires during backoff.
pub struct ResilientStreamingProvider<T> {
    pub routes: HashMap<String, Vec<WireEndpointTarget>>,
    pub transport: T,
    pub retry: RetryBackoffConfig,
    pub temperature: Option<f64>,
    pub tools: Option<Vec<Value>>,
    pub reasoning: Option<Value>,
    pub lineage: String,
    pub working_dir: String,
    pub trace_id: String,
    pub sleep_fn: Option<SleepHook>,
    pub circuit_breaker: Option<Arc<ProviderCircuitBreaker>>,
    /// Optional Tool Search / PTC / `tool_choice` / wire-projection fields
    /// forwarded into `wire::prepare` -> `tool_wire::project_tool_wire`.
    pub wire_extras: Option<serde_json::Map<String, Value>>,
    /// Optional OAuth token manager enabling singleflight HTTP 401 forced refresh
    /// and 1x seamless retry before any stream delta is emitted.
    pub oauth_manager: Option<Arc<OAuthTokenManager>>,
    /// Owner user ID attributed to circuit-breaker isolation and durable
    /// quota-exhaustion callbacks (`0` when unattributed).
    pub owner_user_id: u64,
    /// Optional on-demand fallback route resolver for catalog fallback models
    /// not materialized eagerly in `self.routes` at Turn startup.
    pub lazy_fallback_routes: Option<Arc<dyn LazyFallbackRouteResolver>>,
}

impl<T> ResilientStreamingProvider<T> {
    /// Returns `true` when `self.routes` (or `self.lazy_fallback_routes`)
    /// contains at least one model other than `current_model` with at least one
    /// currently healthy (non-`Open`) target.
    pub fn has_healthy_alternate_model(&self, current_model: &str) -> bool {
        let eager = self.routes.iter().any(|(model, targets)| {
            if model == current_model || targets.is_empty() {
                return false;
            }
            match &self.circuit_breaker {
                Some(cb) => cb.has_available_target_for_owner(self.owner_user_id, targets),
                None => true,
            }
        });
        if eager {
            return true;
        }
        self.lazy_fallback_routes.as_ref().is_some_and(|lazy| {
            lazy.has_healthy_alternate_model(
                current_model,
                self.circuit_breaker.as_deref(),
                self.owner_user_id,
            )
        })
    }

    /// Ranked unique provider identifiers (falling back to `endpoint_key()` when
    /// `provider_id` is empty) of currently non-`Open` targets for `model`.
    pub fn healthy_providers_for_model(&self, model: &str) -> Vec<String> {
        if let Some(targets) = self.routes.get(model) {
            return collect_healthy_providers(
                targets,
                self.circuit_breaker.as_deref(),
                self.owner_user_id,
            );
        }
        self.lazy_fallback_routes
            .as_ref()
            .and_then(|lazy| {
                lazy.healthy_providers(model, self.circuit_breaker.as_deref(), self.owner_user_id)
            })
            .unwrap_or_default()
    }
}

fn target_source_label(target: &WireEndpointTarget) -> String {
    if !target.provider_id.is_empty() {
        target.provider_id.clone()
    } else if !target.base_url.is_empty() {
        target.base_url.clone()
    } else {
        target.wire_model_id.clone()
    }
}

fn build_failed_source_entry(
    target: &WireEndpointTarget,
    status: u16,
    kind: &str,
    now_ms: u64,
    reset_at_ms: Option<u64>,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("provider_id".to_owned(), json!(target_source_label(target)));
    obj.insert("wire_model_id".to_owned(), json!(target.wire_model_id));
    if !target.credential_id.is_empty() {
        obj.insert("credential_id".to_owned(), json!(target.credential_id));
    }
    if !target.account_id.is_empty() {
        obj.insert("account_id".to_owned(), json!(target.account_id));
    }
    obj.insert("status".to_owned(), json!(status));
    obj.insert("kind".to_owned(), json!(kind));
    if let Some(ms) = reset_at_ms.filter(|&m| m > now_ms) {
        let delta_secs = ms.saturating_sub(now_ms).div_ceil(1000);
        obj.insert("resets_at".to_owned(), json!(ms / 1000));
        obj.insert("retry_after_seconds".to_owned(), json!(delta_secs));
    }
    Value::Object(obj)
}

/// A Codex ChatGPT-account capability boundary: the provider rejects the
/// requested model as not in its accessible catalog. This is a deterministic
/// provider-wide fact (all linked accounts share the same ChatGPT-account
/// catalog), never a transient fault to retry.
pub(super) fn is_codex_chatgpt_account_unsupported_detail(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("not supported when using codex with a chatgpt account")
        || lower.contains("model_not_in_accessible_catalog")
}

pub(super) fn is_codex_chatgpt_account_endpoint(target: &WireEndpointTarget) -> bool {
    target.provider_id.eq_ignore_ascii_case("oauth_codex")
        || target
            .base_url
            .to_ascii_lowercase()
            .contains("chatgpt.com/backend-api/codex")
}

fn is_model_not_found_detail(detail: &str) -> bool {
    is_codex_chatgpt_account_unsupported_detail(detail)
        || extract_provider_error_envelope(detail).is_some_and(|env| {
            env.has_any_code(&[
                "model_not_found",
                "deployment_not_found",
                "upstream_model_not_found",
            ])
        })
}

fn enrich_multi_source_error_detail(
    status: u16,
    model: &str,
    raw_detail: &str,
    failed_sources: &[Value],
) -> String {
    let env = extract_provider_error_envelope(raw_detail);
    let base_msg = unwrap_provider_error_message(raw_detail)
        .unwrap_or_else(|| format!("HTTP {status} for model `{model}`"));
    let summary: Vec<String> = failed_sources
        .iter()
        .map(|s| {
            let prov = s
                .get("provider_id")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let st = s
                .get("status")
                .and_then(Value::as_u64)
                .unwrap_or(u64::from(status));
            let kind = s.get("kind").and_then(Value::as_str).unwrap_or("error");
            format!("{prov} ({st} {kind})")
        })
        .collect();
    let message = if summary.is_empty() {
        base_msg
    } else {
        format!("{base_msg} [failed sources: {}]", summary.join(", "))
    };
    let mut err_obj = serde_json::Map::new();
    if let Some(ref e) = env {
        if let Some(ref code) = e.code {
            err_obj.insert("code".to_owned(), json!(code));
        }
        if let Some(ref st) = e.status {
            err_obj.insert("status".to_owned(), json!(st));
        }
        if let Some(ref ty) = e.err_type {
            err_obj.insert("type".to_owned(), json!(ty));
        }
    }
    err_obj.insert("message".to_owned(), json!(message));
    err_obj.insert("sources".to_owned(), Value::Array(failed_sources.to_vec()));
    json!({ "error": err_obj }).to_string()
}

fn build_all_open_error_detail(
    model: &str,
    targets: &[WireEndpointTarget],
    cb: &ProviderCircuitBreaker,
    owner_user_id: u64,
    now_ms: u64,
) -> Option<String> {
    let mut sources = Vec::new();
    let mut earliest_ms: Option<u64> = None;
    let mut all_quota = true;
    let mut first_prev_detail: Option<String> = None;
    for target in targets {
        let (reset_ms, _exact, is_quota, prev_detail) =
            cb.target_open_until_for_owner(owner_user_id, target)?;
        all_quota &= is_quota;
        earliest_ms = Some(earliest_ms.map_or(reset_ms, |prev| prev.min(reset_ms)));
        if first_prev_detail.is_none() {
            first_prev_detail = prev_detail
                .as_deref()
                .and_then(unwrap_provider_error_message);
        }
        let kind = if is_quota { "quota" } else { "ratelimit" };
        sources.push(build_failed_source_entry(
            target,
            429,
            kind,
            now_ms,
            Some(reset_ms),
        ));
    }
    let reset_ms = earliest_ms?;
    let delta_secs = reset_ms.saturating_sub(now_ms).div_ceil(1000);
    let err_type = if all_quota {
        "insufficient_quota"
    } else {
        "rate_limit_error"
    };
    let err_code = if all_quota {
        "insufficient_quota"
    } else {
        "rate_limit_exceeded"
    };
    let source_names: Vec<String> = targets.iter().map(target_source_label).collect();
    let message = first_prev_detail.unwrap_or_else(|| {
        if all_quota {
            format!(
                "All configured sources for model `{model}` ({}) are quota-exhausted until unix_ms={reset_ms} (retry in {delta_secs}s).",
                source_names.join(", ")
            )
        } else {
            format!(
                "All configured sources for model `{model}` ({}) are cooling down after HTTP 429 (earliest retry in {delta_secs}s, unix_ms={reset_ms}).",
                source_names.join(", ")
            )
        }
    });
    Some(
        json!({
            "error": {
                "type": err_type,
                "code": err_code,
                "resets_at": reset_ms / 1000,
                "retry_after_seconds": delta_secs,
                "sources": sources,
                "message": message,
            }
        })
        .to_string(),
    )
}

fn enrich_rate_limit_error_detail(
    status: u16,
    model: &str,
    raw_detail: &str,
    failed_sources: &[Value],
) -> String {
    if failed_sources.is_empty() {
        return raw_detail.to_owned();
    }
    let was_quota = is_quota_exhausted_http_error(status, raw_detail)
        || failed_sources
            .iter()
            .all(|s| s.get("kind").and_then(Value::as_str) == Some("quota"));
    let earliest_resets_at = failed_sources
        .iter()
        .filter_map(|s| s.get("resets_at").and_then(Value::as_u64))
        .min();
    let earliest_retry_secs = failed_sources
        .iter()
        .filter_map(|s| s.get("retry_after_seconds").and_then(Value::as_u64))
        .min();
    let raw_message = unwrap_provider_error_message(raw_detail)
        .unwrap_or_else(|| format!("HTTP {status} for model `{model}`"));
    let (err_type, err_code) = if was_quota {
        ("insufficient_quota", "insufficient_quota")
    } else if status == 529 {
        ("overloaded_error", "overloaded_error")
    } else {
        ("rate_limit_error", "rate_limit_exceeded")
    };
    let mut err_obj = serde_json::Map::new();
    err_obj.insert("type".to_owned(), json!(err_type));
    err_obj.insert("code".to_owned(), json!(err_code));
    err_obj.insert("message".to_owned(), json!(raw_message));
    if let Some(resets_at) = earliest_resets_at {
        err_obj.insert("resets_at".to_owned(), json!(resets_at));
    }
    if let Some(secs) = earliest_retry_secs {
        err_obj.insert("retry_after_seconds".to_owned(), json!(secs));
    }
    err_obj.insert("sources".to_owned(), Value::Array(failed_sources.to_vec()));
    json!({ "error": err_obj }).to_string()
}

impl<T: StreamingTransportPort> ResilientStreamingProvider<T> {
    fn sleep(&self, duration: Duration, cancel: &CancelToken) -> bool {
        match &self.sleep_fn {
            Some(hook) => hook(duration, cancel),
            None => interruptible_sleep(duration, cancel),
        }
    }

    fn request_may_carry_prompt_cache_key(&self, target: &WireEndpointTarget) -> bool {
        self.wire_extras.as_ref().is_some_and(|extras| {
            extras.contains_key("prompt_cache_key") || extras.contains_key("_prompt_cache_key")
        }) || (!self.lineage.is_empty() && supports_openai_prompt_cache_key(target))
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_for_target(
        &self,
        request: &ProviderRequest,
        target: &WireEndpointTarget,
        metered_protocol: Option<Protocol>,
        output_cap: Option<u64>,
        omit_tools: bool,
        fold_system: bool,
        omit_stream_options: bool,
        omit_encrypted_reasoning: bool,
        omit_meta_images: bool,
        omit_prompt_cache_key: bool,
    ) -> Result<PreparedRequest, String> {
        let should_strip_meta_images = omit_meta_images
            || !model_supports_vision(&target.wire_model_id, target.inference_profile.as_ref());
        let base_messages = if should_strip_meta_images
            && request
                .messages
                .iter()
                .any(|m| m.is_meta && !m.images.is_empty())
        {
            strip_meta_tool_images(&request.messages)
        } else {
            request.messages.clone()
        };
        let messages = if fold_system {
            fold_system_messages(&base_messages)
        } else {
            base_messages
        };
        let wire_request = ProviderRequest {
            allow_tools: request.allow_tools && !omit_tools,
            model: target.wire_model_id.clone(),
            messages,
            round: request.round,
        };
        let mut merged_extras = self.wire_extras.clone().unwrap_or_default();
        // Derive extended cache TTL strictly from the route/profile latched at
        // conversation/epoch start (zero per-round ambient env polling).
        let latched_extended_ttl = merged_extras
            .shift_remove("_extended_cache_ttl")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let profile_extended_ttl = target
            .inference_profile
            .as_ref()
            .and_then(|p| p.get("features"))
            .and_then(|f| f.get("extended_cache_ttl"))
            .and_then(Value::as_str)
            == Some("supported");
        let extended_cache_ttl = latched_extended_ttl || profile_extended_ttl;
        let default_profiles =
            default_gateway_profiles(&target.base_url, target.protocol, &target.wire_model_id);
        let route = RouteSpec {
            base_url: &target.base_url,
            api_key: &target.api_key,
            gateway_profiles: &default_profiles,
            inference_profile: target.inference_profile.as_ref(),
            extended_cache_ttl,
            lineage: &self.lineage,
            working_dir: &self.working_dir,
        };
        // Adapt the Turn's reasoning request to this concrete target's declared
        // `inference_profile` and wire protocol so cross-model failover, startup
        // failover, undocumented effort ladders, and unprofiled/non-reasoning
        // destinations degrade cleanly instead of aborting pre-flight with
        // `ReasoningContractError`.
        let persistent_route_supported = target.inference_profile.as_ref().is_some_and(|profile| {
            tofu_model_routing::controls::persistent_route(
                profile,
                target.protocol.name(),
                &target.base_url,
                &target.wire_model_id,
            )
            .is_some()
        });
        let adapted_reasoning = self.reasoning.as_ref().and_then(|r| {
            crate::reasoning::adapt_request_for_profile(
                r,
                target.inference_profile.as_ref(),
                Some(target.protocol.name()),
                persistent_route_supported,
                true,
            )
        });
        let options = RequestOptions {
            protocol: target.protocol,
            route,
            max_tokens: output_cap.map_or(target.max_tokens, |cap| cap.min(target.max_tokens)),
            temperature: self.temperature,
            tools: if omit_tools {
                None
            } else {
                self.tools.as_deref()
            },
            reasoning: adapted_reasoning.as_ref(),
        };
        if omit_prompt_cache_key {
            // 400 self-heal: omit the field on the single retry (including any
            // caller-supplied wire extras).
            merged_extras.shift_remove("_prompt_cache_key");
            merged_extras.shift_remove("prompt_cache_key");
        } else if !self.lineage.is_empty()
            && !merged_extras.contains_key("_prompt_cache_key")
            && !merged_extras.contains_key("prompt_cache_key")
            && supports_openai_prompt_cache_key(target)
        {
            merged_extras.insert(
                "_prompt_cache_key".into(),
                json!(derive_prompt_cache_key(
                    &self.lineage,
                    &target.wire_model_id
                )),
            );
        }
        if metered_protocol.is_some_and(|protocol| protocol != target.protocol) {
            return Err("The metered request protocol does not match the admitted route".into());
        }
        let stream_usage_unsupported = target
            .inference_profile
            .as_ref()
            .and_then(|p| p.get("features"))
            .and_then(Value::as_object)
            .is_some_and(|features| {
                features
                    .get("stream_include_usage")
                    .or_else(|| features.get("stream_options"))
                    .and_then(Value::as_str)
                    == Some("unsupported")
            });
        if (omit_stream_options || stream_usage_unsupported) && metered_protocol.is_none() {
            merged_extras.insert("_tofuOmitStreamOptions".into(), json!(true));
        }
        if let Some(hint) = target.responses_account_hint() {
            merged_extras.insert("_tofuResponsesAccountHint".into(), json!(hint));
        }
        if omit_encrypted_reasoning {
            merged_extras.insert("_tofuOmitEncryptedReasoning".into(), json!(true));
        }
        let is_claude_oauth = target.is_claude_oauth_endpoint();
        if is_claude_oauth {
            merged_extras.insert("_tofuClaudeOAuthCloak".into(), json!(true));
        }
        let extras_ref = (!merged_extras.is_empty()).then_some(&merged_extras);
        let mut prepared = prepare_with_extras(&wire_request, &options, extras_ref)
            .map_err(|err| err.to_string())?;
        let vendor =
            ProviderVendor::detect(&target.provider_id, &target.base_url, &target.wire_model_id);
        apply_vendor_adaptations(
            &mut prepared.sealed,
            target.protocol,
            vendor,
            target.api_key.is_empty(),
            None,
        );
        merge_extra_headers(&mut prepared.sealed, &target.extra_headers);
        if target.is_codex_endpoint() {
            let mut codex_dynamic: Vec<(String, String)> = Vec::new();
            if !self.lineage.is_empty() {
                let stable_session = codex_lineage_uuid(&self.lineage);
                codex_dynamic.push(("session-id".to_owned(), stable_session.clone()));
                codex_dynamic.push(("session_id".to_owned(), stable_session.clone()));
                codex_dynamic.push(("thread-id".to_owned(), stable_session));
            }
            codex_dynamic.push(("x-client-request-id".to_owned(), fresh_request_uuid()));
            if !target.wire_model_id.trim().is_empty() {
                codex_dynamic.push((
                    "x-codex-routing-hint".to_owned(),
                    format!("model={}", target.wire_model_id.trim()),
                ));
            }
            if let Some(ref cb) = self.circuit_breaker {
                if let Some(turn_state) = cb.codex_turn_state(&self.lineage, &target.endpoint_key())
                {
                    codex_dynamic.push(("x-codex-turn-state".to_owned(), turn_state));
                }
            }
            merge_extra_headers(&mut prepared.sealed, &codex_dynamic);
        }
        if is_claude_oauth {
            prepared.sealed.url = tofu_oauth::cloaking::claude_oauth_url(&prepared.sealed.url);
        }
        Ok(prepared)
    }

    fn maybe_apply_gemini_explicit_cache(
        &self,
        request: &ProviderRequest,
        target: &WireEndpointTarget,
        prepared: &mut PreparedRequest,
        attempt_trace: &str,
        cancel: &CancelToken,
        registry: &GeminiExplicitCacheRegistry,
    ) -> Option<String> {
        if target.protocol != Protocol::Gemini || !registry.allows_host(&target.base_url) {
            return None;
        }
        let min_tokens = gemini_explicit_cache_min_tokens(
            &target.wire_model_id,
            target.inference_profile.as_ref(),
        )?;
        let archived_prefix_contents = count_gemini_archived_prefix_contents(&request.messages);
        let mut prefix = wire::gemini_extract_cacheable_prefix_from_payload(
            &target.wire_model_id,
            &prepared.sealed.payload,
            archived_prefix_contents,
        )?;
        // Conservative UTF-8 byte-to-token lower-bound against Google's documented
        // API floor so sub-minimum prefixes never incur wasted create calls.
        if prefix.prefix_bytes / 4 < min_tokens {
            return None;
        }

        let now = SystemTime::now();
        let cache_name = match registry.get_live(&prefix.cache_key, now) {
            Some(existing) => existing,
            None => {
                let fail_key = (
                    target.base_url.clone(),
                    target.wire_model_id.clone(),
                    prefix.cache_key.clone(),
                );
                if registry.is_create_failed(&fail_key.0, &fail_key.1, &fail_key.2) {
                    return None;
                }
                if !registry.try_begin_create(&fail_key) {
                    // Single-flight: another request is already creating this
                    // exact cache prefix; proceed uncached without stampeding.
                    return None;
                }
                let create_body = std::mem::take(&mut prefix.create_body);
                let result = (|| -> Option<String> {
                    let create_url = wire::gemini_cached_contents_url(&target.base_url);
                    let create_req = SealedRequest {
                        url: create_url,
                        headers: prepared.sealed.headers.clone(),
                        payload: create_body,
                        tool_names: Vec::new(),
                    };
                    let create_trace = format!("{attempt_trace}-gcache");
                    let stream = self
                        .transport
                        .open_stream(&create_req, &create_trace, cancel)
                        .ok()?;
                    if stream.status != 200 {
                        return None;
                    }
                    let mut body = Vec::new();
                    if stream
                        .reader
                        .take((MAX_HEADER_BYTES as u64).saturating_add(1))
                        .read_to_end(&mut body)
                        .is_err()
                        || body.len() > MAX_HEADER_BYTES
                    {
                        return None;
                    }
                    let created: Value = serde_json::from_slice(&body).ok()?;
                    let name = created
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?
                        .to_owned();
                    let expire_time = created
                        .get("expireTime")
                        .and_then(Value::as_str)
                        .and_then(parse_rfc3339_system_time)?;
                    if SystemTime::now() >= expire_time {
                        return None;
                    }
                    registry.insert(prefix.cache_key.clone(), name.clone(), expire_time);
                    Some(name)
                })();
                registry.finish_create(&fail_key);
                match result {
                    Some(name) => name,
                    None => {
                        if !cancel.is_cancelled() {
                            registry.record_create_failure(&fail_key.0, &fail_key.1, &fail_key.2);
                        }
                        return None;
                    }
                }
            }
        };

        let cache_key = prefix.cache_key.clone();
        let rewritten = wire::gemini_apply_cached_content_from_prefix(prefix, &cache_name)?;
        prepared.sealed.payload = rewritten;
        Some(cache_key)
    }

    /// Execute one request across ranked endpoints with bounded transient retry,
    /// circuit-breaker health filtering, and failover, returning the final
    /// `ProviderOutcome` and attempt count.
    pub fn stream_with_stats(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> (ProviderOutcome, u32) {
        self.stream_with_policy(
            request,
            on_item,
            cancel,
            None,
            None,
            None,
            None,
            false,
            GeminiExplicitCacheRegistry::global(),
        )
    }

    /// Testable variant injecting an isolated [`GeminiExplicitCacheRegistry`].
    pub fn stream_with_gemini_cache_registry(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        gemini_cache: &GeminiExplicitCacheRegistry,
    ) -> (ProviderOutcome, u32) {
        self.stream_with_policy(
            request,
            on_item,
            cancel,
            None,
            None,
            None,
            None,
            false,
            gemini_cache,
        )
    }

    pub(super) fn stream_resident_reply(
        &self,
        request: &ProviderRequest,
        facts: Option<&mut super::ports::WorkingFactWireInput<'_>>,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.stream_with_policy(
            request,
            on_item,
            cancel,
            None,
            None,
            None,
            facts,
            true,
            GeminiExplicitCacheRegistry::global(),
        )
        .0
    }

    /// A durable physical intent permits exactly one metered chat request.
    pub(super) fn stream_metered_chat_once(
        &self,
        request: &ProviderRequest,
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.stream_metered_chat_with_stats(request, cancel).0
    }

    /// Execute one metered chat request and report whether transport was entered.
    pub fn stream_metered_chat_with_stats(
        &self,
        request: &ProviderRequest,
        cancel: &CancelToken,
    ) -> (ProviderOutcome, u32) {
        self.stream_with_policy(
            request,
            &mut |_| {},
            cancel,
            Some(Protocol::OpenAi),
            None,
            None,
            None,
            false,
            GeminiExplicitCacheRegistry::global(),
        )
    }

    pub(super) fn stream_metered_chat_with_cap(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
    ) -> (ProviderOutcome, u32) {
        self.stream_with_policy(
            request,
            on_item,
            cancel,
            Some(Protocol::OpenAi),
            Some(output_cap),
            None,
            None,
            false,
            GeminiExplicitCacheRegistry::global(),
        )
    }

    /// Execute exactly one OpenAI Chat exchange and retain its billing evidence.
    /// The caller must commit the physical request's wallet authorization first.
    pub fn stream_metered_chat_with_evidence(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        self.metered_exchange(Protocol::OpenAi, request, on_item, cancel, output_cap, None)
    }

    /// Bind the wallet immediately after the exact exchange has been sealed.
    /// A refused admission stops the physical call before entering transport.
    pub fn stream_authorized_metered_chat(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
        authorize: &mut dyn FnMut() -> Result<(), String>,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        self.metered_exchange(
            Protocol::OpenAi,
            request,
            on_item,
            cancel,
            output_cap,
            Some(authorize),
        )
    }

    fn metered_exchange(
        &self,
        protocol: Protocol,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
        authorize: Option<&mut dyn FnMut() -> Result<(), String>>,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        let mut evidence = MeteredChatEvidence::default();
        if output_cap == 0 {
            return (
                ProviderOutcome::Internal {
                    detail: "Metered chat requires a positive output budget".into(),
                },
                evidence,
            );
        }
        let (outcome, _) = self.stream_with_policy(
            request,
            on_item,
            cancel,
            Some(protocol),
            Some(output_cap),
            Some(MeteredChatDispatch {
                evidence: &mut evidence,
                authorize,
            }),
            None,
            false,
            GeminiExplicitCacheRegistry::global(),
        );
        (outcome, evidence)
    }

    fn build_llm_audit_record(
        &self,
        request: &ProviderRequest,
        target: &WireEndpointTarget,
        attempt_trace: &str,
        attempt: u32,
        outcome: &ProviderOutcome,
        elapsed_ms: Option<u64>,
        first_token_ms: Option<u64>,
    ) -> tofu_core_utils::llm_audit::LlmAuditRecord {
        use tofu_core_utils::llm_audit::{
            classify_http_error_kind, extract_endpoint_host, populate_usage_from_json,
            LlmAuditRecord,
        };
        let mut rec = LlmAuditRecord {
            ts: current_unix_ms() as i64,
            owner_user_id: self.owner_user_id,
            trace_id: attempt_trace.to_owned(),
            lineage: self.lineage.clone(),
            provider_id: target.provider_id.clone(),
            subscription_provider: target.subscription_provider.clone(),
            credential_id: target.credential_id.clone(),
            account_id: target.account_id.clone(),
            logical_model: request.model.clone(),
            wire_model: target.wire_model_id.clone(),
            protocol: target.protocol.name().to_owned(),
            endpoint_host: extract_endpoint_host(&target.base_url),
            round: request.round,
            attempt,
            elapsed_ms,
            first_token_ms,
            ..LlmAuditRecord::default()
        };
        match outcome {
            ProviderOutcome::Completed { usage, .. } => {
                rec.status = "ok".to_owned();
                rec.http_status = Some(200);
                populate_usage_from_json(&mut rec, &request.model, usage);
            }
            ProviderOutcome::HttpError { status, detail, .. } => {
                rec.status = "http_error".to_owned();
                rec.http_status = Some(*status);
                rec.error_kind = classify_http_error_kind(*status, detail).to_owned();
            }
            ProviderOutcome::Dropped { .. } => {
                rec.status = "dropped".to_owned();
                rec.error_kind = "network".to_owned();
            }
            ProviderOutcome::Cancelled { .. } => {
                rec.status = "cancelled".to_owned();
                rec.error_kind = "cancelled".to_owned();
            }
            ProviderOutcome::Internal { .. } => {
                rec.status = "internal_error".to_owned();
                rec.error_kind = "internal".to_owned();
            }
            ProviderOutcome::RouteUnavailable { .. } => {
                rec.status = "route_unavailable".to_owned();
                rec.error_kind = "route_unavailable".to_owned();
            }
            ProviderOutcome::ContentFilter { .. } => {
                rec.status = "content_filter".to_owned();
                rec.error_kind = "content_filter".to_owned();
            }
            ProviderOutcome::ContextOverflow { .. } => {
                rec.status = "context_overflow".to_owned();
                rec.error_kind = "context_overflow".to_owned();
            }
        }
        rec
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_llm_audit(
        &self,
        request: &ProviderRequest,
        target: &WireEndpointTarget,
        attempt_trace: &str,
        attempt: u32,
        outcome: &ProviderOutcome,
        elapsed_ms: Option<u64>,
        first_token_ms: Option<u64>,
    ) {
        if tofu_core_utils::llm_audit::configured_logs_dir().is_none() {
            return;
        }
        let rec = self.build_llm_audit_record(
            request,
            target,
            attempt_trace,
            attempt,
            outcome,
            elapsed_ms,
            first_token_ms,
        );
        let _ = tofu_core_utils::llm_audit::record(rec);
    }

    #[allow(clippy::too_many_arguments)]
    fn stream_with_policy(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        metered_protocol: Option<Protocol>,
        output_cap: Option<u64>,
        mut dispatch: Option<MeteredChatDispatch<'_, '_>>,
        mut fact_input: Option<&mut super::ports::WorkingFactWireInput<'_>>,
        retry_complete_empty_stop: bool,
        gemini_cache: &GeminiExplicitCacheRegistry,
    ) -> (ProviderOutcome, u32) {
        let lazy_targets_owned: Vec<WireEndpointTarget>;
        let targets: &[WireEndpointTarget] =
            match self.routes.get(&request.model).filter(|v| !v.is_empty()) {
                Some(v) => v.as_slice(),
                None => match self
                    .lazy_fallback_routes
                    .as_ref()
                    .and_then(|lazy| lazy.resolve_targets(&request.model))
                    .filter(|v| !v.is_empty())
                {
                    Some(v) => {
                        lazy_targets_owned = v;
                        lazy_targets_owned.as_slice()
                    }
                    None => {
                        return (
                            ProviderOutcome::Internal {
                                detail: format!(
                                    "undeclared model {:?} refused by resident provider route",
                                    request.model
                                ),
                            },
                            0,
                        );
                    }
                },
            };
        let (max_total, max_passes) = if metered_protocol.is_some() {
            (1, 0)
        } else {
            (
                self.retry.max_total_attempts.max(1),
                self.retry.max_retries_per_endpoint,
            )
        };
        let lineage_model_key = if self.lineage.is_empty() {
            String::new()
        } else {
            format!("{}|{}", self.lineage, request.model)
        };
        let mut total_attempts: u32 = 0;
        let mut last_outcome: Option<ProviderOutcome> = None;
        let mut failed_sources: Vec<Value> = Vec::new();
        let mut skipped_endpoint_keys: HashSet<String> = HashSet::new();
        // Set once the ChatGPT-account Codex endpoint rejects this model as not
        // in its accessible catalog: sibling accounts on the same provider
        // share that catalog, so skip them without issuing redundant 400s.
        let mut codex_chatgpt_model_unsupported = false;
        let mut first_failed_provider: Option<(String, &'static str)> = None;
        let max_backoff_secs = self.retry.max_backoff.as_secs();
        let max_backoff_ms = u64::try_from(self.retry.max_backoff.as_millis()).unwrap_or(u64::MAX);

        if let Some(ref cb) = self.circuit_breaker {
            if !cb.has_available_target_for_owner(self.owner_user_id, targets) {
                let now_ms = cb.now_ms();
                let all_exceed_exact_backoff = targets.iter().all(|t| {
                    cb.target_open_until_for_owner(self.owner_user_id, t)
                        .is_some_and(|(reset_ms, is_exact, is_quota, _)| {
                            is_quota
                                || (is_exact && reset_ms.saturating_sub(now_ms) > max_backoff_ms)
                        })
                });
                if self.has_healthy_alternate_model(&request.model) || all_exceed_exact_backoff {
                    if let Some(detail_json) = build_all_open_error_detail(
                        &request.model,
                        targets,
                        cb,
                        self.owner_user_id,
                        now_ms,
                    ) {
                        return (
                            ProviderOutcome::HttpError {
                                status: 429,
                                partial_text: String::new(),
                                detail: detail_json,
                            },
                            total_attempts,
                        );
                    }
                }
            }
        }

        for pass in 0..=max_passes {
            let mut pass_retry_after: Option<u64> = None;
            let mut had_transient = false;
            let mut had_rate_limit_or_overload = false;
            let mut pass_all_have_long_reset = true;
            let mut pass_saw_transient = false;
            let candidate_targets: Vec<&WireEndpointTarget> = match &self.circuit_breaker {
                Some(cb) => cb.select_available_for_lineage_for_owner(
                    self.owner_user_id,
                    targets,
                    &lineage_model_key,
                ),
                None => targets.iter().collect(),
            }
            .into_iter()
            .filter(|t| !skipped_endpoint_keys.contains(&t.endpoint_key()))
            .collect();
            if candidate_targets.is_empty() {
                if let Some(ref cb) = self.circuit_breaker {
                    let now_ms = cb.now_ms();
                    if let Some(detail_json) = build_all_open_error_detail(
                        &request.model,
                        targets,
                        cb,
                        self.owner_user_id,
                        now_ms,
                    ) {
                        return (
                            ProviderOutcome::HttpError {
                                status: 429,
                                partial_text: String::new(),
                                detail: detail_json,
                            },
                            total_attempts,
                        );
                    }
                }
                break;
            }
            let total_candidates = candidate_targets.len();

            for (cand_idx, base_target) in candidate_targets.into_iter().enumerate() {
                if cancel.is_cancelled() {
                    return (
                        ProviderOutcome::Cancelled {
                            partial_text: String::new(),
                        },
                        total_attempts,
                    );
                }
                if codex_chatgpt_model_unsupported && is_codex_chatgpt_account_endpoint(base_target)
                {
                    skipped_endpoint_keys.insert(base_target.endpoint_key());
                    continue;
                }
                if total_attempts >= max_total {
                    break;
                }
                total_attempts += 1;

                let mut omit_tools = false;
                let mut fold_system = false;
                let mut omit_stream_options = false;
                let mut omit_prompt_cache_key = false;
                let mut omit_encrypted_reasoning = false;
                let mut omit_meta_images = false;
                let mut geo_healed = false;
                let mut skip_gemini_explicit_cache = false;
                let mut refreshed_401 = false;
                let mut refreshed_target: Option<WireEndpointTarget> = None;
                loop {
                    if cancel.is_cancelled() {
                        return (
                            ProviderOutcome::Cancelled {
                                partial_text: String::new(),
                            },
                            total_attempts,
                        );
                    }
                    let target = refreshed_target.as_ref().unwrap_or(base_target);
                    let mut prepared = match self.prepare_for_target(
                        request,
                        target,
                        metered_protocol,
                        output_cap,
                        omit_tools,
                        fold_system,
                        omit_stream_options,
                        omit_encrypted_reasoning,
                        omit_meta_images,
                        omit_prompt_cache_key,
                    ) {
                        Ok(p) => p,
                        Err(detail) => {
                            last_outcome = Some(ProviderOutcome::Internal { detail });
                            break;
                        }
                    };
                    let mut admitted_facts = false;
                    if let Some(input) = fact_input.as_mut() {
                        admitted_facts =
                            contains_system_section(&prepared.sealed.payload, input.content)
                                && (input.admit)();
                        if !admitted_facts {
                            let base = input.without_section(request);
                            prepared = match self.prepare_for_target(
                                &base,
                                target,
                                metered_protocol,
                                output_cap,
                                omit_tools,
                                fold_system,
                                omit_stream_options,
                                omit_encrypted_reasoning,
                                omit_meta_images,
                                omit_prompt_cache_key,
                            ) {
                                Ok(p) => p,
                                Err(detail) => {
                                    last_outcome = Some(ProviderOutcome::Internal { detail });
                                    break;
                                }
                            };
                        }
                    }

                    let attempt_trace = if total_attempts == 1
                        && !omit_tools
                        && !fold_system
                        && !omit_stream_options
                        && !omit_prompt_cache_key
                        && !omit_encrypted_reasoning
                        && !omit_meta_images
                        && !geo_healed
                        && !skip_gemini_explicit_cache
                        && !refreshed_401
                    {
                        self.trace_id.clone()
                    } else {
                        format!(
                            "{}-a{}{}{}{}{}{}{}{}{}{}",
                            self.trace_id,
                            total_attempts,
                            if omit_tools { "-notools" } else { "" },
                            if fold_system { "-nosys" } else { "" },
                            if omit_stream_options {
                                "-nostreamopts"
                            } else {
                                ""
                            },
                            if omit_prompt_cache_key {
                                "-nopcache"
                            } else {
                                ""
                            },
                            if omit_encrypted_reasoning {
                                "-noenc"
                            } else {
                                ""
                            },
                            if omit_meta_images { "-noimg" } else { "" },
                            if geo_healed { "-geo" } else { "" },
                            if skip_gemini_explicit_cache {
                                "-nogcache"
                            } else {
                                ""
                            },
                            if refreshed_401 { "-reauth" } else { "" }
                        )
                    };
                    let active_gemini_cache_key =
                        if metered_protocol.is_none() && !skip_gemini_explicit_cache {
                            self.maybe_apply_gemini_explicit_cache(
                                request,
                                target,
                                &mut prepared,
                                &attempt_trace,
                                cancel,
                                gemini_cache,
                            )
                        } else {
                            None
                        };
                    if cancel.is_cancelled() {
                        return (
                            ProviderOutcome::Cancelled {
                                partial_text: String::new(),
                            },
                            total_attempts,
                        );
                    }
                    let ep_key = target.endpoint_key();
                    if let Some(dispatch) = dispatch.as_mut() {
                        if let Some(authorize) = dispatch.authorize.as_mut() {
                            if let Err(detail) = authorize() {
                                return (ProviderOutcome::Internal { detail }, total_attempts);
                            }
                        }
                        dispatch.evidence.entered_transport = true;
                    }

                    let stream_started = Instant::now();
                    match self
                        .transport
                        .open_stream(&prepared.sealed, &attempt_trace, cancel)
                    {
                        Err(TransportFailure::Cancelled) => {
                            let outcome = ProviderOutcome::Cancelled {
                                partial_text: String::new(),
                            };
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &outcome,
                                Some(stream_started.elapsed().as_millis() as u64),
                                None,
                            );
                            return (outcome, total_attempts);
                        }
                        Err(TransportFailure::Internal(detail)) => {
                            let outcome = ProviderOutcome::Internal { detail };
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &outcome,
                                Some(stream_started.elapsed().as_millis() as u64),
                                None,
                            );
                            return (outcome, total_attempts);
                        }
                        Err(TransportFailure::NotDelivered(detail)) => {
                            // Provably not delivered: no request bytes were sent,
                            // or the body/END_STREAM was not completed. Safe to
                            // replay on a fresh connection/route within the
                            // bounded budget.
                            if let Some(ref cb) = self.circuit_breaker {
                                cb.record_transient_failure_for_owner(self.owner_user_id, &ep_key);
                            }
                            had_transient = true;
                            pass_saw_transient = true;
                            pass_all_have_long_reset = false;
                            let outcome = ProviderOutcome::Dropped {
                                partial_text: String::new(),
                                detail,
                            };
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &outcome,
                                Some(stream_started.elapsed().as_millis() as u64),
                                None,
                            );
                            last_outcome = Some(outcome);
                            break;
                        }
                        Err(TransportFailure::DeliveryUnknown(detail)) => {
                            // Request body was fully sent but no response head
                            // arrived. The upstream may have processed/billed it;
                            // automatic replay risks double-charge. Surface the
                            // ambiguity to the caller (no blind replay).
                            let outcome = ProviderOutcome::Dropped {
                                partial_text: String::new(),
                                detail: delivery_unknown_outcome_detail(detail),
                            };
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &outcome,
                                Some(stream_started.elapsed().as_millis() as u64),
                                None,
                            );
                            return (outcome, total_attempts);
                        }
                        Err(TransportFailure::RouteUnavailable(reason)) => {
                            // Pre-dispatch availability failure: retryable without
                            // treating the request as delivered or marking the
                            // provider endpoint itself unhealthy.
                            had_transient = true;
                            pass_saw_transient = true;
                            pass_all_have_long_reset = false;
                            let outcome = ProviderOutcome::RouteUnavailable { reason };
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &outcome,
                                Some(stream_started.elapsed().as_millis() as u64),
                                None,
                            );
                            last_outcome = Some(outcome);
                            break;
                        }
                        Ok(stream) => {
                            let header_retry_after = stream.retry_after_secs;
                            let response_meta = stream.response_meta.clone();
                            let mut emitted_any = false;
                            let mut first_token_ms: Option<u64> = None;
                            let mut report = stream_decode(
                                &prepared,
                                stream,
                                &attempt_trace,
                                &mut |item| {
                                    if first_token_ms.is_none()
                                        && matches!(
                                            item,
                                            StreamItem::Text(_)
                                                | StreamItem::Thinking(_)
                                                | StreamItem::ToolCall(_)
                                        )
                                    {
                                        first_token_ms =
                                            Some(stream_started.elapsed().as_millis() as u64);
                                    }
                                    emitted_any = true;
                                    on_item(item);
                                },
                                cancel,
                            );
                            let stream_elapsed_ms = stream_started.elapsed().as_millis() as u64;
                            self.emit_llm_audit(
                                request,
                                target,
                                &attempt_trace,
                                total_attempts,
                                &report.outcome,
                                Some(stream_elapsed_ms),
                                first_token_ms,
                            );
                            if let Some(dispatch) = dispatch.as_mut() {
                                dispatch.evidence.usage = match metered_protocol {
                                    Some(Protocol::OpenAi) => {
                                        report.verified_openai_chat_usage(prepared.protocol)
                                    }
                                    Some(Protocol::Anthropic) => {
                                        report.verified_anthropic_messages_usage(&prepared.model)
                                    }
                                    _ => None,
                                };
                            }
                            if retry_complete_empty_stop
                                && prepared.protocol == Protocol::OpenAi
                                && matches!(report.outcome, ProviderOutcome::Dropped { .. })
                                && report.response.failure.is_none()
                            {
                                if let Some(Ok(StreamOutcome::Finished(done))) = &report.parsed {
                                    // Only a clean Chat stream with an explicit END and no
                                    // authoring content enters the Session's empty-stop counter.
                                    if done.state == "empty_response"
                                        && done.saw_done
                                        && done.saw_finish_reason
                                        && done
                                            .message
                                            .keys()
                                            .all(|key| matches!(key.as_str(), "role" | "content"))
                                    {
                                        let mut usage_val = Value::Object(done.usage.clone());
                                        stamp_dispatch_usage_metadata(
                                            &mut usage_val,
                                            target,
                                            &attempt_trace,
                                            stream_elapsed_ms,
                                            first_token_ms,
                                        );
                                        return (
                                            ProviderOutcome::Completed {
                                                text: String::new(),
                                                tool_calls: Vec::new(),
                                                finish_reason: "stop".to_owned(),
                                                reasoning_blocks: Vec::new(),
                                                usage: usage_val,
                                            },
                                            total_attempts,
                                        );
                                    }
                                }
                            }
                            match &report.outcome {
                                // Do not replay a provider's explicit geographic restriction
                                // on a sibling credential or hand it to connection recovery.
                                ProviderOutcome::HttpError { status, detail, .. }
                                    if is_region_restriction(*status, detail) =>
                                {
                                    return (report.outcome, total_attempts);
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    ..
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 401
                                    && !refreshed_401
                                    && self.oauth_manager.is_some()
                                    && target.oauth_context.is_some() =>
                                {
                                    refreshed_401 = true;
                                    let mgr = self.oauth_manager.as_ref().expect("checked");
                                    let oauth_ctx = target.oauth_context.as_ref().expect("checked");
                                    let failed_token = target.bearer_token();
                                    match mgr.force_refresh_access_token(
                                        oauth_ctx.owner_user_id,
                                        &oauth_ctx.tenant_id,
                                        &oauth_ctx.secret_reference,
                                        oauth_ctx.provider_kind,
                                        &failed_token,
                                    ) {
                                        Ok(fresh) => {
                                            refreshed_target =
                                                Some(target.with_refreshed_oauth_token(&fresh));
                                            continue;
                                        }
                                        Err(err) => {
                                            if let Some(ref cb) = self.circuit_breaker {
                                                cb.record_transient_failure_for_owner(
                                                    self.owner_user_id,
                                                    &ep_key,
                                                );
                                            }
                                            let revoked_outcome = ProviderOutcome::HttpError {
                                                status: 401,
                                                partial_text: String::new(),
                                                detail: err.detail,
                                            };
                                            let has_sibling = cand_idx + 1 < total_candidates;
                                            if err.kind == RouteResolveErrorKind::CredentialRevoked
                                                && has_sibling
                                            {
                                                last_outcome = Some(revoked_outcome);
                                                break;
                                            }
                                            return (revoked_outcome, total_attempts);
                                        }
                                    }
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !omit_encrypted_reasoning
                                    && target.protocol == Protocol::Responses
                                    && is_invalid_encrypted_content_error(detail) =>
                                {
                                    omit_encrypted_reasoning = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    ..
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && matches!(*status, 400 | 404)
                                    && active_gemini_cache_key.is_some() =>
                                {
                                    if let Some(cache_key) = active_gemini_cache_key.as_deref() {
                                        gemini_cache.evict(cache_key);
                                    }
                                    skip_gemini_explicit_cache = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !omit_stream_options
                                    && target.protocol == Protocol::OpenAi
                                    && is_stream_options_unsupported_error(detail) =>
                                {
                                    omit_stream_options = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !omit_prompt_cache_key
                                    && matches!(
                                        target.protocol,
                                        Protocol::OpenAi | Protocol::Responses
                                    )
                                    && self.request_may_carry_prompt_cache_key(target)
                                    && is_prompt_cache_key_unsupported_error(detail) =>
                                {
                                    omit_prompt_cache_key = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !omit_tools
                                    && request.allow_tools
                                    && self.tools.as_ref().is_some_and(|t| !t.is_empty())
                                    && is_function_calling_unsupported_error(detail) =>
                                {
                                    omit_tools = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !fold_system
                                    && request
                                        .messages
                                        .iter()
                                        .any(|m| m.role == super::types::Role::System)
                                    && is_developer_instruction_unsupported_error(detail) =>
                                {
                                    fold_system = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && *status == 400
                                    && !omit_meta_images
                                    && request
                                        .messages
                                        .iter()
                                        .any(|m| m.is_meta && !m.images.is_empty())
                                    && is_vision_unsupported_error(detail) =>
                                {
                                    omit_meta_images = true;
                                    continue;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && !geo_healed
                                    && is_geo_blocked_http_error(*status, detail) =>
                                {
                                    geo_healed = true;
                                    if self.transport.heal_geo_blocked(&prepared.sealed.url) {
                                        continue;
                                    }
                                    if cand_idx + 1 < total_candidates || !failed_sources.is_empty()
                                    {
                                        let now_ms = self
                                            .circuit_breaker
                                            .as_ref()
                                            .map(|cb| cb.now_ms())
                                            .unwrap_or_else(current_unix_ms);
                                        failed_sources.push(build_failed_source_entry(
                                            target,
                                            *status,
                                            "geo_blocked",
                                            now_ms,
                                            None,
                                        ));
                                        if first_failed_provider.is_none() {
                                            first_failed_provider =
                                                Some((target_source_label(target), "geo_blocked"));
                                        }
                                        skipped_endpoint_keys.insert(ep_key);
                                        last_outcome = Some(report.outcome);
                                        break;
                                    }
                                    return (report.outcome, total_attempts);
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && (is_quota_exhausted_http_error(*status, detail)
                                        || (*status == 429
                                            && response_meta.quota.as_ref().is_some_and(
                                                |q| {
                                                    !q.has_credits_override
                                                        && q.exhausted_reset_at_ms.is_some()
                                                },
                                            ))) =>
                                {
                                    let now_ms = self
                                        .circuit_breaker
                                        .as_ref()
                                        .map(|cb| cb.now_ms())
                                        .unwrap_or_else(current_unix_ms);
                                    let exact_reset_ms = resolve_exact_reset_at_ms(
                                        header_retry_after,
                                        &response_meta,
                                        detail,
                                        now_ms,
                                    );
                                    let recorded_reset_ms =
                                        if let Some(ref cb) = self.circuit_breaker {
                                            Some(cb.record_quota_exhausted(
                                                self.owner_user_id,
                                                target,
                                                exact_reset_ms,
                                                detail,
                                                response_meta.quota.clone(),
                                            ))
                                        } else {
                                            exact_reset_ms
                                        };
                                    failed_sources.push(build_failed_source_entry(
                                        target,
                                        *status,
                                        "quota",
                                        now_ms,
                                        recorded_reset_ms,
                                    ));
                                    if first_failed_provider.is_none() {
                                        first_failed_provider =
                                            Some((target_source_label(target), "quota"));
                                    }
                                    // Do NOT set `had_transient = true`: never retry a
                                    // quota-exhausted endpoint on pass 1..N; immediately
                                    // advance to the next healthy sibling credential/provider
                                    // in the same pass, or fail fast to cross-model failover.
                                    last_outcome = Some(report.outcome);
                                    break;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && is_transient_http_status(*status) =>
                                {
                                    let now_ms = self
                                        .circuit_breaker
                                        .as_ref()
                                        .map(|cb| cb.now_ms())
                                        .unwrap_or_else(current_unix_ms);
                                    if matches!(*status, 429 | 529) {
                                        had_rate_limit_or_overload = true;
                                        let exact_reset_ms = resolve_exact_reset_at_ms(
                                            header_retry_after,
                                            &response_meta,
                                            detail,
                                            now_ms,
                                        );
                                        if let Some(ref cb) = self.circuit_breaker {
                                            cb.record_rate_limit_for_owner(
                                                self.owner_user_id,
                                                &ep_key,
                                                exact_reset_ms,
                                                response_meta.quota.clone(),
                                            );
                                        }
                                        let delta_secs = exact_reset_ms
                                            .map(|reset_ms| {
                                                reset_ms.saturating_sub(now_ms).div_ceil(1000)
                                            })
                                            .or(header_retry_after);
                                        if let Some(secs) = delta_secs {
                                            pass_retry_after = Some(
                                                pass_retry_after.map_or(secs, |p| p.min(secs)),
                                            );
                                        }
                                        if !delta_secs.is_some_and(|s| s > max_backoff_secs) {
                                            pass_all_have_long_reset = false;
                                        }
                                        let kind = if *status == 429 {
                                            "ratelimit"
                                        } else {
                                            "overloaded"
                                        };
                                        failed_sources.push(build_failed_source_entry(
                                            target,
                                            *status,
                                            kind,
                                            now_ms,
                                            exact_reset_ms,
                                        ));
                                        if first_failed_provider.is_none() {
                                            first_failed_provider =
                                                Some((target_source_label(target), kind));
                                        }
                                    } else {
                                        pass_all_have_long_reset = false;
                                        if let Some(ref cb) = self.circuit_breaker {
                                            cb.record_transient_failure_for_owner(
                                                self.owner_user_id,
                                                &ep_key,
                                            );
                                        }
                                        if let Some(secs) = header_retry_after {
                                            pass_retry_after = Some(
                                                pass_retry_after
                                                    .map_or(secs, |prev| prev.min(secs)),
                                            );
                                        }
                                    }
                                    had_transient = true;
                                    pass_saw_transient = true;
                                    last_outcome = Some(report.outcome);
                                    break;
                                }
                                ProviderOutcome::Completed { .. } => {
                                    if let Some(input) = fact_input.as_mut() {
                                        input.returned = admitted_facts;
                                    }
                                    let bind_sticky = !target.account_id.is_empty()
                                        || !target.subscription_provider.is_empty();
                                    let projected_quota =
                                        if let Some(ref cb) = self.circuit_breaker {
                                            cb.record_target_success_with_telemetry_for_owner(
                                                self.owner_user_id,
                                                target,
                                                &self.lineage,
                                                &lineage_model_key,
                                                bind_sticky,
                                                &response_meta,
                                            )
                                        } else {
                                            response_meta.quota.as_ref().and_then(|q| {
                                                project_subscription_quota_json(q, None)
                                            })
                                        };
                                    if let ProviderOutcome::Completed { ref mut usage, .. } =
                                        report.outcome
                                    {
                                        stamp_dispatch_usage_metadata(
                                            usage,
                                            target,
                                            &attempt_trace,
                                            stream_elapsed_ms,
                                            first_token_ms,
                                        );
                                        if let Some(quota_val) = projected_quota {
                                            if let Some(map) = usage.as_object_mut() {
                                                map.insert(
                                                    "_subscription_quota".to_owned(),
                                                    quota_val,
                                                );
                                            }
                                        }
                                        if let Some((ref from_provider, reason)) =
                                            first_failed_provider
                                        {
                                            let to_provider = target_source_label(target);
                                            if !from_provider.is_empty() || !to_provider.is_empty()
                                            {
                                                if let Some(dispatch) = usage
                                                    .get_mut("_dispatch")
                                                    .and_then(Value::as_object_mut)
                                                {
                                                    dispatch.insert(
                                                        "provider_failover".to_owned(),
                                                        json!({
                                                            "from_provider": from_provider,
                                                            "to_provider": to_provider,
                                                            "reason": reason,
                                                        }),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    return (report.outcome, total_attempts);
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if metered_protocol.is_none()
                                    && self.transport.allows_response_retry()
                                    && !emitted_any
                                    && partial_text.is_empty()
                                    && (matches!(*status, 401 | 403 | 404)
                                        || (matches!(*status, 400 | 422)
                                            && is_model_not_found_detail(detail))
                                        || is_geo_blocked_http_error(*status, detail))
                                    && (cand_idx + 1 < total_candidates
                                        || !failed_sources.is_empty()) =>
                                {
                                    let now_ms = self
                                        .circuit_breaker
                                        .as_ref()
                                        .map(|cb| cb.now_ms())
                                        .unwrap_or_else(current_unix_ms);
                                    let skip_kind = if is_geo_blocked_http_error(*status, detail) {
                                        "geo_blocked"
                                    } else if *status == 404 || is_model_not_found_detail(detail) {
                                        "not_found"
                                    } else if *status == 401 {
                                        "unauthorized"
                                    } else {
                                        "permission"
                                    };
                                    if is_codex_chatgpt_account_unsupported_detail(detail)
                                        && is_codex_chatgpt_account_endpoint(target)
                                    {
                                        codex_chatgpt_model_unsupported = true;
                                    }
                                    failed_sources.push(build_failed_source_entry(
                                        target, *status, skip_kind, now_ms, None,
                                    ));
                                    if first_failed_provider.is_none() {
                                        first_failed_provider =
                                            Some((target_source_label(target), skip_kind));
                                    }
                                    skipped_endpoint_keys.insert(ep_key);
                                    last_outcome = Some(report.outcome);
                                    break;
                                }
                                ProviderOutcome::HttpError {
                                    status,
                                    partial_text,
                                    detail,
                                } if !emitted_any
                                    && partial_text.is_empty()
                                    && !failed_sources.is_empty() =>
                                {
                                    let now_ms = self
                                        .circuit_breaker
                                        .as_ref()
                                        .map(|cb| cb.now_ms())
                                        .unwrap_or_else(current_unix_ms);
                                    let skip_kind = if matches!(*status, 400 | 422) {
                                        "bad_request"
                                    } else {
                                        "http_error"
                                    };
                                    failed_sources.push(build_failed_source_entry(
                                        target, *status, skip_kind, now_ms, None,
                                    ));
                                    return (
                                        ProviderOutcome::HttpError {
                                            status: *status,
                                            partial_text: String::new(),
                                            detail: enrich_multi_source_error_detail(
                                                *status,
                                                &request.model,
                                                detail,
                                                &failed_sources,
                                            ),
                                        },
                                        total_attempts,
                                    );
                                }
                                _ => return (report.outcome, total_attempts),
                            }
                        }
                    }
                }
            }

            if !had_transient || pass >= max_passes || total_attempts >= max_total {
                break;
            }
            // Never sleep/backoff on a rate-limited/overloaded model when
            // another healthy fallback model is ready in `self.routes` — return
            // immediately (0 ms) so `session.rs` switches sources at once.
            if had_rate_limit_or_overload && self.has_healthy_alternate_model(&request.model) {
                break;
            }
            // Also fail fast in 0 ms when every tried target explicitly
            // declared an upstream reset strictly beyond `retry.max_backoff`
            // (sleeping `max_backoff` would only poke a still-locked endpoint).
            if pass_saw_transient && pass_all_have_long_reset {
                break;
            }
            let backoff = self.retry.backoff_for_retry(pass, pass_retry_after);
            if !self.sleep(backoff, cancel) {
                return (
                    ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    },
                    total_attempts,
                );
            }
        }

        let final_outcome = match last_outcome {
            Some(ProviderOutcome::HttpError {
                status,
                partial_text,
                detail,
            }) if !failed_sources.is_empty()
                && (matches!(status, 402 | 429 | 529)
                    || is_quota_exhausted_http_error(status, &detail)) =>
            {
                ProviderOutcome::HttpError {
                    status,
                    partial_text,
                    detail: enrich_rate_limit_error_detail(
                        status,
                        &request.model,
                        &detail,
                        &failed_sources,
                    ),
                }
            }
            Some(ProviderOutcome::HttpError {
                status,
                partial_text,
                detail,
            }) if !failed_sources.is_empty() => ProviderOutcome::HttpError {
                status,
                partial_text,
                detail: enrich_multi_source_error_detail(
                    status,
                    &request.model,
                    &detail,
                    &failed_sources,
                ),
            },
            Some(other) => other,
            None => ProviderOutcome::Internal {
                detail: "provider retry budget exhausted without outcome".into(),
            },
        };
        (final_outcome, total_attempts)
    }
}

fn stamp_dispatch_usage_metadata(
    usage: &mut Value,
    target: &WireEndpointTarget,
    trace_id: &str,
    stream_elapsed_ms: u64,
    first_token_ms: Option<u64>,
) {
    if !usage.is_object() {
        *usage = Value::Object(serde_json::Map::new());
    }
    let Some(map) = usage.as_object_mut() else {
        return;
    };
    map.entry("stream_elapsed_ms".to_owned())
        .or_insert_with(|| json!(stream_elapsed_ms));
    if let Some(ttft_ms) = first_token_ms {
        map.entry("ttft_ms".to_owned())
            .or_insert_with(|| json!(ttft_ms));
    }
    if !trace_id.is_empty() {
        map.entry("trace_id".to_owned())
            .or_insert_with(|| json!(trace_id));
    }
    let mut dispatch = map
        .get("_dispatch")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !target.wire_model_id.is_empty() {
        dispatch
            .entry("model".to_owned())
            .or_insert_with(|| json!(target.wire_model_id));
    }
    dispatch
        .entry("protocol".to_owned())
        .or_insert_with(|| json!(target.protocol.name()));
    if !target.provider_id.is_empty() {
        dispatch
            .entry("provider_id".to_owned())
            .or_insert_with(|| json!(target.provider_id));
    }
    if !target.credential_id.is_empty() {
        dispatch
            .entry("key".to_owned())
            .or_insert_with(|| json!(target.credential_id));
    }
    if !target.key_tail.is_empty() {
        dispatch
            .entry("key_tail".to_owned())
            .or_insert_with(|| json!(target.key_tail));
    }
    if !target.subscription_provider.is_empty() {
        dispatch
            .entry("subscription_provider".to_owned())
            .or_insert_with(|| json!(target.subscription_provider));
    }
    if !target.account_id.is_empty() {
        dispatch
            .entry("account_id".to_owned())
            .or_insert_with(|| json!(target.account_id));
    }
    if !target.account_label.is_empty() {
        dispatch
            .entry("account_label".to_owned())
            .or_insert_with(|| json!(target.account_label));
    }
    if !dispatch.is_empty() {
        map.insert("_dispatch".to_owned(), Value::Object(dispatch));
    }
}

fn codex_lineage_uuid(lineage: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("tofu-codex-session:{lineage}").as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn fresh_request_uuid() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    use sha2::{Digest, Sha256};
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut b = [0u8; 16];
    #[cfg(unix)]
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .is_ok();
    #[cfg(not(unix))]
    let filled = false;
    if !filled {
        let digest =
            Sha256::digest(format!("tofu-req:{now_ns}:{seq}:{}", std::process::id()).as_bytes());
        b.copy_from_slice(&digest[..16]);
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn project_subscription_quota_json(
    current: &UpstreamQuotaSnapshot,
    previous: Option<&UpstreamQuotaSnapshot>,
) -> Option<Value> {
    let build_win = |win: &UpstreamQuotaWindow, prev: Option<&UpstreamQuotaWindow>| -> Value {
        let used = win.used_percent.clamp(0.0, 100.0);
        let remaining = (100.0 - used).clamp(0.0, 100.0);
        let mut obj = serde_json::Map::new();
        if let Some(mins) = win.window_minutes {
            obj.insert("window_minutes".to_owned(), json!(mins));
        }
        obj.insert("used_percent".to_owned(), json!(used));
        obj.insert("remaining_percent".to_owned(), json!(remaining));
        if let Some(reset_ms) = win.reset_at_ms {
            obj.insert("reset_at_ms".to_owned(), json!(reset_ms));
        }
        if let Some(p) = prev {
            let delta = (used - p.used_percent).max(0.0);
            obj.insert("has_previous_snapshot".to_owned(), json!(true));
            obj.insert("observed_delta_percent".to_owned(), json!(delta));
        }
        Value::Object(obj)
    };
    let mut out = serde_json::Map::new();
    if let Some(ref pri) = current.primary {
        out.insert(
            "primary".to_owned(),
            build_win(pri, previous.and_then(|p| p.primary.as_ref())),
        );
    }
    if let Some(ref sec) = current.secondary {
        out.insert(
            "secondary".to_owned(),
            build_win(sec, previous.and_then(|p| p.secondary.as_ref())),
        );
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

fn is_invalid_encrypted_content_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("encrypted_content")
        || lower.contains("invalid_encrypted")
        || (lower.contains("reasoning") && lower.contains("decrypt"))
}

fn is_stream_options_unsupported_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("stream_options")
        && (lower.contains("unsupported")
            || lower.contains("unknown")
            || lower.contains("unrecognized")
            || lower.contains("not allowed")
            || lower.contains("invalid")
            || lower.contains("extra_forbidden"))
}

fn is_prompt_cache_key_unsupported_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("prompt_cache_key")
        && (lower.contains("unsupported")
            || lower.contains("unknown")
            || lower.contains("unrecognized")
            || lower.contains("not allowed")
            || lower.contains("not permitted")
            || lower.contains("not supported")
            || lower.contains("unexpected")
            || lower.contains("invalid")
            || lower.contains("extra_forbidden"))
}

fn is_function_calling_unsupported_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("function calling is not enabled")
        || lower.contains("does not support tools")
        || lower.contains("does not support function")
        || lower.contains("tool use is not supported")
        || lower.contains("tools is not supported")
        || lower.contains("tools are not supported")
}

fn is_developer_instruction_unsupported_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("developer instruction is not enabled")
        || lower.contains("system instruction is not enabled")
        || lower.contains("system role is not supported")
        || lower.contains("system messages are not supported")
}

fn fold_system_messages(messages: &[Arc<Message>]) -> Vec<Arc<Message>> {
    let mut sys_parts: Vec<&str> = Vec::new();
    let mut rest: Vec<Arc<Message>> = Vec::with_capacity(messages.len());
    for msg in messages {
        if msg.role == super::types::Role::System {
            let trimmed = msg.content.trim();
            if !trimmed.is_empty() {
                sys_parts.push(trimmed);
            }
        } else {
            rest.push(Arc::clone(msg));
        }
    }
    if sys_parts.is_empty() {
        return rest;
    }
    let joined = sys_parts.join("\n\n");
    if let Some(pos) = rest.iter().position(|m| m.role == super::types::Role::User) {
        let mut first_user = (*rest[pos]).clone();
        first_user.content = if first_user.content.is_empty() {
            joined
        } else {
            format!("[Instructions]\n{joined}\n\n{}", first_user.content)
        };
        rest[pos] = Arc::new(first_user);
    } else {
        rest.insert(0, Arc::new(Message::text(super::types::Role::User, joined)));
    }
    rest
}

/// Explicit provider denial, distinct from a transient transport or account error.
pub fn is_region_restriction(status: u16, detail: &str) -> bool {
    status == 403
        && tofu_model_routing::health::extract_provider_error_envelope(detail)
            .is_some_and(|e| e.has_any_code(&["regionerror"]))
}

pub(super) fn is_geo_blocked_http_error(status: u16, detail: &str) -> bool {
    if !matches!(status, 400 | 403) {
        return false;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("user location is not supported for the api use")
        || lower.contains("unsupported_country_region_territory")
        || lower.contains("country, region, or territory not supported")
}

/// Default gateway profile traits for third-party Anthropic-protocol Claude
/// gateways (e.g. FRIDAY / Bedrock-backed proxies) whose upstream enforces a
/// 448-byte tool-name list budget (`route.rs::tool_name_budget_bytes`).
///
/// Direct `api.anthropic.com` / `*.anthropic.com` endpoints and loopback mocks
/// do not carry this gateway constraint and return an empty profile list.
pub fn default_gateway_profiles(
    base_url: &str,
    protocol: Protocol,
    wire_model_id: &str,
) -> Vec<Value> {
    if protocol != Protocol::Anthropic || !crate::route::is_claude(wire_model_id) {
        return Vec::new();
    }
    let host = url::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();
    if host.is_empty()
        || host == "anthropic.com"
        || host.ends_with(".anthropic.com")
        || target_is_loopback(&host)
    {
        return Vec::new();
    }
    vec![json!({
        "hosts": [host],
        "traits": {
            "anthropic_claude_tool_name_budget_bytes": 448
        }
    })]
}

/// Official OpenAI/Codex host-suffix check on the parsed `base_url` host:
/// `api.openai.com`, `chatgpt.com`, or any subdomain of `openai.com` /
/// `chatgpt.com` (case-insensitive). Scheme and proxy/direct routing are not
/// inspected; compatible third-party hosts stay opt-in.
fn is_official_openai_endpoint(base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(base_url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    host == "api.openai.com"
        || host == "chatgpt.com"
        || host.ends_with(".openai.com")
        || host.ends_with(".chatgpt.com")
}

/// Default-safe gate for OpenAI-wire `prompt_cache_key`:
/// - explicit `"supported"` on the matching wire enables it;
/// - explicit `"unsupported"` or `"unknown"` never enables it (so `unknown`
///   opts out even when a declaration is present on an official endpoint);
/// - without a declaration, only an official OpenAI/Codex host suffix enables
///   it (see `is_official_openai_endpoint`); compatible endpoints stay opt-in.
fn supports_openai_prompt_cache_key(target: &WireEndpointTarget) -> bool {
    let wire = match target.protocol {
        Protocol::OpenAi => "openai",
        Protocol::Responses => "responses",
        _ => return false,
    };
    match crate::route::route_feature_declaration(
        target.inference_profile.as_ref(),
        "prompt_cache_key",
        wire,
    ) {
        Some("supported") => true,
        Some(_) => false,
        None => is_official_openai_endpoint(&target.base_url),
    }
}

fn derive_prompt_cache_key(lineage: &str, model: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(lineage.as_bytes());
    hasher.update(b":");
    hasher.update(model.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("tofu:{}", &digest[..24])
}

#[cfg(test)]
mod prompt_cache_key_tests {
    use super::super::types::{Message, Role};
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn make_provider<T: StreamingTransportPort>(
        transport: T,
        base_url: &str,
        protocol: Protocol,
        lineage: &str,
        wire_model_id: &str,
        profile: Option<Value>,
    ) -> ResilientStreamingProvider<T> {
        let target = WireEndpointTarget {
            protocol,
            base_url: base_url.into(),
            api_key: "sk-test".into(),
            wire_model_id: wire_model_id.into(),
            max_tokens: 1024,
            inference_profile: profile,
            ..WireEndpointTarget::default()
        };
        let mut routes = HashMap::new();
        routes.insert(wire_model_id.into(), vec![target]);
        ResilientStreamingProvider {
            transport,
            routes,
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: lineage.into(),
            working_dir: String::new(),
            trace_id: "test-prompt-cache-key".into(),
            sleep_fn: None,
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
            retry: RetryBackoffConfig::default(),
        }
    }

    type HttpProvider = ResilientStreamingProvider<Arc<HttpStreamingTransport>>;

    fn make_http_provider(
        base_url: &str,
        protocol: Protocol,
        lineage: &str,
        wire_model_id: &str,
        profile: Option<Value>,
    ) -> HttpProvider {
        make_provider(
            Arc::new(HttpStreamingTransport::new().unwrap()),
            base_url,
            protocol,
            lineage,
            wire_model_id,
            profile,
        )
    }

    fn prepared_prompt_cache_key<T: StreamingTransportPort>(
        provider: &ResilientStreamingProvider<T>,
        wire_model_id: &str,
    ) -> Option<String> {
        let req = ProviderRequest::new(
            wire_model_id.into(),
            vec![Message::text(Role::User, "hello")],
            1,
            false,
        );
        let target = &provider.routes[wire_model_id][0];
        let prep = provider
            .prepare_for_target(
                &req, target, None, None, true, false, false, false, false, false,
            )
            .unwrap();
        let body: Value = serde_json::from_slice(&prep.sealed.payload).unwrap();
        body.get("prompt_cache_key")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    #[test]
    fn official_openai_endpoint_gets_prompt_cache_key_stably() {
        let p1 = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4",
            None,
        );
        let k1 = prepared_prompt_cache_key(&p1, "gpt-5.4").expect("official endpoint injects");
        assert!(k1.starts_with("tofu:"));
        let p2 = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4",
            None,
        );
        assert_eq!(k1, prepared_prompt_cache_key(&p2, "gpt-5.4").unwrap());

        let other_lineage = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-b",
            "gpt-5.4",
            None,
        );
        assert_ne!(
            k1,
            prepared_prompt_cache_key(&other_lineage, "gpt-5.4").unwrap()
        );

        let other_model = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4-mini",
            None,
        );
        assert_ne!(
            k1,
            prepared_prompt_cache_key(&other_model, "gpt-5.4-mini").unwrap()
        );

        let codex = make_http_provider(
            "https://chatgpt.com/backend-api/codex",
            Protocol::Responses,
            "conv-a",
            "gpt-5.4",
            None,
        );
        assert!(
            prepared_prompt_cache_key(&codex, "gpt-5.4").is_some(),
            "official Codex endpoint keeps default injection"
        );
        let responses = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::Responses,
            "conv-a",
            "gpt-5.4",
            None,
        );
        assert!(
            prepared_prompt_cache_key(&responses, "gpt-5.4").is_some(),
            "official Responses endpoint keeps default injection"
        );
    }

    #[test]
    fn official_host_suffix_accepts_subdomains_and_ignores_scheme() {
        for (base_url, protocol, model) in [
            ("http://api.openai.com/v1", Protocol::OpenAi, "gpt-5.4"),
            ("https://API.OPENAI.COM/v1", Protocol::OpenAi, "gpt-5.4"),
            ("https://billing.openai.com/v1", Protocol::OpenAi, "gpt-5.4"),
            (
                "https://sub.chatgpt.com/backend-api/codex",
                Protocol::Responses,
                "gpt-5.4",
            ),
        ] {
            let provider = make_http_provider(base_url, protocol, "conv-a", model, None);
            assert!(
                prepared_prompt_cache_key(&provider, model).is_some(),
                "{base_url} ({protocol:?}) matches the documented host-suffix check"
            );
        }
        for base_url in [
            "https://api.openai.com.evil.example/v1",
            "https://notopenai.com/v1",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "",
        ] {
            let provider =
                make_http_provider(base_url, Protocol::OpenAi, "conv-a", "gpt-5.4", None);
            assert_eq!(
                prepared_prompt_cache_key(&provider, "gpt-5.4"),
                None,
                "{base_url:?} is not an official OpenAI/Codex host suffix"
            );
        }
    }

    #[test]
    fn compat_endpoints_default_to_no_prompt_cache_key() {
        for (base_url, protocol) in [
            (
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                Protocol::OpenAi,
            ),
            ("https://api.deepseek.com/v1", Protocol::OpenAi),
            (
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                Protocol::Responses,
            ),
            ("https://api.nvidia.com/v1", Protocol::OpenAi),
        ] {
            let p = make_http_provider(base_url, protocol, "conv-a", "deepseek-v3", None);
            assert_eq!(
                prepared_prompt_cache_key(&p, "deepseek-v3"),
                None,
                "{base_url} ({protocol:?}) must not receive prompt_cache_key by default"
            );
        }
    }

    #[test]
    fn explicit_feature_declaration_controls_prompt_cache_key() {
        let supported = make_http_provider(
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Protocol::OpenAi,
            "conv-a",
            "deepseek-v3",
            Some(json!({"features": {"prompt_cache_key": "supported"}})),
        );
        let key = prepared_prompt_cache_key(&supported, "deepseek-v3")
            .expect("explicit supported declaration enables prompt_cache_key");
        assert!(key.starts_with("tofu:"));

        let unsupported = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4",
            Some(json!({"features": {"prompt_cache_key": "unsupported"}})),
        );
        assert_eq!(
            prepared_prompt_cache_key(&unsupported, "gpt-5.4"),
            None,
            "explicit unsupported opts out even on an official endpoint"
        );

        let unknown = make_http_provider(
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Protocol::OpenAi,
            "conv-a",
            "deepseek-v3",
            Some(json!({"features": {"prompt_cache_key": "unknown"}})),
        );
        assert_eq!(
            prepared_prompt_cache_key(&unknown, "deepseek-v3"),
            None,
            "unknown must not count as enabled"
        );

        let unknown_official = make_http_provider(
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4",
            Some(json!({"features": {"prompt_cache_key": "unknown"}})),
        );
        assert_eq!(
            prepared_prompt_cache_key(&unknown_official, "gpt-5.4"),
            None,
            "explicit unknown must not count as enabled even on an official endpoint"
        );

        let undeclared = make_http_provider(
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Protocol::OpenAi,
            "conv-a",
            "deepseek-v3",
            Some(json!({"features": {"stream_include_usage": "supported"}})),
        );
        assert_eq!(
            prepared_prompt_cache_key(&undeclared, "deepseek-v3"),
            None,
            "a profile without prompt_cache_key declaration must not inject on a compat endpoint"
        );
    }

    #[test]
    fn prompt_cache_key_400_self_heals_once_without_prompt_cache_key() {
        struct HealTransport {
            bodies: Arc<Mutex<Vec<Value>>>,
        }
        impl StreamingTransportPort for HealTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                let body: Value = serde_json::from_slice(&request.payload).unwrap();
                self.bodies.lock().unwrap().push(body.clone());
                if body.get("prompt_cache_key").is_some() {
                    let err = r#"{"error":{"message":"Unrecognized request argument supplied: prompt_cache_key","type":"invalid_request_error"}}"#;
                    return Ok(StreamingHttpBody {
                        status: 400,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(err.as_bytes().to_vec())),
                    });
                }
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                })
            }
        }

        let bodies = Arc::new(Mutex::new(Vec::new()));
        let provider = make_provider(
            HealTransport {
                bodies: Arc::clone(&bodies),
            },
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Protocol::OpenAi,
            "conv-a",
            "deepseek-v3",
            Some(json!({"features": {"prompt_cache_key": "supported"}})),
        );
        let req = ProviderRequest::new(
            "deepseek-v3".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let cancel = CancelToken::new();
        let gemini_cache = GeminiExplicitCacheRegistry::for_test();
        let (outcome, attempts) = provider.stream_with_policy(
            &req,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &gemini_cache,
        );
        assert!(
            matches!(outcome, ProviderOutcome::Completed { ref text, .. } if text == "ok"),
            "unexpected outcome: {outcome:?}"
        );
        assert_eq!(attempts, 1, "self-heal stays within one provider attempt");
        let captured = bodies.lock().unwrap();
        assert_eq!(captured.len(), 2, "exactly one self-heal wire retry");
        assert!(
            captured[0].get("prompt_cache_key").is_some(),
            "first attempt must carry prompt_cache_key"
        );
        assert!(
            captured[1].get("prompt_cache_key").is_none(),
            "self-heal retry must omit prompt_cache_key"
        );
    }

    #[test]
    fn provider_templates_default_injection_matches_the_58_template_bundle() {
        let bundle: Value = serde_json::from_str(include_str!(
            "../../../tofu-front-rs/host/src/routes/provider_templates_static.json"
        ))
        .unwrap();
        let items = bundle["items"].as_array().expect("items array");
        assert_eq!(
            items.len(),
            58,
            "source: packages/tofu-front-rs/host/src/routes/provider_templates_static.json"
        );
        let without_protocol = items
            .iter()
            .filter(|item| item.get("protocol").and_then(Value::as_str).is_none())
            .count();
        assert_eq!(without_protocol, 56, "56 templates omit explicit protocol");
        let explicit_protocols: Vec<&str> = items
            .iter()
            .filter_map(|item| item.get("protocol").and_then(Value::as_str))
            .collect();
        assert_eq!(explicit_protocols.len(), 2);
        assert!(explicit_protocols.contains(&"anthropic"));
        assert!(explicit_protocols.contains(&"responses"));

        let transport = Arc::new(HttpStreamingTransport::new().unwrap());
        let mut injected = Vec::new();
        let mut not_injected = 0usize;
        for item in items {
            let key = item["key"].as_str().unwrap();
            let base_url = item["base_url"].as_str().unwrap_or_default();
            let protocol = match item
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("openai")
            {
                "openai" => Protocol::OpenAi,
                "responses" => Protocol::Responses,
                "anthropic" => Protocol::Anthropic,
                other => panic!("unmapped template protocol {other} for {key}"),
            };
            let provider = make_provider(
                Arc::clone(&transport),
                base_url,
                protocol,
                "conv-a",
                "probe-model",
                None,
            );
            if prepared_prompt_cache_key(&provider, "probe-model").is_some() {
                injected.push(key.to_owned());
            } else {
                not_injected += 1;
            }
        }
        assert_eq!(
            injected,
            vec!["openai".to_owned()],
            "only the openai template targets an official host"
        );
        assert_eq!(not_injected, 57, "58 templates: 1 injects, 57 do not");
    }

    #[test]
    fn unrelated_400_does_not_retry_or_strip_prompt_cache_key() {
        struct Unrelated400Transport {
            bodies: Arc<Mutex<Vec<Value>>>,
        }
        impl StreamingTransportPort for Unrelated400Transport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                let body: Value = serde_json::from_slice(&request.payload).unwrap();
                self.bodies.lock().unwrap().push(body);
                let err =
                    r#"{"error":{"message":"Invalid model id","type":"invalid_request_error"}}"#;
                Ok(StreamingHttpBody {
                    status: 400,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(err.as_bytes().to_vec())),
                })
            }
        }

        let bodies = Arc::new(Mutex::new(Vec::new()));
        let provider = make_provider(
            Unrelated400Transport {
                bodies: Arc::clone(&bodies),
            },
            "https://api.openai.com/v1",
            Protocol::OpenAi,
            "conv-a",
            "gpt-5.4",
            None,
        );
        let req = ProviderRequest::new(
            "gpt-5.4".into(),
            vec![Message::text(Role::User, "hi")],
            1,
            false,
        );
        let cancel = CancelToken::new();
        let gemini_cache = GeminiExplicitCacheRegistry::for_test();
        let (outcome, attempts) = provider.stream_with_policy(
            &req,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &gemini_cache,
        );
        assert!(
            matches!(outcome, ProviderOutcome::HttpError { status: 400, .. }),
            "unexpected outcome: {outcome:?}"
        );
        assert_eq!(attempts, 1);
        let captured = bodies.lock().unwrap();
        assert_eq!(
            captured.len(),
            1,
            "unrelated HTTP 400 must not trigger the prompt_cache_key self-heal"
        );
        assert!(
            captured[0].get("prompt_cache_key").is_some(),
            "unrelated 400 must not strip prompt_cache_key"
        );
    }
}

fn contains_system_section(payload: &[u8], section: &str) -> bool {
    let Ok(body) = serde_json::from_slice::<Value>(payload) else {
        return false;
    };
    let contains = |text: &Value| text.as_str().is_some_and(|text| text.contains(section));
    let contains_parts = |value: &Value| {
        contains(value)
            || value
                .as_array()
                .into_iter()
                .flatten()
                .any(|part| contains(&part["text"]))
    };
    ["system", "instructions"]
        .into_iter()
        .any(|key| contains_parts(&body[key]))
        || ["systemInstruction", "system_instruction"]
            .into_iter()
            .any(|key| contains_parts(&body[key]["parts"]))
        || ["messages", "input"].into_iter().any(|key| {
            body[key].as_array().into_iter().flatten().any(|message| {
                matches!(
                    message["role"].as_str(),
                    Some("system" | "developer" | "user")
                ) && contains_parts(&message["content"])
            })
        })
        || body["contents"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|content| contains_parts(&content["parts"]))
}

impl<T: StreamingTransportPort> ProviderPort for ResilientStreamingProvider<T> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.stream_with_stats(request, on_item, cancel).0
    }

    fn stream_with_working_fact_input(
        &self,
        request: &ProviderRequest,
        input: &mut super::ports::WorkingFactWireInput<'_>,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.stream_with_policy(
            request,
            on_item,
            cancel,
            None,
            None,
            None,
            Some(input),
            false,
            GeminiExplicitCacheRegistry::global(),
        )
        .0
    }

    fn stream_authorized_metered_chat(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
        authorize: &mut dyn FnMut() -> Result<(), String>,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        Self::stream_authorized_metered_chat(self, request, on_item, cancel, output_cap, authorize)
    }

    fn stream_authorized_metered_messages(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
        output_cap: u64,
        authorize: &mut dyn FnMut() -> Result<(), String>,
    ) -> (ProviderOutcome, MeteredChatEvidence) {
        self.metered_exchange(
            Protocol::Anthropic,
            request,
            on_item,
            cancel,
            output_cap,
            Some(authorize),
        )
    }
}

#[cfg(test)]
mod context_overflow_classification_tests {
    use super::*;
    use crate::stream::{Raised, StreamOutcome};
    use tofu_model_routing::rate_limit::utc_components_to_ms;

    #[test]
    fn model_network_pool_is_scoped_to_owner_and_configuration() {
        let networks = ProviderNetworks::default();
        let dir = std::env::temp_dir();
        let pool = |owner, dir| networks.get(owner, dir).unwrap().transport;
        let first = pool(1, dir.clone());
        assert!(Arc::ptr_eq(&first, &pool(1, dir.clone())));
        assert!(!Arc::ptr_eq(&first, &pool(2, dir.clone())));
        assert!(!Arc::ptr_eq(&first, &pool(1, dir.join("other"))));
        assert!(networks.get(0, dir).is_err());
    }

    #[test]
    fn standalone_proxy_is_applied_per_destination_and_invalid_settings_fail_closed() {
        let environment = ProxyEnvironment::from_lookup(|name| {
            (name == "http_proxy").then(|| "invalid://proxy".to_owned())
        });
        let transport = HttpStreamingTransport::with_environment(environment).unwrap();
        let attempt = |url: &str| {
            let request = SealedRequest {
                url: url.to_owned(),
                headers: vec![],
                payload: vec![],
                tool_names: vec![],
            };
            transport.open_stream(&request, "standalone", &CancelToken::new())
        };
        assert!(
            matches!(attempt("http://upstream.invalid/v1"), Err(TransportFailure::Internal(msg)) if msg.contains("InvalidProxy"))
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = String::new();
            BufReader::new(&stream).read_line(&mut head).unwrap();
            assert!(head.starts_with("POST /v1 "));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        assert_eq!(attempt(&url).unwrap().status, 200);
        server.join().unwrap();
    }

    #[test]
    fn owner_model_transport_declares_subscription_scope_before_probing() {
        let network = OwnerProviderNetwork::new(1, std::env::temp_dir()).unwrap();
        let binding = network.transport.route_service.as_ref().unwrap();
        assert!(Arc::ptr_eq(&binding.service, &network.routes));
        assert_eq!(binding.scope, Some("subscription"));
    }

    #[test]
    fn pooled_connections_do_not_cross_proxy_authentication_or_protocol_changes() {
        let key = |url| ParsedProxy::parse(url).unwrap().pool_identity;
        let original = key("http://alice:secret@proxy.test:8888");
        assert_eq!(original, key("http://alice:secret@proxy.test:8888"));
        assert_ne!(original, key("http://alice:other@proxy.test:8888"));
        assert_ne!(original, key("socks5h://alice:secret@proxy.test:8888"));
        assert!(!format!("{original:?}").contains("secret"));
    }

    #[test]
    fn classifies_413_400_context_length_and_prompt_too_long_as_context_overflow() {
        assert!(matches!(
            classify_http_error_outcome(413, "Payload Too Large".into()),
            ProviderOutcome::ContextOverflow { .. }
        ));
        assert!(matches!(
            classify_http_error_outcome(
                400,
                r#"{"error":{"code":"context_length_exceeded","message":"This model's maximum context length is 128000 tokens"}}"#.into()
            ),
            ProviderOutcome::ContextOverflow { .. }
        ));
        assert!(matches!(
            classify_http_error_outcome(400, r#"{"error":{"message":"invalid json"}}"#.into()),
            ProviderOutcome::HttpError { status: 400, .. }
        ));
        let raised = Ok(StreamOutcome::Raised(Raised::plain(
            "PromptTooLongError",
            "prompt is too long: 210000 tokens > 200000 maximum".into(),
        )));
        assert!(matches!(
            map_parsed_outcome(
                &raised,
                String::new(),
                true,
                Protocol::OpenAi,
                &HashMap::new(),
                None
            ),
            ProviderOutcome::ContextOverflow { .. }
        ));
    }

    #[test]
    fn default_gateway_profiles_matches_route_schema_for_gateways_and_excludes_direct_anthropic() {
        let gateway_url = "https://aigc.sankuai.com/v1";
        let profiles =
            default_gateway_profiles(gateway_url, Protocol::Anthropic, "claude-sonnet-4-5");
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0]["hosts"], json!(["aigc.sankuai.com"]));
        assert_eq!(
            profiles[0]["traits"]["anthropic_claude_tool_name_budget_bytes"],
            json!(448)
        );
        let route = RouteSpec {
            base_url: gateway_url,
            api_key: "sk-test",
            gateway_profiles: &profiles,
            inference_profile: None,
            extended_cache_ttl: false,
            lineage: "",
            working_dir: "",
        };
        assert_eq!(
            crate::route::tool_name_budget_bytes(&route, "anthropic", "claude-sonnet-4-5"),
            448
        );

        // Build >448 bytes of tool names including discovery gateway pair and verify sealing caps <= 448.
        let mut tools = vec![
            json!({"type":"function","function":{"name":"search_tools","description":"search","parameters":{"type":"object","properties":{}}}}),
            json!({"type":"function","function":{"name":"execute","description":"exec","parameters":{"type":"object","properties":{}}}}),
        ];
        for i in 0..25 {
            tools.push(json!({
                "type": "function",
                "function": {
                    "name": format!("custom_deliverable_tool_name_{i:02}"),
                    "description": "d",
                    "parameters": {"type": "object", "properties": {}}
                }
            }));
        }
        let req = ProviderRequest::new(
            "claude-sonnet-4-5".into(),
            vec![Message::text(super::super::types::Role::User, "hi")],
            1,
            true,
        );
        let options = RequestOptions {
            protocol: Protocol::Anthropic,
            route,
            max_tokens: 1024,
            temperature: None,
            tools: Some(&tools),
            reasoning: None,
        };
        let prepared = prepare(&req, &options).expect("sealed gateway request");
        let name_bytes: usize = prepared.sealed.tool_names.iter().map(|n| n.len() + 1).sum();
        assert!(
            name_bytes <= 448,
            "gateway tool_names bytes ({name_bytes}) must fit 448-byte budget"
        );
        assert!(prepared
            .sealed
            .tool_names
            .iter()
            .any(|n| n == "search_tools"));
        assert!(prepared.sealed.tool_names.iter().any(|n| n == "execute"));

        // Direct api.anthropic.com MUST return 0 budget.
        let direct_profiles = default_gateway_profiles(
            "https://api.anthropic.com/v1",
            Protocol::Anthropic,
            "claude-sonnet-4-5",
        );
        assert!(direct_profiles.is_empty());
        let direct_route = RouteSpec {
            base_url: "https://api.anthropic.com/v1",
            api_key: "sk-test",
            gateway_profiles: &direct_profiles,
            inference_profile: None,
            extended_cache_ttl: false,
            lineage: "",
            working_dir: "",
        };
        assert_eq!(
            crate::route::tool_name_budget_bytes(&direct_route, "anthropic", "claude-sonnet-4-5"),
            0
        );
        // Non-Anthropic and loopback also return empty.
        assert!(
            default_gateway_profiles(gateway_url, Protocol::OpenAi, "claude-sonnet-4-5").is_empty()
        );
        assert!(default_gateway_profiles(
            "http://127.0.0.1:8080/v1",
            Protocol::Anthropic,
            "claude-sonnet-4-5"
        )
        .is_empty());
    }

    #[test]
    fn http_streaming_transport_reuses_keep_alive_connection_through_http_proxy() {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let server = std::thread::spawn(move || {
            let (stream, _) = proxy_listener.accept().unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            for idx in 1..=2 {
                let mut req_line = String::new();
                assert!(reader.read_line(&mut req_line).unwrap() > 0);
                assert!(
                    req_line
                        .starts_with("POST http://upstream.example/v1/chat/completions HTTP/1.1"),
                    "unexpected proxy request line: {req_line}"
                );
                let mut content_len = 0usize;
                let mut saw_keep_alive = false;
                loop {
                    let mut hdr = String::new();
                    reader.read_line(&mut hdr).unwrap();
                    if hdr == "\r\n" || hdr == "\n" || hdr.is_empty() {
                        break;
                    }
                    let lower = hdr.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        content_len = v.trim().parse().unwrap();
                    }
                    if lower.starts_with("connection:") && lower.contains("keep-alive") {
                        saw_keep_alive = true;
                    }
                }
                assert!(
                    saw_keep_alive,
                    "proxied request #{idx} must request keep-alive"
                );
                let mut req_body = vec![0u8; content_len];
                reader.read_exact(&mut req_body).unwrap();
                let resp_body = format!("chunk-{idx}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                writer.write_all(resp.as_bytes()).unwrap();
                writer.flush().unwrap();
            }
        });

        let transport = HttpStreamingTransport::new()
            .unwrap()
            .with_http_proxy(&format!("http://{proxy_addr}"))
            .unwrap();
        let req = SealedRequest {
            url: "http://upstream.example/v1/chat/completions".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            payload: br#"{"ok":true}"#.to_vec(),
            tool_names: Vec::new(),
        };
        let cancel = CancelToken::new();
        for idx in 1..=2 {
            let mut body = transport
                .open_stream(&req, &format!("trace-{idx}"), &cancel)
                .unwrap();
            assert_eq!(body.status, 200);
            let mut text = String::new();
            body.reader.read_to_string(&mut text).unwrap();
            assert_eq!(text, format!("chunk-{idx}"));
            drop(body);
        }
        server.join().unwrap();
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "proxied HTTP/1.1 requests must reuse the pooled proxy socket"
        );
    }

    #[test]
    fn openai_streaming_always_emits_stream_options_unless_declared_unsupported() {
        let make_provider = |profile: Option<Value>| {
            let target = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://api.openai.com/v1".into(),
                api_key: "sk-test".into(),
                wire_model_id: "gpt-5.4".into(),
                max_tokens: 1024,
                inference_profile: profile,
                ..WireEndpointTarget::default()
            };
            let mut routes = HashMap::new();
            routes.insert("gpt-5.4".into(), vec![target]);
            ResilientStreamingProvider {
                transport: Arc::new(HttpStreamingTransport::new().unwrap()),
                routes,
                temperature: None,
                tools: None,
                reasoning: None,
                lineage: "conv-1".into(),
                working_dir: String::new(),
                trace_id: "test-stream-options".into(),
                sleep_fn: None,
                circuit_breaker: None,
                wire_extras: None,
                oauth_manager: None,
                owner_user_id: 0,
                lazy_fallback_routes: None,
                retry: RetryBackoffConfig::default(),
            }
        };
        let req = ProviderRequest::new(
            "gpt-5.4".into(),
            vec![Message::text(super::super::types::Role::User, "hello")],
            1,
            false,
        );
        let p_default = make_provider(None);
        let target_default = &p_default.routes["gpt-5.4"][0];
        let prep = p_default
            .prepare_for_target(
                &req,
                target_default,
                None,
                None,
                true,
                false,
                false,
                false,
                false,
                false,
            )
            .unwrap();
        let body: Value = serde_json::from_slice(&prep.sealed.payload).unwrap();
        assert_eq!(body["stream_options"]["include_usage"], json!(true));

        let p_unsup = make_provider(Some(json!({
            "features": {"stream_include_usage": "unsupported"}
        })));
        let target_unsup = &p_unsup.routes["gpt-5.4"][0];
        let prep_unsup = p_unsup
            .prepare_for_target(
                &req,
                target_unsup,
                None,
                None,
                true,
                false,
                false,
                false,
                false,
                false,
            )
            .unwrap();
        let body_unsup: Value = serde_json::from_slice(&prep_unsup.sealed.payload).unwrap();
        assert!(body_unsup.get("stream_options").is_none());
    }

    #[test]
    fn prepare_for_target_adapts_turn_reasoning_across_failover_and_undocumented_models() {
        let make_provider =
            |model: &str, protocol: Protocol, profile: Option<Value>, reasoning: Option<Value>| {
                let target = WireEndpointTarget {
                    protocol,
                    base_url: "https://api.example.com/v1".into(),
                    api_key: "sk-test".into(),
                    wire_model_id: model.into(),
                    max_tokens: 1024,
                    inference_profile: profile,
                    ..WireEndpointTarget::default()
                };
                let mut routes = HashMap::new();
                routes.insert(model.to_owned(), vec![target]);
                ResilientStreamingProvider {
                    transport: Arc::new(HttpStreamingTransport::new().unwrap()),
                    routes,
                    temperature: Some(1.0),
                    tools: None,
                    reasoning,
                    lineage: "conv-failover-reasoning".into(),
                    working_dir: String::new(),
                    trace_id: "test-reasoning-adapt".into(),
                    sleep_fn: None,
                    circuit_breaker: None,
                    wire_extras: None,
                    oauth_manager: None,
                    owner_user_id: 1,
                    lazy_fallback_routes: None,
                    retry: RetryBackoffConfig::default(),
                }
            };
        let req = |m: &str| {
            ProviderRequest::new(
                m.into(),
                vec![Message::text(super::super::types::Role::User, "hello")],
                1,
                false,
            )
        };

        // Exact turn `mxxth1ow102our` reasoning config failing over to qwen2.5-7b-instruct
        // (both officially declared `support: unsupported` and unprofiled local vLLM `None`).
        let xhigh_reasoning = Some(json!({
            "thinking_depth": "xhigh",
            "thinking_enabled": true
        }));
        let qwen_unsupported = json!({
            "source": "official",
            "reasoning": {"support": "unsupported", "wire_format": "none"}
        });
        for profile in [Some(qwen_unsupported), None] {
            let p = make_provider(
                "qwen2.5-7b-instruct",
                Protocol::OpenAi,
                profile,
                xhigh_reasoning.clone(),
            );
            let target = &p.routes["qwen2.5-7b-instruct"][0];
            let prep = p
                .prepare_for_target(
                    &req("qwen2.5-7b-instruct"),
                    target,
                    None,
                    None,
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                )
                .expect("non-reasoning/unprofiled failover target must not raise ReasoningContractError");
            let body: Value = serde_json::from_slice(&prep.sealed.payload).unwrap();
            assert!(body.get("reasoning_effort").is_none());
            assert!(body.get("thinking").is_none());
            assert!(body.get("enable_thinking").is_none());
        }

        // Exact `effort: "low"` against an undocumented effort ladder (`gpt-6.2-sol`)
        // must degrade to default omission instead of `unsupported_effort`.
        let undoc_profile = json!({
            "reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": false,
                "effort_knowledge": "undocumented"
            }
        });
        let p_undoc = make_provider(
            "gpt-6.2-sol",
            Protocol::Responses,
            Some(undoc_profile),
            Some(json!({"effort": "low"})),
        );
        let target_undoc = &p_undoc.routes["gpt-6.2-sol"][0];
        let prep_undoc = p_undoc
            .prepare_for_target(
                &req("gpt-6.2-sol"),
                target_undoc,
                None,
                None,
                true,
                false,
                false,
                false,
                false,
                false,
            )
            .expect("undocumented effort ladder must not raise ReasoningContractError");
        let body_undoc: Value = serde_json::from_slice(&prep_undoc.sealed.payload).unwrap();
        assert!(body_undoc.get("reasoning").is_none());

        // Supported reasoning target still emits exact requested depth.
        let neon_profile = json!({
            "reasoning": {
                "support": "supported",
                "wire_format": "reasoning_effort",
                "can_disable": false,
                "supported_efforts": ["low", "medium", "high", "xhigh"],
                "default_effort": "high"
            }
        });
        let p_neon = make_provider(
            "gemini-4-neon",
            Protocol::OpenAi,
            Some(neon_profile),
            xhigh_reasoning,
        );
        let target_neon = &p_neon.routes["gemini-4-neon"][0];
        let prep_neon = p_neon
            .prepare_for_target(
                &req("gemini-4-neon"),
                target_neon,
                None,
                None,
                true,
                false,
                false,
                false,
                false,
                false,
            )
            .expect("supported reasoning target should compile cleanly");
        let body_neon: Value = serde_json::from_slice(&prep_neon.sealed.payload).unwrap();
        assert_eq!(body_neon["reasoning_effort"], json!("xhigh"));
    }

    #[test]
    fn parses_bailian_yearless_utc_quota_reset_and_classifies_quota_exhaustion() {
        let now_ms = utc_components_to_ms(2026, 12, 15, 6, 40, 0, 0).unwrap();
        let expected_reset = utc_components_to_ms(2026, 12, 24, 16, 0, 0, 0).unwrap();
        let bailian = r#"{"error":{"message":"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-24 16:00:00 UTC.","id":"28cd1b96-2fc6-9f10-95ce-d71343b54fd0","type":"insufficient_quota","code":"insufficient_quota"}}"#;
        assert!(is_quota_exhausted_http_error(429, bailian));
        assert!(!is_quota_exhausted_http_error(
            429,
            r#"{"error":{"message":"Rate limit reached: too many requests per minute","type":"rate_limit_error"}}"#
        ));
        assert_eq!(
            parse_rate_limit_reset_from_body(bailian, now_ms),
            Some(expected_reset)
        );
        // Year rollover: if today is Dec 25, 2026, "12-24 16:00:00 UTC" resolves to 2027-12-24.
        let after_dec24 = utc_components_to_ms(2026, 12, 25, 0, 0, 0, 0).unwrap();
        let expected_next_year = utc_components_to_ms(2027, 12, 24, 16, 0, 0, 0).unwrap();
        assert_eq!(
            parse_rate_limit_reset_from_body(bailian, after_dec24),
            Some(expected_next_year)
        );
        // Full ISO-8601 inside prose message.
        let iso_msg =
            r#"{"error":{"message":"Monthly quota exhausted, resets at 2026-12-31 23:59:59 UTC"}}"#;
        assert_eq!(
            parse_rate_limit_reset_from_body(iso_msg, now_ms),
            utc_components_to_ms(2026, 12, 31, 23, 59, 59, 0)
        );
    }

    #[test]
    fn quota_exhaustion_trips_shared_credential_across_models_and_never_probes_before_reset() {
        let now_ms = utc_components_to_ms(2026, 12, 15, 6, 40, 0, 0).unwrap();
        let reset_ms = utc_components_to_ms(2026, 12, 24, 16, 0, 0, 0).unwrap();
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(now_ms));
        let clock_read = Arc::clone(&clock);
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || clock_read.load(Ordering::SeqCst)),
        );
        let model_a = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1".into(),
            wire_model_id: "deepseek-v4.1-flash-1017".into(),
            provider_id: "bailian_token_plan".into(),
            credential_id: "byo-credential-1".into(),
            account_id: "bailian_token_plan:byo-credential-1".into(),
            ..WireEndpointTarget::default()
        };
        let model_b_same_cred = WireEndpointTarget {
            wire_model_id: "qwen4-max".into(),
            ..model_a.clone()
        };
        let healthy_sibling = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://opencode.ai/inference/go/openai/v1".into(),
            wire_model_id: "deepseek-v4.1-flash".into(),
            provider_id: "opencode_go".into(),
            credential_id: "cred-opencode-1".into(),
            account_id: String::new(),
            ..WireEndpointTarget::default()
        };

        let observed = Arc::new(Mutex::new(Vec::<(u64, String, u64)>::new()));
        let obs_clone = Arc::clone(&observed);
        cb.set_quota_observer(Some(Arc::new(move |owner, t, until, _| {
            obs_clone
                .lock()
                .unwrap()
                .push((owner, t.credential_scope_key(), until));
        })));

        cb.record_quota_exhausted(11, &model_a, Some(reset_ms), "insufficient_quota", None);
        assert_eq!(observed.lock().unwrap().len(), 1);
        assert_eq!(observed.lock().unwrap()[0].0, 11);
        assert_eq!(observed.lock().unwrap()[0].2, reset_ms);

        // Model A and Model B sharing the exhausted credential are both immediately Open for owner 11,
        // while distinct owners (0 and 22) remain unaffected.
        assert_eq!(
            cb.state_for_target_for_owner(11, &model_a),
            CircuitState::Open
        );
        assert_eq!(
            cb.state_for_target_for_owner(11, &model_b_same_cred),
            CircuitState::Open
        );
        assert_eq!(
            cb.state_for_target_for_owner(11, &healthy_sibling),
            CircuitState::Closed
        );
        assert_eq!(cb.state_for_target(&model_a), CircuitState::Closed);
        assert_eq!(
            cb.state_for_target_for_owner(22, &model_a),
            CircuitState::Closed
        );

        // When only exhausted endpoints exist, select_available_for_owner returns EMPTY (never hammers dead account).
        assert!(cb
            .select_available_for_owner(11, std::slice::from_ref(&model_a))
            .is_empty());
        assert!(cb
            .select_available_for_owner(11, std::slice::from_ref(&model_b_same_cred))
            .is_empty());

        // When a healthy sibling exists, select_available_for_owner selects ONLY the healthy sibling.
        let pair = [model_a.clone(), healthy_sibling.clone()];
        let picked = cb.select_available_for_owner(11, &pair);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].provider_id, "opencode_go");

        // 8 days later: still closed off; at exact reset time: recovers to HalfOpen.
        clock.store(reset_ms - 1, Ordering::SeqCst);
        assert!(cb
            .select_available_for_owner(11, std::slice::from_ref(&model_a))
            .is_empty());
        clock.store(reset_ms, Ordering::SeqCst);
        assert_eq!(cb.select_available_for_owner(11, &[model_a]).len(), 1);
    }

    #[test]
    fn resilient_provider_switches_same_turn_on_quota_exhausted_and_zero_retries_when_all_exhausted(
    ) {
        use std::sync::atomic::AtomicUsize;

        struct ScriptedTransport {
            calls: Arc<Mutex<Vec<String>>>,
            bailian_hits: Arc<AtomicUsize>,
            succeed_on_sibling: bool,
        }
        impl StreamingTransportPort for ScriptedTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                self.calls.lock().unwrap().push(request.url.clone());
                if request.url.contains("aliyuncs.com") {
                    self.bailian_hits.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"error":{"message":"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-24 16:00:00 UTC.","type":"insufficient_quota","code":"insufficient_quota"}}"#;
                    return Ok(StreamingHttpBody {
                        status: 429,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(body.as_bytes().to_vec())),
                    });
                }
                if self.succeed_on_sibling {
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok-from-sibling\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    return Ok(StreamingHttpBody {
                        status: 200,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                    });
                }
                let body = r#"{"error":{"message":"quota_exhausted","code":"insufficient_quota"}}"#;
                Ok(StreamingHttpBody {
                    status: 429,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(body.as_bytes().to_vec())),
                })
            }
        }

        let now_ms = utc_components_to_ms(2026, 12, 15, 6, 40, 0, 0).unwrap();
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        let bailian = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1".into(),
            api_key: "sk-bailian".into(),
            wire_model_id: "deepseek-v4.1-flash-1017".into(),
            provider_id: "bailian_token_plan".into(),
            credential_id: "cred-bailian".into(),
            account_id: "bailian_token_plan:cred-bailian".into(),
            max_tokens: 256,
            ..WireEndpointTarget::default()
        };
        let sibling = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://opencode.ai/inference/go/openai/v1".into(),
            api_key: "sk-opencode".into(),
            wire_model_id: "deepseek-v4.1-flash".into(),
            provider_id: "opencode_go".into(),
            credential_id: "cred-opencode".into(),
            account_id: String::new(),
            max_tokens: 256,
            ..WireEndpointTarget::default()
        };

        // Case 1: healthy sibling succeeds in SAME turn with 1 Bailian hit + 1 sibling hit.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let bailian_hits = Arc::new(AtomicUsize::new(0));
        let mut routes = HashMap::new();
        routes.insert(
            "deepseek-v4.1-flash-1017".into(),
            vec![bailian.clone(), sibling],
        );
        let provider = ResilientStreamingProvider {
            routes,
            transport: ScriptedTransport {
                calls: Arc::clone(&calls),
                bailian_hits: Arc::clone(&bailian_hits),
                succeed_on_sibling: true,
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "watchdog-1".into(),
            working_dir: String::new(),
            trace_id: "t1".into(),
            sleep_fn: Some(Arc::new(|_, _| true)),
            circuit_breaker: Some(Arc::clone(&cb)),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest::new(
            "deepseek-v4.1-flash-1017".into(),
            vec![Message::text(super::super::types::Role::User, "ping")],
            1,
            false,
        );
        let cancel = CancelToken::new();
        let gemini_cache = GeminiExplicitCacheRegistry::for_test();
        let (out1, attempts1) = provider.stream_with_policy(
            &req,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &gemini_cache,
        );
        assert!(
            matches!(out1, ProviderOutcome::Completed { ref text, .. } if text == "ok-from-sibling")
        );
        assert_eq!(attempts1, 2);
        assert_eq!(bailian_hits.load(Ordering::SeqCst), 1);

        // Next turn skips Bailian in 0ms (still only 1 total Bailian hit!).
        let (out2, attempts2) = provider.stream_with_policy(
            &req,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &gemini_cache,
        );
        assert!(matches!(out2, ProviderOutcome::Completed { .. }));
        assert_eq!(attempts2, 1);
        assert_eq!(bailian_hits.load(Ordering::SeqCst), 1);

        // Case 2: model with ONLY the exhausted Bailian target fails fast with 0 wire calls!
        let calls2 = Arc::new(Mutex::new(Vec::new()));
        let bailian_hits2 = Arc::new(AtomicUsize::new(0));
        let mut routes2 = HashMap::new();
        routes2.insert(
            "qwen4-max".into(),
            vec![WireEndpointTarget {
                wire_model_id: "qwen4-max".into(),
                ..bailian
            }],
        );
        let provider2 = ResilientStreamingProvider {
            routes: routes2,
            transport: ScriptedTransport {
                calls: Arc::clone(&calls2),
                bailian_hits: Arc::clone(&bailian_hits2),
                succeed_on_sibling: false,
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "watchdog-2".into(),
            working_dir: String::new(),
            trace_id: "t2".into(),
            sleep_fn: Some(Arc::new(|_, _| true)),
            circuit_breaker: Some(Arc::clone(&cb)),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let req2 = ProviderRequest::new(
            "qwen4-max".into(),
            vec![Message::text(super::super::types::Role::User, "ping")],
            1,
            false,
        );
        let (out3, attempts3) = provider2.stream_with_policy(
            &req2,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &gemini_cache,
        );
        assert!(
            matches!(out3, ProviderOutcome::HttpError { status: 429, ref detail, .. } if is_quota_exhausted_http_error(429, detail))
        );
        assert_eq!(
            attempts3, 0,
            "must short-circuit in 0ms without touching the dead account"
        );
        assert_eq!(bailian_hits2.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn gemini_explicit_cache_memoizes_creation_failure_across_rounds() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CacheCountingTransport {
            cache_create_hits: Arc<AtomicUsize>,
            generate_hits: Arc<AtomicUsize>,
        }

        impl StreamingTransportPort for CacheCountingTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                if request.url.contains("cachedContents") {
                    self.cache_create_hits.fetch_add(1, Ordering::SeqCst);
                    return Ok(StreamingHttpBody {
                        status: 400,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(
                            br#"{"error":{"code":400,"message":"cache unsupported"}}"#.to_vec(),
                        )),
                    });
                }
                self.generate_hits.fetch_add(1, Ordering::SeqCst);
                let sse = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                })
            }
        }

        let cache_hits = Arc::new(AtomicUsize::new(0));
        let gen_hits = Arc::new(AtomicUsize::new(0));
        let mut routes = HashMap::new();
        routes.insert(
            "gemini-2.5-pro".into(),
            vec![WireEndpointTarget {
                provider_id: "google".into(),
                protocol: Protocol::Gemini,
                base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
                api_key: "test-key".into(),
                wire_model_id: "gemini-2.5-pro".into(),
                credential_id: "default".into(),
                ..WireEndpointTarget::default()
            }],
        );
        let provider = ResilientStreamingProvider {
            routes,
            transport: CacheCountingTransport {
                cache_create_hits: Arc::clone(&cache_hits),
                generate_hits: Arc::clone(&gen_hits),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "gcache-test".into(),
            working_dir: String::new(),
            trace_id: "gc-1".into(),
            sleep_fn: Some(Arc::new(|_, _| true)),
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };

        // Prefix > 4096 estimated tokens (20 KB) so Gemini explicit cache triggers.
        let large_sys = "You are a coding assistant.\n".repeat(800);
        let mut sys_msg = Message::text(super::super::types::Role::System, large_sys);
        sys_msg.cache_breakpoint = true;
        let req1 = ProviderRequest::new(
            "gemini-2.5-pro".into(),
            vec![
                sys_msg.clone(),
                Message::text(super::super::types::Role::User, "round 1"),
            ],
            1,
            false,
        );
        let req2 = ProviderRequest::new(
            "gemini-2.5-pro".into(),
            vec![
                sys_msg,
                Message::text(super::super::types::Role::User, "round 2"),
            ],
            2,
            false,
        );
        let registry = GeminiExplicitCacheRegistry::for_test();
        let cancel = CancelToken::new();

        let (out1, _) = provider.stream_with_policy(
            &req1,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &registry,
        );
        assert!(
            matches!(out1, ProviderOutcome::Completed { .. }),
            "{out1:?}"
        );
        assert_eq!(cache_hits.load(Ordering::SeqCst), 1);

        // Round 2 with the exact same (endpoint, model, prefix_key) must NOT retry
        // the failed `cachedContents` POST.
        let (out2, _) = provider.stream_with_policy(
            &req2,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &registry,
        );
        assert!(
            matches!(out2, ProviderOutcome::Completed { .. }),
            "{out2:?}"
        );
        assert_eq!(
            cache_hits.load(Ordering::SeqCst),
            1,
            "failed Gemini cachedContents POST must be memoized across rounds"
        );
        assert_eq!(gen_hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn suffix_repetition_detector_catches_verbatim_loops_and_ignores_normal_code_and_tables() {
        // 1. Short phrase loop split across misaligned 7-byte streaming chunks.
        let mut det = StreamingSuffixRepetitionDetector::new();
        let loop_phrase = "Wait, let me check. ";
        let repeated = loop_phrase.repeat(120);
        let mut hit = None;
        for chunk in repeated.as_bytes().chunks(7) {
            if let Some(found) = det.feed(chunk) {
                hit = Some(found);
                break;
            }
        }
        let hit = hit.expect("must catch verbatim short-phrase repetition loop");
        assert_eq!(hit.period_bytes, loop_phrase.len());
        assert!(hit.repetitions >= 8);
        assert!(hit.span_bytes >= 1024);

        // 2. CJK reasoning repetition loop.
        let mut det_cjk = StreamingSuffixRepetitionDetector::new();
        let cjk_phrase = "让我再仔细检查一下这个边界条件。";
        let hit_cjk = det_cjk
            .feed(cjk_phrase.repeat(40).as_bytes())
            .expect("must catch CJK verbatim repetition loop");
        assert_eq!(hit_cjk.period_bytes, cjk_phrase.len());

        // 3. Longer multi-sentence paragraph loop (300B x 5).
        let mut det_para = StreamingSuffixRepetitionDetector::new();
        let para = "Wait, let me reconsider the memory layout of the ring buffer header. \
            If the write index wraps past capacity, we need to ensure the consumer pointer \
            does not advance past the uncommitted tail before the memory fence settles. \
            Let me double-check the exact arithmetic in step three.\n";
        assert!(para.len() > 250);
        let mut para_hit = None;
        for _ in 0..6 {
            if let Some(found) = det_para.feed(para.as_bytes()) {
                para_hit = Some(found);
                break;
            }
        }
        let para_hit = para_hit.expect("must catch long paragraph 4x+ repetition");
        assert_eq!(para_hit.period_bytes, para.len());
        assert!(para_hit.repetitions >= 4);

        // 4. Non-trigger on normal code with numbered cases/assertions, Markdown tables,
        //    dividers, ASCII borders, whitespace, zero arrays, and base64 zero padding.
        let normal_code: String = (0..120)
            .map(|i| format!("    assert_eq!(compute_value({i}), expected[{i}]);\n"))
            .collect();
        let normal_table: String =
            std::iter::once("| Id | Metric | Status |\n|---|---|---|\n".to_owned())
                .chain((0..120).map(|i| format!("| row-{i:03} | {}.{} | pass |\n", i * 3, i % 10)))
                .collect();
        let markdown_divider = "|---".repeat(600);
        let ascii_border = "=".repeat(3000);
        let whitespace_run = "    \n".repeat(600);
        let zero_array = "0, ".repeat(600);
        let base64_zeros = "AAAA".repeat(600);
        let short_repeat_fixture = "    assert_eq!(status, 200);\n".repeat(12); // ~348 B < 1024 B

        for (label, sample) in [
            ("normal_code", normal_code.as_str()),
            ("normal_table", normal_table.as_str()),
            ("markdown_divider", markdown_divider.as_str()),
            ("ascii_border", ascii_border.as_str()),
            ("whitespace_run", whitespace_run.as_str()),
            ("zero_array", zero_array.as_str()),
            ("base64_zeros", base64_zeros.as_str()),
            ("short_repeat_fixture", short_repeat_fixture.as_str()),
        ] {
            let mut d = StreamingSuffixRepetitionDetector::new();
            for chunk in sample.as_bytes().chunks(128) {
                assert_eq!(
                    d.feed(chunk),
                    None,
                    "detector must NOT false-trigger on {label}"
                );
            }
        }
    }

    #[test]
    fn stream_decode_aborts_degenerate_thinking_loop_mid_stream_before_eof() {
        struct EndlessLoopSseReader {
            chunks_served: Arc<AtomicU64>,
            buf: Vec<u8>,
            pos: usize,
        }
        impl Read for EndlessLoopSseReader {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.pos >= self.buf.len() {
                    let idx = self.chunks_served.fetch_add(1, Ordering::SeqCst);
                    let delta_chunk = json!({
                        "id": "chatcmpl-loop",
                        "object": "chat.completion.chunk",
                        "created": 1,
                        "model": "deepseek-v4.1-flash",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "reasoning_content": if idx == 0 {
                                    "Starting analysis of the build error.\n"
                                } else {
                                    "Wait, let me double-check the offset. "
                                }
                            },
                            "finish_reason": null
                        }]
                    });
                    self.buf = format!("data: {delta_chunk}\n\n").into_bytes();
                    self.pos = 0;
                }
                let avail = &self.buf[self.pos..];
                let n = avail.len().min(out.len());
                out[..n].copy_from_slice(&avail[..n]);
                self.pos += n;
                Ok(n)
            }
        }

        let chunks_served = Arc::new(AtomicU64::new(0));
        let reader = EndlessLoopSseReader {
            chunks_served: Arc::clone(&chunks_served),
            buf: Vec::new(),
            pos: 0,
        };
        let req = ProviderRequest::new(
            "deepseek-v4.1-flash".into(),
            vec![Message::text(super::super::types::Role::User, "hi")],
            1,
            false,
        );
        let prepared = prepare(
            &req,
            &RequestOptions {
                protocol: Protocol::OpenAi,
                route: RouteSpec::plain("http://127.0.0.1:1/v1", "sk-test"),
                max_tokens: 16384,
                temperature: None,
                tools: None,
                reasoning: None,
            },
        )
        .unwrap();
        let body = StreamingHttpBody {
            status: 200,
            reader: Box::new(reader),
            retry_after_secs: None,
            response_meta: UpstreamResponseMeta::default(),
        };
        let cancel = CancelToken::new();
        let report = stream_decode(&prepared, body, "trace-loop", &mut |_| {}, &cancel);
        match report.outcome {
            ProviderOutcome::Dropped { detail, .. } => {
                assert!(
                    detail.starts_with(DEGENERATE_REPETITION_PREFIX),
                    "expected degenerate repetition prefix, got: {detail}"
                );
                assert!(detail.contains("channel=thinking"), "{detail}");
                assert!(detail.contains("period_bytes=38"), "{detail}");
            }
            other => panic!("expected ProviderOutcome::Dropped abort, got {other:?}"),
        }
        let served = chunks_served.load(Ordering::SeqCst);
        assert!(
            served < 80,
            "stream_decode must abort early on endless repetition instead of reading endlessly (served {served} chunks)"
        );
    }

    #[test]
    fn model_supports_vision_respects_profile_and_known_text_only_families() {
        assert!(!model_supports_vision("deepseek-v4.1-flash", None));
        assert!(!model_supports_vision("deepseek-v4.1-flash-1017", None));
        assert!(!model_supports_vision("deepseek-r1", None));
        assert!(!model_supports_vision("qwen2.5-coder-32b", None));
        assert!(!model_supports_vision("qwen2.5-7b-instruct", None));
        assert!(!model_supports_vision("qwen2-5-7b-instruct", None));
        assert!(model_supports_vision("qwen2.5-vl-7b-instruct", None));
        assert!(model_supports_vision("qwen2.5-omni-7b", None));
        assert!(model_supports_vision("deepseek-vl2", None));
        assert!(model_supports_vision("claude-sonnet-4", None));
        assert!(model_supports_vision("gpt-5.4", None));
        assert!(model_supports_vision("gemini-2.5-pro", None));
        assert!(model_supports_vision("fixture-model", None));

        // Explicit inference profile overrides family defaults in both directions.
        let no_vis = json!({"vision": false});
        let with_caps = json!({"capabilities": ["text", "vision"]});
        let text_only_mods = json!({"input_modalities": ["text"]});
        assert!(!model_supports_vision("gpt-5.4", Some(&no_vis)));
        assert!(model_supports_vision(
            "deepseek-v4.1-flash",
            Some(&with_caps)
        ));
        assert!(!model_supports_vision(
            "claude-sonnet-4",
            Some(&text_only_mods)
        ));
    }

    #[test]
    fn same_model_two_source_429_switches_with_zero_sleep_and_skips_cooled_source() {
        use std::sync::atomic::AtomicUsize;

        struct TwoSourceTransport {
            a_hits: Arc<AtomicUsize>,
            b_hits: Arc<AtomicUsize>,
            a_retry_after: Option<u64>,
        }
        impl StreamingTransportPort for TwoSourceTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                if request.url.contains("source-a.example") {
                    self.a_hits.fetch_add(1, Ordering::SeqCst);
                    return Ok(StreamingHttpBody {
                        status: 429,
                        retry_after_secs: self.a_retry_after,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(
                            br#"{"error":{"code":"rate_limit_exceeded","message":"Too Many Requests"}}"#
                                .to_vec(),
                        )),
                    });
                }
                self.b_hits.fetch_add(1, Ordering::SeqCst);
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"from-b\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                })
            }
        }

        for retry_after in [Some(30), None] {
            let now_ms = 1_800_000_000_000u64;
            let clock = Arc::new(AtomicU64::new(now_ms));
            let clock_r = Arc::clone(&clock);
            let cb = ProviderCircuitBreaker::with_clock(
                3,
                Duration::from_secs(30),
                Arc::new(move || clock_r.load(Ordering::SeqCst)),
            );
            let target_a = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://source-a.example/v1".into(),
                api_key: "sk-a".into(),
                wire_model_id: "deepseek-v4.1-flash".into(),
                provider_id: "free_pool_a".into(),
                credential_id: "cred-a".into(),
                ..WireEndpointTarget::default()
            };
            let target_b = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://source-b.example/v1".into(),
                api_key: "sk-b".into(),
                wire_model_id: "deepseek-v4.1-flash".into(),
                provider_id: "opencode_go".into(),
                credential_id: "cred-b".into(),
                ..WireEndpointTarget::default()
            };
            let a_hits = Arc::new(AtomicUsize::new(0));
            let b_hits = Arc::new(AtomicUsize::new(0));
            let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
            let sleeps_r = Arc::clone(&sleeps);
            let mut routes = HashMap::new();
            routes.insert(
                "deepseek-v4.1-flash".into(),
                vec![target_a.clone(), target_b],
            );
            let provider = ResilientStreamingProvider {
                routes,
                transport: TwoSourceTransport {
                    a_hits: Arc::clone(&a_hits),
                    b_hits: Arc::clone(&b_hits),
                    a_retry_after: retry_after,
                },
                retry: RetryBackoffConfig::default(),
                temperature: None,
                tools: None,
                reasoning: None,
                lineage: String::new(),
                working_dir: String::new(),
                trace_id: "t-2src".into(),
                sleep_fn: Some(Arc::new(move |d, _| {
                    sleeps_r.lock().unwrap().push(d);
                    true
                })),
                circuit_breaker: Some(Arc::clone(&cb)),
                wire_extras: None,
                oauth_manager: None,
                owner_user_id: 0,
                lazy_fallback_routes: None,
            };
            let req = ProviderRequest::new(
                "deepseek-v4.1-flash".into(),
                vec![Message::text(super::super::types::Role::User, "hi")],
                1,
                false,
            );
            let cancel = CancelToken::new();
            let cache = GeminiExplicitCacheRegistry::for_test();
            let (out1, attempts1) = provider.stream_with_policy(
                &req,
                &mut |_| {},
                &cancel,
                None,
                None,
                None,
                None,
                false,
                &cache,
            );
            assert_eq!(attempts1, 2, "retry_after={retry_after:?}");
            assert!(
                sleeps.lock().unwrap().is_empty(),
                "must fail over with 0ms sleep, got {:?} (retry_after={retry_after:?})",
                *sleeps.lock().unwrap()
            );
            match out1 {
                ProviderOutcome::Completed { text, usage, .. } => {
                    assert_eq!(text, "from-b");
                    assert_eq!(
                        usage["_dispatch"]["provider_failover"],
                        json!({
                            "from_provider": "free_pool_a",
                            "to_provider": "opencode_go",
                            "reason": "ratelimit",
                        })
                    );
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            assert_eq!(cb.state_for_target(&target_a), CircuitState::Open);

            // Subsequent request while A is still cooling down skips A immediately (0 hits to A).
            clock.store(now_ms + 10_000, Ordering::SeqCst);
            let (out2, attempts2) = provider.stream_with_policy(
                &req,
                &mut |_| {},
                &cancel,
                None,
                None,
                None,
                None,
                false,
                &cache,
            );
            assert!(matches!(out2, ProviderOutcome::Completed { .. }));
            assert_eq!(attempts2, 1);
            assert_eq!(a_hits.load(Ordering::SeqCst), 1);
            assert_eq!(b_hits.load(Ordering::SeqCst), 2);
            assert!(sleeps.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn transient_429_returns_with_zero_sleep_when_healthy_alternate_model_exists_and_short_circuits_next_call(
    ) {
        use std::sync::atomic::AtomicUsize;

        struct Always429Transport {
            hits: Arc<AtomicUsize>,
            retry_after: Option<u64>,
        }
        impl StreamingTransportPort for Always429Transport {
            fn open_stream(
                &self,
                _request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                self.hits.fetch_add(1, Ordering::SeqCst);
                Ok(StreamingHttpBody {
                    status: 429,
                    retry_after_secs: self.retry_after,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(b"Too Many Requests".to_vec())),
                })
            }
        }

        let now_ms = 1_800_000_000_000u64;
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        let target_a = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://token-plan.example/v1".into(),
            api_key: "sk-a".into(),
            wire_model_id: "model-a".into(),
            provider_id: "bailian_token_plan".into(),
            credential_id: "cred-a".into(),
            ..WireEndpointTarget::default()
        };
        let target_b = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://opencode.example/v1".into(),
            api_key: "sk-b".into(),
            wire_model_id: "model-b".into(),
            provider_id: "opencode_go".into(),
            credential_id: "cred-b".into(),
            ..WireEndpointTarget::default()
        };
        let hits = Arc::new(AtomicUsize::new(0));
        let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let sleeps_r = Arc::clone(&sleeps);
        let mut routes = HashMap::new();
        routes.insert("model-a".into(), vec![target_a]);
        routes.insert("model-b".into(), vec![target_b]);
        let provider = ResilientStreamingProvider {
            routes,
            transport: Always429Transport {
                hits: Arc::clone(&hits),
                retry_after: Some(30),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-alt".into(),
            sleep_fn: Some(Arc::new(move |d, _| {
                sleeps_r.lock().unwrap().push(d);
                true
            })),
            circuit_breaker: Some(cb),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest::new(
            "model-a".into(),
            vec![Message::text(super::super::types::Role::User, "hi")],
            1,
            false,
        );
        let cancel = CancelToken::new();
        let cache = GeminiExplicitCacheRegistry::for_test();
        let (out1, attempts1) = provider.stream_with_policy(
            &req,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert_eq!(attempts1, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(sleeps.lock().unwrap().is_empty());
        let ProviderOutcome::HttpError {
            status: 429,
            detail,
            ..
        } = out1
        else {
            panic!("expected 429 HttpError");
        };
        assert!(!is_quota_exhausted_http_error(429, &detail));
        let parsed: Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(parsed["error"]["retry_after_seconds"], 30);
        assert_eq!(
            parsed["error"]["sources"][0]["provider_id"],
            "bailian_token_plan"
        );

        // Second call while model-a is Open and model-b is healthy: 0 wire calls, 0ms sleep.
        let (out2, attempts2) = provider.stream_with_policy(
            &req,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert_eq!(attempts2, 0);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(sleeps.lock().unwrap().is_empty());
        assert!(matches!(
            out2,
            ProviderOutcome::HttpError { status: 429, .. }
        ));
    }

    #[test]
    fn solo_model_fails_fast_without_sleep_when_retry_after_exceeds_max_backoff() {
        use std::sync::atomic::AtomicUsize;

        struct Long429Transport(Arc<AtomicUsize>);
        impl StreamingTransportPort for Long429Transport {
            fn open_stream(
                &self,
                _request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(StreamingHttpBody {
                    status: 429,
                    retry_after_secs: Some(60),
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(b"rate limit".to_vec())),
                })
            }
        }

        let hits = Arc::new(AtomicUsize::new(0));
        let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let sleeps_r = Arc::clone(&sleeps);
        let mut routes = HashMap::new();
        routes.insert(
            "solo".into(),
            vec![WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://solo.example/v1".into(),
                api_key: "sk-s".into(),
                wire_model_id: "solo".into(),
                provider_id: "solo_provider".into(),
                ..WireEndpointTarget::default()
            }],
        );
        let provider = ResilientStreamingProvider {
            routes,
            transport: Long429Transport(Arc::clone(&hits)),
            retry: RetryBackoffConfig::default(), // max_backoff = 8s < 60s
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: String::new(),
            working_dir: String::new(),
            trace_id: "t-long".into(),
            sleep_fn: Some(Arc::new(move |d, _| {
                sleeps_r.lock().unwrap().push(d);
                true
            })),
            circuit_breaker: Some(ProviderCircuitBreaker::new(3, Duration::from_secs(30))),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest::new(
            "solo".into(),
            vec![Message::text(super::super::types::Role::User, "hi")],
            1,
            false,
        );
        let (out, attempts) = provider.stream_with_stats(&req, &mut |_| {}, &CancelToken::new());
        assert_eq!(attempts, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(sleeps.lock().unwrap().is_empty());
        assert!(matches!(
            out,
            ProviderOutcome::HttpError { status: 429, .. }
        ));
    }

    #[test]
    fn parse_rate_limit_reset_handles_gemini_array_and_text_fallback() {
        let now_ms = utc_components_to_ms(2026, 12, 17, 10, 0, 0, 0).unwrap();
        let gemini_arr = r#"[{"error":{"details":[{"retryDelay":"42s"}]}}]"#;
        assert_eq!(
            parse_rate_limit_reset_from_body(gemini_arr, now_ms),
            Some(now_ms + 42_000)
        );
        let double_encoded = r#"{"error":{"message":"{\"error\":{\"message\":\"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-24 16:00:00 UTC.\"}}"}}"#;
        assert_eq!(
            parse_rate_limit_reset_from_body(double_encoded, now_ms),
            utc_components_to_ms(2026, 12, 24, 16, 0, 0, 0)
        );
        // JSON envelope without a standard reset key still falls back to text scanning.
        let nonstandard_json = r#"[{"note":"quota will reset at 2026-12-20 00:00:00 UTC"}]"#;
        assert_eq!(
            parse_rate_limit_reset_from_body(nonstandard_json, now_ms),
            utc_components_to_ms(2026, 12, 20, 0, 0, 0, 0)
        );
    }

    #[test]
    fn all_open_and_enriched_error_details_never_double_encode_error_message() {
        let now_ms = 1_800_000_000_000u64;
        let reset_ms = now_ms + 3_600_000;
        let target = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://token-plan.example/v1".into(),
            wire_model_id: "qwen4-max".into(),
            provider_id: "bailian_token_plan".into(),
            credential_id: "cred-1".into(),
            account_id: "acct-1".into(),
            ..WireEndpointTarget::default()
        };
        let double_encoded = r#"{"error":{"message":"{\"error\":{\"message\":\"Your token-plan 1-month quota has been exhausted.\",\"id\":\"req-9\"}}"}}"#;
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        cb.record_quota_exhausted(0, &target, Some(reset_ms), double_encoded, None);
        let detail =
            build_all_open_error_detail("qwen4-max", std::slice::from_ref(&target), &cb, 0, now_ms)
                .expect("all-open detail");
        let parsed: Value = serde_json::from_str(&detail).unwrap();
        let msg = parsed["error"]["message"].as_str().unwrap();
        assert_eq!(msg, "Your token-plan 1-month quota has been exhausted.");
        assert!(!msg.contains("{\"error\""));

        // Hydrated Gemini array detail is also unwrapped to plain text.
        let cb_arr = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        cb_arr.hydrate_quota_exhausted(
            &target.credential_scope_key(),
            reset_ms,
            r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Gemini quota hit"}}]"#,
        );
        let detail_arr = build_all_open_error_detail(
            "qwen4-max",
            std::slice::from_ref(&target),
            &cb_arr,
            0,
            now_ms,
        )
        .expect("all-open arr detail");
        let parsed_arr: Value = serde_json::from_str(&detail_arr).unwrap();
        assert_eq!(parsed_arr["error"]["message"], "Gemini quota hit");

        // `enrich_rate_limit_error_detail` unwraps Gemini array & double-encoded JSON too.
        let failed = vec![build_failed_source_entry(
            &target,
            429,
            "quota",
            now_ms,
            Some(reset_ms),
        )];
        let enriched = enrich_rate_limit_error_detail(429, "qwen4-max", double_encoded, &failed);
        let enriched_val: Value = serde_json::from_str(&enriched).unwrap();
        assert_eq!(
            enriched_val["error"]["message"],
            "Your token-plan 1-month quota has been exhausted."
        );
    }

    #[test]
    fn resilient_provider_fails_over_to_sibling_on_404_model_not_found_and_unhealed_geo_block() {
        use std::sync::atomic::AtomicUsize;

        struct SiblingTransport {
            first_status: u16,
            first_body: String,
            second_status: u16,
            second_body: String,
            hits_first: Arc<AtomicUsize>,
            hits_second: Arc<AtomicUsize>,
        }

        impl StreamingTransportPort for SiblingTransport {
            fn heal_geo_blocked(&self, _url: &str) -> bool {
                false
            }

            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                if request.url.contains("primary.example") {
                    self.hits_first.fetch_add(1, Ordering::SeqCst);
                    return Ok(StreamingHttpBody {
                        status: self.first_status,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(self.first_body.as_bytes().to_vec())),
                    });
                }
                self.hits_second.fetch_add(1, Ordering::SeqCst);
                Ok(StreamingHttpBody {
                    status: self.second_status,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(self.second_body.as_bytes().to_vec())),
                })
            }
        }

        let ok_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"from-secondary\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let run_case =
            |first_status: u16, first_body: &str, second_status: u16, second_body: &str| {
                let hits_first = Arc::new(AtomicUsize::new(0));
                let hits_second = Arc::new(AtomicUsize::new(0));
                let t0 = WireEndpointTarget {
                    protocol: Protocol::OpenAi,
                    base_url: "https://primary.example/v1".into(),
                    api_key: "sk-0".into(),
                    wire_model_id: "gemini-3-flash".into(),
                    provider_id: "prov_primary".into(),
                    credential_id: "cred-0".into(),
                    max_tokens: 128,
                    ..WireEndpointTarget::default()
                };
                let t1 = WireEndpointTarget {
                    protocol: Protocol::OpenAi,
                    base_url: "https://secondary.example/v1".into(),
                    api_key: "sk-1".into(),
                    wire_model_id: "gemini-3-flash".into(),
                    provider_id: "prov_secondary".into(),
                    credential_id: "cred-1".into(),
                    max_tokens: 128,
                    ..WireEndpointTarget::default()
                };
                let mut routes = HashMap::new();
                routes.insert("gemini-3-flash".into(), vec![t0, t1]);
                let provider = ResilientStreamingProvider {
                    routes,
                    transport: SiblingTransport {
                        first_status,
                        first_body: first_body.to_owned(),
                        second_status,
                        second_body: second_body.to_owned(),
                        hits_first: Arc::clone(&hits_first),
                        hits_second: Arc::clone(&hits_second),
                    },
                    retry: RetryBackoffConfig::default(),
                    temperature: None,
                    tools: None,
                    reasoning: None,
                    lineage: String::new(),
                    working_dir: String::new(),
                    trace_id: "t-sib".into(),
                    sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
                    circuit_breaker: None,
                    wire_extras: None,
                    oauth_manager: None,
                    owner_user_id: 0,
                    lazy_fallback_routes: None,
                };
                let req = ProviderRequest::new(
                    "gemini-3-flash".into(),
                    vec![Message::text(super::super::types::Role::User, "hi")],
                    1,
                    false,
                );
                let (out, attempts) =
                    provider.stream_with_stats(&req, &mut |_| {}, &CancelToken::new());
                (
                    out,
                    attempts,
                    hits_first.load(Ordering::SeqCst),
                    hits_second.load(Ordering::SeqCst),
                )
            };

        // A provider's explicit model-availability decision is final. An
        // account change or a connection retry cannot repair this reply.
        let region =
            r#"{"type":"error","error":{"type":"RegionError","message":"model unavailable"}}"#;
        let (out, attempts, first, second) = run_case(403, region, 200, ok_sse);
        assert_eq!((attempts, first, second), (1, 1, 0));
        assert!(
            matches!(out, ProviderOutcome::HttpError {status:403,detail,..} if detail == region)
        );
        for (label, status, body) in [
            (
                "404 model_not_found",
                404,
                r#"{"error":{"code":"model_not_found","message":"missing"}}"#,
            ),
            (
                "Codex 400 model_not_found",
                400,
                r#"{"error":{"code":"model_not_found","message":"unsupported on this source"}}"#,
            ),
            (
                "unhealed 400 geo-block",
                400,
                r#"[{"error":{"code":400,"status":"FAILED_PRECONDITION","message":"User location is not supported for the API use."}}]"#,
            ),
            (
                "401 non-oauth",
                401,
                r#"{"error":{"message":"unauthorized"}}"#,
            ),
            ("403 forbidden", 403, r#"{"error":{"message":"forbidden"}}"#),
        ] {
            let (out, attempts, h0, h1) = run_case(status, body, 200, ok_sse);
            assert!(
                matches!(out, ProviderOutcome::Completed { ref text, .. } if text == "from-secondary"),
                "{label}: expected secondary success, got {out:?}"
            );
            assert_eq!((attempts, h0, h1), (2, 1, 1), "{label}");
        }

        // Plain 400 INVALID_ARGUMENT (not model_not_found / geo-block) stops on primary.
        let (out_bad, attempts_bad, h0_bad, h1_bad) = run_case(
            400,
            r#"[{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"bad payload"}}]"#,
            200,
            ok_sse,
        );
        assert!(matches!(
            out_bad,
            ProviderOutcome::HttpError { status: 400, .. }
        ));
        assert_eq!((attempts_bad, h0_bad, h1_bad), (1, 1, 0));

        // When both siblings fail, final error preserves both sources and never double-encodes.
        let (out_both, attempts_both, h0_both, h1_both) = run_case(
            400,
            r#"[{"error":{"code":400,"status":"FAILED_PRECONDITION","message":"User location is not supported for the API use."}}]"#,
            404,
            r#"[{"error":{"code":404,"status":"NOT_FOUND","message":"models/gemini-3-flash not found"}}]"#,
        );
        assert_eq!((attempts_both, h0_both, h1_both), (2, 1, 1));
        let ProviderOutcome::HttpError {
            status: 404,
            detail,
            ..
        } = out_both
        else {
            panic!("expected 404 HttpError, got {out_both:?}");
        };
        let parsed: Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(parsed["error"]["sources"].as_array().unwrap().len(), 2);
        let msg = parsed["error"]["message"].as_str().unwrap();
        assert!(msg.contains("prov_primary (400 geo_blocked)"), "{msg}");
        assert!(msg.contains("prov_secondary (404 not_found)"), "{msg}");
        assert!(!msg.contains("{\"error\""), "{msg}");
    }

    #[test]
    fn circuit_breaker_isolates_owners_for_failures_and_quota_exhaustion() {
        use std::io::Cursor;
        use std::sync::atomic::AtomicUsize;

        struct StatusTransport {
            status: u16,
            body: String,
            hits: Arc<AtomicUsize>,
        }
        impl StreamingTransportPort for StatusTransport {
            fn open_stream(
                &self,
                _request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                self.hits.fetch_add(1, Ordering::SeqCst);
                Ok(StreamingHttpBody {
                    status: self.status,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(Cursor::new(self.body.clone().into_bytes())),
                })
            }
        }

        let now_ms = 1_800_000_000_000u64;
        let reset_ms = now_ms + 3_600_000;
        let cb = ProviderCircuitBreaker::with_clock(
            1,
            Duration::from_secs(60),
            Arc::new(move || now_ms),
        );
        let model_a = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://provider.example/v1".into(),
            wire_model_id: "model-a".into(),
            provider_id: "shared_prov".into(),
            credential_id: "cred-1".into(),
            account_id: "acct-1".into(),
            ..WireEndpointTarget::default()
        };
        let model_b_same_cred = WireEndpointTarget {
            wire_model_id: "model-b".into(),
            ..model_a.clone()
        };
        let make_provider =
            |owner_user_id: u64, status: u16, body: &str, hits: Arc<AtomicUsize>| {
                ResilientStreamingProvider {
                    routes: HashMap::from([
                        ("model-a".to_owned(), vec![model_a.clone()]),
                        ("model-b".to_owned(), vec![model_b_same_cred.clone()]),
                    ]),
                    transport: StatusTransport {
                        status,
                        body: body.to_owned(),
                        hits,
                    },
                    retry: RetryBackoffConfig {
                        max_retries_per_endpoint: 0,
                        max_total_attempts: 1,
                        initial_backoff: Duration::from_millis(1),
                        max_backoff: Duration::from_millis(5),
                    },
                    temperature: None,
                    tools: None,
                    reasoning: None,
                    lineage: format!("lin-owner-{owner_user_id}"),
                    working_dir: String::new(),
                    trace_id: format!("trace-owner-{owner_user_id}"),
                    sleep_fn: Some(Arc::new(|_, _| true)),
                    circuit_breaker: Some(Arc::clone(&cb)),
                    wire_extras: None,
                    oauth_manager: None,
                    owner_user_id,
                    lazy_fallback_routes: None,
                }
            };
        let req_a = ProviderRequest::new(
            "model-a".into(),
            vec![Message::text(super::super::types::Role::User, "hi")],
            1,
            false,
        );
        let cancel = CancelToken::new();
        let cache = GeminiExplicitCacheRegistry::for_test();
        let ok_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

        // 1. Transient failure for owner 1 opens owner 1's endpoint without affecting owner 2.
        let hits_1_fail = Arc::new(AtomicUsize::new(0));
        let p1_fail = make_provider(
            1,
            503,
            r#"{"error":{"message":"down"}}"#,
            Arc::clone(&hits_1_fail),
        );
        let hits_2_ok = Arc::new(AtomicUsize::new(0));
        let p2_ok = make_provider(2, 200, ok_sse, Arc::clone(&hits_2_ok));
        let (out_1, _) = p1_fail.stream_with_policy(
            &req_a,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert!(matches!(
            out_1,
            ProviderOutcome::HttpError { status: 503, .. }
        ));
        assert!(p1_fail.healthy_providers_for_model("model-a").is_empty());
        assert_eq!(
            p2_ok.healthy_providers_for_model("model-a"),
            vec!["shared_prov"]
        );

        // 2. Owner 2 succeeding must not clear owner 1's open circuit.
        let (out_2, attempts_2) = p2_ok.stream_with_policy(
            &req_a,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert!(matches!(out_2, ProviderOutcome::Completed { .. }));
        assert_eq!(attempts_2, 1);
        assert!(p1_fail.healthy_providers_for_model("model-a").is_empty());

        // 3. Quota exhaustion for owner 1 blocks owner 1's shared-credential models
        //    with 0 wire calls, while owner 2 remains open/unaffected on both models.
        cb.record_quota_exhausted(1, &model_a, Some(reset_ms), "insufficient_quota", None);
        assert!(p1_fail.healthy_providers_for_model("model-a").is_empty());
        assert!(p1_fail.healthy_providers_for_model("model-b").is_empty());
        assert!(!p1_fail.has_healthy_alternate_model("other"));
        let hits_1_after = Arc::new(AtomicUsize::new(0));
        let p1_after = make_provider(1, 200, ok_sse, Arc::clone(&hits_1_after));
        let (out_1_blocked, attempts_1_blocked) = p1_after.stream_with_policy(
            &req_a,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert!(matches!(
            out_1_blocked,
            ProviderOutcome::HttpError { status: 429, .. }
        ));
        assert_eq!(attempts_1_blocked, 0);
        assert_eq!(hits_1_after.load(Ordering::SeqCst), 0);

        assert_eq!(
            p2_ok.healthy_providers_for_model("model-a"),
            vec!["shared_prov"]
        );
        assert_eq!(
            p2_ok.healthy_providers_for_model("model-b"),
            vec!["shared_prov"]
        );
        assert!(p2_ok.has_healthy_alternate_model("other"));
        let (out_2_after, attempts_2_after) = p2_ok.stream_with_policy(
            &req_a,
            &mut |_| {},
            &cancel,
            None,
            None,
            None,
            None,
            false,
            &cache,
        );
        assert!(matches!(out_2_after, ProviderOutcome::Completed { .. }));
        assert_eq!(attempts_2_after, 1);
        assert_eq!(hits_2_ok.load(Ordering::SeqCst), 2);
        assert!(p1_after.healthy_providers_for_model("model-a").is_empty());

        // 4. Direct `*_for_owner` API keeps state, cooldown lists, hydration, rate limits,
        //    and success clearing strictly partitioned by owner_user_id.
        let ep_key = model_a.endpoint_key();
        let cred_key = model_a.credential_scope_key();
        assert_eq!(cb.state_for_owner(1, &ep_key), CircuitState::Open);
        assert_eq!(cb.state_for_owner(2, &ep_key), CircuitState::Closed);
        assert_eq!(cb.state(&ep_key), CircuitState::Closed);
        assert!(cb
            .target_quota_exhausted_until_for_owner(1, &model_b_same_cred)
            .is_some());
        assert!(cb
            .target_quota_exhausted_until_for_owner(2, &model_b_same_cred)
            .is_none());
        assert_eq!(cb.active_credential_cooldowns_for_owner(1).len(), 1);
        assert!(cb.active_credential_cooldowns_for_owner(2).is_empty());
        assert!(cb.active_credential_cooldowns().is_empty());
        assert!(cb
            .select_available_for_owner(1, std::slice::from_ref(&model_a))
            .is_empty());
        assert_eq!(
            cb.select_available_for_owner(2, std::slice::from_ref(&model_a))
                .len(),
            1
        );

        cb.record_rate_limit_for_owner(3, &ep_key, Some(now_ms + 120_000), None);
        assert_eq!(cb.state_for_owner(3, &ep_key), CircuitState::Open);
        assert_eq!(cb.state_for_owner(2, &ep_key), CircuitState::Closed);
        cb.record_success_for_owner(2, &ep_key);
        assert_eq!(cb.state_for_owner(3, &ep_key), CircuitState::Open);

        cb.hydrate_quota_exhausted_for_owner(4, &cred_key, reset_ms, "hydrated for 4");
        assert_eq!(
            cb.state_for_target_for_owner(4, &model_b_same_cred),
            CircuitState::Open
        );
        assert_eq!(
            cb.state_for_target_for_owner(5, &model_b_same_cred),
            CircuitState::Closed
        );
        assert_eq!(
            cb.state_for_target(&model_b_same_cred),
            CircuitState::Closed
        );

        cb.record_success_for_target_for_owner(1, &model_a);
        assert_eq!(
            cb.state_for_target_for_owner(1, &model_a),
            CircuitState::Closed
        );
        assert_eq!(
            cb.state_for_target_for_owner(4, &model_b_same_cred),
            CircuitState::Open
        );
        assert_eq!(cb.state_for_owner(3, &ep_key), CircuitState::Open);
    }

    #[test]
    fn google_temporary_spend_cap_rate_limit_retries_and_never_poisons_credential_or_siblings() {
        use crate::engine::types::Role;
        use std::sync::atomic::AtomicUsize;

        let now_ms = 1_797_951_899_000u64; // 2026-12-22 23:04:59+08
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        let quota_hits = Arc::new(AtomicUsize::new(0));
        let quota_hits_obs = Arc::clone(&quota_hits);
        cb.set_quota_observer(Some(Arc::new(move |_, _, _, _| {
            quota_hits_obs.fetch_add(1, Ordering::SeqCst);
        })));

        let neon = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            api_key: "sk-test".into(),
            wire_model_id: "models/gemini-4-neon".into(),
            provider_id: "sub_credit_antigravity".into(),
            credential_id: "cred_95322c8b435cc8783eff664cd0ca5eef".into(),
            max_tokens: 256,
            ..WireEndpointTarget::default()
        };
        let sibling_helium = WireEndpointTarget {
            wire_model_id: "models/gemini-helium".into(),
            ..neon.clone()
        };

        struct TempSpendCapTransport {
            calls: Arc<AtomicUsize>,
        }
        impl StreamingTransportPort for TempSpendCapTransport {
            fn open_stream(
                &self,
                _request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    let body = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying."}}]"#;
                    return Ok(StreamingHttpBody {
                        status: 429,
                        retry_after_secs: None,
                        response_meta: UpstreamResponseMeta::default(),
                        reader: Box::new(std::io::Cursor::new(body.as_bytes().to_vec())),
                    });
                }
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"recovered-from-temp-spend-cap\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(sse.as_bytes().to_vec())),
                })
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let sleeps_cb = Arc::clone(&sleeps);
        let mut routes = HashMap::new();
        routes.insert("gemini-4-neon".into(), vec![neon.clone()]);
        let provider = ResilientStreamingProvider {
            routes,
            transport: TempSpendCapTransport {
                calls: Arc::clone(&calls),
            },
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "mxxtr070bhr8bl".into(),
            working_dir: String::new(),
            trace_id: "t-temp-spend-cap".into(),
            sleep_fn: Some(Arc::new(move |d, _| {
                sleeps_cb.lock().unwrap().push(d);
                true
            })),
            circuit_breaker: Some(cb.clone()),
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 1,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest {
            allow_tools: false,
            model: "gemini-4-neon".into(),
            messages: vec![Arc::new(Message::text(Role::User, "hi"))],
            round: 1,
        };
        let mut streamed = String::new();
        let outcome = provider.stream(
            &req,
            &mut |item| {
                if let StreamItem::Text(s) = item {
                    streamed.push_str(&s);
                }
            },
            &CancelToken::new(),
        );
        assert!(
            matches!(outcome, ProviderOutcome::Completed { .. }),
            "{outcome:?}"
        );
        assert_eq!(streamed, "recovered-from-temp-spend-cap");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!sleeps.lock().unwrap().is_empty());
        assert_eq!(
            quota_hits.load(Ordering::SeqCst),
            0,
            "temporary monthly-spending-cap throttle must never trip quota_observer"
        );
        assert!(
            cb.target_quota_exhausted_until_for_owner(1, &sibling_helium)
                .is_none(),
            "sibling model on shared credential must remain healthy"
        );
    }

    #[test]
    fn http_200_clears_exhausted_authority_and_invokes_recovery_observer_once() {
        let now_ms = 1_797_951_900_000u64;
        let reset_ms = now_ms + 32_000_000;
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        let recoveries = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
        let rec_obs = Arc::clone(&recoveries);
        cb.set_recovery_observer(Some(Arc::new(move |owner, target| {
            rec_obs
                .lock()
                .unwrap()
                .push((owner, target.credential_scope_key()));
        })));

        let target = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
            api_key: "sk-test".into(),
            wire_model_id: "models/gemini-4-neon".into(),
            provider_id: "sub_credit_antigravity".into(),
            credential_id: "cred_95322c8b435cc8783eff664cd0ca5eef".into(),
            max_tokens: 256,
            ..WireEndpointTarget::default()
        };
        cb.record_quota_exhausted(1, &target, Some(reset_ms), "quota exceeded", None);
        assert_eq!(
            cb.state_for_target_for_owner(1, &target),
            CircuitState::Open
        );
        assert!(!cb
            .authority()
            .evaluate_route("", 1, &target.to_route_identity("", 0), 0, now_ms)
            .is_admissible());

        // Real HTTP 200 clears BOTH legacy endpoints AND SupplyHealthAuthority,
        // and notifies recovery_observer so durable SupplyHealthLedger clears too.
        let _ = cb.record_target_success_with_telemetry_for_owner(
            1,
            &target,
            "mxxth1ow102our",
            "mxxth1ow102our|gemini-4-neon",
            false,
            &UpstreamResponseMeta::default(),
        );
        assert_eq!(
            cb.state_for_target_for_owner(1, &target),
            CircuitState::Closed
        );
        assert!(cb
            .authority()
            .evaluate_route("", 1, &target.to_route_identity("", 0), 0, now_ms)
            .is_admissible());
        assert_eq!(
            *recoveries.lock().unwrap(),
            vec![(
                1,
                "cred:sub_credit_antigravity:cred_95322c8b435cc8783eff664cd0ca5eef:".to_owned()
            )]
        );

        // Subsequent normal healthy HTTP 200 must NOT emit redundant durable writes.
        let _ = cb.record_target_success_with_telemetry_for_owner(
            1,
            &target,
            "mxxth1ow102our",
            "mxxth1ow102our|gemini-4-neon",
            false,
            &UpstreamResponseMeta::default(),
        );
        assert_eq!(recoveries.lock().unwrap().len(), 1);
    }

    #[test]
    fn hydrate_quota_exhausted_skips_stale_misclassified_rate_limit_details() {
        let now_ms = 1_797_951_900_000u64;
        let reset_ms = now_ms + 32_000_000;
        let cb = ProviderCircuitBreaker::with_clock(
            3,
            Duration::from_secs(30),
            Arc::new(move || now_ms),
        );
        let target = WireEndpointTarget {
            provider_id: "sub_credit_antigravity".into(),
            credential_id: "cred_95322c8b435cc8783eff664cd0ca5eef".into(),
            wire_model_id: "models/gemini-4-neon".into(),
            ..WireEndpointTarget::default()
        };
        let cred_key = target.credential_scope_key();
        cb.hydrate_quota_exhausted_for_owner(
            1,
            &cred_key,
            reset_ms,
            "Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying.",
        );
        assert_eq!(
            cb.state_for_target_for_owner(1, &target),
            CircuitState::Closed
        );
        assert!(cb
            .authority()
            .evaluate_route("", 1, &target.to_route_identity("", 0), 0, now_ms)
            .is_admissible());

        // Real quota exhaustion still hydrates normally.
        cb.hydrate_quota_exhausted_for_owner(
            1,
            &cred_key,
            reset_ms,
            "credit_balance_exhausted: You have no credits remaining.",
        );
        assert_eq!(
            cb.state_for_target_for_owner(1, &target),
            CircuitState::Open
        );
    }

    #[test]
    fn empty_responses_account_hint_falls_back_to_responses() {
        let persistent_output = json!([
            {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "opaque"}
        ]);
        let done = stream::Finished {
            message: serde_json::Map::new(),
            provider_finish_reason: Some("stop".into()),
            saw_done: true,
            saw_finish_reason: true,
            malformed_frame_count: 0,
            state: "provider_finished",
            model_refusal: None,
            usage: serde_json::Map::new(),
            normalized: crate::stream::Normalized::default(),
            convention: "responses",
            split_input: (0, 0),
            responses_reasoning_items: Vec::new(),
            responses_persistent_output: Some(persistent_output.clone()),
        };
        let from_empty = reasoning_from_finished(&done, Protocol::Responses, Some(""));
        let from_none = reasoning_from_finished(&done, Protocol::Responses, None);
        assert_eq!(from_empty.len(), 1);
        assert_eq!(
            from_empty[0].provider_hint.as_deref(),
            Some("persistent-output:responses")
        );
        assert_eq!(from_empty[0].provider_hint, from_none[0].provider_hint);

        let mut done_reasoning = done;
        done_reasoning.responses_persistent_output = None;
        done_reasoning.responses_reasoning_items = persistent_output.as_array().unwrap().clone();
        let reasoning_blocks =
            reasoning_from_finished(&done_reasoning, Protocol::Responses, Some(""));
        assert_eq!(reasoning_blocks.len(), 1);
        assert_eq!(
            reasoning_blocks[0].provider_hint.as_deref(),
            Some("responses")
        );
    }

    #[test]
    fn target_is_loopback_matches_ipv4_mapped_loopback() {
        for loopback in [
            "localhost",
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "[::1]",
            "::ffff:127.0.0.1",
            "[::ffff:127.0.0.1]",
            "::ffff:127.0.0.2",
        ] {
            assert!(
                target_is_loopback(loopback),
                "expected loopback for {loopback}"
            );
        }
        assert_eq!(
            target_is_loopback("::ffff:127.0.0.1"),
            target_is_loopback("127.0.0.1")
        );
        for non_loopback in ["1.1.1.1", "10.0.0.1", "::ffff:1.1.1.1", "example.com"] {
            assert!(
                !target_is_loopback(non_loopback),
                "expected non-loopback for {non_loopback}"
            );
        }
    }
}

#[cfg(test)]
mod connect_tcp_tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    #[test]
    fn connect_tcp_and_proxy_tunnel_returns_cancelled_before_dialing() {
        let transport = HttpStreamingTransport::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);
        let target = ParsedHttpUrl::parse(&format!("http://{closed_addr}/v1/chat")).unwrap();
        let cancel = CancelToken::new();
        cancel.cancel("planned_restart");
        let res = transport.connect_tcp_and_proxy_tunnel(&target, None, &cancel);
        assert!(
            matches!(res, Err(DialFailure::Cancelled)),
            "pre-cancelled connect must return DialFailure::Cancelled without dialing"
        );
    }

    #[test]
    fn connect_tcp_and_proxy_tunnel_honors_mid_dial_cancel_and_timeout() {
        // 1. Mid-dial cancel returns promptly even when DNS/SYN blocks.
        {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let cancel = CancelToken::new();
            let cancel_trigger = cancel.clone();
            let canceller = std::thread::spawn(move || {
                entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                std::thread::sleep(Duration::from_millis(25));
                let _ = cancel_trigger.cancel("planned_restart");
            });
            let started = Instant::now();
            let res = connect_tcp_with_cancel_using(
                "blocked.invalid",
                443,
                Duration::from_secs(5),
                &cancel,
                move |_, _, _, _| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    let _ = done_tx.send(());
                    Err(io::Error::new(io::ErrorKind::TimedOut, "late"))
                },
            );
            let elapsed = started.elapsed();
            canceller.join().unwrap();
            let _ = release_tx.send(());
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(res, Err(DialFailure::Cancelled)));
            assert!(
                elapsed < Duration::from_secs(1),
                "mid-dial cancel stalled for {elapsed:?}"
            );
        }

        // 2. Short caller timeout bounds a stalled dial without cancel.
        {
            let (release_tx, release_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let cancel = CancelToken::new();
            let timeout = Duration::from_millis(60);
            let started = Instant::now();
            let res = connect_tcp_with_cancel_using(
                "blocked.invalid",
                443,
                timeout,
                &cancel,
                move |_, _, _, _| {
                    let _ = release_rx.recv();
                    let _ = done_tx.send(());
                    Err(io::Error::other("late"))
                },
            );
            let elapsed = started.elapsed();
            let _ = release_tx.send(());
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(
                matches!(
                    res,
                    Err(DialFailure::Network(TransportFailure::NotDelivered(ref msg)))
                        if msg.contains("timed out")
                ),
                "expected timed out DialFailure::Network"
            );
            assert!(
                elapsed >= Duration::from_millis(40) && elapsed < Duration::from_secs(1),
                "timeout elapsed {elapsed:?} outside expected range"
            );
        }

        // 3. Zero timeout fails immediately without invoking the dialer.
        {
            let invoked = Arc::new(AtomicBool::new(false));
            let invoked_bg = Arc::clone(&invoked);
            let res = connect_tcp_with_cancel_using(
                "blocked.invalid",
                443,
                Duration::ZERO,
                &CancelToken::new(),
                move |_, _, _, _| {
                    invoked_bg.store(true, Ordering::SeqCst);
                    Err(io::Error::new(io::ErrorKind::TimedOut, "unexpected"))
                },
            );
            assert!(matches!(res, Err(DialFailure::Network(_))));
            assert!(!invoked.load(Ordering::SeqCst));
        }

        // 4. Silent loopback HTTP CONNECT proxy honors both short timeout and cancel.
        {
            let transport = HttpStreamingTransport::new().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let proxy_addr = listener.local_addr().unwrap();
            let (stop_tx, stop_rx) = mpsc::channel();
            let server = std::thread::spawn(move || {
                let mut held = Vec::new();
                for _ in 0..2 {
                    if let Ok((sock, _)) = listener.accept() {
                        held.push(sock);
                    }
                }
                let _ = stop_rx.recv_timeout(Duration::from_secs(5));
                drop(held);
            });
            let target = ParsedHttpUrl::parse("https://example.invalid/v1/chat").unwrap();
            let proxy = ParsedProxy::parse_http(&format!("http://{proxy_addr}")).unwrap();

            let started = Instant::now();
            let timed = transport.connect_tcp_and_proxy_tunnel_with_timeout(
                &target,
                Some(&proxy),
                Duration::from_millis(80),
                &CancelToken::new(),
            );
            assert!(matches!(timed, Err(DialFailure::Network(_))));
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "silent proxy timeout stalled for {:?}",
                started.elapsed()
            );

            let cancel = CancelToken::new();
            let cancel_trigger = cancel.clone();
            let canceller = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(25));
                let _ = cancel_trigger.cancel("planned_restart");
            });
            let cancel_started = Instant::now();
            let cancelled = transport.connect_tcp_and_proxy_tunnel_with_timeout(
                &target,
                Some(&proxy),
                Duration::from_secs(5),
                &cancel,
            );
            canceller.join().unwrap();
            assert!(matches!(cancelled, Err(DialFailure::Cancelled)));
            assert!(
                cancel_started.elapsed() < Duration::from_secs(1),
                "silent proxy cancel stalled for {:?}",
                cancel_started.elapsed()
            );
            let _ = stop_tx.send(());
            server.join().unwrap();
        }

        // 5. Healthy loopback TCP connect succeeds and leaves streaming timeouts unset.
        {
            let transport = HttpStreamingTransport::new().unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let target = ParsedHttpUrl::parse(&format!("http://{addr}/v1/chat")).unwrap();
            let Ok((stream, _guard)) =
                transport.connect_tcp_and_proxy_tunnel(&target, None, &CancelToken::new())
            else {
                panic!("expected loopback connect to succeed");
            };
            assert_eq!(stream.read_timeout().unwrap(), None);
            assert_eq!(stream.write_timeout().unwrap(), None);
        }
    }
}

#[cfg(test)]
mod http1_bounded_framing_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct InfiniteRepeatingReader {
        prefix: Vec<u8>,
        prefix_pos: usize,
        pattern: Vec<u8>,
        pattern_pos: usize,
        bytes_read: Arc<AtomicUsize>,
    }

    impl InfiniteRepeatingReader {
        fn new(prefix: &[u8], pattern: &[u8], bytes_read: Arc<AtomicUsize>) -> Self {
            Self {
                prefix: prefix.to_vec(),
                prefix_pos: 0,
                pattern: pattern.to_vec(),
                pattern_pos: 0,
                bytes_read,
            }
        }
    }

    impl Read for InfiniteRepeatingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.prefix_pos < self.prefix.len() {
                let n = buf.len().min(self.prefix.len() - self.prefix_pos);
                buf[..n].copy_from_slice(&self.prefix[self.prefix_pos..self.prefix_pos + n]);
                self.prefix_pos += n;
                self.bytes_read.fetch_add(n, Ordering::Relaxed);
                return Ok(n);
            }
            for slot in buf.iter_mut() {
                *slot = self.pattern[self.pattern_pos];
                self.pattern_pos = (self.pattern_pos + 1) % self.pattern.len();
            }
            self.bytes_read.fetch_add(buf.len(), Ordering::Relaxed);
            Ok(buf.len())
        }
    }

    fn chunked_head() -> Http1ResponseHead {
        Http1ResponseHead {
            status: 200,
            chunked: true,
            content_length: None,
            retry_after_secs: None,
            response_meta: UpstreamResponseMeta::default(),
        }
    }

    #[test]
    fn provider_wire_rejects_unbounded_http1_framing() {
        for (prefix, pattern) in [
            (&b""[..], &b"a"[..]),
            (&b"HTTP/1.1 200 OK\r\nX-Big: "[..], &b"a"[..]),
            (&b""[..], &b"HTTP/1.1 100 Continue\r\n\r\n"[..]),
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let mut reader = BufReader::new(InfiniteRepeatingReader::new(
                prefix,
                pattern,
                Arc::clone(&count),
            ));
            let err = read_http1_head(&mut reader).expect_err("unbounded head must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(
                count.load(Ordering::Relaxed) <= MAX_HEADER_BYTES + 8192,
                "read too many bytes: {}",
                count.load(Ordering::Relaxed)
            );
        }

        // Oversized chunk-size line, infinite trailers, oversized trailer, and blank line.
        let mut sink = [0u8; 16];
        for (prefix, pattern) in [
            (&b"5;"[..], &b"a"[..]),
            (&b"0\r\n"[..], &b"X-Trailer: a\r\n"[..]),
            (&b"0\r\nX-Big: "[..], &b"a"[..]),
            (&b""[..], &b"\r\n"[..]),
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let mut reader = Http1BodyReader::new(
                BufReader::new(InfiniteRepeatingReader::new(
                    prefix,
                    pattern,
                    Arc::clone(&count),
                )),
                &chunked_head(),
            );
            let err = reader
                .read(&mut sink)
                .expect_err("unbounded chunked framing must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(
                count.load(Ordering::Relaxed) <= prefix.len() + MAX_HEADER_BYTES + 8192,
                "read too many bytes: {}",
                count.load(Ordering::Relaxed)
            );
        }

        // Unbounded garbage after chunk payload fails in consume_crlf_into without reading far.
        let post_chunk_count = Arc::new(AtomicUsize::new(0));
        let mut post_chunk = Http1BodyReader::new(
            BufReader::with_capacity(
                16,
                InfiniteRepeatingReader::new(b"5\r\nhello", b"a", Arc::clone(&post_chunk_count)),
            ),
            &chunked_head(),
        );
        let mut payload = [0u8; 5];
        post_chunk
            .read_exact(&mut payload)
            .expect("first chunk payload");
        assert_eq!(&payload, b"hello");
        let err = post_chunk
            .read(&mut sink)
            .expect_err("oversized post-chunk crlf must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(post_chunk_count.load(Ordering::Relaxed) <= 32);

        // consume_crlf_into rejects >2 bytes and invalid endings without reading unboundedly.
        let mut line_buf = String::new();
        for bad in [&b"   \r\n"[..], &b"\rX"[..], &b"\r"[..], &b"\r\r\n"[..]] {
            let res = consume_crlf_into(&mut io::Cursor::new(bad), &mut line_buf);
            assert!(
                res.as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::InvalidData),
                "expected InvalidData for {bad:?}, got {res:?}"
            );
        }
        assert_eq!(
            consume_crlf_into(&mut io::Cursor::new(&b""[..]), &mut line_buf)
                .expect_err("empty crlf")
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        for good in [&b"\r\nnext"[..], &b"\nnext"[..]] {
            let mut c = io::Cursor::new(good);
            consume_crlf_into(&mut c, &mut line_buf).expect("valid terminator");
            assert_eq!(&good[c.position() as usize..], b"next");
        }
        let crlf_count = Arc::new(AtomicUsize::new(0));
        let mut crlf_reader = BufReader::with_capacity(
            1,
            InfiniteRepeatingReader::new(b"", b"a", Arc::clone(&crlf_count)),
        );
        let err = consume_crlf_into(&mut crlf_reader, &mut line_buf)
            .expect_err("infinite crlf must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            crlf_count.load(Ordering::Relaxed) <= 3,
            "crlf read too many bytes: {}",
            crlf_count.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn provider_wire_content_length_and_legitimate_framing() {
        for raw in [
            "HTTP/1.1 200 OK\r\nContent-Length: 10, 20\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: \r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Length: 20\r\n\r\n",
        ] {
            let res = read_http1_head(&mut io::Cursor::new(raw.as_bytes()));
            assert!(
                res.as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::InvalidData),
                "expected InvalidData for {raw:?}, got {res:?}"
            );
        }

        let head = read_http1_head(&mut io::Cursor::new(
            &b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\nContent-Length: 5\r\n\r\n"[..],
        ))
        .expect("100 Continue + identical Content-Length succeeds");
        assert_eq!(head.status, 200);
        assert_eq!(head.content_length, Some(5));

        // Transfer-Encoding: chunked takes precedence over valid Content-Length.
        let te_head = read_http1_head(&mut io::Cursor::new(
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n"[..],
        ))
        .expect("chunked + valid Content-Length");
        assert!(te_head.chunked);
        assert_eq!(te_head.content_length, None);

        // Exact MAX_HEADER_BYTES succeeds; MAX_HEADER_BYTES + 1 fails.
        let head_prefix = b"HTTP/1.1 200 OK\r\nX-Pad: ";
        let head_suffix = b"\r\n\r\n";
        let mut exact = Vec::with_capacity(MAX_HEADER_BYTES + 1);
        exact.extend_from_slice(head_prefix);
        exact.resize(MAX_HEADER_BYTES - head_suffix.len(), b'x');
        exact.extend_from_slice(head_suffix);
        assert_eq!(
            read_http1_head(&mut io::Cursor::new(&exact))
                .expect("exact head")
                .status,
            200
        );
        exact.insert(head_prefix.len(), b'x');
        assert_eq!(
            read_http1_head(&mut io::Cursor::new(&exact))
                .expect_err("head + 1")
                .kind(),
            io::ErrorKind::InvalidData
        );

        let mut chunked = Http1BodyReader::new(
            io::Cursor::new(&b"5\r\nhello\r\n0\r\nX-Trailer: ok\r\n\r\n"[..]),
            &chunked_head(),
        );
        let mut body = String::new();
        chunked.read_to_string(&mut body).expect("chunked body");
        assert_eq!(body, "hello");
    }
}

#[cfg(test)]
mod bounded_body_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct CountingReader {
        data: Vec<u8>,
        pos: usize,
        max_chunk: usize,
        bytes_read: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
        cancel_after: Option<(usize, CancelToken)>,
    }

    impl CountingReader {
        fn new(
            data: Vec<u8>,
            max_chunk: usize,
            bytes_read: Arc<AtomicUsize>,
            dropped: Arc<AtomicBool>,
        ) -> Self {
            Self {
                data,
                pos: 0,
                max_chunk,
                bytes_read,
                dropped,
                cancel_after: None,
            }
        }

        fn with_cancel_after(mut self, after: usize, cancel: CancelToken) -> Self {
            self.cancel_after = Some((after, cancel));
            self
        }
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let remaining = self.data.len().saturating_sub(self.pos);
            if remaining == 0 {
                return Ok(0);
            }
            let n = remaining.min(buf.len()).min(self.max_chunk);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            let total = self.bytes_read.fetch_add(n, Ordering::SeqCst) + n;
            if let Some((after, cancel)) = &self.cancel_after {
                if total >= *after {
                    cancel.cancel("test-cancel");
                }
            }
            Ok(n)
        }
    }

    impl Drop for CountingReader {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    fn openai_prepared_request() -> PreparedRequest {
        let req = ProviderRequest::new(
            "gpt-5".into(),
            vec![Message::text(super::super::types::Role::User, "hi")],
            1,
            false,
        );
        prepare(
            &req,
            &RequestOptions {
                protocol: Protocol::OpenAi,
                route: RouteSpec::plain("http://127.0.0.1:1/v1", "sk-test"),
                max_tokens: 1024,
                temperature: None,
                tools: None,
                reasoning: None,
            },
        )
        .expect("prepare openai request")
    }

    #[test]
    fn stream_decode_non_200_caps_error_body_and_honors_cancel() {
        let prepared = openai_prepared_request();

        // Huge error stream stops at MAX_ERROR_BODY_BYTES for both aligned and misaligned reads.
        for (status, max_chunk) in [(500u16, 4096usize), (502, 1000)] {
            let mut payload = vec![b'e'; MAX_ERROR_BODY_BYTES * 10];
            // Place a 3-byte UTF-8 sequence ('中') straddling the cap boundary.
            payload[MAX_ERROR_BODY_BYTES - 1..MAX_ERROR_BODY_BYTES + 2]
                .copy_from_slice("中".as_bytes());
            let expected = payload[..MAX_ERROR_BODY_BYTES].to_vec();
            let bytes_read = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicBool::new(false));
            let body = StreamingHttpBody {
                status,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(CountingReader::new(
                    payload,
                    max_chunk,
                    Arc::clone(&bytes_read),
                    Arc::clone(&dropped),
                )),
            };
            let report = stream_decode(
                &prepared,
                body,
                "trace-err-cap",
                &mut |_| {},
                &CancelToken::new(),
            );
            assert!(
                dropped.load(Ordering::SeqCst),
                "reader must be dropped on cap (status={status}, max_chunk={max_chunk})"
            );
            assert!(
                bytes_read.load(Ordering::SeqCst) <= MAX_ERROR_BODY_BYTES,
                "consumed {} > {MAX_ERROR_BODY_BYTES} (max_chunk={max_chunk})",
                bytes_read.load(Ordering::SeqCst)
            );
            assert_eq!(bytes_read.load(Ordering::SeqCst), MAX_ERROR_BODY_BYTES);
            assert_eq!(report.response.status, Some(status));
            assert!(report.response.failure.is_none());
            assert_eq!(report.response.body, expected);
            assert!(
                !matches!(
                    report.outcome,
                    ProviderOutcome::Cancelled { .. } | ProviderOutcome::Completed { .. }
                ),
                "unexpected outcome: {:?}",
                report.outcome
            );
        }

        // Short error body is read completely.
        let short = b"upstream overloaded".to_vec();
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let report = stream_decode(
            &prepared,
            StreamingHttpBody {
                status: 503,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(CountingReader::new(
                    short.clone(),
                    4096,
                    Arc::clone(&bytes_read),
                    Arc::clone(&dropped),
                )),
            },
            "trace-err-short",
            &mut |_| {},
            &CancelToken::new(),
        );
        assert_eq!(bytes_read.load(Ordering::SeqCst), short.len());
        assert_eq!(report.response.body, short);

        // Pre-cancelled token performs zero reads.
        let pre_cancel = CancelToken::new();
        pre_cancel.cancel("pre");
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let report = stream_decode(
            &prepared,
            StreamingHttpBody {
                status: 500,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(CountingReader::new(
                    vec![b'x'; MAX_ERROR_BODY_BYTES * 2],
                    4096,
                    Arc::clone(&bytes_read),
                    Arc::clone(&dropped),
                )),
            },
            "trace-err-precancel",
            &mut |_| {},
            &pre_cancel,
        );
        assert!(matches!(report.outcome, ProviderOutcome::Cancelled { .. }));
        assert_eq!(bytes_read.load(Ordering::SeqCst), 0);

        // Cancellation mid-stream stops before reaching MAX_ERROR_BODY_BYTES.
        let mid_cancel = CancelToken::new();
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let report = stream_decode(
            &prepared,
            StreamingHttpBody {
                status: 500,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(
                    CountingReader::new(
                        vec![b'x'; MAX_ERROR_BODY_BYTES * 2],
                        1024,
                        Arc::clone(&bytes_read),
                        Arc::clone(&dropped),
                    )
                    .with_cancel_after(1024, mid_cancel.clone()),
                ),
            },
            "trace-err-midcancel",
            &mut |_| {},
            &mid_cancel,
        );
        assert!(matches!(report.outcome, ProviderOutcome::Cancelled { .. }));
        assert_eq!(bytes_read.load(Ordering::SeqCst), 1024);

        // Cancellation fired during the final read filling MAX_ERROR_BODY_BYTES is still honored.
        let end_cancel = CancelToken::new();
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let report = stream_decode(
            &prepared,
            StreamingHttpBody {
                status: 500,
                retry_after_secs: None,
                response_meta: UpstreamResponseMeta::default(),
                reader: Box::new(
                    CountingReader::new(
                        vec![b'x'; MAX_ERROR_BODY_BYTES * 2],
                        4096,
                        Arc::clone(&bytes_read),
                        Arc::clone(&dropped),
                    )
                    .with_cancel_after(MAX_ERROR_BODY_BYTES, end_cancel.clone()),
                ),
            },
            "trace-err-endcancel",
            &mut |_| {},
            &end_cancel,
        );
        assert!(matches!(report.outcome, ProviderOutcome::Cancelled { .. }));
        assert_eq!(bytes_read.load(Ordering::SeqCst), MAX_ERROR_BODY_BYTES);
    }

    #[test]
    fn gemini_cached_contents_create_bounds_response_body() {
        struct FixedCacheBodyTransport {
            payload: Vec<u8>,
            bytes_read: Arc<AtomicUsize>,
            dropped: Arc<AtomicBool>,
        }

        impl StreamingTransportPort for FixedCacheBodyTransport {
            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                assert!(request.url.contains("cachedContents"), "{}", request.url);
                Ok(StreamingHttpBody {
                    status: 200,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(CountingReader::new(
                        self.payload.clone(),
                        8192,
                        Arc::clone(&self.bytes_read),
                        Arc::clone(&self.dropped),
                    )),
                })
            }
        }

        let padded_cache_json = |name: &str, total_len: usize| -> Vec<u8> {
            let prefix =
                format!(r#"{{"name":"{name}","expireTime":"2099-01-01T00:00:00Z","pad":""#);
            let suffix = r#""}"#;
            let mut out = Vec::with_capacity(total_len);
            out.extend_from_slice(prefix.as_bytes());
            out.resize(total_len - suffix.len(), b'p');
            out.extend_from_slice(suffix.as_bytes());
            assert_eq!(out.len(), total_len);
            out
        };

        let run_case = |payload: Vec<u8>| -> (Option<String>, usize, bool, String) {
            let bytes_read = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicBool::new(false));
            let target = WireEndpointTarget {
                provider_id: "google".into(),
                protocol: Protocol::Gemini,
                base_url: "https://generativelanguage.googleapis.com/v1beta".into(),
                api_key: "test-key".into(),
                wire_model_id: "gemini-2.5-pro".into(),
                credential_id: "default".into(),
                ..WireEndpointTarget::default()
            };
            let mut routes = HashMap::new();
            routes.insert("gemini-2.5-pro".into(), vec![target.clone()]);
            let provider = ResilientStreamingProvider {
                routes,
                transport: FixedCacheBodyTransport {
                    payload,
                    bytes_read: Arc::clone(&bytes_read),
                    dropped: Arc::clone(&dropped),
                },
                retry: RetryBackoffConfig::default(),
                temperature: None,
                tools: None,
                reasoning: None,
                lineage: "gcache-bound-test".into(),
                working_dir: String::new(),
                trace_id: "gc-bound".into(),
                sleep_fn: Some(Arc::new(|_, _| true)),
                circuit_breaker: None,
                wire_extras: None,
                oauth_manager: None,
                owner_user_id: 0,
                lazy_fallback_routes: None,
            };
            let large_sys = "You are a coding assistant.\n".repeat(800);
            let mut sys_msg = Message::text(super::super::types::Role::System, large_sys);
            sys_msg.cache_breakpoint = true;
            let req = ProviderRequest::new(
                "gemini-2.5-pro".into(),
                vec![
                    sys_msg,
                    Message::text(super::super::types::Role::User, "hello"),
                ],
                1,
                false,
            );
            let mut prepared = provider
                .prepare_for_target(
                    &req, &target, None, None, false, false, false, false, false, false,
                )
                .expect("prepare gemini request");
            let registry = GeminiExplicitCacheRegistry::for_test();
            let result = provider.maybe_apply_gemini_explicit_cache(
                &req,
                &target,
                &mut prepared,
                "gc-bound",
                &CancelToken::new(),
                &registry,
            );
            (
                result,
                bytes_read.load(Ordering::SeqCst),
                dropped.load(Ordering::SeqCst),
                String::from_utf8_lossy(&prepared.sealed.payload).into_owned(),
            )
        };

        // Oversized response (4x MAX_HEADER_BYTES and MAX_HEADER_BYTES + 1) stops at MAX_HEADER_BYTES + 1 and returns None.
        for total in [MAX_HEADER_BYTES * 4, MAX_HEADER_BYTES + 1] {
            let (res, read, dropped, _) = run_case(padded_cache_json("cachedContents/big", total));
            assert!(res.is_none(), "total={total} must be rejected");
            assert_eq!(read, MAX_HEADER_BYTES + 1, "total={total} consumed {read}");
            assert!(dropped, "total={total} reader must be dropped");
        }

        // Exact MAX_HEADER_BYTES valid JSON parses and rewrites payload.
        let (res, read, dropped, rewritten) = run_case(padded_cache_json(
            "cachedContents/exact-cap",
            MAX_HEADER_BYTES,
        ));
        assert!(res.is_some(), "exact MAX_HEADER_BYTES must succeed");
        assert_eq!(read, MAX_HEADER_BYTES);
        assert!(dropped);
        assert!(
            rewritten.contains("cachedContents/exact-cap"),
            "{rewritten}"
        );

        // Normal small JSON response succeeds.
        let small =
            br#"{"name":"cachedContents/small","expireTime":"2099-01-01T00:00:00Z"}"#.to_vec();
        let small_len = small.len();
        let (res, read, dropped, rewritten) = run_case(small);
        assert!(res.is_some(), "small valid response must succeed");
        assert_eq!(read, small_len);
        assert!(dropped);
        assert!(rewritten.contains("cachedContents/small"), "{rewritten}");
    }

    #[cfg(unix)]
    #[test]
    fn h2_closed_before_body_complete_falls_back_to_http1_and_succeeds() {
        use std::io::Read as _;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // Generate an ephemeral CA + end-entity TLS cert for 127.0.0.1 via `openssl`
        // (`rustls-webpki` requires CA:FALSE on the leaf cert).
        let dir = tempfile::tempdir().unwrap();
        let ca_key = dir.path().join("ca.key");
        let ca_pem = dir.path().join("ca.pem");
        let ca_der_path = dir.path().join("ca.der");
        let leaf_key = dir.path().join("leaf.key");
        let leaf_csr = dir.path().join("leaf.csr");
        let leaf_pem = dir.path().join("leaf.pem");
        let leaf_ext = dir.path().join("leaf.ext");
        let cert_der_path = dir.path().join("cert.der");
        let key_der_path = dir.path().join("key.der");
        std::fs::write(
            &leaf_ext,
            "basicConstraints=critical,CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=IP:127.0.0.1\n",
        )
        .unwrap();
        let gen_ok = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-subj",
                "/CN=TofuTestCA",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-days",
                "1",
                "-keyout",
                ca_key.to_str().unwrap(),
                "-out",
                ca_pem.to_str().unwrap(),
            ])
            .output();
        let Ok(out) = gen_ok else {
            return;
        };
        if !out.status.success() {
            return;
        }
        assert!(std::process::Command::new("openssl")
            .args([
                "req",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-subj",
                "/CN=127.0.0.1",
                "-keyout",
                leaf_key.to_str().unwrap(),
                "-out",
                leaf_csr.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("openssl")
            .args([
                "x509",
                "-req",
                "-in",
                leaf_csr.to_str().unwrap(),
                "-CA",
                ca_pem.to_str().unwrap(),
                "-CAkey",
                ca_key.to_str().unwrap(),
                "-CAcreateserial",
                "-days",
                "1",
                "-extfile",
                leaf_ext.to_str().unwrap(),
                "-out",
                leaf_pem.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("openssl")
            .args([
                "x509",
                "-in",
                ca_pem.to_str().unwrap(),
                "-outform",
                "DER",
                "-out",
                ca_der_path.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("openssl")
            .args([
                "x509",
                "-in",
                leaf_pem.to_str().unwrap(),
                "-outform",
                "DER",
                "-out",
                cert_der_path.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("openssl")
            .args([
                "pkcs8",
                "-topk8",
                "-nocrypt",
                "-in",
                leaf_key.to_str().unwrap(),
                "-outform",
                "DER",
                "-out",
                key_der_path.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());

        let ca_der = rustls::pki_types::CertificateDer::from(std::fs::read(&ca_der_path).unwrap());
        let cert_der =
            rustls::pki_types::CertificateDer::from(std::fs::read(&cert_der_path).unwrap());
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(std::fs::read(&key_der_path).unwrap()),
        );

        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca_der).unwrap();
        let transport = HttpStreamingTransport::with_root_certificates(roots).unwrap();

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut srv_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap();
        srv_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(srv_cfg));

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = std_listener.local_addr().unwrap();
        std_listener.set_nonblocking(true).unwrap();

        let negotiated_protos = Arc::new(Mutex::new(Vec::<String>::new()));
        let protos_w = Arc::clone(&negotiated_protos);

        let server_task = h2_io_handle().spawn(async move {
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            // Connections 1 & 2: both H2 attempts negotiate H2 and reset the stream
            // before the request body completes (`ClosedBeforeBodyComplete`).
            for _ in 0..2 {
                if let Ok((tcp, _)) = listener.accept().await {
                    if let Ok(tls) = acceptor.accept(tcp).await {
                        let proto = tls
                            .get_ref()
                            .1
                            .alpn_protocol()
                            .map(|p| String::from_utf8_lossy(p).into_owned())
                            .unwrap_or_default();
                        protos_w.lock().unwrap().push(proto);
                        if let Ok(mut conn) = h2::server::handshake(tls).await {
                            if let Some(Ok((_req, mut respond))) = conn.accept().await {
                                respond.send_reset(h2::Reason::INTERNAL_ERROR);
                                conn.graceful_shutdown();
                                // Drive connection briefly so RST_STREAM flushes before drop.
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(100),
                                    conn.accept(),
                                )
                                .await;
                            }
                        }
                    }
                }
            }
            // Connection 3: fallback MUST negotiate `http/1.1` (never `h2`) and succeed.
            if let Ok((tcp, _)) = listener.accept().await {
                if let Ok(mut tls) = acceptor.accept(tcp).await {
                    let proto = tls
                        .get_ref()
                        .1
                        .alpn_protocol()
                        .map(|p| String::from_utf8_lossy(p).into_owned())
                        .unwrap_or_default();
                    protos_w.lock().unwrap().push(proto);
                    // Drain the full HTTP/1.1 request headers + Content-Length body
                    // before replying so the client's write_all never hits EPIPE.
                    let mut req_buf = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let mut header_end: Option<usize> = None;
                    let mut content_len: usize = 0;
                    while let Ok(n) = tls.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&chunk[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                let end = pos + 4;
                                header_end = Some(end);
                                let hdrs = String::from_utf8_lossy(&req_buf[..end]);
                                for line in hdrs.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if req_buf.len() >= end + content_len {
                                break;
                            }
                        }
                    }
                    let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"ok\":\"http1!\"}";
                    let _ = tls.write_all(resp).await;
                    let _ = tls.shutdown().await;
                }
            }
        });

        // Large payload (> 64 KiB initial H2 flow-control window) ensures H2 body
        // streaming observes `RST_STREAM` before body completion (`ClosedBeforeBodyComplete`).
        let payload = vec![b'a'; 128 * 1024];
        let sealed = SealedRequest {
            url: format!("https://127.0.0.1:{}/v1/chat/completions", addr.port()),
            headers: vec![("content-type".into(), "application/json".into())],
            payload,
            tool_names: Vec::new(),
        };
        let mut body = transport
            .open_stream(&sealed, "trace-h2-http1-fallback", &CancelToken::new())
            .expect("H2 ClosedBeforeBodyComplete must automatically fall back to HTTP/1.1");
        assert_eq!(body.status, 200);
        let mut text = String::new();
        body.reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, r#"{"ok":"http1!"}"#);
        let _ = h2_io_handle().block_on(server_task);
        let protos = negotiated_protos.lock().unwrap().clone();
        assert_eq!(
            protos,
            vec!["h2".to_owned(), "h2".to_owned(), "http/1.1".to_owned()],
            "expected two H2 attempts then HTTP/1.1 fallback, got {protos:?}"
        );
    }

    #[test]
    fn codex_chatgpt_account_model_boundary_skips_sibling_accounts_and_falls_to_api_key() {
        use std::sync::atomic::AtomicUsize;

        struct CodexBoundaryTransport {
            hits: Arc<Vec<AtomicUsize>>,
        }

        impl StreamingTransportPort for CodexBoundaryTransport {
            fn heal_geo_blocked(&self, _url: &str) -> bool {
                false
            }

            fn open_stream(
                &self,
                request: &SealedRequest,
                _trace_id: &str,
                _cancel: &CancelToken,
            ) -> Result<StreamingHttpBody, TransportFailure> {
                let body = if request.url.contains("chatgpt.com/backend-api/codex") {
                    self.hits[0].fetch_add(1, Ordering::SeqCst);
                    r#"{"error":{"code":"model_not_found","type":"invalid_request_error","message":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account."}}"#.to_owned()
                } else if request.url.contains("secondary.example") {
                    self.hits[1].fetch_add(1, Ordering::SeqCst);
                    r#"{"error":{"code":"model_not_found","type":"invalid_request_error","message":"The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account."}}"#.to_owned()
                } else {
                    self.hits[2].fetch_add(1, Ordering::SeqCst);
                    "data: {\"choices\":[{\"delta\":{\"content\":\"from-api-key\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_owned()
                };
                let status = if request.url.contains("chatgpt.com/backend-api/codex")
                    || request.url.contains("secondary.example")
                {
                    400
                } else {
                    200
                };
                Ok(StreamingHttpBody {
                    status,
                    retry_after_secs: None,
                    response_meta: UpstreamResponseMeta::default(),
                    reader: Box::new(std::io::Cursor::new(body.into_bytes())),
                })
            }
        }

        let run_case = |with_api_key: bool| {
            let hits = Arc::new(vec![
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
            ]);
            let t0 = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                api_key: "oauth-1".into(),
                wire_model_id: "gpt-6.3-astra".into(),
                provider_id: "oauth_codex".into(),
                credential_id: "cred_2faac".into(),
                account_id: "account_1".into(),
                max_tokens: 128,
                ..WireEndpointTarget::default()
            };
            let t1 = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://chatgpt.com/backend-api/codex".into(),
                api_key: "oauth-2".into(),
                wire_model_id: "gpt-6.3-astra".into(),
                provider_id: "oauth_codex".into(),
                credential_id: "cred_2faac".into(),
                account_id: "account_2".into(),
                max_tokens: 128,
                ..WireEndpointTarget::default()
            };
            let t2 = WireEndpointTarget {
                protocol: Protocol::OpenAi,
                base_url: "https://api.openai.com/v1".into(),
                api_key: "sk-credit".into(),
                wire_model_id: "gpt-6.3-astra".into(),
                provider_id: "sub_credit_codex".into(),
                credential_id: "cred_credit".into(),
                max_tokens: 128,
                ..WireEndpointTarget::default()
            };
            let mut routes = HashMap::new();
            routes.insert(
                "gpt-6.3-astra".into(),
                if with_api_key {
                    vec![t0.clone(), t1.clone(), t2]
                } else {
                    // A distinct base_url gives the second account its own
                    // sealed entry while still being a Codex ChatGPT endpoint
                    // (the skip rule matches both base_url and provider_id).
                    let mut t1b = t1.clone();
                    t1b.base_url = "https://secondary.example/backend-api/codex".into();
                    t1b.provider_id = "oauth_codex".into();
                    vec![t0, t1b]
                },
            );
            let provider = ResilientStreamingProvider {
                routes,
                transport: CodexBoundaryTransport {
                    hits: Arc::clone(&hits),
                },
                retry: RetryBackoffConfig::default(),
                temperature: None,
                tools: None,
                reasoning: None,
                lineage: String::new(),
                working_dir: String::new(),
                trace_id: "t-codex-boundary".into(),
                sleep_fn: Some(Arc::new(|d, _| panic!("unexpected sleep {d:?}"))),
                circuit_breaker: None,
                wire_extras: None,
                oauth_manager: None,
                owner_user_id: 0,
                lazy_fallback_routes: None,
            };
            let req = ProviderRequest::new(
                "gpt-6.3-astra".into(),
                vec![Message::text(super::super::types::Role::User, "hi")],
                1,
                false,
            );
            let (out, attempts) =
                provider.stream_with_stats(&req, &mut |_| {}, &CancelToken::new());
            let observed: Vec<usize> = hits.iter().map(|h| h.load(Ordering::SeqCst)).collect();
            (out, attempts, observed)
        };

        // With API-key route: first oauth account fails fast 400 model_not_found,
        // second oauth account is skipped, API-key route completes. No retry.
        let (out, attempts, observed) = run_case(true);
        assert!(
            matches!(out, ProviderOutcome::Completed { ref text, .. } if text == "from-api-key"),
            "expected API-key completion, got {out:?}"
        );
        assert_eq!((attempts, observed.as_slice()), (2, [1, 0, 1].as_slice()));

        // Only oauth_codex accounts: first reports the permanent capability
        // boundary, second sibling account is skipped (no second 400 probe), and
        // the final error classifies as not_found/model_not_found.
        let (out, attempts, observed) = run_case(false);
        assert_eq!((attempts, observed.as_slice()), (1, [1, 0, 0].as_slice()));
        let ProviderOutcome::HttpError { status, detail, .. } = out else {
            panic!("expected HttpError, got {out:?}");
        };
        assert_eq!(status, 400);
        let parsed: Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(parsed["error"]["code"], "model_not_found");
        let msg = parsed["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("not supported when using Codex"), "{msg}");
        assert!(
            msg.contains("failed sources") || parsed["error"]["sources"].is_array(),
            "{detail}"
        );
    }
}

#[cfg(test)]
mod delivery_safety_tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    #[test]
    fn transport_failure_delivery_safety_classification_is_explicit() {
        let not_delivered = TransportFailure::not_delivered(
            "h2 send stream closed before request body completed".into(),
        );
        assert!(not_delivered.safe_to_replay_without_delivery());
        assert!(not_delivered
            .detail()
            .contains("before request body completed"));

        let connect_timeout = TransportFailure::not_delivered("connect failed: timed out".into());
        assert!(connect_timeout.safe_to_replay_without_delivery());

        let unknown =
            TransportFailure::response_head_lost("response head failed: unexpected EOF".into());
        assert!(!unknown.safe_to_replay_without_delivery());

        let tls_close_notify =
            TransportFailure::response_head_lost("response head failed: tls close_notify".into());
        assert!(!tls_close_notify.safe_to_replay_without_delivery());

        let route = TransportFailure::RouteUnavailable(RouteAvailabilityFailure::AllUnhealthy);
        assert!(!route.safe_to_replay_without_delivery());
    }

    #[test]
    fn delivery_unknown_outcome_detail_is_structured_idempotent_and_distinct_from_not_delivered() {
        let detail = delivery_unknown_outcome_detail("response head failed: unexpected EOF");
        assert!(is_delivery_unknown_detail(&detail), "{detail}");
        assert!(
            detail.contains("Provider request delivery is unknown. Automatic replay stopped."),
            "{detail}"
        );
        assert_eq!(delivery_unknown_outcome_detail(&detail), detail);
        assert!(!is_delivery_unknown_detail(
            "connect failed: connection refused"
        ));
        assert!(!is_delivery_unknown_detail("premature_close"));
        assert!(!is_delivery_unknown_detail(DEGENERATE_REPETITION_PREFIX));
    }

    #[test]
    fn h2_body_not_completed_maps_to_safe_replay_but_response_head_lost_does_not() {
        let body_not_completed = H2SendError::ClosedBeforeBodyComplete(
            "h2 send stream closed before request body completed".into(),
        );
        let mapped = match body_not_completed {
            H2SendError::ClosedBeforeBodyComplete(detail) => {
                TransportFailure::not_delivered(detail)
            }
            H2SendError::Dropped(detail) => TransportFailure::response_head_lost(detail),
            H2SendError::StaleBeforeSend(detail) => TransportFailure::not_delivered(detail),
            H2SendError::Cancelled => TransportFailure::Cancelled,
            H2SendError::Internal(detail) => TransportFailure::Internal(detail),
        };
        assert!(mapped.safe_to_replay_without_delivery());

        let head_lost = H2SendError::Dropped("h2 response head failed: stream closed".into());
        let mapped = match head_lost {
            H2SendError::ClosedBeforeBodyComplete(detail) => {
                TransportFailure::not_delivered(detail)
            }
            H2SendError::Dropped(detail) => TransportFailure::response_head_lost(detail),
            H2SendError::StaleBeforeSend(detail) => TransportFailure::not_delivered(detail),
            H2SendError::Cancelled => TransportFailure::Cancelled,
            H2SendError::Internal(detail) => TransportFailure::Internal(detail),
        };
        assert!(!mapped.safe_to_replay_without_delivery());
    }

    #[test]
    fn http1_response_head_failure_after_body_sent_is_delivery_unknown() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let mut received = Vec::new();
            loop {
                match sock.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        received.extend_from_slice(&buf[..n]);
                        if received.windows(4).any(|w| w == b"\r\n\r\n") {
                            let _ =
                                sock.set_read_timeout(Some(std::time::Duration::from_millis(100)));
                            let mut body_buf = [0u8; 4096];
                            let _ = sock.read(&mut body_buf);
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let req = SealedRequest {
            url: format!("http://127.0.0.1:{}/v1/chat/completions", addr.port()),
            payload: b"{\"model\":\"m\",\"messages\":[]}".to_vec(),
            headers: vec![("content-type".into(), "application/json".into())],
            tool_names: Vec::new(),
        };
        let transport = Http1LoopbackTransport::new(addr).unwrap();
        let cancel = CancelToken::new();
        let err = match transport.open_stream(&req, "trace-close-notify", &cancel) {
            Ok(_) => panic!("expected delivery-unknown transport failure"),
            Err(err) => err,
        };
        match &err {
            TransportFailure::DeliveryUnknown(detail) => {
                assert!(detail.contains("response head failed"), "{detail}");
                assert!(!err.safe_to_replay_without_delivery());
            }
            other => panic!("expected DeliveryUnknown (no blind replay), got {other:?}"),
        }
        let _ = server.join();
    }

    #[test]
    fn build_llm_audit_record_captures_routing_usage_and_http_error_fields() {
        let target = WireEndpointTarget {
            protocol: Protocol::OpenAi,
            base_url: "https://opencode.ai/inference/go/openai/v1".into(),
            api_key: "secret-should-never-appear".into(),
            wire_model_id: "glm-5.3-fast".into(),
            max_tokens: 8192,
            provider_id: "opencode_go".into(),
            credential_id: "cred_982fff".into(),
            account_id: "oa_b778f1".into(),
            subscription_provider: "opencode_go".into(),
            ..WireEndpointTarget::default()
        };
        let provider = ResilientStreamingProvider {
            routes: HashMap::new(),
            transport: Arc::new(HttpStreamingTransport::new().unwrap()),
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "paper-panel:glm-5.3-fast".into(),
            working_dir: String::new(),
            trace_id: "paper-panel-1".into(),
            sleep_fn: None,
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 7,
            lazy_fallback_routes: None,
        };
        let req = ProviderRequest::new("glm-5.3-fast".into(), vec![], 2, false);

        let ok_outcome = ProviderOutcome::Completed {
            text: "{}".into(),
            tool_calls: Vec::new(),
            finish_reason: "stop".into(),
            reasoning_blocks: Vec::new(),
            usage: json!({"prompt_tokens": 5000, "completion_tokens": 300, "total_tokens": 5300}),
        };
        let ok_rec = provider.build_llm_audit_record(
            &req,
            &target,
            "paper-panel-1-a1",
            1,
            &ok_outcome,
            Some(950),
            Some(210),
        );
        assert_eq!(ok_rec.owner_user_id, 7);
        assert_eq!(ok_rec.provider_id, "opencode_go");
        assert_eq!(ok_rec.wire_model, "glm-5.3-fast");
        assert_eq!(ok_rec.logical_model, "glm-5.3-fast");
        assert_eq!(ok_rec.endpoint_host, "opencode.ai");
        assert_eq!(ok_rec.status, "ok");
        assert_eq!(ok_rec.http_status, Some(200));
        assert_eq!(ok_rec.input_tokens, 5000);
        assert_eq!(ok_rec.output_tokens, 300);
        assert_eq!(ok_rec.total_tokens, 5300);
        assert_eq!(ok_rec.elapsed_ms, Some(950));
        assert_eq!(ok_rec.first_token_ms, Some(210));
        let serialized = serde_json::to_string(&ok_rec).unwrap();
        assert!(!serialized.contains("secret-should-never-appear"));

        let err_outcome = ProviderOutcome::HttpError {
            status: 429,
            partial_text: String::new(),
            detail: "OpenCode Go usage limit reached (insufficient_quota)".into(),
        };
        let err_rec = provider.build_llm_audit_record(
            &req,
            &target,
            "paper-panel-1-a2",
            2,
            &err_outcome,
            Some(120),
            None,
        );
        assert_eq!(err_rec.status, "http_error");
        assert_eq!(err_rec.http_status, Some(429));
        assert_eq!(err_rec.error_kind, "quota");
    }

    #[test]
    fn http1_head_handles_multibyte_header_names_and_interim_1xx_responses() {
        let raw = concat!(
            "HTTP/1.1 103 Early Hints\r\n",
            "Link: </style.css>; rel=preload\r\n",
            "\r\n",
            "HTTP/1.1 200 OK\r\n",
            "X-中文-头: safe\r\n",
            "Content-Length: 2\r\n",
            "\r\n",
            "ok"
        );
        let mut reader = BufReader::new(raw.as_bytes());
        let head = read_http1_head(&mut reader).expect("must not panic on UTF-8 header or 103");
        assert_eq!(head.status, 200);
        assert_eq!(head.content_length, Some(2));
    }

    #[test]
    fn socks5_rejects_unoffered_auth_and_invalid_auth_subnegotiation_version() {
        // 1. Server demands method 0x02 when client offered only 0x00 (no auth).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 3];
            let _ = sock.read_exact(&mut buf);
            let _ = sock.write_all(&[0x05, 0x02]);
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let err = establish_socks5_tunnel(
            &mut client,
            "example.com",
            443,
            None,
            None,
            &CancelToken::new(),
        )
        .unwrap_err();
        assert!(
            matches!(err, DialFailure::ProxyAuth(_)),
            "expected DialFailure::ProxyAuth when proxy demands unoffered auth"
        );
        let _ = server.join();

        // 2. Server returns bad RFC 1929 auth version (0x02 != 0x01) with status 0x00.
        let listener2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let server2 = std::thread::spawn(move || {
            let (mut sock, _) = listener2.accept().unwrap();
            let mut g = [0u8; 4];
            let _ = sock.read_exact(&mut g);
            let _ = sock.write_all(&[0x05, 0x02]);
            let mut auth = [0u8; 64];
            let _ = sock.read(&mut auth);
            let _ = sock.write_all(&[0x02, 0x00]);
        });
        let mut client2 = TcpStream::connect(addr2).unwrap();
        let err2 = establish_socks5_tunnel(
            &mut client2,
            "example.com",
            443,
            Some("user"),
            Some("pass"),
            &CancelToken::new(),
        )
        .unwrap_err();
        assert!(
            matches!(err2, DialFailure::ProxyAuth(_)),
            "expected DialFailure::ProxyAuth on invalid RFC 1929 auth version"
        );
        let _ = server2.join();
    }

    #[test]
    fn openai_billing_observer_caps_line_buffer_and_supports_cr_crlf_lf_framing() {
        // Standalone `\r` and split `\r`+`\n` framing capture usage cleanly.
        let mut obs = OpenAiBillingStreamObserver::default();
        obs.feed_bytes(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\r",
        );
        obs.feed_bytes(
            b"\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\rdata: [DONE]\r",
        );
        let verified = obs.finish("stop");
        assert!(
            verified.is_some(),
            "expected verified usage over CR/CRLF framing"
        );

        // Oversized line beyond MAX_SSE_EVENT_BYTES invalidates billing and clears buffer.
        let mut over = OpenAiBillingStreamObserver::default();
        let chunk = vec![b'a'; 64 * 1024];
        let mut total = 0usize;
        while total <= crate::stream::MAX_SSE_EVENT_BYTES + chunk.len() {
            over.feed_bytes(&chunk);
            total += chunk.len();
        }
        assert!(over.invalidated);
        assert!(over.line_buf.is_empty());
        assert!(over.finish("stop").is_none());
    }
}
