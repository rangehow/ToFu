//! Resident-engine owner-scoped paid media generation adapter
//! (`generate_image`, `generate_video`, `generate_audio_stem`, `generate_speech`).
//!
//! Resolves the authenticated owner's configured media provider & Fernet-sealed
//! credentials directly via `StorageProviderResolver` and executes outbound
//! HTTP/HTTPS requests over `web::http_fetch` (shared `rustls` + proxy +
//! fail-closed SSRF boundary), so `tofu-engine serve` can execute paid cinema
//! generation with zero loopback coupling to `tofu-server`.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::generated_media_generation::MediaModality;
use tofu_media_studio::generation::adapters::{
    adapter_for, AdapterContext, AdapterPollOutcome, AdapterSubmitOutcome, GenerationSubmitInput,
    PreparedHttpRequest, ResolvedMediaInputs,
};
use tofu_media_studio::generation::state_machine::sniff_media_mime_ext;
use tofu_media_studio::motion::cinema::{
    resolve_binary,
    score::{stitch_narration_segments, NarrationSegmentInput},
};
use tofu_model_routing::media_capabilities::detect_provider_adapter;
use tofu_storage_client::StorageV2Client;

use crate::engine::cancel::CancelToken;
use crate::engine::oauth::OAuthTokenManager;
use crate::engine::provider_routing::{ResolvedProviderRoute, StorageProviderResolver};

use super::web::{http_fetch, WebToolConfig};
use super::MediaGenTool;

const TASK_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const IMAGE_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const VIDEO_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const AUDIO_RESPONSE_BYTES: usize = 48 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaProviderFlavor {
    VolcengineArk,
    GoogleGemini,
    OpenRouter,
    OpenAiCompat,
}

pub fn detect_provider_flavor(
    base_url: &str,
    wire_model: &str,
    provider_id: &str,
) -> MediaProviderFlavor {
    let b = base_url.to_ascii_lowercase();
    let m = wire_model.to_ascii_lowercase();
    let p = provider_id.to_ascii_lowercase();
    if b.contains("volces.com")
        || p.contains("volcengine")
        || p.contains("ark")
        || m.contains("doubao-seed")
        || m.contains("seedream")
        || m.contains("seedance")
    {
        MediaProviderFlavor::VolcengineArk
    } else if b.contains("openrouter.ai") || p.contains("openrouter") {
        MediaProviderFlavor::OpenRouter
    } else if b.contains("googleapis.com")
        || p.contains("google")
        || p.contains("gemini")
        || m.starts_with("veo-")
        || m.starts_with("lyria-")
        || m.starts_with("gemini-")
    {
        MediaProviderFlavor::GoogleGemini
    } else {
        MediaProviderFlavor::OpenAiCompat
    }
}

fn decode_base64_flex(raw: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    STANDARD
        .decode(&cleaned)
        .or_else(|_| STANDARD_NO_PAD.decode(cleaned.trim_end_matches('=')))
        .map_err(|e| format!("base64 decode failed: {e}"))
}

fn file_to_data_uri(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("failed to read media input '{}': {e}", path.display()))?;
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        "image/png"
    };
    Ok(format!("data:{mime};base64,{}", STANDARD.encode(&bytes)))
}

fn sniff_image_mime_suffix(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("image/png", ".png"))
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(("image/jpeg", ".jpg"))
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some(("image/webp", ".webp"))
    } else {
        None
    }
}

pub fn build_ark_seedream_body(
    wire_model: &str,
    prompt: &str,
    size: &str,
    reference_data_uris: &[String],
) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(wire_model));
    body.insert("prompt".into(), json!(prompt));
    body.insert(
        "size".into(),
        json!(if size.is_empty() { "2K" } else { size }),
    );
    body.insert("output_format".into(), json!("png"));
    body.insert("response_format".into(), json!("b64_json"));
    body.insert("watermark".into(), json!(false));
    if reference_data_uris.len() == 1 {
        body.insert("image".into(), json!(reference_data_uris[0]));
    } else if reference_data_uris.len() > 1 {
        body.insert("image".into(), json!(reference_data_uris));
    }
    Value::Object(body)
}

pub fn build_ark_seedance_body(
    wire_model: &str,
    prompt: &str,
    first_frame_uri: Option<&str>,
    last_frame_uri: Option<&str>,
    resolution: &str,
    ratio: &str,
    duration_s: i64,
    generate_audio: bool,
) -> Value {
    let mut content = vec![json!({"type": "text", "text": prompt})];
    if let Some(ff) = first_frame_uri {
        content.push(json!({
            "type": "image_url",
            "image_url": {"url": ff},
            "role": "first_frame",
        }));
    }
    if let Some(lf) = last_frame_uri {
        content.push(json!({
            "type": "image_url",
            "image_url": {"url": lf},
            "role": "last_frame",
        }));
    }
    json!({
        "model": wire_model,
        "content": content,
        "resolution": if resolution.is_empty() { "720p" } else { resolution },
        "ratio": if ratio.is_empty() { "adaptive" } else { ratio },
        "duration": duration_s.clamp(2, 12),
        "generate_audio": generate_audio,
        "watermark": false,
    })
}

pub type LyriaSseResult = Result<(Vec<u8>, Option<f64>, Option<String>), String>;

/// Decode OpenRouter Lyria SSE stream chunks into raw audio bytes + reported `usage.cost`.
/// Decodes each `delta.audio.data` chunk INDIVIDUALLY so mid-stream base64 `=` padding
/// between SSE frames never truncates or corrupts the audio payload.
pub fn parse_openrouter_lyria_sse(sse_text: &str) -> LyriaSseResult {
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
        if let Some(cost) = v
            .get("usage")
            .and_then(|u| u.get("cost"))
            .and_then(Value::as_f64)
        {
            cost_usd = Some(cost);
        }
        if let Some(choices) = v.get("choices").and_then(Value::as_array) {
            for ch in choices {
                let chunk_b64 = ch
                    .get("delta")
                    .and_then(|d| d.get("audio"))
                    .and_then(|a| a.get("data"))
                    .and_then(Value::as_str)
                    .or_else(|| {
                        ch.get("message")
                            .and_then(|m| m.get("audio"))
                            .and_then(|a| a.get("data"))
                            .and_then(Value::as_str)
                    });
                if let Some(b64) = chunk_b64.filter(|s| !s.is_empty()) {
                    let decoded = decode_base64_flex(b64).map_err(|e| {
                        format!("failed to decode OpenRouter Lyria base64 chunk: {e}")
                    })?;
                    audio_bytes.extend_from_slice(&decoded);
                }
            }
        }
    }

    if audio_bytes.is_empty() {
        return Err("OpenRouter Lyria stream returned zero audio bytes".to_string());
    }
    Ok((audio_bytes, cost_usd, request_id))
}

fn bearer_headers(route: &ResolvedProviderRoute) -> Vec<(String, String)> {
    let mut headers = vec![("Content-Type".into(), "application/json".into())];
    if !route.api_key.is_empty() {
        headers.push(("Authorization".into(), format!("Bearer {}", route.api_key)));
    }
    headers.extend(route.extra_headers.clone());
    headers
}

fn cfg_for_media(base: &WebToolConfig, timeout_s: u64, max_bytes: usize) -> WebToolConfig {
    let mut cfg = base.clone();
    cfg.timeout = Duration::from_secs(timeout_s);
    cfg.max_body_bytes = max_bytes;
    cfg
}

fn post_json_sync(
    base_cfg: &WebToolConfig,
    url: &str,
    headers: &[(String, String)],
    body: &Value,
    timeout_s: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(body).map_err(|e| e.to_string())?;
    let cfg = cfg_for_media(base_cfg, timeout_s, max_bytes);
    let cancel = CancelToken::new();
    let resp = http_fetch(&cfg, "POST", url, headers, Some(&bytes), false, &cancel)
        .map_err(|e| format!("media provider POST failed: {e:?}"))?;
    if resp.status / 100 != 2 {
        let preview = String::from_utf8_lossy(&resp.body);
        let snippet: String = preview.chars().take(400).collect();
        return Err(format!(
            "media provider returned HTTP {}: {}",
            resp.status, snippet
        ));
    }
    Ok(resp.body)
}

fn get_bytes_sync(
    base_cfg: &WebToolConfig,
    url: &str,
    headers: &[(String, String)],
    timeout_s: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let cfg = cfg_for_media(base_cfg, timeout_s, max_bytes);
    let cancel = CancelToken::new();
    let resp = http_fetch(&cfg, "GET", url, headers, None, false, &cancel)
        .map_err(|e| format!("media provider GET failed: {e:?}"))?;
    if resp.status / 100 != 2 {
        let preview = String::from_utf8_lossy(&resp.body);
        let snippet: String = preview.chars().take(400).collect();
        return Err(format!(
            "media GET returned HTTP {}: {}",
            resp.status, snippet
        ));
    }
    Ok(resp.body)
}

fn extract_openai_image_bytes(
    base_cfg: &WebToolConfig,
    raw: &[u8],
) -> Result<(Vec<u8>, Option<String>), String> {
    let data: Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    let first = data["data"]
        .as_array()
        .and_then(|arr| arr.first())
        .ok_or_else(|| "image response missing data[0]".to_string())?;
    let bytes = if let Some(b64) = first["b64_json"].as_str() {
        decode_base64_flex(b64)?
    } else if let Some(url) = first["url"].as_str() {
        get_bytes_sync(base_cfg, url, &[], 60, IMAGE_RESPONSE_BYTES)?
    } else {
        return Err("image response contained neither b64_json nor url".to_string());
    };
    let req_id = data.get("id").and_then(Value::as_str).map(str::to_owned);
    Ok((bytes, req_id))
}

fn generate_image_sync(
    resolver: &StorageProviderResolver,
    web_cfg: &WebToolConfig,
    owner_user_id: u64,
    tenant_id: &str,
    args: &Value,
) -> Result<Value, String> {
    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "generate_image requires a non-empty 'prompt'".to_string())?;
    let requested_model = args.get("model_id").and_then(Value::as_str);
    let preferred_provider = args.get("creator_id").and_then(Value::as_str);

    let route = resolver
        .resolve_media_capability(
            owner_user_id,
            tenant_id,
            "image_gen",
            requested_model,
            preferred_provider,
        )
        .or_else(|_| {
            resolver.resolve_media_capability(
                owner_user_id,
                tenant_id,
                "image",
                requested_model,
                preferred_provider,
            )
        })
        .map_err(|e| format!("no image_gen provider configured for owner: {e}"))?;

    let size = args.get("size").and_then(Value::as_str).unwrap_or("");
    let mut ref_uris = Vec::new();
    if let Some(refs) = args.get("reference_images").and_then(Value::as_array) {
        for r in refs {
            if let Some(path_str) = r.as_str() {
                if path_str.starts_with("data:") || path_str.starts_with("http") {
                    ref_uris.push(path_str.to_string());
                } else {
                    ref_uris.push(file_to_data_uri(Path::new(path_str))?);
                }
            }
        }
    }

    let flavor = detect_provider_flavor(&route.base_url, &route.wire_model_id, &route.provider_id);
    let base = route.base_url.trim_end_matches('/');

    let (bytes, request_id) = match flavor {
        MediaProviderFlavor::GoogleGemini => {
            let endpoint = format!(
                "{base}/models/{}:generateContent?key={}",
                route.wire_model_id, route.api_key
            );
            let mut parts = vec![json!({"text": prompt})];
            for uri in &ref_uris {
                if let Some((meta, b64)) = uri.split_once(";base64,") {
                    let mime = meta.strip_prefix("data:").unwrap_or("image/png");
                    parts.push(json!({"inlineData": {"mimeType": mime, "data": b64}}));
                }
            }
            let body = json!({
                "contents": [{"role": "user", "parts": parts}],
                "generationConfig": {"responseModalities": ["IMAGE"]},
            });
            let headers = vec![("Content-Type".into(), "application/json".into())];
            let raw = post_json_sync(
                web_cfg,
                &endpoint,
                &headers,
                &body,
                180,
                IMAGE_RESPONSE_BYTES,
            )?;
            let data: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            let b64 = data["candidates"]
                .as_array()
                .and_then(|c| c.first())
                .and_then(|c| c["content"]["parts"].as_array())
                .and_then(|parts| {
                    parts.iter().find_map(|p| {
                        p.get("inlineData")
                            .or_else(|| p.get("inline_data"))
                            .and_then(|d| d.get("data"))
                            .and_then(Value::as_str)
                    })
                })
                .ok_or_else(|| "Gemini image response contained no inlineData image".to_string())?;
            let decoded = decode_base64_flex(b64)?;
            (
                decoded,
                data.get("responseId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            )
        }
        MediaProviderFlavor::VolcengineArk => {
            let endpoint = if base.ends_with("/images/generations") {
                base.to_owned()
            } else {
                format!("{base}/images/generations")
            };
            let body = build_ark_seedream_body(&route.wire_model_id, prompt, size, &ref_uris);
            let headers = bearer_headers(&route);
            let raw = post_json_sync(
                web_cfg,
                &endpoint,
                &headers,
                &body,
                180,
                IMAGE_RESPONSE_BYTES,
            )?;
            extract_openai_image_bytes(web_cfg, &raw)?
        }
        MediaProviderFlavor::OpenAiCompat | MediaProviderFlavor::OpenRouter => {
            let endpoint = if base.ends_with("/images/generations") {
                base.to_owned()
            } else {
                format!("{base}/images/generations")
            };
            let mut body = json!({
                "model": route.wire_model_id,
                "prompt": prompt,
                "n": 1,
                "response_format": "b64_json",
            });
            if !size.is_empty() {
                body["size"] = json!(size);
            }
            let headers = bearer_headers(&route);
            let raw = post_json_sync(
                web_cfg,
                &endpoint,
                &headers,
                &body,
                180,
                IMAGE_RESPONSE_BYTES,
            )?;
            extract_openai_image_bytes(web_cfg, &raw)?
        }
    };

    let (mime, suffix) = sniff_image_mime_suffix(&bytes)
        .ok_or_else(|| "generated image payload failed magic-byte validation".to_string())?;

    let mut output_path_str = String::new();
    if let Some(out) = args
        .get("output_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let p = Path::new(out);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(p, &bytes).map_err(|e| e.to_string())?;
        output_path_str = out.to_string();
    }

    Ok(json!({
        "ok": true,
        "provider": route.provider_id,
        "model": route.wire_model_id,
        "output_path": output_path_str,
        "bytes": bytes.len(),
        "mime": mime,
        "suffix": suffix,
        "request_id": request_id,
    }))
}

fn poll_ark_video_task_sync(
    web_cfg: &WebToolConfig,
    poll_url: &str,
    headers: &[(String, String)],
    timeout_s: u64,
) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_secs(4));
        let raw = get_bytes_sync(web_cfg, poll_url, headers, 30, TASK_RESPONSE_BYTES)?;
        let data: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let status = data["status"].as_str().unwrap_or("").to_ascii_lowercase();
        if status == "succeeded" {
            let url = data["content"]["video_url"]
                .as_str()
                .or_else(|| data["video_url"].as_str())
                .ok_or_else(|| "Ark Seedance succeeded without content.video_url".to_string())?;
            return Ok(url.to_string());
        }
        if matches!(status.as_str(), "failed" | "cancelled" | "expired") {
            return Err(format!("Ark Seedance task {status}: {}", data["error"]));
        }
    }
    Err(format!("Ark Seedance task timed out after {timeout_s}s"))
}

fn poll_google_video_op_sync(
    web_cfg: &WebToolConfig,
    poll_url: &str,
    timeout_s: u64,
) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_secs(5));
        let raw = get_bytes_sync(web_cfg, poll_url, &[], 30, TASK_RESPONSE_BYTES)?;
        let data: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        if data["done"] == true {
            if let Some(err) = data.get("error") {
                return Err(format!("Google Veo failed: {err}"));
            }
            let url = data["response"]["generateVideoResponse"]["generatedSamples"][0]["video"]
                ["uri"]
                .as_str()
                .or_else(|| data["response"]["videos"][0]["uri"].as_str())
                .ok_or_else(|| "Google Veo completed without video uri".to_string())?;
            return Ok(url.to_string());
        }
    }
    Err(format!("Google Veo operation timed out after {timeout_s}s"))
}

fn poll_generic_video_task_sync(
    web_cfg: &WebToolConfig,
    poll_url: &str,
    headers: &[(String, String)],
    timeout_s: u64,
) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_secs(3));
        let raw = get_bytes_sync(web_cfg, poll_url, headers, 30, TASK_RESPONSE_BYTES)?;
        let data: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let status = data
            .get("status")
            .or_else(|| data.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(
            status.as_str(),
            "succeeded" | "completed" | "done" | "success"
        ) {
            let url = data
                .get("video_url")
                .or_else(|| data.get("url"))
                .and_then(Value::as_str)
                .ok_or_else(|| "video task succeeded without video_url".to_string())?;
            return Ok(url.to_string());
        }
        if matches!(status.as_str(), "failed" | "error" | "cancelled") {
            return Err(format!("video task {status}: {}", data["error"]));
        }
    }
    Err(format!("video task timed out after {timeout_s}s"))
}

fn generate_video_sync(
    resolver: &StorageProviderResolver,
    web_cfg: &WebToolConfig,
    owner_user_id: u64,
    tenant_id: &str,
    args: &Value,
) -> Result<Value, String> {
    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "generate_video requires a non-empty 'prompt'".to_string())?;
    let requested_model = args.get("model_id").and_then(Value::as_str);
    let preferred_provider = args.get("creator_id").and_then(Value::as_str);

    let route = resolver
        .resolve_media_capability(
            owner_user_id,
            tenant_id,
            "video_gen",
            requested_model,
            preferred_provider,
        )
        .map_err(|e| format!("no video_gen provider configured for owner: {e}"))?;

    let first_frame_uri = match args
        .get("first_frame_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        Some(p) => Some(file_to_data_uri(Path::new(p))?),
        None => None,
    };
    let last_frame_uri = match args
        .get("last_frame_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        Some(p) => Some(file_to_data_uri(Path::new(p))?),
        None => None,
    };

    let duration_s = args.get("duration_s").and_then(Value::as_i64).unwrap_or(5);
    let resolution = args
        .get("resolution")
        .and_then(Value::as_str)
        .unwrap_or("720p");
    let ratio = args
        .get("ratio")
        .and_then(Value::as_str)
        .unwrap_or("adaptive");
    let generate_audio = args
        .get("generate_audio")
        .or_else(|| args.get("with_audio"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let timeout_s = args.get("timeout_s").and_then(Value::as_u64).unwrap_or(420);

    let flavor = detect_provider_flavor(&route.base_url, &route.wire_model_id, &route.provider_id);
    let base = route.base_url.trim_end_matches('/');
    let headers = bearer_headers(&route);

    let (video_url, task_id) = match flavor {
        MediaProviderFlavor::VolcengineArk => {
            let submit_url = format!("{base}/contents/generations/tasks");
            let body = build_ark_seedance_body(
                &route.wire_model_id,
                prompt,
                first_frame_uri.as_deref(),
                last_frame_uri.as_deref(),
                resolution,
                ratio,
                duration_s,
                generate_audio,
            );
            let raw = post_json_sync(
                web_cfg,
                &submit_url,
                &headers,
                &body,
                60,
                TASK_RESPONSE_BYTES,
            )?;
            let sub: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            let tid = sub["id"]
                .as_str()
                .ok_or_else(|| "Ark Seedance submit returned no task id".to_string())?
                .to_string();
            let poll_url = format!("{base}/contents/generations/tasks/{tid}");
            let vurl = poll_ark_video_task_sync(web_cfg, &poll_url, &headers, timeout_s)?;
            (vurl, tid)
        }
        MediaProviderFlavor::GoogleGemini => {
            let submit_url = format!(
                "{base}/models/{}:predictLongRunning?key={}",
                route.wire_model_id, route.api_key
            );
            let mut instance = json!({"prompt": prompt});
            if let Some(uri) = &first_frame_uri {
                if let Some((meta, b64)) = uri.split_once(";base64,") {
                    let mime = meta.strip_prefix("data:").unwrap_or("image/png");
                    instance["image"] = json!({"bytesBase64Encoded": b64, "mimeType": mime});
                }
            }
            let mut params = json!({"durationSeconds": duration_s.clamp(3, 15)});
            if generate_audio {
                params["generateAudio"] = json!(true);
            }
            let body = json!({
                "instances": [instance],
                "parameters": params,
            });
            let g_headers = vec![("Content-Type".into(), "application/json".into())];
            let raw = post_json_sync(
                web_cfg,
                &submit_url,
                &g_headers,
                &body,
                60,
                TASK_RESPONSE_BYTES,
            )?;
            let op: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            let op_name = op["name"]
                .as_str()
                .ok_or_else(|| "Google Veo submit returned no operation name".to_string())?
                .to_string();
            let poll_url = format!("{base}/{op_name}?key={}", route.api_key);
            let vurl = poll_google_video_op_sync(web_cfg, &poll_url, timeout_s)?;
            (vurl, op_name)
        }
        MediaProviderFlavor::OpenAiCompat | MediaProviderFlavor::OpenRouter => {
            let submit_url = format!("{base}/videos/generations");
            let mut body = json!({
                "model": route.wire_model_id,
                "prompt": prompt,
                "duration": duration_s.clamp(2, 12),
            });
            if generate_audio {
                body["generate_audio"] = json!(true);
            }
            if let Some(ff) = &first_frame_uri {
                body["image_url"] = json!(ff);
            }
            let raw = post_json_sync(
                web_cfg,
                &submit_url,
                &headers,
                &body,
                60,
                TASK_RESPONSE_BYTES,
            )?;
            let sub: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            let tid = sub
                .get("id")
                .or_else(|| sub.get("task_id"))
                .and_then(Value::as_str)
                .ok_or_else(|| "video submit returned no task id".to_string())?
                .to_string();
            let poll_url = format!("{base}/videos/generations/{tid}");
            let vurl = poll_generic_video_task_sync(web_cfg, &poll_url, &headers, timeout_s)?;
            (vurl, tid)
        }
    };

    let bytes = get_bytes_sync(web_cfg, &video_url, &[], 180, VIDEO_RESPONSE_BYTES)?;
    if bytes.is_empty() {
        return Err("downloaded generated video was empty".to_string());
    }

    let mut output_path_str = String::new();
    if let Some(out) = args
        .get("output_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let p = Path::new(out);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(p, &bytes).map_err(|e| e.to_string())?;
        output_path_str = out.to_string();
    }

    Ok(json!({
        "ok": true,
        "provider": route.provider_id,
        "model": route.wire_model_id,
        "mode": if first_frame_uri.is_some() { "i2v" } else { "t2v" },
        "generate_audio": generate_audio,
        "output_path": output_path_str,
        "bytes": bytes.len(),
        "request_id": task_id,
    }))
}

fn generate_audio_stem_sync(
    resolver: &StorageProviderResolver,
    web_cfg: &WebToolConfig,
    owner_user_id: u64,
    tenant_id: &str,
    args: &Value,
) -> Result<Value, String> {
    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "generate_audio_stem requires a non-empty 'prompt'".to_string())?;
    let requested_model = args.get("model_id").and_then(Value::as_str);
    let preferred_provider = args.get("creator_id").and_then(Value::as_str);

    let route = resolver
        .resolve_media_capability(
            owner_user_id,
            tenant_id,
            "audio_gen",
            requested_model,
            preferred_provider,
        )
        .map_err(|e| format!("no audio_gen provider configured for owner: {e}"))?;

    let format = args.get("format").and_then(Value::as_str).unwrap_or("wav");
    let seed = args.get("seed").and_then(Value::as_i64);
    let flavor = detect_provider_flavor(&route.base_url, &route.wire_model_id, &route.provider_id);
    let base = route.base_url.trim_end_matches('/');

    let (audio_bytes, cost_usd, request_id) = match flavor {
        MediaProviderFlavor::OpenRouter | MediaProviderFlavor::OpenAiCompat => {
            let endpoint = if base.ends_with("/chat/completions") {
                base.to_owned()
            } else {
                format!("{base}/chat/completions")
            };
            let mut body = json!({
                "model": route.wire_model_id,
                "modalities": ["audio", "text"],
                "audio": {"format": format},
                "messages": [{"role": "user", "content": prompt}],
                "stream": true,
            });
            if let Some(s) = seed {
                body["seed"] = json!(s);
            }
            let headers = bearer_headers(&route);
            let raw = post_json_sync(
                web_cfg,
                &endpoint,
                &headers,
                &body,
                180,
                AUDIO_RESPONSE_BYTES,
            )?;
            let sse_text = String::from_utf8(raw)
                .map_err(|e| format!("Lyria response was not UTF-8 SSE: {e}"))?;
            parse_openrouter_lyria_sse(&sse_text)?
        }
        MediaProviderFlavor::GoogleGemini | MediaProviderFlavor::VolcengineArk => {
            let endpoint = format!(
                "{base}/models/{}:generateContent?key={}",
                route.wire_model_id, route.api_key
            );
            let body = json!({
                "contents": [{"role": "user", "parts": [{"text": prompt}]}],
                "generationConfig": {"responseModalities": ["AUDIO"]},
            });
            let headers = vec![("Content-Type".into(), "application/json".into())];
            let raw = post_json_sync(
                web_cfg,
                &endpoint,
                &headers,
                &body,
                180,
                AUDIO_RESPONSE_BYTES,
            )?;
            let data: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            let b64 = data["candidates"][0]["content"]["parts"]
                .as_array()
                .and_then(|parts| {
                    parts.iter().find_map(|p| {
                        p.get("inlineData")
                            .or_else(|| p.get("inline_data"))
                            .and_then(|d| d.get("data"))
                            .and_then(Value::as_str)
                    })
                })
                .ok_or_else(|| "Google Lyria response contained no inlineData audio".to_string())?;
            let bytes = decode_base64_flex(b64)?;
            (
                bytes,
                None,
                data.get("responseId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            )
        }
    };

    let mut output_path_str = String::new();
    if let Some(out) = args
        .get("output_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let p = Path::new(out);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(p, &audio_bytes).map_err(|e| e.to_string())?;
        output_path_str = out.to_string();
    }

    let mut receipt = json!({
        "ok": true,
        "provider": route.provider_id,
        "model": route.wire_model_id,
        "format": format,
        "output_path": output_path_str,
        "bytes": audio_bytes.len(),
        "request_id": request_id,
    });
    if let Some(cost) = cost_usd {
        receipt["cost_usd"] = json!(cost);
    }
    Ok(receipt)
}

/// Wrap raw 16-bit little-endian PCM bytes (e.g. Gemini TTS `audio/L16;rate=24000`)
/// into a standards-compliant RIFF/WAVE container.
pub fn pcm_s16le_to_wav(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let byte_rate = sample_rate
        .saturating_mul(channels as u32)
        .saturating_mul(2);
    let block_align = channels.saturating_mul(2);
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&36u32.saturating_add(data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

fn parse_pcm_sample_rate(mime: &str) -> u32 {
    for part in mime.split(';') {
        if let Some(val) = part.trim().strip_prefix("rate=") {
            if let Ok(sr) = val.trim().parse::<u32>() {
                if (8000..=192000).contains(&sr) {
                    return sr;
                }
            }
        }
    }
    24000
}

fn synthesize_speech_clip_bytes(
    route: &ResolvedProviderRoute,
    web_cfg: &WebToolConfig,
    text: &str,
    voice: &str,
    speed: Option<f64>,
    instructions: Option<&str>,
) -> Result<(Vec<u8>, &'static str, Option<String>), String> {
    let flavor = detect_provider_flavor(&route.base_url, &route.wire_model_id, &route.provider_id);
    let base = route.base_url.trim_end_matches('/');

    match flavor {
        MediaProviderFlavor::GoogleGemini => {
            let endpoint = format!(
                "{base}/models/{}:generateContent?key={}",
                route.wire_model_id, route.api_key
            );
            let prompt_text = match instructions.filter(|s| !s.trim().is_empty()) {
                Some(inst) => format!("{inst}\n\n{text}"),
                None => text.to_string(),
            };
            let voice_name = if voice.trim().is_empty() {
                "Kore"
            } else {
                voice.trim()
            };
            let body = json!({
                "contents": [{"role": "user", "parts": [{"text": prompt_text}]}],
                "generationConfig": {
                    "responseModalities": ["AUDIO"],
                    "speechConfig": {
                        "voiceConfig": {
                            "prebuiltVoiceConfig": {
                                "voiceName": voice_name
                            }
                        }
                    }
                }
            });
            let headers = vec![("Content-Type".into(), "application/json".into())];
            let raw = post_json_sync(
                web_cfg,
                &endpoint,
                &headers,
                &body,
                180,
                AUDIO_RESPONSE_BYTES,
            )?;
            let data: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            let inline = data["candidates"][0]["content"]["parts"]
                .as_array()
                .and_then(|parts| {
                    parts
                        .iter()
                        .find_map(|p| p.get("inlineData").or_else(|| p.get("inline_data")))
                })
                .ok_or_else(|| "Gemini TTS response contained no inlineData audio".to_string())?;
            let b64 = inline["data"]
                .as_str()
                .ok_or_else(|| "Gemini TTS inlineData missing base64 data".to_string())?;
            let mime = inline
                .get("mimeType")
                .or_else(|| inline.get("mime_type"))
                .and_then(Value::as_str)
                .unwrap_or("audio/L16;rate=24000");
            let decoded = decode_base64_flex(b64)?;
            let wav = if decoded.starts_with(b"RIFF") && decoded.get(8..12) == Some(b"WAVE") {
                decoded
            } else {
                pcm_s16le_to_wav(&decoded, parse_pcm_sample_rate(mime), 1)
            };
            let req_id = data
                .get("responseId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Ok((wav, "wav", req_id))
        }
        MediaProviderFlavor::OpenAiCompat
        | MediaProviderFlavor::OpenRouter
        | MediaProviderFlavor::VolcengineArk => {
            let endpoint = if base.ends_with("/audio/speech") {
                base.to_owned()
            } else {
                format!("{base}/audio/speech")
            };
            let eff_voice = if voice.trim().is_empty() {
                "alloy"
            } else {
                voice.trim()
            };
            let mut body = json!({
                "model": route.wire_model_id,
                "input": text,
                "voice": eff_voice,
                "response_format": "wav",
            });
            if let Some(spd) = speed.filter(|s| s.is_finite() && *s >= 0.25 && *s <= 4.0) {
                body["speed"] = json!(spd);
            }
            if let Some(inst) = instructions.filter(|s| !s.trim().is_empty()) {
                body["instructions"] = json!(inst);
            }
            let headers = bearer_headers(route);
            let raw = post_json_sync(
                web_cfg,
                &endpoint,
                &headers,
                &body,
                180,
                AUDIO_RESPONSE_BYTES,
            )?;
            if raw.starts_with(b"RIFF") && raw.get(8..12) == Some(b"WAVE") {
                return Ok((raw, "wav", None));
            }
            if raw.first() == Some(&b'{') {
                if let Ok(data) = serde_json::from_slice::<Value>(&raw) {
                    if let Some(b64) = data
                        .get("audio")
                        .or_else(|| data.get("b64_json"))
                        .or_else(|| data.get("data"))
                        .and_then(Value::as_str)
                    {
                        let decoded = decode_base64_flex(b64)?;
                        let ext = if decoded.starts_with(b"RIFF")
                            && decoded.get(8..12) == Some(b"WAVE")
                        {
                            "wav"
                        } else {
                            "mp3"
                        };
                        return Ok((
                            decoded,
                            ext,
                            data.get("id").and_then(Value::as_str).map(str::to_owned),
                        ));
                    }
                }
            }
            // Some OpenAI-compatible gateways ignore response_format=wav and return MP3/FLAC/OGG.
            let ext = if raw.starts_with(b"ID3") || raw.starts_with(&[0xFF, 0xFB]) {
                "mp3"
            } else if raw.starts_with(b"fLaC") {
                "flac"
            } else if raw.starts_with(b"OggS") {
                "ogg"
            } else {
                "wav"
            };
            Ok((raw, ext, None))
        }
    }
}

fn generate_speech_sync(
    resolver: &StorageProviderResolver,
    web_cfg: &WebToolConfig,
    owner_user_id: u64,
    tenant_id: &str,
    args: &Value,
) -> Result<Value, String> {
    let requested_model = args.get("model_id").and_then(Value::as_str);
    let preferred_provider = args.get("creator_id").and_then(Value::as_str);

    let route = ["tts", "audio_speech", "speech"]
        .iter()
        .find_map(|cap| {
            resolver
                .resolve_media_capability(
                    owner_user_id,
                    tenant_id,
                    cap,
                    requested_model,
                    preferred_provider,
                )
                .ok()
        })
        .ok_or_else(|| {
            "no TTS / speech provider configured for owner (configure a model with capability 'tts' in ToFu Settings)".to_string()
        })?;

    let default_voice = args.get("voice").and_then(Value::as_str).unwrap_or("");
    let default_speed = args.get("speed").and_then(Value::as_f64);
    let default_instructions = args.get("instructions").and_then(Value::as_str);
    let default_pause = args
        .get("pause_after_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.35);

    struct SegReq {
        id: String,
        text: String,
        voice: String,
        speed: Option<f64>,
        instructions: Option<String>,
        pause_after_s: f64,
    }

    let mut seg_reqs: Vec<SegReq> = Vec::new();
    if let Some(arr) = args.get("segments").and_then(Value::as_array) {
        for (idx, item) in arr.iter().enumerate() {
            let text = item
                .get("text")
                .or_else(|| item.get("input"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                continue;
            }
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("seg-{:02}", idx + 1));
            let voice = item
                .get("voice")
                .and_then(Value::as_str)
                .unwrap_or(default_voice)
                .to_owned();
            let speed = item.get("speed").and_then(Value::as_f64).or(default_speed);
            let instructions = item
                .get("instructions")
                .and_then(Value::as_str)
                .or(default_instructions)
                .map(str::to_owned);
            let pause_after_s = item.get("pause_after_s").and_then(Value::as_f64).unwrap_or(
                if idx + 1 == arr.len() {
                    0.2
                } else {
                    default_pause
                },
            );
            seg_reqs.push(SegReq {
                id,
                text: text.to_owned(),
                voice,
                speed,
                instructions,
                pause_after_s,
            });
        }
    } else if let Some(text) = args
        .get("text")
        .or_else(|| args.get("prompt"))
        .or_else(|| args.get("input"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        seg_reqs.push(SegReq {
            id: "seg-01".to_owned(),
            text: text.to_owned(),
            voice: default_voice.to_owned(),
            speed: default_speed,
            instructions: default_instructions.map(str::to_owned),
            pause_after_s: args
                .get("pause_after_s")
                .and_then(Value::as_f64)
                .unwrap_or(0.2),
        });
    }

    if seg_reqs.is_empty() {
        return Err("generate_speech requires non-empty 'text' or 'segments'".to_string());
    }

    let out_str = args
        .get("output_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "generate_speech requires 'output_path'".to_string())?;
    let out_path = PathBuf::from(out_str);
    let out_dir = out_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let cache_dir = out_dir.join(".tts_cache");
    std::fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;

    let mut stitched_inputs: Vec<NarrationSegmentInput> = Vec::with_capacity(seg_reqs.len());
    let mut cache_hits = 0usize;
    let mut last_req_id: Option<String> = None;

    for seg in &seg_reqs {
        let mut h = Sha256::new();
        h.update(route.provider_id.as_bytes());
        h.update(b"\0");
        h.update(route.wire_model_id.as_bytes());
        h.update(b"\0");
        h.update(seg.voice.as_bytes());
        h.update(b"\0");
        h.update(format!("{:.3}", seg.speed.unwrap_or(1.0)).as_bytes());
        h.update(b"\0");
        h.update(seg.instructions.as_deref().unwrap_or("").as_bytes());
        h.update(b"\0");
        h.update(seg.text.as_bytes());
        let key = hex::encode(&h.finalize()[..12]);

        let cached_wav = cache_dir.join(format!("{key}.wav"));
        let cached_mp3 = cache_dir.join(format!("{key}.mp3"));
        let seg_path = if cached_wav.is_file() {
            cache_hits += 1;
            cached_wav
        } else if cached_mp3.is_file() {
            cache_hits += 1;
            cached_mp3
        } else {
            let (bytes, ext, req_id) = synthesize_speech_clip_bytes(
                &route,
                web_cfg,
                &seg.text,
                &seg.voice,
                seg.speed,
                seg.instructions.as_deref(),
            )?;
            if req_id.is_some() {
                last_req_id = req_id;
            }
            let target = cache_dir.join(format!("{key}.{ext}"));
            std::fs::write(&target, &bytes).map_err(|e| e.to_string())?;
            target
        };

        stitched_inputs.push(NarrationSegmentInput {
            id: seg.id.clone(),
            text: seg.text.clone(),
            audio_path: seg_path,
            pause_after_s: seg.pause_after_s,
        });
    }

    let srt_path = args
        .get("srt_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| out_path.with_extension("srt"));
    let vtt_path = args
        .get("vtt_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| out_path.with_extension("vtt"));
    let ffmpeg = resolve_binary(None, "TOFU_FFMPEG_PATH", "ffmpeg");

    let mut receipt = stitch_narration_segments(
        &stitched_inputs,
        &out_path,
        Some(&srt_path),
        Some(&vtt_path),
        ffmpeg.as_deref(),
    )
    .map_err(|e| format!("failed to stitch synthesized narration segments: {e}"))?;

    if let Some(obj) = receipt.as_object_mut() {
        obj.insert("provider".into(), json!(route.provider_id));
        obj.insert("model".into(), json!(route.wire_model_id));
        obj.insert(
            "voice".into(),
            json!(if default_voice.is_empty() {
                "default"
            } else {
                default_voice
            }),
        );
        obj.insert("cache_hits".into(), json!(cache_hits));
        obj.insert("request_id".into(), json!(last_req_id));
    }
    Ok(receipt)
}

/// Execute any multimodal generation modality (`image`, `video`, `music`,
/// `speech`) through the single-authority `tofu-media-studio::generation::adapters`
/// engine over `web::http_fetch`, unlocking all 12 provider protocols (OpenAI,
/// Google Gemini/Imagen/Veo/Lyria/TTS, MiniMax, DashScope, Volcengine Ark,
/// Kling, Runway, PixVerse, xAI, Suno, OpenRouter).
fn execute_unified_adapter_sync(
    web_cfg: &WebToolConfig,
    route: &ResolvedProviderRoute,
    modality: MediaModality,
    prompt: &str,
    params: Map<String, Value>,
    inputs: ResolvedMediaInputs,
    max_download_bytes: usize,
) -> Result<(Vec<u8>, String, Option<f64>, Option<f64>, Option<String>), String> {
    let adapter_kind = detect_provider_adapter(
        &route.base_url,
        &route.wire_model_id,
        &route.provider_id,
        &route.creator_id,
    );
    let adapter = adapter_for(adapter_kind);
    let ctx = AdapterContext {
        base_url: route.base_url.clone(),
        wire_model_id: route.wire_model_id.clone(),
        provider_id: route.provider_id.clone(),
        api_key: route.api_key.clone(),
        use_oauth_bearer: route.oauth_bearer,
        extra_headers: route.extra_headers.clone(),
    };
    let input = GenerationSubmitInput {
        modality,
        prompt: prompt.to_owned(),
        params,
        inputs,
    };
    let send_req = |req: &PreparedHttpRequest,
                    timeout_s: u64,
                    max_bytes: usize|
     -> Result<(u16, Vec<u8>), String> {
        let cfg = cfg_for_media(web_cfg, timeout_s, max_bytes);
        let cancel = CancelToken::new();
        let resp = http_fetch(
            &cfg,
            req.method,
            &req.url,
            &req.headers,
            req.body.as_deref(),
            false,
            &cancel,
        )
        .map_err(|e| format!("media provider {} failed: {e:?}", req.method))?;
        Ok((resp.status, resp.body))
    };

    let submit_req = adapter.prepare_submit(&ctx, &input)?;
    let (status, body) = send_req(&submit_req, 180, max_download_bytes)?;
    let outcome = adapter.parse_submit(&ctx, &input, status, &body)?;

    let (raw_bytes, mime_hint, duration_s, cost_usd, task_id) = match outcome {
        AdapterSubmitOutcome::ImmediateAssets {
            assets,
            provider_task_id,
            cost_usd,
        } => {
            let first = assets
                .into_iter()
                .next()
                .ok_or_else(|| "provider returned no media asset".to_owned())?;
            (
                first.bytes,
                first.mime_hint,
                first.duration_s,
                cost_usd,
                provider_task_id,
            )
        }
        AdapterSubmitOutcome::ImmediateUrls {
            urls,
            provider_task_id,
            cost_usd,
        } => {
            let first = urls
                .into_iter()
                .next()
                .ok_or_else(|| "provider returned no media URL".to_owned())?;
            let bytes =
                get_bytes_sync(web_cfg, &first.url, &first.headers, 180, max_download_bytes)?;
            (
                bytes,
                first.mime_hint,
                first.duration_s,
                cost_usd,
                provider_task_id,
            )
        }
        AdapterSubmitOutcome::AsyncJob {
            provider_task_id,
            mut poll_request,
            ..
        } => {
            let started = Instant::now();
            loop {
                if started.elapsed() > Duration::from_secs(30 * 60) {
                    return Err(format!(
                        "async media task '{provider_task_id}' timed out before settling"
                    ));
                }
                thread::sleep(Duration::from_secs(2));
                let (p_status, p_body) = send_req(&poll_request, 60, TASK_RESPONSE_BYTES)?;
                match adapter.parse_poll(&ctx, modality, &provider_task_id, p_status, &p_body)? {
                    AdapterPollOutcome::Pending { next_poll, .. } => {
                        if let Some(np) = next_poll {
                            poll_request = np;
                        }
                    }
                    AdapterPollOutcome::FollowUpFetch { next_request, .. } => {
                        poll_request = next_request;
                    }
                    AdapterPollOutcome::ReadyAssets { assets, cost_usd } => {
                        let first = assets
                            .into_iter()
                            .next()
                            .ok_or_else(|| "async media task produced no assets".to_owned())?;
                        break (
                            first.bytes,
                            first.mime_hint,
                            first.duration_s,
                            cost_usd,
                            Some(provider_task_id),
                        );
                    }
                    AdapterPollOutcome::ReadyUrls { urls, cost_usd } => {
                        let first = urls
                            .into_iter()
                            .next()
                            .ok_or_else(|| "async media task produced no URLs".to_owned())?;
                        let bytes = get_bytes_sync(
                            web_cfg,
                            &first.url,
                            &first.headers,
                            180,
                            max_download_bytes,
                        )?;
                        break (
                            bytes,
                            first.mime_hint,
                            first.duration_s,
                            cost_usd,
                            Some(provider_task_id),
                        );
                    }
                    AdapterPollOutcome::Failed { message, .. } => {
                        return Err(message);
                    }
                }
            }
        }
    };

    let (mime, _) = sniff_media_mime_ext(&raw_bytes, modality, mime_hint.as_deref());
    Ok((raw_bytes, mime.to_owned(), duration_s, cost_usd, task_id))
}

fn generate_music_sync(
    resolver: &StorageProviderResolver,
    web_cfg: &WebToolConfig,
    owner_user_id: u64,
    tenant_id: &str,
    args: &Value,
) -> Result<Value, String> {
    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "generate_music requires a non-empty 'prompt'".to_string())?;
    let requested_model = args.get("model_id").and_then(Value::as_str);
    let preferred_provider = args.get("creator_id").and_then(Value::as_str);
    let route = resolver
        .resolve_media_capability(
            owner_user_id,
            tenant_id,
            "audio_gen",
            requested_model,
            preferred_provider,
        )
        .map_err(|e| format!("no music/audio_gen provider configured for owner: {e}"))?;

    let mut params = Map::new();
    for key in [
        "lyrics",
        "instrumental",
        "style",
        "duration_s",
        "format",
        "seed",
    ] {
        if let Some(v) = args.get(key) {
            if !v.is_null() {
                params.insert(key.to_owned(), v.clone());
            }
        }
    }
    let inputs = ResolvedMediaInputs {
        reference_image_uris: Vec::new(),
        first_frame_uri: None,
        last_frame_uri: None,
    };
    let (bytes, mime, duration_s, cost_usd, task_id) = execute_unified_adapter_sync(
        web_cfg,
        &route,
        MediaModality::Music,
        prompt,
        params,
        inputs,
        AUDIO_RESPONSE_BYTES,
    )?;
    let out_path = PathBuf::from(
        args.get("output_path")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "generate_music requires 'output_path'".to_string())?,
    );
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create music output dir: {e}"))?;
    }
    std::fs::write(&out_path, &bytes).map_err(|e| format!("failed to write music file: {e}"))?;
    Ok(json!({
        "ok": true,
        "modality": "music",
        "output_path": out_path.to_string_lossy(),
        "bytes": bytes.len(),
        "mime": mime,
        "duration_s": duration_s,
        "provider": route.provider_id,
        "model": route.logical_model_id,
        "wire_model": route.wire_model_id,
        "prompt": prompt,
        "cost_usd": cost_usd,
        "request_id": task_id,
    }))
}

/// Build an owner-scoped `MediaGenTool` backed directly by `StorageProviderResolver`
/// and `web::http_fetch` for `tofu-engine serve`.
pub fn build_storage_media_provider(
    client: Arc<StorageV2Client>,
    config_dir: PathBuf,
    oauth_manager: Option<Arc<OAuthTokenManager>>,
    tenant_id: String,
    web_cfg: WebToolConfig,
) -> Arc<MediaGenTool> {
    Arc::new(move |tool_name, owner_user_id, args| {
        let mut resolver =
            StorageProviderResolver::for_storage_client(Arc::clone(&client), config_dir.clone());
        if let Some(ref mgr) = oauth_manager {
            resolver = resolver.with_oauth_manager(Arc::clone(mgr));
        }
        match tool_name {
            "generate_image" => {
                generate_image_sync(&resolver, &web_cfg, owner_user_id, &tenant_id, args)
            }
            "generate_video" => {
                generate_video_sync(&resolver, &web_cfg, owner_user_id, &tenant_id, args)
            }
            "generate_music" => {
                generate_music_sync(&resolver, &web_cfg, owner_user_id, &tenant_id, args)
            }
            "generate_audio_stem" => {
                generate_audio_stem_sync(&resolver, &web_cfg, owner_user_id, &tenant_id, args)
            }
            "generate_speech" => {
                generate_speech_sync(&resolver, &web_cfg, owner_user_id, &tenant_id, args)
            }
            other => Err(format!("unsupported media provider tool '{other}'")),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_flavor_and_payloads_match_upstream_contracts() {
        assert_eq!(
            detect_provider_flavor(
                "https://ark.cn-beijing.volces.com/api/v3",
                "doubao-seedream-5-0",
                "volcengine"
            ),
            MediaProviderFlavor::VolcengineArk
        );
        assert_eq!(
            detect_provider_flavor(
                "https://openrouter.ai/api/v1",
                "google/lyria-3-clip-preview",
                "openrouter"
            ),
            MediaProviderFlavor::OpenRouter
        );
        assert_eq!(
            detect_provider_flavor(
                "https://generativelanguage.googleapis.com/v1beta",
                "veo-3.1-fast",
                "google"
            ),
            MediaProviderFlavor::GoogleGemini
        );

        let seedream = build_ark_seedream_body(
            "doubao-seedream-5-0",
            "warm travertine arch",
            "2K",
            &["data:image/png;base64,AAAA".into()],
        );
        assert_eq!(seedream["watermark"], false);
        assert_eq!(seedream["image"], "data:image/png;base64,AAAA");

        let seedance = build_ark_seedance_body(
            "doubao-seedance-2-0",
            "slow camera glide",
            Some("data:image/png;base64,FF"),
            Some("data:image/png;base64,LF"),
            "720p",
            "16:9",
            5,
            true,
        );
        assert_eq!(seedance["content"].as_array().unwrap().len(), 3);
        assert_eq!(seedance["content"][1]["role"], "first_frame");
        assert_eq!(seedance["content"][2]["role"], "last_frame");
        assert_eq!(seedance["generate_audio"], true);

        let wav = pcm_s16le_to_wav(&[0, 0, 1, 0, 2, 0, 3, 0], 24000, 1);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 52);
        assert_eq!(
            parse_pcm_sample_rate("audio/L16;codec=pcm;rate=24000"),
            24000
        );
        assert_eq!(parse_pcm_sample_rate("audio/L16;rate=16000"), 16000);
    }

    #[test]
    fn openrouter_lyria_sse_decodes_padded_chunks_individually() {
        // Two separate base64 chunks each containing `=` padding (would corrupt if concatenated first)
        let c1 = STANDARD.encode(b"RIFF");
        let c2 = STANDARD.encode(b"WAVE!");
        let sse = format!(
            "data: {{\"id\":\"gen-1\",\"choices\":[{{\"delta\":{{\"audio\":{{\"data\":\"{c1}\"}}}}}}]}}\n\n\
             data: {{\"id\":\"gen-1\",\"choices\":[{{\"delta\":{{\"audio\":{{\"data\":\"{c2}\"}}}}}}],\"usage\":{{\"cost\":0.04}}}}\n\n\
             data: [DONE]\n"
        );
        let (bytes, cost, req_id) = parse_openrouter_lyria_sse(&sse).unwrap();
        assert_eq!(bytes, b"RIFFWAVE!");
        assert_eq!(cost, Some(0.04));
        assert_eq!(req_id.as_deref(), Some("gen-1"));
    }
}
