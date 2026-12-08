//! Owner-scoped multi-provider Cinema Media generation adapters built on ToFu's
//! shared outbound HTTP & routing authority (`http_client.rs`).
//!
//! Supported capabilities & providers:
//! - `generate_image` (T2I + I2I reference images):
//!   - Volcengine Ark Seedream (`ark.*.volces.com` / `doubao-seedream*`)
//!   - Google Gemini Image (`generativelanguage.googleapis.com` / `gemini-*-image*`)
//!   - OpenAI GPT Image (`/images/generations`)
//! - `generate_video` (first-class I2V with locked `first_frame_path` + optional `last_frame_path`, and T2V):
//!   - Volcengine Ark Seedance (`/contents/generations/tasks` + async poll)
//!   - Google Veo / Gemini Omni (`:predictLongRunning` + async poll)
//!   - OpenAI / compatible `/videos/generations` + async poll
//! - `generate_audio_stem` (solo-instrument stems):
//!   - OpenRouter Lyria SSE stream (per-chunk base64 decoding immune to mid-stream `=` padding)
//!   - Google Lyria direct audio endpoint

use std::path::Path;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Map, Value};

use crate::routes::http_client::{
    request_bytes, resolve_owner_provider_target, validate_public_fetch_url_async,
    OutboundResponse, ResolvedProviderTarget,
};
use crate::routes::{llm_live::decode_base64_std, NativeRoutes};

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

/// Derive Pexels/stock orientation from target canvas width & height.
pub fn stock_orientation_for_aspect(width: i64, height: i64) -> &'static str {
    if width <= 0 || height <= 0 {
        return "landscape";
    }
    if width > height {
        "landscape"
    } else if height > width {
        "portrait"
    } else {
        "square"
    }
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

/// Build Volcengine Ark Seedream T2I / I2I request body (matches `zahT3/china/gen/ark.py`).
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

/// Build Volcengine Ark Seedance I2V / T2V task creation body (`POST /contents/generations/tasks`).
pub fn build_ark_seedance_body(
    wire_model: &str,
    prompt: &str,
    first_frame_uri: Option<&str>,
    last_frame_uri: Option<&str>,
    resolution: &str,
    ratio: &str,
    duration_s: i64,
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
        "generate_audio": false,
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
                    let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
                    let decoded = decode_base64_std(&cleaned).map_err(|e| {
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

fn bearer_headers(target: &ResolvedProviderTarget) -> Vec<(String, String)> {
    let mut headers = vec![("Content-Type".into(), "application/json".into())];
    if !target.api_key.is_empty() {
        headers.push(("Authorization".into(), format!("Bearer {}", target.api_key)));
    }
    headers.extend(target.extra_headers.clone());
    headers
}

async fn post_json(
    url: &str,
    headers: &[(String, String)],
    body: &Value,
    timeout_s: u64,
    max_bytes: usize,
) -> Result<OutboundResponse, String> {
    let bytes = serde_json::to_vec(body).map_err(|e| e.to_string())?;
    let resp = request_bytes(
        "POST",
        url,
        headers,
        Some(bytes),
        timeout_s,
        false,
        max_bytes,
    )
    .await
    .map_err(|e| format!("media provider POST failed: {}", e.detail))?;
    if resp.status / 100 != 2 {
        let preview = String::from_utf8_lossy(&resp.body);
        let snippet: String = preview.chars().take(400).collect();
        return Err(format!(
            "media provider returned HTTP {}: {}",
            resp.status, snippet
        ));
    }
    Ok(resp)
}

/// Owner-scoped image generation (`generate_image`): supports OpenAI GPT Image,
/// Volcengine Ark Seedream (T2I & I2I), and Google Gemini Image.
pub async fn generate_image_owned(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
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

    let target = match resolve_owner_provider_target(
        routes,
        owner,
        tenant,
        requested_model,
        preferred_provider,
        "image_gen",
    )
    .await
    {
        Ok(t) => t,
        Err(_) => resolve_owner_provider_target(
            routes,
            owner,
            tenant,
            requested_model,
            preferred_provider,
            "image",
        )
        .await
        .map_err(|e| format!("no image_gen provider configured for owner: {e}"))?,
    };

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

    let flavor = detect_provider_flavor(&target.base_url, &target.wire_model, &target.provider_id);
    let base = target.base_url.trim_end_matches('/');

    let (bytes, request_id) = match flavor {
        MediaProviderFlavor::GoogleGemini => {
            let endpoint = format!(
                "{base}/models/{}:generateContent?key={}",
                target.wire_model, target.api_key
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
            let resp = post_json(&endpoint, &headers, &body, 180, IMAGE_RESPONSE_BYTES).await?;
            let data: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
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
            let decoded = decode_base64_std(b64).map_err(|e| e.to_string())?;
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
            let body = build_ark_seedream_body(&target.wire_model, prompt, size, &ref_uris);
            let headers = bearer_headers(&target);
            let resp = post_json(&endpoint, &headers, &body, 180, IMAGE_RESPONSE_BYTES).await?;
            extract_openai_image_bytes(&resp.body).await?
        }
        MediaProviderFlavor::OpenAiCompat | MediaProviderFlavor::OpenRouter => {
            let endpoint = if base.ends_with("/images/generations") {
                base.to_owned()
            } else {
                format!("{base}/images/generations")
            };
            let mut body = json!({
                "model": target.wire_model,
                "prompt": prompt,
                "n": 1,
                "response_format": "b64_json",
            });
            if !size.is_empty() {
                body["size"] = json!(size);
            }
            let headers = bearer_headers(&target);
            let resp = post_json(&endpoint, &headers, &body, 180, IMAGE_RESPONSE_BYTES).await?;
            extract_openai_image_bytes(&resp.body).await?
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
        "provider": target.provider_id,
        "model": target.wire_model,
        "output_path": output_path_str,
        "bytes": bytes.len(),
        "mime": mime,
        "suffix": suffix,
        "request_id": request_id,
    }))
}

async fn extract_openai_image_bytes(raw: &[u8]) -> Result<(Vec<u8>, Option<String>), String> {
    let data: Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    let first = data["data"]
        .as_array()
        .and_then(|arr| arr.first())
        .ok_or_else(|| "image response missing data[0]".to_string())?;
    let bytes = if let Some(b64) = first["b64_json"].as_str() {
        decode_base64_std(b64).map_err(|e| e.to_string())?
    } else if let Some(url) = first["url"].as_str() {
        validate_public_fetch_url_async(url, None)
            .await
            .map_err(|e| e.to_string())?;
        let dl = request_bytes("GET", url, &[], None, 60, false, IMAGE_RESPONSE_BYTES)
            .await
            .map_err(|e| format!("failed to download generated image URL: {}", e.detail))?;
        if dl.status / 100 != 2 {
            return Err(format!("image download returned HTTP {}", dl.status));
        }
        dl.body
    } else {
        return Err("image response contained neither b64_json nor url".to_string());
    };
    let req_id = data.get("id").and_then(Value::as_str).map(str::to_owned);
    Ok((bytes, req_id))
}

/// Owner-scoped video generation (`generate_video`): supports first-class I2V
/// (`first_frame_path` + optional `last_frame_path`) AND T2V on Volcengine Ark
/// Seedance, Google Veo / Gemini Omni, and OpenAI-compatible `/videos/generations`.
pub async fn generate_video_owned(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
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

    let target = resolve_owner_provider_target(
        routes,
        owner,
        tenant,
        requested_model,
        preferred_provider,
        "video_gen",
    )
    .await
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
    let timeout_s = args.get("timeout_s").and_then(Value::as_u64).unwrap_or(420);

    let flavor = detect_provider_flavor(&target.base_url, &target.wire_model, &target.provider_id);
    let base = target.base_url.trim_end_matches('/');
    let headers = bearer_headers(&target);

    let (video_url, task_id) = match flavor {
        MediaProviderFlavor::VolcengineArk => {
            let submit_url = format!("{base}/contents/generations/tasks");
            let body = build_ark_seedance_body(
                &target.wire_model,
                prompt,
                first_frame_uri.as_deref(),
                last_frame_uri.as_deref(),
                resolution,
                ratio,
                duration_s,
            );
            let resp = post_json(&submit_url, &headers, &body, 60, TASK_RESPONSE_BYTES).await?;
            let sub: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            let tid = sub["id"]
                .as_str()
                .ok_or_else(|| "Ark Seedance submit returned no task id".to_string())?
                .to_string();
            let poll_url = format!("{base}/contents/generations/tasks/{tid}");
            let vurl = poll_ark_video_task(&poll_url, &headers, timeout_s).await?;
            (vurl, tid)
        }
        MediaProviderFlavor::GoogleGemini => {
            let submit_url = format!(
                "{base}/models/{}:predictLongRunning?key={}",
                target.wire_model, target.api_key
            );
            let mut instance = json!({"prompt": prompt});
            if let Some(uri) = &first_frame_uri {
                if let Some((meta, b64)) = uri.split_once(";base64,") {
                    let mime = meta.strip_prefix("data:").unwrap_or("image/png");
                    instance["image"] = json!({"bytesBase64Encoded": b64, "mimeType": mime});
                }
            }
            let body = json!({
                "instances": [instance],
                "parameters": {"durationSeconds": duration_s.clamp(3, 15)},
            });
            let g_headers = vec![("Content-Type".into(), "application/json".into())];
            let resp = post_json(&submit_url, &g_headers, &body, 60, TASK_RESPONSE_BYTES).await?;
            let op: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            let op_name = op["name"]
                .as_str()
                .ok_or_else(|| "Google Veo submit returned no operation name".to_string())?
                .to_string();
            let poll_url = format!("{base}/{op_name}?key={}", target.api_key);
            let vurl = poll_google_video_op(&poll_url, timeout_s).await?;
            (vurl, op_name)
        }
        MediaProviderFlavor::OpenAiCompat | MediaProviderFlavor::OpenRouter => {
            let submit_url = format!("{base}/videos/generations");
            let mut body = json!({
                "model": target.wire_model,
                "prompt": prompt,
                "duration": duration_s.clamp(2, 12),
            });
            if let Some(ff) = &first_frame_uri {
                body["image_url"] = json!(ff);
            }
            let resp = post_json(&submit_url, &headers, &body, 60, TASK_RESPONSE_BYTES).await?;
            let sub: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            let tid = sub
                .get("id")
                .or_else(|| sub.get("task_id"))
                .and_then(Value::as_str)
                .ok_or_else(|| "video submit returned no task id".to_string())?
                .to_string();
            let poll_url = format!("{base}/videos/generations/{tid}");
            let vurl = poll_generic_video_task(&poll_url, &headers, timeout_s).await?;
            (vurl, tid)
        }
    };

    validate_public_fetch_url_async(&video_url, None)
        .await
        .map_err(|e| format!("untrusted generated video URL: {e}"))?;
    let dl = request_bytes(
        "GET",
        &video_url,
        &[],
        None,
        180,
        false,
        VIDEO_RESPONSE_BYTES,
    )
    .await
    .map_err(|e| format!("failed to download generated video: {}", e.detail))?;
    if dl.status / 100 != 2 || dl.body.is_empty() {
        return Err(format!("video download returned HTTP {}", dl.status));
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
        std::fs::write(p, &dl.body).map_err(|e| e.to_string())?;
        output_path_str = out.to_string();
    }

    Ok(json!({
        "ok": true,
        "provider": target.provider_id,
        "model": target.wire_model,
        "mode": if first_frame_uri.is_some() { "i2v" } else { "t2v" },
        "output_path": output_path_str,
        "bytes": dl.body.len(),
        "request_id": task_id,
    }))
}

async fn poll_ark_video_task(
    poll_url: &str,
    headers: &[(String, String)],
    timeout_s: u64,
) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(timeout_s), async {
        loop {
            tokio::time::sleep(Duration::from_secs(4)).await;
            let resp = request_bytes(
                "GET",
                poll_url,
                headers,
                None,
                30,
                false,
                TASK_RESPONSE_BYTES,
            )
            .await
            .map_err(|e| e.detail)?;
            let data: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            let status = data["status"].as_str().unwrap_or("").to_ascii_lowercase();
            if status == "succeeded" {
                let url = data["content"]["video_url"]
                    .as_str()
                    .or_else(|| data["video_url"].as_str())
                    .ok_or_else(|| {
                        "Ark Seedance succeeded without content.video_url".to_string()
                    })?;
                return Ok(url.to_string());
            }
            if matches!(status.as_str(), "failed" | "cancelled" | "expired") {
                return Err(format!("Ark Seedance task {status}: {}", data["error"]));
            }
        }
    })
    .await
    .map_err(|_| format!("Ark Seedance task timed out after {timeout_s}s"))?
}

async fn poll_google_video_op(poll_url: &str, timeout_s: u64) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(timeout_s), async {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let resp = request_bytes("GET", poll_url, &[], None, 30, false, TASK_RESPONSE_BYTES)
                .await
                .map_err(|e| e.detail)?;
            let data: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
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
    })
    .await
    .map_err(|_| format!("Google Veo operation timed out after {timeout_s}s"))?
}

async fn poll_generic_video_task(
    poll_url: &str,
    headers: &[(String, String)],
    timeout_s: u64,
) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(timeout_s), async {
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let resp = request_bytes(
                "GET",
                poll_url,
                headers,
                None,
                30,
                false,
                TASK_RESPONSE_BYTES,
            )
            .await
            .map_err(|e| e.detail)?;
            let data: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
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
    })
    .await
    .map_err(|_| format!("video task timed out after {timeout_s}s"))?
}

/// Owner-scoped solo-instrument music/stem generation (`generate_audio_stem`):
/// supports OpenRouter Lyria SSE (with per-chunk base64 decoding) and Google Lyria.
pub async fn generate_audio_stem_owned(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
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

    let target = resolve_owner_provider_target(
        routes,
        owner,
        tenant,
        requested_model,
        preferred_provider,
        "audio_gen",
    )
    .await
    .map_err(|e| format!("no audio_gen provider configured for owner: {e}"))?;

    let format = args.get("format").and_then(Value::as_str).unwrap_or("wav");
    let seed = args.get("seed").and_then(Value::as_i64);
    let flavor = detect_provider_flavor(&target.base_url, &target.wire_model, &target.provider_id);
    let base = target.base_url.trim_end_matches('/');

    let (audio_bytes, cost_usd, request_id) = match flavor {
        MediaProviderFlavor::OpenRouter | MediaProviderFlavor::OpenAiCompat => {
            let endpoint = if base.ends_with("/chat/completions") {
                base.to_owned()
            } else {
                format!("{base}/chat/completions")
            };
            let mut body = json!({
                "model": target.wire_model,
                "modalities": ["audio", "text"],
                "audio": {"format": format},
                "messages": [{"role": "user", "content": prompt}],
                "stream": true,
            });
            if let Some(s) = seed {
                body["seed"] = json!(s);
            }
            let headers = bearer_headers(&target);
            let resp = post_json(&endpoint, &headers, &body, 180, AUDIO_RESPONSE_BYTES).await?;
            let sse_text = String::from_utf8(resp.body)
                .map_err(|e| format!("Lyria response was not UTF-8 SSE: {e}"))?;
            parse_openrouter_lyria_sse(&sse_text)?
        }
        MediaProviderFlavor::GoogleGemini | MediaProviderFlavor::VolcengineArk => {
            let endpoint = format!(
                "{base}/models/{}:generateContent?key={}",
                target.wire_model, target.api_key
            );
            let body = json!({
                "contents": [{"role": "user", "parts": [{"text": prompt}]}],
                "generationConfig": {"responseModalities": ["AUDIO"]},
            });
            let headers = vec![("Content-Type".into(), "application/json".into())];
            let resp = post_json(&endpoint, &headers, &body, 180, AUDIO_RESPONSE_BYTES).await?;
            let data: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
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
                .ok_or_else(|| {
                    "Google Lyria response contained no inline audio data".to_string()
                })?;
            let decoded = decode_base64_std(b64).map_err(|e| e.to_string())?;
            (
                decoded,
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

    Ok(json!({
        "ok": true,
        "provider": target.provider_id,
        "model": target.wire_model,
        "output_path": output_path_str,
        "bytes": audio_bytes.len(),
        "format": format,
        "cost_usd": cost_usd,
        "request_id": request_id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ark_payloads_and_stock_orientation_match_contracts() {
        assert_eq!(stock_orientation_for_aspect(1920, 1080), "landscape");
        assert_eq!(stock_orientation_for_aspect(1080, 1920), "portrait");
        assert_eq!(stock_orientation_for_aspect(1080, 1080), "square");

        let sd = build_ark_seedream_body(
            "doubao-seedream-5-0-260128",
            "minimalist arch bridge",
            "2K",
            &["data:image/png;base64,AAAA".into()],
        );
        assert_eq!(sd["watermark"], false);
        assert_eq!(sd["output_format"], "png");
        assert_eq!(sd["image"], "data:image/png;base64,AAAA");

        let i2v = build_ark_seedance_body(
            "doubao-seedance-2-0-pro",
            "slow steam drift above roof",
            Some("data:image/png;base64,FIRST"),
            Some("data:image/png;base64,LAST"),
            "720p",
            "adaptive",
            5,
        );
        assert_eq!(i2v["generate_audio"], false);
        assert_eq!(i2v["content"][1]["role"], "first_frame");
        assert_eq!(i2v["content"][2]["role"], "last_frame");
    }

    #[test]
    fn openrouter_lyria_sse_decodes_padded_chunks_independently() {
        // Two chunks whose individual base64 strings both end with `=` padding!
        // Naive string concatenation before base64 decoding would fail or truncate here.
        let c1 = STANDARD.encode(b"RIFF");
        let c2 = STANDARD.encode(b"WAVEfmt ");
        let sse = format!(
            "data: {{\"id\":\"gen-1\",\"choices\":[{{\"delta\":{{\"audio\":{{\"data\":\"{c1}\"}}}}}}]}}\n\n\
             data: {{\"id\":\"gen-1\",\"choices\":[{{\"delta\":{{\"audio\":{{\"data\":\"{c2}\"}}}}}}],\"usage\":{{\"cost\":0.04}}}}\n\n\
             data: [DONE]\n"
        );
        let (bytes, cost, req_id) = parse_openrouter_lyria_sse(&sse).unwrap();
        assert_eq!(bytes, b"RIFFWAVEfmt ");
        assert_eq!(cost, Some(0.04));
        assert_eq!(req_id.as_deref(), Some("gen-1"));
    }
}
