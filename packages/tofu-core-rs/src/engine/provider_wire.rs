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
use tofu_core_utils::network_auth::sync_http::{MAX_ERROR_BODY_BYTES, MAX_HEADER_BYTES};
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
        || low.contains("llama3.3")
        || low.ends_with("-code")
        || low.contains("-code-")
        || low.contains("-coder");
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

mod circuit_breaker;
mod error_enrichment;
mod gemini_cache;
mod h2_and_transport;
mod http_proxy_and_pool;
#[cfg(test)]
mod inline_tests;
mod request_prepare;
mod resilient_provider;
mod response_decode;
mod stream_decode;

#[allow(unused_imports)]
pub use circuit_breaker::*;
#[allow(unused_imports)]
pub use error_enrichment::*;
#[allow(unused_imports)]
pub use gemini_cache::*;
#[allow(unused_imports)]
pub use h2_and_transport::*;
#[allow(unused_imports)]
pub use http_proxy_and_pool::*;
#[allow(unused_imports)]
pub use request_prepare::*;
#[allow(unused_imports)]
pub use resilient_provider::*;
#[allow(unused_imports)]
pub use response_decode::*;
#[allow(unused_imports)]
pub use stream_decode::*;

#[cfg(test)]
#[path = "provider_wire_tests.rs"]
mod provider_wire_tests;
