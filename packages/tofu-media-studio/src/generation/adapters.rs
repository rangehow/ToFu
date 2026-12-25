//! Single-authority provider wire adapters for unified multimodal generation
//! (`image`, `video`, `music`, `speech`).
//!
//! Completely transport-agnostic: every adapter builds [`PreparedHttpRequest`]
//! values and parses raw HTTP responses into [`AdapterSubmitOutcome`] /
//! [`AdapterPollOutcome`], so BOTH `tofu-front-host` (async `reqwest` over
//! `tofu-core-utils` network authority) and `tofu-core-rs` (sync `http_fetch`
//! in resident `tofu-engine`) share ONE protocol implementation with zero
//! duplication.

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tofu_contracts::generated_media_generation::{MediaModality, MediaProviderAdapter};

/// Transport credentials and endpoint context supplied by the caller.
#[derive(Clone, Debug)]
pub struct AdapterContext {
    pub base_url: String,
    pub wire_model_id: String,
    pub provider_id: String,
    pub api_key: String,
    pub use_oauth_bearer: bool,
    pub extra_headers: Vec<(String, String)>,
}

/// Resolved input reference bytes/data-URI prepared for a generation call.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedMediaInputs {
    #[serde(default)]
    pub reference_image_uris: Vec<String>,
    #[serde(default)]
    pub first_frame_uri: Option<String>,
    #[serde(default)]
    pub last_frame_uri: Option<String>,
    #[serde(default)]
    pub source_audio_uris: Vec<String>,
    #[serde(default)]
    pub source_video_uris: Vec<String>,
}

/// Normalized input request passed into [`MediaGenerationAdapter::prepare_submit`].
#[derive(Clone, Debug)]
pub struct GenerationSubmitInput {
    pub modality: MediaModality,
    pub prompt: String,
    pub params: Map<String, Value>,
    pub inputs: ResolvedMediaInputs,
}

/// Pure HTTP request description executed by the caller's shared network client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedHttpRequest {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

/// Raw binary asset decoded directly from a synchronous or SSE provider response.
#[derive(Clone, Debug)]
pub struct RawGeneratedAsset {
    pub bytes: Vec<u8>,
    pub mime_hint: Option<String>,
    pub duration_s: Option<f64>,
    pub revised_prompt: Option<String>,
    pub response_text: Option<String>,
}

/// Remote URL returned by a provider that must be SSRF-validated & downloaded
/// by the caller's shared network client.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteAssetRef {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub mime_hint: Option<String>,
    pub duration_s: Option<f64>,
    pub revised_prompt: Option<String>,
}

/// Outcome of submitting a generation request to the provider.
#[derive(Clone, Debug)]
pub enum AdapterSubmitOutcome {
    ImmediateAssets {
        assets: Vec<RawGeneratedAsset>,
        provider_task_id: Option<String>,
        cost_usd: Option<f64>,
    },
    ImmediateUrls {
        urls: Vec<RemoteAssetRef>,
        provider_task_id: Option<String>,
        cost_usd: Option<f64>,
    },
    AsyncJob {
        provider_task_id: String,
        poll_request: PreparedHttpRequest,
        stage_message: String,
    },
}

/// Outcome of one poll cycle on an asynchronous provider task.
#[derive(Clone, Debug)]
pub enum AdapterPollOutcome {
    Pending {
        progress_percent: Option<u8>,
        stage_message: String,
        next_poll: Option<PreparedHttpRequest>,
    },
    FollowUpFetch {
        next_request: PreparedHttpRequest,
        stage_message: String,
    },
    ReadyUrls {
        urls: Vec<RemoteAssetRef>,
        cost_usd: Option<f64>,
    },
    ReadyAssets {
        assets: Vec<RawGeneratedAsset>,
        cost_usd: Option<f64>,
    },
    Failed {
        message: String,
        code: String,
    },
}

/// Unified multimodal provider adapter trait.
pub trait MediaGenerationAdapter: Send + Sync {
    fn adapter_id(&self) -> MediaProviderAdapter;
    fn supports_modality(&self, modality: MediaModality) -> bool;

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String>;

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String>;

    /// Build a poll request for a previously submitted asynchronous task so
    /// crash recovery resumes polling using the exact same URL/header logic as
    /// [`Self::parse_submit`]. Returns `None` when the adapter/modality is
    /// synchronous-only or `provider_task_id` is empty.
    fn prepare_poll(
        &self,
        _ctx: &AdapterContext,
        _modality: MediaModality,
        _provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        None
    }

    fn parse_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String>;

    /// Optional follow-up parser (e.g., MiniMax Hailuo `/v1/files/retrieve`).
    fn parse_followup(
        &self,
        _ctx: &AdapterContext,
        _modality: MediaModality,
        _status: u16,
        _body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        Err("adapter does not use follow-up fetch".to_owned())
    }

    /// Optional upstream cancel request.
    fn prepare_cancel(
        &self,
        _ctx: &AdapterContext,
        _provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        None
    }
}

/// Return the single-authority adapter for any [`MediaProviderAdapter`].
pub fn adapter_for(kind: MediaProviderAdapter) -> Box<dyn MediaGenerationAdapter> {
    match kind {
        MediaProviderAdapter::Openai | MediaProviderAdapter::OpenaiCompat => {
            Box::new(OpenAiAdapter { kind })
        }
        MediaProviderAdapter::GoogleGemini => Box::new(GoogleGeminiAdapter),
        MediaProviderAdapter::Minimax => Box::new(MiniMaxAdapter),
        MediaProviderAdapter::Dashscope => Box::new(DashScopeAdapter),
        MediaProviderAdapter::VolcengineArk => Box::new(VolcengineArkAdapter),
        MediaProviderAdapter::Kling => Box::new(KlingAdapter),
        MediaProviderAdapter::Runway => Box::new(RunwayAdapter),
        MediaProviderAdapter::Pixverse => Box::new(PixVerseAdapter),
        MediaProviderAdapter::Xai => Box::new(XaiAdapter),
        MediaProviderAdapter::Suno => Box::new(SunoAdapter),
        MediaProviderAdapter::Openrouter => Box::new(OpenRouterAdapter),
    }
}

// ── Shared helpers ──────────────────────────────────────────────────────────

pub fn decode_base64_flex(raw: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    STANDARD
        .decode(&cleaned)
        .or_else(|_| STANDARD_NO_PAD.decode(cleaned.trim_end_matches('=')))
        .map_err(|e| format!("base64 decode failed: {e}"))
}

fn bearer_json_headers(ctx: &AdapterContext) -> Vec<(String, String)> {
    let mut headers = vec![("Content-Type".into(), "application/json".into())];
    if !ctx.api_key.is_empty() {
        headers.push(("Authorization".into(), format!("Bearer {}", ctx.api_key)));
    }
    headers.extend(ctx.extra_headers.clone());
    headers
}

fn base_trimmed(ctx: &AdapterContext) -> &str {
    ctx.base_url.trim().trim_end_matches('/')
}

fn percent_encode_unreserved(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// Percent-encode a single dynamic URL path segment, neutralizing `.` / `..`,
/// `/`, `?`, `#`, `\`, and non-RFC3986 bytes to prevent path traversal or query injection.
fn encode_url_path_segment(seg: &str) -> String {
    match seg {
        "." => "%2E".to_owned(),
        ".." => "%2E%2E".to_owned(),
        _ => percent_encode_unreserved(seg),
    }
}

/// Percent-encode a single dynamic URL query parameter value.
fn encode_url_query_value(val: &str) -> String {
    percent_encode_unreserved(val)
}

/// Validate and percent-encode a multi-segment operation path (e.g. Google Veo
/// `models/<model>/operations/<id>`), rejecting empty, `.`, or `..` segments.
fn encode_operation_path(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.ends_with('/') {
        return None;
    }
    let mut encoded = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        encoded.push(encode_url_path_segment(seg));
    }
    Some(encoded.join("/"))
}

/// Check whether `candidate` shares scheme, ASCII host, and effective port with `base_url`.
fn url_matches_base_origin(candidate: &url::Url, base_url: &str) -> bool {
    let Ok(base) = url::Url::parse(base_url.trim()) else {
        return false;
    };
    candidate.scheme().eq_ignore_ascii_case(base.scheme())
        && candidate.host_str().map(|h| h.to_ascii_lowercase())
            == base.host_str().map(|h| h.to_ascii_lowercase())
        && candidate.port_or_known_default() == base.port_or_known_default()
}

/// Sniff known audio container/codec magic bytes so JSON/HTML error payloads are never
/// saved verbatim as `.mp3`.
fn sniff_audio_mime_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.is_empty() {
        return None;
    }
    if bytes.starts_with(b"ID3") {
        return Some("audio/mpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if bytes.starts_with(b"fLaC") {
        return Some("audio/flac");
    }
    if bytes.starts_with(b"OggS") {
        return Some("audio/ogg");
    }
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return Some("audio/mp4");
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("audio/webm");
    }
    if bytes.len() >= 12
        && &bytes[0..4] == b"FORM"
        && (&bytes[8..12] == b"AIFF" || &bytes[8..12] == b"AIFC")
    {
        return Some("audio/aiff");
    }
    // ADTS AAC or MPEG audio frame sync (11-bit syncword 0xFFE).
    if bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0 {
        if (bytes[1] & 0xF6) == 0xF0 {
            return Some("audio/aac");
        }
        return Some("audio/mpeg");
    }
    None
}

fn check_minimax_business_error(data: &Value) -> Option<AdapterPollOutcome> {
    let code = data
        .pointer("/base_resp/status_code")
        .and_then(Value::as_i64)?;
    if code == 0 {
        return None;
    }
    let msg = data
        .pointer("/base_resp/status_msg")
        .and_then(Value::as_str)
        .unwrap_or("MiniMax API error");
    Some(AdapterPollOutcome::Failed {
        message: format!("MiniMax error {code}: {msg}"),
        code: format!("minimax_{code}"),
    })
}

fn check_kling_business_error(data: &Value) -> Option<(i64, String)> {
    let code = data.get("code").and_then(Value::as_i64)?;
    if code == 0 {
        return None;
    }
    let msg = data
        .get("message")
        .or_else(|| data.get("msg"))
        .and_then(Value::as_str)
        .unwrap_or("Kling API error");
    Some((code, format!("Kling error {code}: {msg}")))
}

fn param_str<'a>(params: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn param_i64(params: &Map<String, Value>, key: &str) -> Option<i64> {
    params.get(key).and_then(|v| match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.round() as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    })
}

fn param_f64(params: &Map<String, Value>, key: &str) -> Option<f64> {
    params.get(key).and_then(|v| match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    })
}

fn param_bool(params: &Map<String, Value>, key: &str) -> Option<bool> {
    params.get(key).and_then(|v| match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    })
}

fn aspect_to_openai_size(aspect: &str, resolution: Option<&str>) -> &'static str {
    let hi =
        resolution.is_some_and(|r| r.eq_ignore_ascii_case("2k") || r.eq_ignore_ascii_case("4k"));
    match aspect {
        "16:9" | "3:2" | "4:3" => {
            if hi {
                "2048x1152"
            } else {
                "1536x1024"
            }
        }
        "9:16" | "2:3" | "3:4" => {
            if hi {
                "1152x2048"
            } else {
                "1024x1536"
            }
        }
        _ => {
            if hi {
                "2048x2048"
            } else {
                "1024x1024"
            }
        }
    }
}

fn parse_openai_images_response(body: &[u8]) -> Result<AdapterSubmitOutcome, String> {
    let data: Value = serde_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}"))?;
    let rows = data
        .get("data")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| "image response missing data[]".to_owned())?;
    let task_id = data.get("id").and_then(Value::as_str).map(str::to_owned);
    let mut raw_assets = Vec::new();
    let mut remote_urls = Vec::new();
    for item in rows {
        let revised = item
            .get("revised_prompt")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(b64) = item.get("b64_json").and_then(Value::as_str) {
            raw_assets.push(RawGeneratedAsset {
                bytes: decode_base64_flex(b64)?,
                mime_hint: Some("image/png".into()),
                duration_s: None,
                revised_prompt: revised,
                response_text: None,
            });
        } else if let Some(url) = item.get("url").and_then(Value::as_str) {
            remote_urls.push(RemoteAssetRef {
                url: url.to_owned(),
                headers: Vec::new(),
                mime_hint: Some("image/png".into()),
                duration_s: None,
                revised_prompt: revised,
            });
        }
    }
    if !raw_assets.is_empty() {
        Ok(AdapterSubmitOutcome::ImmediateAssets {
            assets: raw_assets,
            provider_task_id: task_id,
            cost_usd: None,
        })
    } else if !remote_urls.is_empty() {
        Ok(AdapterSubmitOutcome::ImmediateUrls {
            urls: remote_urls,
            provider_task_id: task_id,
            cost_usd: None,
        })
    } else {
        Err("image response contained neither b64_json nor url".to_owned())
    }
}

fn check_http_ok(status: u16, body: &[u8], label: &str) -> Result<(), String> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let snippet: String = String::from_utf8_lossy(body).chars().take(400).collect();
    Err(format!(
        "{label} returned HTTP {status}: {}",
        snippet.trim()
    ))
}

// ── 1. OpenAI & OpenAI-Compatible Adapter ───────────────────────────────────

struct OpenAiAdapter {
    kind: MediaProviderAdapter,
}

impl MediaGenerationAdapter for OpenAiAdapter {
    fn adapter_id(&self) -> MediaProviderAdapter {
        self.kind
    }

    fn supports_modality(&self, _modality: MediaModality) -> bool {
        true
    }

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String> {
        let base = base_trimmed(ctx);
        let headers = bearer_json_headers(ctx);
        match req.modality {
            MediaModality::Image => {
                let endpoint = if base.ends_with("/images/generations") {
                    base.to_owned()
                } else {
                    format!("{base}/images/generations")
                };
                let n = param_i64(&req.params, "n").unwrap_or(1).clamp(1, 10);
                let size = param_str(&req.params, "size")
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        aspect_to_openai_size(
                            param_str(&req.params, "aspect_ratio").unwrap_or("1:1"),
                            param_str(&req.params, "resolution"),
                        )
                        .to_owned()
                    });
                let mut body = json!({
                    "model": ctx.wire_model_id,
                    "prompt": req.prompt,
                    "n": n,
                    "size": size,
                    "response_format": "b64_json",
                });
                if let Some(q) = param_str(&req.params, "quality") {
                    body["quality"] = json!(q);
                }
                if let Some(bg) = param_str(&req.params, "background") {
                    body["background"] = json!(bg);
                }
                if let Some(fmt) = param_str(&req.params, "format") {
                    body["output_format"] = json!(fmt);
                }
                if !req.inputs.reference_image_uris.is_empty() {
                    body["reference_images"] = json!(req.inputs.reference_image_uris);
                }
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: endpoint,
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Video => {
                let is_sora = ctx.wire_model_id.to_ascii_lowercase().contains("sora");
                let endpoint = if is_sora {
                    format!("{base}/videos")
                } else {
                    format!("{base}/videos/generations")
                };
                let duration = param_i64(&req.params, "duration_s")
                    .unwrap_or(5)
                    .clamp(2, 20);
                let mut body = json!({
                    "model": ctx.wire_model_id,
                    "prompt": req.prompt,
                    "duration": duration,
                });
                if is_sora {
                    body["seconds"] = json!(duration.to_string());
                }
                if let Some(ar) = param_str(&req.params, "aspect_ratio") {
                    body["aspect_ratio"] = json!(ar);
                }
                if let Some(res) = param_str(&req.params, "resolution") {
                    body["resolution"] = json!(res);
                }
                if let Some(ff) = &req.inputs.first_frame_uri {
                    body["image_url"] = json!(ff);
                }
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: endpoint,
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Music => {
                let endpoint = format!("{base}/audio/generations");
                let mut body = json!({
                    "model": ctx.wire_model_id,
                    "prompt": req.prompt,
                    "instrumental": param_bool(&req.params, "instrumental").unwrap_or(false),
                });
                if let Some(lyrics) = param_str(&req.params, "lyrics") {
                    body["lyrics"] = json!(lyrics);
                }
                if let Some(style) = param_str(&req.params, "style") {
                    body["style"] = json!(style);
                }
                if let Some(fmt) = param_str(&req.params, "audio_format") {
                    body["format"] = json!(fmt);
                }
                if let Some(seed) = param_i64(&req.params, "seed") {
                    body["seed"] = json!(seed);
                }
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: endpoint,
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Speech => {
                let endpoint = if base.ends_with("/audio/speech") {
                    base.to_owned()
                } else {
                    format!("{base}/audio/speech")
                };
                let voice = param_str(&req.params, "voice").unwrap_or("alloy");
                let format = param_str(&req.params, "audio_format").unwrap_or("mp3");
                let mut body = json!({
                    "model": ctx.wire_model_id,
                    "input": req.prompt,
                    "voice": voice,
                    "response_format": format,
                });
                if let Some(speed) = param_f64(&req.params, "speed") {
                    body["speed"] = json!(speed.clamp(0.25, 4.0));
                }
                if let Some(instr) = param_str(&req.params, "instructions") {
                    body["instructions"] = json!(instr);
                }
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: endpoint,
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
        }
    }

    fn prepare_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let tid = provider_task_id.trim();
        if tid.is_empty() {
            return None;
        }
        let base = base_trimmed(ctx);
        let encoded_tid = encode_url_path_segment(tid);
        let url = match modality {
            MediaModality::Video => {
                if ctx.wire_model_id.to_ascii_lowercase().contains("sora") {
                    format!("{base}/videos/{encoded_tid}")
                } else {
                    format!("{base}/videos/generations/{encoded_tid}")
                }
            }
            MediaModality::Music => format!("{base}/audio/generations/{encoded_tid}"),
            MediaModality::Image | MediaModality::Speech => return None,
        };
        Some(PreparedHttpRequest {
            method: "GET",
            url,
            headers: bearer_json_headers(ctx),
            body: None,
        })
    }

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String> {
        check_http_ok(status, body, "OpenAI media provider")?;
        match req.modality {
            MediaModality::Image => parse_openai_images_response(body),
            MediaModality::Speech => {
                if body.is_empty() {
                    return Err("OpenAI speech endpoint returned empty audio".to_owned());
                }
                let fmt = param_str(&req.params, "audio_format").unwrap_or("mp3");
                let mime = match fmt {
                    "wav" => "audio/wav",
                    "opus" => "audio/ogg",
                    "flac" => "audio/flac",
                    "aac" => "audio/aac",
                    _ => "audio/mpeg",
                };
                Ok(AdapterSubmitOutcome::ImmediateAssets {
                    assets: vec![RawGeneratedAsset {
                        bytes: body.to_vec(),
                        mime_hint: Some(mime.to_owned()),
                        duration_s: None,
                        revised_prompt: None,
                        response_text: None,
                    }],
                    provider_task_id: None,
                    cost_usd: None,
                })
            }
            MediaModality::Video => {
                let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
                let tid = data
                    .get("id")
                    .or_else(|| data.get("task_id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "video submit returned no task id".to_owned())?
                    .to_owned();
                let poll_request = self
                    .prepare_poll(ctx, req.modality, &tid)
                    .ok_or_else(|| "video submit returned empty task id".to_owned())?;
                Ok(AdapterSubmitOutcome::AsyncJob {
                    provider_task_id: tid,
                    poll_request,
                    stage_message: "Video rendering started".to_owned(),
                })
            }
            MediaModality::Music => {
                // Accepts either raw audio bytes, JSON with b64/url, or async task id.
                if let Ok(data) = serde_json::from_slice::<Value>(body) {
                    if let Some(b64) = data
                        .get("audio_base64")
                        .or_else(|| data.pointer("/data/0/b64_json"))
                        .and_then(Value::as_str)
                    {
                        return Ok(AdapterSubmitOutcome::ImmediateAssets {
                            assets: vec![RawGeneratedAsset {
                                bytes: decode_base64_flex(b64)?,
                                mime_hint: Some("audio/mpeg".into()),
                                duration_s: data.get("duration").and_then(Value::as_f64),
                                revised_prompt: None,
                                response_text: None,
                            }],
                            provider_task_id: data
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            cost_usd: None,
                        });
                    }
                    if let Some(url) = data
                        .get("audio_url")
                        .or_else(|| data.get("url"))
                        .and_then(Value::as_str)
                    {
                        return Ok(AdapterSubmitOutcome::ImmediateUrls {
                            urls: vec![RemoteAssetRef {
                                url: url.to_owned(),
                                headers: Vec::new(),
                                mime_hint: Some("audio/mpeg".into()),
                                duration_s: data.get("duration").and_then(Value::as_f64),
                                revised_prompt: None,
                            }],
                            provider_task_id: data
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            cost_usd: None,
                        });
                    }
                    if let Some(tid) = data
                        .get("id")
                        .or_else(|| data.get("task_id"))
                        .and_then(Value::as_str)
                    {
                        if let Some(poll_request) = self.prepare_poll(ctx, req.modality, tid) {
                            return Ok(AdapterSubmitOutcome::AsyncJob {
                                provider_task_id: tid.to_owned(),
                                poll_request,
                                stage_message: "Composing audio track".to_owned(),
                            });
                        }
                    }
                    let err_detail = data
                        .pointer("/error/message")
                        .or_else(|| data.get("message"))
                        .or_else(|| data.get("detail"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            let s = String::from_utf8_lossy(body);
                            s.chars().take(240).collect()
                        });
                    return Err(format!(
                        "OpenAI music endpoint returned JSON without audio or task id: {err_detail}"
                    ));
                }
                let mime = sniff_audio_mime_magic(body).ok_or_else(|| {
                    "OpenAI music endpoint returned non-audio payload (expected valid audio bytes)"
                        .to_owned()
                })?;
                Ok(AdapterSubmitOutcome::ImmediateAssets {
                    assets: vec![RawGeneratedAsset {
                        bytes: body.to_vec(),
                        mime_hint: Some(mime.to_owned()),
                        duration_s: None,
                        revised_prompt: None,
                        response_text: None,
                    }],
                    provider_task_id: None,
                    cost_usd: None,
                })
            }
        }
    }

    fn parse_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        check_http_ok(status, body, "OpenAI media poll")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        let st = data
            .get("status")
            .or_else(|| data.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let progress = data
            .get("progress")
            .and_then(Value::as_u64)
            .map(|p| p.min(99) as u8);
        match st.as_str() {
            "succeeded" | "completed" | "done" | "success" => {
                if let Some(url) = data
                    .get("video_url")
                    .or_else(|| data.get("audio_url"))
                    .or_else(|| data.get("url"))
                    .or_else(|| data.pointer("/data/0/url"))
                    .and_then(Value::as_str)
                {
                    return Ok(AdapterPollOutcome::ReadyUrls {
                        urls: vec![RemoteAssetRef {
                            url: url.to_owned(),
                            headers: Vec::new(),
                            mime_hint: Some(if modality == MediaModality::Video {
                                "video/mp4".into()
                            } else {
                                "audio/mpeg".into()
                            }),
                            duration_s: data.get("duration").and_then(Value::as_f64),
                            revised_prompt: None,
                        }],
                        cost_usd: None,
                    });
                }
                // Sora `/videos/{id}/content` authenticated download fallback.
                if modality == MediaModality::Video {
                    let base = base_trimmed(ctx);
                    let encoded_tid = encode_url_path_segment(provider_task_id.trim());
                    return Ok(AdapterPollOutcome::ReadyUrls {
                        urls: vec![RemoteAssetRef {
                            url: format!("{base}/videos/{encoded_tid}/content"),
                            headers: bearer_json_headers(ctx),
                            mime_hint: Some("video/mp4".into()),
                            duration_s: data.get("seconds").and_then(Value::as_f64),
                            revised_prompt: None,
                        }],
                        cost_usd: None,
                    });
                }
                Err("task succeeded without output URL".to_owned())
            }
            "failed" | "error" | "cancelled" | "expired" => Ok(AdapterPollOutcome::Failed {
                message: format!("provider task {st}: {}", data["error"]),
                code: st,
            }),
            _ => Ok(AdapterPollOutcome::Pending {
                progress_percent: progress,
                stage_message: format!(
                    "Provider status: {}",
                    if st.is_empty() { "running" } else { &st }
                ),
                next_poll: None,
            }),
        }
    }
}

// ── 2. Google Gemini / Nano Banana / Imagen / Veo / Lyria / TTS Adapter ─────

struct GoogleGeminiAdapter;

fn gemini_native_base(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    trimmed
        .strip_suffix("/openai")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_owned()
}

fn gemini_auth_url_and_headers(
    ctx: &AdapterContext,
    path_without_leading_slash: &str,
) -> (String, Vec<(String, String)>) {
    let base = gemini_native_base(&ctx.base_url);
    let mut headers = vec![("Content-Type".into(), "application/json".into())];
    headers.extend(ctx.extra_headers.clone());
    if ctx.use_oauth_bearer {
        if !ctx.api_key.is_empty() {
            headers.push(("Authorization".into(), format!("Bearer {}", ctx.api_key)));
        }
        (format!("{base}/{path_without_leading_slash}"), headers)
    } else if !ctx.api_key.is_empty() {
        let sep = if path_without_leading_slash.contains('?') {
            "&"
        } else {
            "?"
        };
        (
            format!(
                "{base}/{path_without_leading_slash}{sep}key={}",
                encode_url_query_value(&ctx.api_key)
            ),
            headers,
        )
    } else {
        (format!("{base}/{path_without_leading_slash}"), headers)
    }
}

impl MediaGenerationAdapter for GoogleGeminiAdapter {
    fn adapter_id(&self) -> MediaProviderAdapter {
        MediaProviderAdapter::GoogleGemini
    }

    fn supports_modality(&self, _modality: MediaModality) -> bool {
        true
    }

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String> {
        let wire_lower = ctx.wire_model_id.to_ascii_lowercase();
        let encoded_model = encode_url_path_segment(ctx.wire_model_id.trim());
        match req.modality {
            MediaModality::Image => {
                if wire_lower.starts_with("imagen-") {
                    let (url, headers) = gemini_auth_url_and_headers(
                        ctx,
                        &format!("models/{encoded_model}:predict"),
                    );
                    let mut parameters = json!({
                        "sampleCount": param_i64(&req.params, "n").unwrap_or(1).clamp(1, 4),
                    });
                    if let Some(ar) = param_str(&req.params, "aspect_ratio") {
                        parameters["aspectRatio"] = json!(ar);
                    }
                    let body = json!({
                        "instances": [{"prompt": req.prompt}],
                        "parameters": parameters,
                    });
                    return Ok(PreparedHttpRequest {
                        method: "POST",
                        url,
                        headers,
                        body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                    });
                }
                let (url, headers) = gemini_auth_url_and_headers(
                    ctx,
                    &format!("models/{encoded_model}:generateContent"),
                );
                let mut parts = vec![json!({"text": req.prompt})];
                for uri in &req.inputs.reference_image_uris {
                    if let Some((meta, b64)) = uri.split_once(";base64,") {
                        let mime = meta.strip_prefix("data:").unwrap_or("image/png");
                        parts.push(json!({"inlineData": {"mimeType": mime, "data": b64}}));
                    }
                }
                let mut gen_cfg = json!({"responseModalities": ["IMAGE", "TEXT"]});
                let mut img_cfg = Map::new();
                if let Some(ar) = param_str(&req.params, "aspect_ratio") {
                    img_cfg.insert("aspectRatio".into(), json!(ar));
                }
                if let Some(res) = param_str(&req.params, "resolution") {
                    img_cfg.insert("imageSize".into(), json!(res));
                }
                if !img_cfg.is_empty() {
                    gen_cfg["imageConfig"] = Value::Object(img_cfg);
                }
                let body = json!({
                    "contents": [{"role": "user", "parts": parts}],
                    "generationConfig": gen_cfg,
                });
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url,
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Video => {
                let (url, headers) = gemini_auth_url_and_headers(
                    ctx,
                    &format!("models/{encoded_model}:predictLongRunning"),
                );
                let mut instance = json!({"prompt": req.prompt});
                if let Some(uri) = &req.inputs.first_frame_uri {
                    if let Some((meta, b64)) = uri.split_once(";base64,") {
                        let mime = meta.strip_prefix("data:").unwrap_or("image/png");
                        instance["image"] = json!({"bytesBase64Encoded": b64, "mimeType": mime});
                    }
                }
                if let Some(uri) = &req.inputs.last_frame_uri {
                    if let Some((meta, b64)) = uri.split_once(";base64,") {
                        let mime = meta.strip_prefix("data:").unwrap_or("image/png");
                        instance["lastFrame"] =
                            json!({"bytesBase64Encoded": b64, "mimeType": mime});
                    }
                }
                let dur = param_i64(&req.params, "duration_s")
                    .unwrap_or(5)
                    .clamp(3, 15);
                let mut parameters = json!({"durationSeconds": dur});
                if let Some(ar) = param_str(&req.params, "aspect_ratio") {
                    parameters["aspectRatio"] = json!(ar);
                }
                if let Some(res) = param_str(&req.params, "resolution") {
                    parameters["resolution"] = json!(res);
                }
                let body = json!({
                    "instances": [instance],
                    "parameters": parameters,
                });
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url,
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Music => {
                let (url, headers) = gemini_auth_url_and_headers(
                    ctx,
                    &format!("models/{encoded_model}:generateContent"),
                );
                let mut full_prompt = req.prompt.clone();
                if let Some(style) = param_str(&req.params, "style") {
                    full_prompt.push_str(&format!("\nStyle: {style}"));
                }
                if param_bool(&req.params, "instrumental") == Some(true) {
                    full_prompt.push_str("\nInstrumental only, no vocals.");
                } else if let Some(lyrics) = param_str(&req.params, "lyrics") {
                    full_prompt.push_str(&format!("\nLyrics:\n{lyrics}"));
                }
                let body = json!({
                    "contents": [{"role": "user", "parts": [{"text": full_prompt}]}],
                    "generationConfig": {"responseModalities": ["AUDIO"]},
                });
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url,
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Speech => {
                let (url, headers) = gemini_auth_url_and_headers(
                    ctx,
                    &format!("models/{encoded_model}:generateContent"),
                );
                let voice = param_str(&req.params, "voice").unwrap_or("Kore");
                let text = if let Some(instr) = param_str(&req.params, "instructions") {
                    format!("{instr}: {}", req.prompt)
                } else {
                    req.prompt.clone()
                };
                let body = json!({
                    "contents": [{"role": "user", "parts": [{"text": text}]}],
                    "generationConfig": {
                        "responseModalities": ["AUDIO"],
                        "speechConfig": {
                            "voiceConfig": {
                                "prebuiltVoiceConfig": {
                                    "voiceName": voice
                                }
                            }
                        }
                    },
                });
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url,
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
        }
    }

    fn prepare_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        if modality != MediaModality::Video {
            return None;
        }
        let op_path = encode_operation_path(provider_task_id)?;
        let (url, headers) = gemini_auth_url_and_headers(ctx, &op_path);
        Some(PreparedHttpRequest {
            method: "GET",
            url,
            headers,
            body: None,
        })
    }

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String> {
        check_http_ok(status, body, "Google Gemini media provider")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if req.modality == MediaModality::Video {
            let op_name = data["name"]
                .as_str()
                .ok_or_else(|| "Google Veo submit returned no operation name".to_owned())?
                .to_owned();
            let poll_request = self
                .prepare_poll(ctx, req.modality, &op_name)
                .ok_or_else(|| "Google Veo submit returned empty operation name".to_owned())?;
            return Ok(AdapterSubmitOutcome::AsyncJob {
                provider_task_id: op_name,
                poll_request,
                stage_message: "Veo video synthesis queued".to_owned(),
            });
        }
        // Imagen `predictions[]`
        if let Some(preds) = data.get("predictions").and_then(Value::as_array) {
            let mut assets = Vec::new();
            for p in preds {
                if let Some(b64) = p.get("bytesBase64Encoded").and_then(Value::as_str) {
                    assets.push(RawGeneratedAsset {
                        bytes: decode_base64_flex(b64)?,
                        mime_hint: p.get("mimeType").and_then(Value::as_str).map(str::to_owned),
                        duration_s: None,
                        revised_prompt: None,
                        response_text: None,
                    });
                }
            }
            if !assets.is_empty() {
                return Ok(AdapterSubmitOutcome::ImmediateAssets {
                    assets,
                    provider_task_id: None,
                    cost_usd: None,
                });
            }
        }
        // Gemini `candidates[].content.parts[]` inlineData
        let mut assets = Vec::new();
        let mut response_text = None;
        if let Some(parts) = data
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
        {
            for part in parts {
                if let Some(txt) = part.get("text").and_then(Value::as_str) {
                    if !txt.trim().is_empty() {
                        response_text = Some(txt.to_owned());
                    }
                }
                if let Some(inline) = part.get("inlineData").or_else(|| part.get("inline_data")) {
                    if let Some(b64) = inline.get("data").and_then(Value::as_str) {
                        let raw_mime = inline
                            .get("mimeType")
                            .or_else(|| inline.get("mime_type"))
                            .and_then(Value::as_str);
                        let decoded = decode_base64_flex(b64)?;
                        let (bytes, mime) = if raw_mime.is_some_and(|m| {
                            let lower = m.to_ascii_lowercase();
                            lower.starts_with("audio/l16") || lower.starts_with("audio/pcm")
                        }) {
                            let sample_rate = raw_mime
                                .and_then(|m| {
                                    m.split(';').find_map(|seg| {
                                        seg.trim()
                                            .strip_prefix("rate=")
                                            .and_then(|r| r.trim().parse::<u32>().ok())
                                    })
                                })
                                .unwrap_or(24_000);
                            let data_len = u32::try_from(decoded.len()).unwrap_or(u32::MAX - 36);
                            let mut wav = Vec::with_capacity(44 + decoded.len());
                            wav.extend_from_slice(b"RIFF");
                            wav.extend_from_slice(&data_len.saturating_add(36).to_le_bytes());
                            wav.extend_from_slice(b"WAVEfmt ");
                            wav.extend_from_slice(&16u32.to_le_bytes());
                            wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
                            wav.extend_from_slice(&1u16.to_le_bytes()); // mono
                            wav.extend_from_slice(&sample_rate.to_le_bytes());
                            wav.extend_from_slice(&sample_rate.saturating_mul(2).to_le_bytes());
                            wav.extend_from_slice(&2u16.to_le_bytes());
                            wav.extend_from_slice(&16u16.to_le_bytes());
                            wav.extend_from_slice(b"data");
                            wav.extend_from_slice(&data_len.to_le_bytes());
                            wav.extend_from_slice(&decoded);
                            (wav, Some("audio/wav".to_owned()))
                        } else {
                            (decoded, raw_mime.map(str::to_owned))
                        };
                        assets.push(RawGeneratedAsset {
                            bytes,
                            mime_hint: mime,
                            duration_s: None,
                            revised_prompt: None,
                            response_text: response_text.clone(),
                        });
                    }
                }
            }
        }
        if assets.is_empty() {
            return Err("Google Gemini response contained no inline media bytes".to_owned());
        }
        Ok(AdapterSubmitOutcome::ImmediateAssets {
            assets,
            provider_task_id: data
                .get("responseId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            cost_usd: None,
        })
    }

    fn parse_poll(
        &self,
        ctx: &AdapterContext,
        _modality: MediaModality,
        _provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        check_http_ok(status, body, "Google Veo poll")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if data.get("done").and_then(Value::as_bool) != Some(true) {
            return Ok(AdapterPollOutcome::Pending {
                progress_percent: data
                    .pointer("/metadata/progressPercent")
                    .and_then(Value::as_u64)
                    .map(|p| p.min(99) as u8),
                stage_message: "Google Veo rendering video".to_owned(),
                next_poll: None,
            });
        }
        if let Some(err) = data.get("error") {
            return Ok(AdapterPollOutcome::Failed {
                message: format!("Google Veo failed: {err}"),
                code: "veo_error".to_owned(),
            });
        }
        let uri = data
            .pointer("/response/generateVideoResponse/generatedSamples/0/video/uri")
            .or_else(|| data.pointer("/response/videos/0/uri"))
            .and_then(Value::as_str)
            .ok_or_else(|| "Google Veo completed without video uri".to_owned())?;
        let mut parsed_uri = url::Url::parse(uri)
            .map_err(|e| format!("Google Veo returned invalid video uri: {e}"))?;
        if !matches!(parsed_uri.scheme(), "https" | "http") {
            return Err(format!(
                "Google Veo returned disallowed video uri scheme: {}",
                parsed_uri.scheme()
            ));
        }
        let same_origin = url_matches_base_origin(&parsed_uri, &ctx.base_url);
        let mut headers = Vec::new();
        let download_url = if same_origin && ctx.use_oauth_bearer && !ctx.api_key.is_empty() {
            headers.push(("Authorization".into(), format!("Bearer {}", ctx.api_key)));
            parsed_uri.into()
        } else if same_origin && !ctx.api_key.is_empty() {
            let has_key = parsed_uri.query_pairs().any(|(k, _)| k == "key");
            if !has_key {
                parsed_uri
                    .query_pairs_mut()
                    .append_pair("key", &ctx.api_key);
            }
            parsed_uri.into()
        } else {
            parsed_uri.into()
        };
        Ok(AdapterPollOutcome::ReadyUrls {
            urls: vec![RemoteAssetRef {
                url: download_url,
                headers,
                mime_hint: Some("video/mp4".into()),
                duration_s: None,
                revised_prompt: None,
            }],
            cost_usd: None,
        })
    }
}

// ── 3. MiniMax Adapter (Image-01, H3/Hailuo Video, Music-2.5, Speech-2.6) ───

struct MiniMaxAdapter;

pub fn minimax_api_host(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    base.strip_suffix("/v1")
        .unwrap_or(base)
        .trim_end_matches('/')
        .to_owned()
}

fn decode_hex_bytes(raw: &str) -> Result<Vec<u8>, String> {
    hex::decode(raw.trim()).map_err(|e| format!("hex decode failed: {e}"))
}

impl MediaGenerationAdapter for MiniMaxAdapter {
    fn adapter_id(&self) -> MediaProviderAdapter {
        MediaProviderAdapter::Minimax
    }

    fn supports_modality(&self, _modality: MediaModality) -> bool {
        true
    }

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String> {
        let host = minimax_api_host(&ctx.base_url);
        let headers = bearer_json_headers(ctx);
        match req.modality {
            MediaModality::Image => {
                let mut body = json!({
                    "model": ctx.wire_model_id,
                    "prompt": req.prompt,
                    "aspect_ratio": param_str(&req.params, "aspect_ratio").unwrap_or("1:1"),
                    "n": param_i64(&req.params, "n").unwrap_or(1).clamp(1, 9),
                    "response_format": "base64",
                    "prompt_optimizer": true,
                });
                if let Some(seed) = param_i64(&req.params, "seed") {
                    body["seed"] = json!(seed);
                }
                if let Some(first_ref) = req.inputs.reference_image_uris.first() {
                    body["subject_reference"] = json!([{
                        "type": "character",
                        "image_file": first_ref,
                    }]);
                }
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: format!("{host}/v1/image_generation"),
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Video => {
                let dur = param_i64(&req.params, "duration_s").unwrap_or(6);
                let res = param_str(&req.params, "resolution").unwrap_or("768P");
                let ratio = param_str(&req.params, "aspect_ratio").unwrap_or("16:9");
                if ctx.wire_model_id.to_ascii_lowercase().contains("hailuo") {
                    let is_02 = ctx.wire_model_id.to_ascii_lowercase().contains("hailuo-02");
                    let mm_res = match res.to_ascii_uppercase().as_str() {
                        "1080P" => "1080P",
                        "512P" if is_02 => "512P",
                        _ => "768P",
                    };
                    let mut body = json!({
                        "model": ctx.wire_model_id,
                        "prompt": req.prompt,
                        "duration": if dur <= 8 { 6 } else { 10 },
                        "resolution": mm_res,
                    });
                    if let Some(ff) = &req.inputs.first_frame_uri {
                        body["first_frame_image"] = json!(ff);
                    }
                    if let Some(lf) = &req.inputs.last_frame_uri {
                        body["last_frame_image"] = json!(lf);
                    }
                    Ok(PreparedHttpRequest {
                        method: "POST",
                        url: format!("{host}/v1/video_generation"),
                        headers,
                        body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                    })
                } else {
                    let mut content = vec![json!({"type": "text", "text": req.prompt})];
                    if let Some(ff) = &req.inputs.first_frame_uri {
                        content.push(json!({"type": "image_url", "image_url": {"url": ff}, "role": "first_frame"}));
                    }
                    if let Some(lf) = &req.inputs.last_frame_uri {
                        content.push(json!({"type": "image_url", "image_url": {"url": lf}, "role": "last_frame"}));
                    }
                    let wire = ctx.wire_model_id.to_ascii_lowercase();
                    let supports_2k = !(wire.contains("highspeed")
                        || wire.contains("-lite")
                        || wire.contains("max"));
                    let mm_res = match res.to_ascii_uppercase().as_str() {
                        "2K" | "1440P" | "4K" | "2160P" if supports_2k => "2K",
                        "480P" => "480P",
                        _ => "768P",
                    };
                    let concrete = ["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"].contains(&ratio);
                    let final_ratio = if concrete {
                        ratio
                    } else if req.inputs.first_frame_uri.is_some() {
                        "adaptive"
                    } else {
                        "16:9"
                    };
                    let body = json!({
                        "model": ctx.wire_model_id,
                        "content": content,
                        "resolution": mm_res,
                        "duration": dur.clamp(4, 15),
                        "ratio": final_ratio,
                        "generate_audio": param_bool(&req.params, "generate_audio").unwrap_or(true),
                    });
                    Ok(PreparedHttpRequest {
                        method: "POST",
                        url: format!("{host}/v2/video_generation"),
                        headers,
                        body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                    })
                }
            }
            MediaModality::Music => {
                let instrumental = param_bool(&req.params, "instrumental").unwrap_or(false);
                let style = param_str(&req.params, "style").unwrap_or("");
                let prompt = if style.is_empty() {
                    req.prompt.clone()
                } else {
                    format!("{style}, {}", req.prompt)
                };
                let lyrics = if instrumental {
                    "[Inst]".to_owned()
                } else {
                    param_str(&req.params, "lyrics")
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("[Verse]\n{}", req.prompt))
                };
                let format = param_str(&req.params, "audio_format").unwrap_or("mp3");
                let body = json!({
                    "model": ctx.wire_model_id,
                    "prompt": prompt,
                    "lyrics": lyrics,
                    "audio_setting": {
                        "sample_rate": 44100,
                        "bitrate": 256000,
                        "format": format,
                    },
                });
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: format!("{host}/v1/music_generation"),
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Speech => {
                let voice = param_str(&req.params, "voice").unwrap_or("male-qn-qingse");
                let speed = param_f64(&req.params, "speed")
                    .unwrap_or(1.0)
                    .clamp(0.5, 2.0);
                let format = param_str(&req.params, "audio_format").unwrap_or("mp3");
                let mut voice_setting = json!({
                    "voice_id": voice,
                    "speed": speed,
                    "vol": 1.0,
                    "pitch": 0,
                });
                if let Some(emotion) = param_str(&req.params, "instructions") {
                    voice_setting["emotion"] = json!(emotion);
                }
                let body = json!({
                    "model": ctx.wire_model_id,
                    "text": req.prompt,
                    "stream": false,
                    "voice_setting": voice_setting,
                    "audio_setting": {
                        "sample_rate": 32000,
                        "bitrate": 128000,
                        "format": format,
                        "channel": 1,
                    },
                });
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: format!("{host}/v1/t2a_v2"),
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
        }
    }

    fn prepare_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let tid = provider_task_id.trim();
        if modality != MediaModality::Video || tid.is_empty() {
            return None;
        }
        let host = minimax_api_host(&ctx.base_url);
        let url = if ctx.wire_model_id.to_ascii_lowercase().contains("hailuo") {
            format!(
                "{host}/v1/query/video_generation?task_id={}",
                encode_url_query_value(tid)
            )
        } else {
            format!(
                "{host}/v2/query/video_generation/{}",
                encode_url_path_segment(tid)
            )
        };
        Some(PreparedHttpRequest {
            method: "GET",
            url,
            headers: bearer_json_headers(ctx),
            body: None,
        })
    }

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String> {
        check_http_ok(status, body, "MiniMax media provider")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if let Some(code) = data
            .pointer("/base_resp/status_code")
            .and_then(Value::as_i64)
        {
            if code != 0 {
                let msg = data
                    .pointer("/base_resp/status_msg")
                    .and_then(Value::as_str)
                    .unwrap_or("MiniMax API error");
                return Err(format!("MiniMax error {code}: {msg}"));
            }
        }
        match req.modality {
            MediaModality::Image => {
                let mut assets = Vec::new();
                if let Some(arr) = data.pointer("/data/image_base64").and_then(Value::as_array) {
                    for b64 in arr.iter().filter_map(Value::as_str) {
                        assets.push(RawGeneratedAsset {
                            bytes: decode_base64_flex(b64)?,
                            mime_hint: Some("image/jpeg".into()),
                            duration_s: None,
                            revised_prompt: None,
                            response_text: None,
                        });
                    }
                }
                if !assets.is_empty() {
                    return Ok(AdapterSubmitOutcome::ImmediateAssets {
                        assets,
                        provider_task_id: data.get("id").and_then(Value::as_str).map(str::to_owned),
                        cost_usd: None,
                    });
                }
                if let Some(urls) = data.pointer("/data/image_urls").and_then(Value::as_array) {
                    let refs: Vec<RemoteAssetRef> = urls
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|u| RemoteAssetRef {
                            url: u.to_owned(),
                            headers: Vec::new(),
                            mime_hint: Some("image/jpeg".into()),
                            duration_s: None,
                            revised_prompt: None,
                        })
                        .collect();
                    if !refs.is_empty() {
                        return Ok(AdapterSubmitOutcome::ImmediateUrls {
                            urls: refs,
                            provider_task_id: data
                                .get("id")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            cost_usd: None,
                        });
                    }
                }
                Err("MiniMax image_generation returned no images".to_owned())
            }
            MediaModality::Video => {
                let tid = data
                    .get("task_id")
                    .and_then(Value::as_str)
                    .or_else(|| data.pointer("/task/id").and_then(Value::as_str))
                    .ok_or_else(|| "MiniMax video submit returned no task_id".to_owned())?
                    .to_owned();
                let poll_request = self
                    .prepare_poll(ctx, req.modality, &tid)
                    .ok_or_else(|| "MiniMax video submit returned empty task_id".to_owned())?;
                Ok(AdapterSubmitOutcome::AsyncJob {
                    provider_task_id: tid,
                    poll_request,
                    stage_message: "MiniMax video rendering queued".to_owned(),
                })
            }
            MediaModality::Music | MediaModality::Speech => {
                let raw_audio = data
                    .pointer("/data/audio")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let duration_s = data
                    .pointer("/extra_info/music_duration")
                    .or_else(|| data.pointer("/extra_info/audio_length"))
                    .and_then(Value::as_f64)
                    .map(|ms| if ms > 1000.0 { ms / 1000.0 } else { ms });
                if raw_audio.starts_with("http://") || raw_audio.starts_with("https://") {
                    return Ok(AdapterSubmitOutcome::ImmediateUrls {
                        urls: vec![RemoteAssetRef {
                            url: raw_audio.to_owned(),
                            headers: Vec::new(),
                            mime_hint: Some("audio/mpeg".into()),
                            duration_s,
                            revised_prompt: None,
                        }],
                        provider_task_id: data
                            .get("trace_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        cost_usd: None,
                    });
                }
                if !raw_audio.is_empty() {
                    let bytes =
                        decode_hex_bytes(raw_audio).or_else(|_| decode_base64_flex(raw_audio))?;
                    return Ok(AdapterSubmitOutcome::ImmediateAssets {
                        assets: vec![RawGeneratedAsset {
                            bytes,
                            mime_hint: Some("audio/mpeg".into()),
                            duration_s,
                            revised_prompt: None,
                            response_text: None,
                        }],
                        provider_task_id: data
                            .get("trace_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        cost_usd: None,
                    });
                }
                Err("MiniMax audio endpoint returned empty data.audio".to_owned())
            }
        }
    }

    fn parse_poll(
        &self,
        ctx: &AdapterContext,
        _modality: MediaModality,
        _provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        check_http_ok(status, body, "MiniMax video poll")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if let Some(failed) = check_minimax_business_error(&data) {
            return Ok(failed);
        }
        if ctx.wire_model_id.to_ascii_lowercase().contains("hailuo") {
            let st = data
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            return match st.as_str() {
                "success" => {
                    let file_id = data
                        .get("file_id")
                        .map(|v| match v {
                            Value::Number(n) => n.to_string(),
                            Value::String(s) => s.clone(),
                            _ => String::new(),
                        })
                        .unwrap_or_default();
                    if file_id.is_empty() {
                        return Err("MiniMax Hailuo succeeded without file_id".to_owned());
                    }
                    let host = minimax_api_host(&ctx.base_url);
                    Ok(AdapterPollOutcome::FollowUpFetch {
                        next_request: PreparedHttpRequest {
                            method: "GET",
                            url: format!(
                                "{host}/v1/files/retrieve?file_id={}",
                                encode_url_query_value(&file_id)
                            ),
                            headers: bearer_json_headers(ctx),
                            body: None,
                        },
                        stage_message: "Fetching MiniMax video download URL".to_owned(),
                    })
                }
                "fail" => Ok(AdapterPollOutcome::Failed {
                    message: format!("MiniMax Hailuo failed: {}", data["base_resp"]),
                    code: "minimax_hailuo_failed".to_owned(),
                }),
                _ => Ok(AdapterPollOutcome::Pending {
                    progress_percent: None,
                    stage_message: format!("MiniMax Hailuo status: {st}"),
                    next_poll: None,
                }),
            };
        }
        let task = data.get("task").unwrap_or(&data);
        let st = task
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        match st.as_str() {
            "succeeded" => {
                let url = task["content"]["url"]
                    .as_str()
                    .ok_or_else(|| "MiniMax video task succeeded without content.url".to_owned())?;
                Ok(AdapterPollOutcome::ReadyUrls {
                    urls: vec![RemoteAssetRef {
                        url: url.to_owned(),
                        headers: Vec::new(),
                        mime_hint: Some("video/mp4".into()),
                        duration_s: None,
                        revised_prompt: None,
                    }],
                    cost_usd: None,
                })
            }
            "failed" | "cancelled" => Ok(AdapterPollOutcome::Failed {
                message: format!("MiniMax video task {st}: {}", task["error"]),
                code: st,
            }),
            _ => Ok(AdapterPollOutcome::Pending {
                progress_percent: None,
                stage_message: format!("MiniMax H3 rendering ({st})"),
                next_poll: None,
            }),
        }
    }

    fn parse_followup(
        &self,
        _ctx: &AdapterContext,
        _modality: MediaModality,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        check_http_ok(status, body, "MiniMax file retrieve")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if let Some(failed) = check_minimax_business_error(&data) {
            return Ok(failed);
        }
        let url = data["file"]["download_url"]
            .as_str()
            .ok_or_else(|| "MiniMax file retrieve missing file.download_url".to_owned())?;
        Ok(AdapterPollOutcome::ReadyUrls {
            urls: vec![RemoteAssetRef {
                url: url.to_owned(),
                headers: Vec::new(),
                mime_hint: Some("video/mp4".into()),
                duration_s: None,
                revised_prompt: None,
            }],
            cost_usd: None,
        })
    }
}

// ── 4. Alibaba DashScope / Bailian Adapter (Wan / Qwen-Image / Qwen-TTS) ────

struct DashScopeAdapter;

pub fn dashscope_api_base(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if let Some(stripped) = base.strip_suffix("/compatible-mode/v1") {
        format!("{stripped}/api/v1")
    } else if base.ends_with("/api/v1") {
        base.to_owned()
    } else if let Some(stripped) = base.strip_suffix("/v1") {
        format!("{stripped}/api/v1")
    } else {
        format!("{base}/api/v1")
    }
}

impl MediaGenerationAdapter for DashScopeAdapter {
    fn adapter_id(&self) -> MediaProviderAdapter {
        MediaProviderAdapter::Dashscope
    }

    fn supports_modality(&self, modality: MediaModality) -> bool {
        matches!(
            modality,
            MediaModality::Image | MediaModality::Video | MediaModality::Speech
        )
    }

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String> {
        let host = dashscope_api_base(&ctx.base_url);
        let mut headers = bearer_json_headers(ctx);
        match req.modality {
            MediaModality::Image => {
                headers.push(("X-DashScope-Async".into(), "enable".into()));
                let size = match param_str(&req.params, "aspect_ratio").unwrap_or("1:1") {
                    "16:9" => "1328*747",
                    "9:16" => "747*1328",
                    "4:3" => "1152*864",
                    "3:4" => "864*1152",
                    _ => "1024*1024",
                };
                let body = json!({
                    "model": ctx.wire_model_id,
                    "input": {"prompt": req.prompt},
                    "parameters": {
                        "size": size,
                        "n": param_i64(&req.params, "n").unwrap_or(1).clamp(1, 4),
                        "watermark": false,
                    },
                });
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: format!("{host}/services/aigc/text2image/image-synthesis"),
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Video => {
                headers.push(("X-DashScope-Async".into(), "enable".into()));
                let wire = ctx.wire_model_id.to_ascii_lowercase();
                let res = param_str(&req.params, "resolution").unwrap_or("720p");
                let tier = match res.to_ascii_lowercase().as_str() {
                    "480p" => "480P",
                    "1080p" | "2k" | "4k" => "1080P",
                    _ => "720P",
                };
                let ratio = param_str(&req.params, "aspect_ratio").unwrap_or("16:9");
                let dur = param_i64(&req.params, "duration_s")
                    .unwrap_or(5)
                    .clamp(2, 15);
                let mut input = json!({"prompt": req.prompt});
                if wire.contains("kf2v") {
                    if let Some(ff) = &req.inputs.first_frame_uri {
                        input["first_frame_url"] = json!(ff);
                    }
                    if let Some(lf) = &req.inputs.last_frame_uri {
                        input["last_frame_url"] = json!(lf);
                    }
                } else if let Some(ff) = &req.inputs.first_frame_uri {
                    input["img_url"] = json!(ff);
                }
                let path = if wire.contains("kf2v") {
                    "services/aigc/image2video/video-synthesis"
                } else {
                    "services/aigc/video-generation/video-synthesis"
                };
                let body = json!({
                    "model": ctx.wire_model_id,
                    "input": input,
                    "parameters": {
                        "resolution": tier,
                        "ratio": ratio,
                        "duration": dur,
                        "audio": param_bool(&req.params, "generate_audio").unwrap_or(true),
                    },
                });
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: format!("{host}/{path}"),
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Speech => {
                let voice = param_str(&req.params, "voice").unwrap_or("Cherry");
                let body = json!({
                    "model": ctx.wire_model_id,
                    "input": {
                        "text": req.prompt,
                        "voice": voice,
                    },
                });
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: format!("{host}/services/aigc/multimodal-generation/generation"),
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Music => {
                Err("DashScope adapter does not support music generation".into())
            }
        }
    }

    fn prepare_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let tid = provider_task_id.trim();
        if !matches!(modality, MediaModality::Image | MediaModality::Video) || tid.is_empty() {
            return None;
        }
        let host = dashscope_api_base(&ctx.base_url);
        Some(PreparedHttpRequest {
            method: "GET",
            url: format!("{host}/tasks/{}", encode_url_path_segment(tid)),
            headers: bearer_json_headers(ctx),
            body: None,
        })
    }

    fn prepare_cancel(
        &self,
        ctx: &AdapterContext,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let mut req = self.prepare_poll(ctx, MediaModality::Video, provider_task_id)?;
        req.method = "POST";
        req.url.push_str("/cancel");
        Some(req)
    }

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String> {
        check_http_ok(status, body, "DashScope media provider")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if req.modality == MediaModality::Speech {
            if let Some(url) = data.pointer("/output/audio/url").and_then(Value::as_str) {
                return Ok(AdapterSubmitOutcome::ImmediateUrls {
                    urls: vec![RemoteAssetRef {
                        url: url.to_owned(),
                        headers: Vec::new(),
                        mime_hint: Some("audio/wav".into()),
                        duration_s: None,
                        revised_prompt: None,
                    }],
                    provider_task_id: data
                        .get("request_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    cost_usd: None,
                });
            }
            if let Some(b64) = data.pointer("/output/audio/data").and_then(Value::as_str) {
                return Ok(AdapterSubmitOutcome::ImmediateAssets {
                    assets: vec![RawGeneratedAsset {
                        bytes: decode_base64_flex(b64)?,
                        mime_hint: Some("audio/wav".into()),
                        duration_s: None,
                        revised_prompt: None,
                        response_text: None,
                    }],
                    provider_task_id: data
                        .get("request_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    cost_usd: None,
                });
            }
            return Err("DashScope TTS returned neither output.audio.url nor data".to_owned());
        }
        let tid = data
            .pointer("/output/task_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "DashScope submit returned no output.task_id".to_owned())?
            .to_owned();
        let poll_request = self
            .prepare_poll(ctx, req.modality, &tid)
            .ok_or_else(|| "DashScope submit returned empty or non-pollable task_id".to_owned())?;
        Ok(AdapterSubmitOutcome::AsyncJob {
            provider_task_id: tid,
            poll_request,
            stage_message: "DashScope async generation queued".to_owned(),
        })
    }

    fn parse_poll(
        &self,
        _ctx: &AdapterContext,
        modality: MediaModality,
        _provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        check_http_ok(status, body, "DashScope poll")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        let output = data.get("output").cloned().unwrap_or(Value::Null);
        let st = output
            .get("task_status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        match st.as_str() {
            "SUCCEEDED" => {
                if modality == MediaModality::Image {
                    let urls: Vec<RemoteAssetRef> = output
                        .get("results")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|r| r.get("url").and_then(Value::as_str))
                        .map(|u| RemoteAssetRef {
                            url: u.to_owned(),
                            headers: Vec::new(),
                            mime_hint: Some("image/png".into()),
                            duration_s: None,
                            revised_prompt: None,
                        })
                        .collect();
                    if urls.is_empty() {
                        return Err(
                            "DashScope image task succeeded without output.results[].url".into(),
                        );
                    }
                    return Ok(AdapterPollOutcome::ReadyUrls {
                        urls,
                        cost_usd: None,
                    });
                }
                let url = output["video_url"].as_str().ok_or_else(|| {
                    "DashScope video task succeeded without output.video_url".to_owned()
                })?;
                Ok(AdapterPollOutcome::ReadyUrls {
                    urls: vec![RemoteAssetRef {
                        url: url.to_owned(),
                        headers: Vec::new(),
                        mime_hint: Some("video/mp4".into()),
                        duration_s: None,
                        revised_prompt: None,
                    }],
                    cost_usd: None,
                })
            }
            "FAILED" | "CANCELED" | "UNKNOWN" => Ok(AdapterPollOutcome::Failed {
                message: format!(
                    "DashScope task {st}: {} {}",
                    output.get("code").and_then(Value::as_str).unwrap_or(""),
                    output.get("message").and_then(Value::as_str).unwrap_or("")
                ),
                code: st.to_ascii_lowercase(),
            }),
            _ => Ok(AdapterPollOutcome::Pending {
                progress_percent: None,
                stage_message: format!("DashScope status: {st}"),
                next_poll: None,
            }),
        }
    }
}

// ── 5. Volcengine Ark Adapter (Seedream T2I/I2I + Seedance T2V/I2V) ─────────

struct VolcengineArkAdapter;

impl MediaGenerationAdapter for VolcengineArkAdapter {
    fn adapter_id(&self) -> MediaProviderAdapter {
        MediaProviderAdapter::VolcengineArk
    }

    fn supports_modality(&self, modality: MediaModality) -> bool {
        matches!(modality, MediaModality::Image | MediaModality::Video)
    }

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String> {
        let base = base_trimmed(ctx);
        let headers = bearer_json_headers(ctx);
        match req.modality {
            MediaModality::Image => {
                let endpoint = if base.ends_with("/images/generations") {
                    base.to_owned()
                } else {
                    format!("{base}/images/generations")
                };
                let size = param_str(&req.params, "resolution")
                    .or_else(|| param_str(&req.params, "size"))
                    .unwrap_or_else(|| {
                        match param_str(&req.params, "aspect_ratio").unwrap_or("") {
                            "16:9" => "2560x1440",
                            "4:3" => "2304x1728",
                            "3:2" => "2496x1664",
                            "2:3" => "1664x2496",
                            "3:4" => "1728x2304",
                            "9:16" => "1440x2560",
                            _ => "2K",
                        }
                    });
                let mut body = Map::new();
                body.insert("model".into(), json!(ctx.wire_model_id));
                body.insert("prompt".into(), json!(req.prompt));
                body.insert("size".into(), json!(size));
                body.insert("output_format".into(), json!("png"));
                body.insert("response_format".into(), json!("b64_json"));
                body.insert("watermark".into(), json!(false));
                if req.inputs.reference_image_uris.len() == 1 {
                    body.insert("image".into(), json!(req.inputs.reference_image_uris[0]));
                } else if req.inputs.reference_image_uris.len() > 1 {
                    body.insert("image".into(), json!(req.inputs.reference_image_uris));
                }
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: endpoint,
                    headers,
                    body: Some(
                        serde_json::to_vec(&Value::Object(body)).map_err(|e| e.to_string())?,
                    ),
                })
            }
            MediaModality::Video => {
                let mut content = vec![json!({"type": "text", "text": req.prompt})];
                if let Some(ff) = &req.inputs.first_frame_uri {
                    content.push(json!({"type": "image_url", "image_url": {"url": ff}, "role": "first_frame"}));
                }
                if let Some(lf) = &req.inputs.last_frame_uri {
                    content.push(json!({"type": "image_url", "image_url": {"url": lf}, "role": "last_frame"}));
                }
                let res = param_str(&req.params, "resolution")
                    .unwrap_or("720p")
                    .to_ascii_lowercase();
                let ratio = param_str(&req.params, "aspect_ratio").unwrap_or("adaptive");
                let dur = param_i64(&req.params, "duration_s").unwrap_or(5);
                let max_dur = if ctx
                    .wire_model_id
                    .to_ascii_lowercase()
                    .contains("seedance-2-5")
                {
                    30
                } else {
                    15
                };
                let body = json!({
                    "model": ctx.wire_model_id,
                    "content": content,
                    "resolution": res,
                    "ratio": ratio,
                    "duration": dur.clamp(4, max_dur),
                    "generate_audio": param_bool(&req.params, "generate_audio").unwrap_or(true),
                    "watermark": false,
                });
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: format!("{base}/contents/generations/tasks"),
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            _ => Err("Volcengine Ark adapter supports image and video modalities".into()),
        }
    }

    fn prepare_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let tid = provider_task_id.trim();
        if modality != MediaModality::Video || tid.is_empty() {
            return None;
        }
        let base = base_trimmed(ctx);
        Some(PreparedHttpRequest {
            method: "GET",
            url: format!(
                "{base}/contents/generations/tasks/{}",
                encode_url_path_segment(tid)
            ),
            headers: bearer_json_headers(ctx),
            body: None,
        })
    }

    fn prepare_cancel(
        &self,
        ctx: &AdapterContext,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let mut req = self.prepare_poll(ctx, MediaModality::Video, provider_task_id)?;
        req.method = "DELETE";
        Some(req)
    }

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String> {
        check_http_ok(status, body, "Volcengine Ark provider")?;
        match req.modality {
            MediaModality::Image => parse_openai_images_response(body),
            MediaModality::Video => {
                let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
                let tid = data["id"]
                    .as_str()
                    .ok_or_else(|| "Ark Seedance submit returned no task id".to_owned())?
                    .to_owned();
                let poll_request = self
                    .prepare_poll(ctx, req.modality, &tid)
                    .ok_or_else(|| "Ark Seedance submit returned empty task id".to_owned())?;
                Ok(AdapterSubmitOutcome::AsyncJob {
                    provider_task_id: tid,
                    poll_request,
                    stage_message: "Ark Seedance rendering queued".to_owned(),
                })
            }
            _ => Err("Volcengine Ark adapter supports image and video modalities".into()),
        }
    }

    fn parse_poll(
        &self,
        _ctx: &AdapterContext,
        _modality: MediaModality,
        _provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        check_http_ok(status, body, "Volcengine Ark poll")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        let st = data["status"].as_str().unwrap_or("").to_ascii_lowercase();
        match st.as_str() {
            "succeeded" => {
                let url = data["content"]["video_url"]
                    .as_str()
                    .or_else(|| data["video_url"].as_str())
                    .ok_or_else(|| "Ark Seedance succeeded without content.video_url".to_owned())?;
                Ok(AdapterPollOutcome::ReadyUrls {
                    urls: vec![RemoteAssetRef {
                        url: url.to_owned(),
                        headers: Vec::new(),
                        mime_hint: Some("video/mp4".into()),
                        duration_s: None,
                        revised_prompt: None,
                    }],
                    cost_usd: None,
                })
            }
            "failed" | "cancelled" | "expired" => Ok(AdapterPollOutcome::Failed {
                message: format!("Ark Seedance task {st}: {}", data["error"]),
                code: st,
            }),
            _ => Ok(AdapterPollOutcome::Pending {
                progress_percent: None,
                stage_message: format!("Ark Seedance status: {st}"),
                next_poll: None,
            }),
        }
    }
}

// ── 6. Kling Adapter ────────────────────────────────────────────────────────

struct KlingAdapter;

fn kling_path_model(wire_model: &str) -> &str {
    match wire_model.trim() {
        "kling-v2-6" => "kling-2.6",
        "kling-v2-5-turbo" => "kling-2.5-turbo",
        "kling-v3-omni" => "kling-3.0-omni",
        "kling-v3" => "kling-3.0",
        "kling-video-o1" => "kling-o1",
        other => other,
    }
}

impl MediaGenerationAdapter for KlingAdapter {
    fn adapter_id(&self) -> MediaProviderAdapter {
        MediaProviderAdapter::Kling
    }

    fn supports_modality(&self, modality: MediaModality) -> bool {
        matches!(modality, MediaModality::Image | MediaModality::Video)
    }

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String> {
        let base = base_trimmed(ctx);
        let headers = bearer_json_headers(ctx);
        match req.modality {
            MediaModality::Image => {
                let body = json!({
                    "model_name": ctx.wire_model_id,
                    "prompt": req.prompt,
                    "aspect_ratio": param_str(&req.params, "aspect_ratio").unwrap_or("1:1"),
                    "n": param_i64(&req.params, "n").unwrap_or(1).clamp(1, 4),
                });
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url: format!("{base}/images/generations"),
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            MediaModality::Video => {
                let path_model = kling_path_model(&ctx.wire_model_id);
                let dur = param_i64(&req.params, "duration_s")
                    .unwrap_or(5)
                    .clamp(3, 15);
                let res = match param_str(&req.params, "resolution")
                    .unwrap_or("720p")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "1080p" => "1080p",
                    "4k" => "4k",
                    _ => "720p",
                };
                let (url, body) = if req.inputs.first_frame_uri.is_some() {
                    let mut contents = vec![json!({"type": "prompt", "text": req.prompt})];
                    if let Some(ff) = &req.inputs.first_frame_uri {
                        contents.push(json!({"type": "first_frame", "url": ff}));
                    }
                    if let Some(lf) = &req.inputs.last_frame_uri {
                        contents.push(json!({"type": "last_frame", "url": lf}));
                    }
                    (
                        format!("{base}/image-to-video/{path_model}"),
                        json!({
                            "contents": contents,
                            "settings": {"resolution": res, "duration": dur},
                            "options": {"watermark_info": {"enabled": false}},
                        }),
                    )
                } else {
                    let mut settings = json!({"resolution": res, "duration": dur});
                    if let Some(ar) = param_str(&req.params, "aspect_ratio") {
                        settings["aspect_ratio"] = json!(ar);
                    }
                    (
                        format!("{base}/text-to-video/{path_model}"),
                        json!({
                            "prompt": req.prompt,
                            "settings": settings,
                            "options": {"watermark_info": {"enabled": false}},
                        }),
                    )
                };
                Ok(PreparedHttpRequest {
                    method: "POST",
                    url,
                    headers,
                    body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
                })
            }
            _ => Err("Kling adapter supports image and video modalities".into()),
        }
    }

    fn prepare_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let tid = provider_task_id.trim();
        if tid.is_empty() {
            return None;
        }
        let base = base_trimmed(ctx);
        let url = match modality {
            MediaModality::Image => {
                format!("{base}/images/generations/{}", encode_url_path_segment(tid))
            }
            MediaModality::Video => {
                format!("{base}/tasks?task_ids={}", encode_url_query_value(tid))
            }
            MediaModality::Music | MediaModality::Speech => return None,
        };
        Some(PreparedHttpRequest {
            method: "GET",
            url,
            headers: bearer_json_headers(ctx),
            body: None,
        })
    }

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String> {
        check_http_ok(status, body, "Kling provider")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if let Some((_, msg)) = check_kling_business_error(&data) {
            return Err(msg);
        }
        let tid = data
            .pointer("/data/id")
            .or_else(|| data.pointer("/data/task_id"))
            .and_then(Value::as_str)
            .ok_or_else(|| "Kling submit returned no task id".to_owned())?
            .to_owned();
        let poll_request = self
            .prepare_poll(ctx, req.modality, &tid)
            .ok_or_else(|| "Kling submit returned empty or non-pollable task id".to_owned())?;
        Ok(AdapterSubmitOutcome::AsyncJob {
            provider_task_id: tid,
            poll_request,
            stage_message: "Kling generation queued".to_owned(),
        })
    }

    fn parse_poll(
        &self,
        _ctx: &AdapterContext,
        modality: MediaModality,
        _provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        check_http_ok(status, body, "Kling poll")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if let Some((code, msg)) = check_kling_business_error(&data) {
            return Ok(AdapterPollOutcome::Failed {
                message: msg,
                code: format!("kling_{code}"),
            });
        }
        let item = match data.get("data") {
            Some(Value::Array(rows)) => rows.first().unwrap_or(&data),
            Some(single @ Value::Object(_)) => single,
            _ => &data,
        };
        let st = item
            .get("status")
            .or_else(|| item.get("task_status"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        match st.as_str() {
            "succeeded" | "succeed" => {
                let mut urls = Vec::new();
                if let Some(outputs) = item.get("outputs").and_then(Value::as_array) {
                    for row in outputs {
                        if let Some(u) = row.get("url").and_then(Value::as_str) {
                            urls.push(RemoteAssetRef {
                                url: u.to_owned(),
                                headers: Vec::new(),
                                mime_hint: Some(if modality == MediaModality::Image {
                                    "image/png".into()
                                } else {
                                    "video/mp4".into()
                                }),
                                duration_s: None,
                                revised_prompt: None,
                            });
                        }
                    }
                }
                if let Some(imgs) = item
                    .pointer("/task_result/images")
                    .and_then(Value::as_array)
                {
                    for row in imgs {
                        if let Some(u) = row.get("url").and_then(Value::as_str) {
                            urls.push(RemoteAssetRef {
                                url: u.to_owned(),
                                headers: Vec::new(),
                                mime_hint: Some("image/png".into()),
                                duration_s: None,
                                revised_prompt: None,
                            });
                        }
                    }
                }
                if urls.is_empty() {
                    return Err("Kling task succeeded without output URL".to_owned());
                }
                Ok(AdapterPollOutcome::ReadyUrls {
                    urls,
                    cost_usd: None,
                })
            }
            "failed" => Ok(AdapterPollOutcome::Failed {
                message: format!("Kling task failed: {item}"),
                code: "kling_failed".to_owned(),
            }),
            _ => Ok(AdapterPollOutcome::Pending {
                progress_percent: None,
                stage_message: format!("Kling status: {st}"),
                next_poll: None,
            }),
        }
    }
}

// ── 7. Suno Music Adapter ───────────────────────────────────────────────────

struct SunoAdapter;

impl MediaGenerationAdapter for SunoAdapter {
    fn adapter_id(&self) -> MediaProviderAdapter {
        MediaProviderAdapter::Suno
    }

    fn supports_modality(&self, modality: MediaModality) -> bool {
        modality == MediaModality::Music
    }

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String> {
        if req.modality != MediaModality::Music {
            return Err("Suno adapter only supports music modality".into());
        }
        let base = base_trimmed(ctx);
        let instrumental = param_bool(&req.params, "instrumental").unwrap_or(false);
        let lyrics = param_str(&req.params, "lyrics");
        let style = param_str(&req.params, "style");
        let custom_mode = lyrics.is_some() || style.is_some();
        let body = if custom_mode {
            json!({
                "mv": ctx.wire_model_id,
                "prompt": lyrics.unwrap_or(&req.prompt),
                "tags": style.unwrap_or(""),
                "title": req.prompt.chars().take(80).collect::<String>(),
                "make_instrumental": instrumental,
                "custom_mode": true,
            })
        } else {
            json!({
                "mv": ctx.wire_model_id,
                "gpt_description_prompt": req.prompt,
                "make_instrumental": instrumental,
                "custom_mode": false,
            })
        };
        Ok(PreparedHttpRequest {
            method: "POST",
            url: format!("{base}/generate"),
            headers: bearer_json_headers(ctx),
            body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
        })
    }

    fn prepare_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let tid = provider_task_id.trim();
        if modality != MediaModality::Music || tid.is_empty() {
            return None;
        }
        let base = base_trimmed(ctx);
        Some(PreparedHttpRequest {
            method: "GET",
            url: format!("{base}/feed?ids={}", encode_url_query_value(tid)),
            headers: bearer_json_headers(ctx),
            body: None,
        })
    }

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String> {
        check_http_ok(status, body, "Suno music provider")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        let tid = data
            .get("id")
            .or_else(|| data.get("task_id"))
            .or_else(|| data.pointer("/clips/0/id"))
            .or_else(|| data.pointer("/0/id"))
            .and_then(Value::as_str)
            .ok_or_else(|| "Suno submit returned no clip/task id".to_owned())?
            .to_owned();
        let poll_request = self
            .prepare_poll(ctx, req.modality, &tid)
            .ok_or_else(|| "Suno submit returned empty or non-pollable task id".to_owned())?;
        Ok(AdapterSubmitOutcome::AsyncJob {
            provider_task_id: tid,
            poll_request,
            stage_message: "Suno composing track".to_owned(),
        })
    }

    fn parse_poll(
        &self,
        _ctx: &AdapterContext,
        _modality: MediaModality,
        _provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        check_http_ok(status, body, "Suno poll")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        let clip = match &data {
            Value::Array(arr) => arr.first().unwrap_or(&data),
            Value::Object(m) => m
                .get("clips")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .or_else(|| {
                    m.get("data")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                })
                .unwrap_or(&data),
            _ => &data,
        };
        let st = clip
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        match st.as_str() {
            "complete" | "completed" | "succeeded" => {
                if let Some(url) = clip
                    .get("audio_url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return Ok(AdapterPollOutcome::ReadyUrls {
                        urls: vec![RemoteAssetRef {
                            url: url.to_owned(),
                            headers: Vec::new(),
                            mime_hint: Some("audio/mpeg".into()),
                            duration_s: clip
                                .pointer("/metadata/duration")
                                .or_else(|| clip.get("duration"))
                                .and_then(Value::as_f64),
                            revised_prompt: None,
                        }],
                        cost_usd: None,
                    });
                }
                Ok(AdapterPollOutcome::Pending {
                    progress_percent: Some(85),
                    stage_message: "Suno finalizing audio download URL".to_owned(),
                    next_poll: None,
                })
            }
            "streaming" => Ok(AdapterPollOutcome::Pending {
                progress_percent: Some(65),
                stage_message: "Suno streaming preview (awaiting completion)".to_owned(),
                next_poll: None,
            }),
            "error" | "failed" => Ok(AdapterPollOutcome::Failed {
                message: format!(
                    "Suno generation failed: {}",
                    clip.pointer("/metadata/error_message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                ),
                code: "suno_failed".to_owned(),
            }),
            _ => Ok(AdapterPollOutcome::Pending {
                progress_percent: Some(30),
                stage_message: format!("Suno composing ({st})"),
                next_poll: None,
            }),
        }
    }
}

// ── 8. OpenRouter Adapter (Lyria SSE chunk-by-chunk + OpenAI compat) ────────

struct OpenRouterAdapter;

pub fn parse_openrouter_lyria_sse(
    sse_text: &str,
) -> Result<(Vec<u8>, Option<f64>, Option<String>), String> {
    let mut audio_bytes = Vec::new();
    let mut cost_usd: Option<f64> = None;
    let mut request_id: Option<String> = None;

    for raw_line in sse_text.lines() {
        let line = raw_line.trim();
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        if request_id.is_none() {
            request_id = v.get("id").and_then(Value::as_str).map(str::to_owned);
        }
        if let Some(cost) = v.pointer("/usage/cost").and_then(Value::as_f64) {
            cost_usd = Some(cost);
        }
        if let Some(choices) = v.get("choices").and_then(Value::as_array) {
            for ch in choices {
                let chunk_b64 = ch
                    .pointer("/delta/audio/data")
                    .or_else(|| ch.pointer("/message/audio/data"))
                    .and_then(Value::as_str);
                if let Some(b64) = chunk_b64.filter(|s| !s.is_empty()) {
                    audio_bytes.extend_from_slice(&decode_base64_flex(b64)?);
                }
            }
        }
    }
    if audio_bytes.is_empty() {
        return Err("OpenRouter Lyria stream returned zero audio bytes".to_owned());
    }
    Ok((audio_bytes, cost_usd, request_id))
}

impl MediaGenerationAdapter for OpenRouterAdapter {
    fn adapter_id(&self) -> MediaProviderAdapter {
        MediaProviderAdapter::Openrouter
    }

    fn supports_modality(&self, _modality: MediaModality) -> bool {
        true
    }

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String> {
        if req.modality == MediaModality::Music {
            let base = base_trimmed(ctx);
            let endpoint = if base.ends_with("/chat/completions") {
                base.to_owned()
            } else {
                format!("{base}/chat/completions")
            };
            let format = param_str(&req.params, "audio_format").unwrap_or("wav");
            let mut body = json!({
                "model": ctx.wire_model_id,
                "modalities": ["audio", "text"],
                "audio": {"format": format},
                "messages": [{"role": "user", "content": req.prompt}],
                "stream": true,
            });
            if let Some(seed) = param_i64(&req.params, "seed") {
                body["seed"] = json!(seed);
            }
            return Ok(PreparedHttpRequest {
                method: "POST",
                url: endpoint,
                headers: bearer_json_headers(ctx),
                body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
            });
        }
        OpenAiAdapter {
            kind: MediaProviderAdapter::Openrouter,
        }
        .prepare_submit(ctx, req)
    }

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String> {
        if req.modality == MediaModality::Music {
            check_http_ok(status, body, "OpenRouter audio provider")?;
            let sse_text = String::from_utf8(body.to_vec())
                .map_err(|e| format!("OpenRouter SSE was not UTF-8: {e}"))?;
            let (bytes, cost_usd, req_id) = parse_openrouter_lyria_sse(&sse_text)?;
            return Ok(AdapterSubmitOutcome::ImmediateAssets {
                assets: vec![RawGeneratedAsset {
                    bytes,
                    mime_hint: Some("audio/wav".into()),
                    duration_s: None,
                    revised_prompt: None,
                    response_text: None,
                }],
                provider_task_id: req_id,
                cost_usd,
            });
        }
        OpenAiAdapter {
            kind: MediaProviderAdapter::Openrouter,
        }
        .parse_submit(ctx, req, status, body)
    }

    fn prepare_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        if modality == MediaModality::Music {
            return None;
        }
        OpenAiAdapter {
            kind: MediaProviderAdapter::Openrouter,
        }
        .prepare_poll(ctx, modality, provider_task_id)
    }

    fn parse_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        OpenAiAdapter {
            kind: MediaProviderAdapter::Openrouter,
        }
        .parse_poll(ctx, modality, provider_task_id, status, body)
    }
}

// ── 9–11. Runway, PixVerse, xAI Video Adapters ──────────────────────────────

struct RunwayAdapter;

fn runway_headers(ctx: &AdapterContext) -> Vec<(String, String)> {
    let mut headers = bearer_json_headers(ctx);
    headers.push(("X-Runway-Version".into(), "2024-11-06".into()));
    headers
}

impl MediaGenerationAdapter for RunwayAdapter {
    fn adapter_id(&self) -> MediaProviderAdapter {
        MediaProviderAdapter::Runway
    }

    fn supports_modality(&self, modality: MediaModality) -> bool {
        modality == MediaModality::Video
    }

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String> {
        let base = base_trimmed(ctx);
        let headers = runway_headers(ctx);
        let ratio = match param_str(&req.params, "aspect_ratio").unwrap_or("16:9") {
            "9:16" => "720:1280",
            "1:1" => "960:960",
            "4:3" => "1104:832",
            "3:4" => "832:1104",
            "21:9" => "1584:672",
            _ => "1280:720",
        };
        let dur = param_i64(&req.params, "duration_s")
            .unwrap_or(5)
            .clamp(2, 10);
        let (url, body) = if let Some(ff) = &req.inputs.first_frame_uri {
            (
                format!("{base}/image_to_video"),
                json!({
                    "model": ctx.wire_model_id,
                    "promptImage": ff,
                    "promptText": req.prompt,
                    "ratio": ratio,
                    "duration": dur,
                }),
            )
        } else {
            (
                format!("{base}/text_to_video"),
                json!({
                    "model": ctx.wire_model_id,
                    "promptText": req.prompt,
                    "ratio": ratio,
                    "duration": dur,
                }),
            )
        };
        Ok(PreparedHttpRequest {
            method: "POST",
            url,
            headers,
            body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
        })
    }

    fn prepare_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let tid = provider_task_id.trim();
        if modality != MediaModality::Video || tid.is_empty() {
            return None;
        }
        Some(PreparedHttpRequest {
            method: "GET",
            url: format!(
                "{}/tasks/{}",
                base_trimmed(ctx),
                encode_url_path_segment(tid)
            ),
            headers: runway_headers(ctx),
            body: None,
        })
    }

    fn prepare_cancel(
        &self,
        ctx: &AdapterContext,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let mut req = self.prepare_poll(ctx, MediaModality::Video, provider_task_id)?;
        req.method = "DELETE";
        Some(req)
    }

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String> {
        check_http_ok(status, body, "Runway provider")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        let tid = data["id"]
            .as_str()
            .ok_or_else(|| "Runway submit returned no id".to_owned())?
            .to_owned();
        let poll_request = self
            .prepare_poll(ctx, req.modality, &tid)
            .ok_or_else(|| "Runway submit returned empty or non-pollable id".to_owned())?;
        Ok(AdapterSubmitOutcome::AsyncJob {
            provider_task_id: tid,
            poll_request,
            stage_message: "Runway task queued".to_owned(),
        })
    }

    fn parse_poll(
        &self,
        _ctx: &AdapterContext,
        _modality: MediaModality,
        _provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        check_http_ok(status, body, "Runway poll")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        let st = data["status"].as_str().unwrap_or("").to_ascii_uppercase();
        match st.as_str() {
            "SUCCEEDED" => {
                let url = data["output"][0]
                    .as_str()
                    .ok_or_else(|| "Runway task succeeded without output[0]".to_owned())?;
                Ok(AdapterPollOutcome::ReadyUrls {
                    urls: vec![RemoteAssetRef {
                        url: url.to_owned(),
                        headers: Vec::new(),
                        mime_hint: Some("video/mp4".into()),
                        duration_s: None,
                        revised_prompt: None,
                    }],
                    cost_usd: None,
                })
            }
            "FAILED" | "CANCELLED" => Ok(AdapterPollOutcome::Failed {
                message: format!(
                    "Runway task {st}: {}",
                    data.get("failure").and_then(Value::as_str).unwrap_or("")
                ),
                code: st.to_ascii_lowercase(),
            }),
            _ => Ok(AdapterPollOutcome::Pending {
                progress_percent: data
                    .get("progress")
                    .and_then(Value::as_f64)
                    .map(|p| (p * 100.0).round().clamp(0.0, 99.0) as u8),
                stage_message: format!("Runway status: {st}"),
                next_poll: None,
            }),
        }
    }
}

struct XaiAdapter;

impl MediaGenerationAdapter for XaiAdapter {
    fn adapter_id(&self) -> MediaProviderAdapter {
        MediaProviderAdapter::Xai
    }

    fn supports_modality(&self, modality: MediaModality) -> bool {
        matches!(modality, MediaModality::Image | MediaModality::Video)
    }

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String> {
        if req.modality == MediaModality::Image {
            return OpenAiAdapter {
                kind: MediaProviderAdapter::Xai,
            }
            .prepare_submit(ctx, req);
        }
        let base = base_trimmed(ctx);
        let mut body = json!({
            "model": ctx.wire_model_id,
            "prompt": req.prompt,
            "duration": param_i64(&req.params, "duration_s").unwrap_or(5).clamp(1, 15),
            "generate_audio": param_bool(&req.params, "generate_audio").unwrap_or(true),
        });
        if let Some(res) = param_str(&req.params, "resolution") {
            body["resolution"] = json!(res.to_ascii_lowercase());
        }
        if let Some(ar) = param_str(&req.params, "aspect_ratio") {
            body["aspect_ratio"] = json!(ar);
        }
        if let Some(ff) = &req.inputs.first_frame_uri {
            body["image"] = json!({"url": ff});
        }
        Ok(PreparedHttpRequest {
            method: "POST",
            url: format!("{base}/videos/generations"),
            headers: bearer_json_headers(ctx),
            body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
        })
    }

    fn prepare_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let tid = provider_task_id.trim();
        if modality != MediaModality::Video || tid.is_empty() {
            return None;
        }
        Some(PreparedHttpRequest {
            method: "GET",
            url: format!(
                "{}/videos/{}",
                base_trimmed(ctx),
                encode_url_path_segment(tid)
            ),
            headers: bearer_json_headers(ctx),
            body: None,
        })
    }

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String> {
        if req.modality == MediaModality::Image {
            return OpenAiAdapter {
                kind: MediaProviderAdapter::Xai,
            }
            .parse_submit(ctx, req, status, body);
        }
        check_http_ok(status, body, "xAI video provider")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        let tid = data["request_id"]
            .as_str()
            .ok_or_else(|| "xAI video submit returned no request_id".to_owned())?
            .to_owned();
        let poll_request = self.prepare_poll(ctx, req.modality, &tid).ok_or_else(|| {
            "xAI video submit returned empty or non-pollable request_id".to_owned()
        })?;
        Ok(AdapterSubmitOutcome::AsyncJob {
            provider_task_id: tid,
            poll_request,
            stage_message: "xAI Grok Imagine rendering".to_owned(),
        })
    }

    fn parse_poll(
        &self,
        _ctx: &AdapterContext,
        _modality: MediaModality,
        _provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        check_http_ok(status, body, "xAI poll")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        let st = data["status"].as_str().unwrap_or("").to_ascii_lowercase();
        match st.as_str() {
            "done" => {
                let url = data["video"]["url"]
                    .as_str()
                    .ok_or_else(|| "xAI task done without video.url".to_owned())?;
                Ok(AdapterPollOutcome::ReadyUrls {
                    urls: vec![RemoteAssetRef {
                        url: url.to_owned(),
                        headers: Vec::new(),
                        mime_hint: Some("video/mp4".into()),
                        duration_s: None,
                        revised_prompt: None,
                    }],
                    cost_usd: None,
                })
            }
            "failed" | "expired" => Ok(AdapterPollOutcome::Failed {
                message: format!("xAI video task {st}: {}", data["error"]),
                code: st,
            }),
            _ => Ok(AdapterPollOutcome::Pending {
                progress_percent: None,
                stage_message: format!("xAI status: {st}"),
                next_poll: None,
            }),
        }
    }
}

struct PixVerseAdapter;

fn pixverse_headers(ctx: &AdapterContext) -> Vec<(String, String)> {
    vec![
        ("Content-Type".into(), "application/json".into()),
        ("API-KEY".into(), ctx.api_key.clone()),
    ]
}

impl MediaGenerationAdapter for PixVerseAdapter {
    fn adapter_id(&self) -> MediaProviderAdapter {
        MediaProviderAdapter::Pixverse
    }

    fn supports_modality(&self, modality: MediaModality) -> bool {
        modality == MediaModality::Video
    }

    fn prepare_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
    ) -> Result<PreparedHttpRequest, String> {
        let base = base_trimmed(ctx);
        let headers = pixverse_headers(ctx);
        let mut body = json!({
            "model": ctx.wire_model_id,
            "prompt": req.prompt,
            "duration": param_i64(&req.params, "duration_s").unwrap_or(5).clamp(1, 15),
            "quality": param_str(&req.params, "resolution").unwrap_or("720p").to_ascii_lowercase(),
            "generate_audio_switch": param_bool(&req.params, "generate_audio").unwrap_or(true),
        });
        if let Some(ar) = param_str(&req.params, "aspect_ratio") {
            body["aspect_ratio"] = json!(ar);
        }
        Ok(PreparedHttpRequest {
            method: "POST",
            url: format!("{base}/openapi/v2/video/text/generate"),
            headers,
            body: Some(serde_json::to_vec(&body).map_err(|e| e.to_string())?),
        })
    }

    fn prepare_poll(
        &self,
        ctx: &AdapterContext,
        modality: MediaModality,
        provider_task_id: &str,
    ) -> Option<PreparedHttpRequest> {
        let tid = provider_task_id.trim();
        if modality != MediaModality::Video || tid.is_empty() {
            return None;
        }
        Some(PreparedHttpRequest {
            method: "GET",
            url: format!(
                "{}/openapi/v2/video/result/{}",
                base_trimmed(ctx),
                encode_url_path_segment(tid)
            ),
            headers: pixverse_headers(ctx),
            body: None,
        })
    }

    fn parse_submit(
        &self,
        ctx: &AdapterContext,
        req: &GenerationSubmitInput,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterSubmitOutcome, String> {
        check_http_ok(status, body, "PixVerse provider")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if data.get("ErrCode").and_then(Value::as_i64).unwrap_or(0) != 0 {
            return Err(format!(
                "PixVerse error {}: {}",
                data["ErrCode"],
                data.get("ErrMsg").and_then(Value::as_str).unwrap_or("")
            ));
        }
        let tid = match &data["Resp"]["video_id"] {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            _ => return Err("PixVerse submit returned no Resp.video_id".to_owned()),
        };
        let poll_request = self
            .prepare_poll(ctx, req.modality, &tid)
            .ok_or_else(|| "PixVerse submit returned empty or non-pollable video_id".to_owned())?;
        Ok(AdapterSubmitOutcome::AsyncJob {
            provider_task_id: tid,
            poll_request,
            stage_message: "PixVerse rendering video".to_owned(),
        })
    }

    fn parse_poll(
        &self,
        _ctx: &AdapterContext,
        _modality: MediaModality,
        _provider_task_id: &str,
        status: u16,
        body: &[u8],
    ) -> Result<AdapterPollOutcome, String> {
        check_http_ok(status, body, "PixVerse poll")?;
        let data: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if let Some(code) = data.get("ErrCode").and_then(Value::as_i64) {
            if code != 0 {
                let msg = data
                    .get("ErrMsg")
                    .and_then(Value::as_str)
                    .unwrap_or("PixVerse API error");
                return Ok(AdapterPollOutcome::Failed {
                    message: format!("PixVerse error {code}: {msg}"),
                    code: format!("pixverse_{code}"),
                });
            }
        }
        let st = data
            .pointer("/Resp/status")
            .and_then(Value::as_i64)
            .unwrap_or(5);
        match st {
            1 => {
                let url = data["Resp"]["url"]
                    .as_str()
                    .ok_or_else(|| "PixVerse done without Resp.url".to_owned())?;
                Ok(AdapterPollOutcome::ReadyUrls {
                    urls: vec![RemoteAssetRef {
                        url: url.to_owned(),
                        headers: Vec::new(),
                        mime_hint: Some("video/mp4".into()),
                        duration_s: None,
                        revised_prompt: None,
                    }],
                    cost_usd: None,
                })
            }
            7 | 8 => Ok(AdapterPollOutcome::Failed {
                message: format!("PixVerse task failed (status {st})"),
                code: format!("pixverse_{st}"),
            }),
            _ => Ok(AdapterPollOutcome::Pending {
                progress_percent: None,
                stage_message: "PixVerse rendering".to_owned(),
                next_poll: None,
            }),
        }
    }
}

#[cfg(test)]
#[path = "adapters_tests.rs"]
mod tests;
