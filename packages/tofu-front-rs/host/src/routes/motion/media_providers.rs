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
//!   - MiniMax H3 (`/v2/video_generation` + `/v2/query/video_generation/{id}` poll)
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
    MiniMax,
    XaiVideo,
    KlingVideo,
    RunwayVideo,
    PixVerseVideo,
    DashScopeVideo,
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
    // Relay wires are namespaced ("klingai/kling-4.0"); prefix/exact
    // checks always run on the bare segment after the last '/'.
    let bare = m.rsplit('/').next().unwrap_or(&m);
    let ark_token = p
        .split(|c: char| c == '_' || c == '-')
        .any(|token| token == "ark");
    if b.contains("openrouter.ai") || p.contains("openrouter") {
        // The relay host defines the wire protocol; model names served
        // through it (grok-imagine, seedance, veo, ...) must not switch
        // the submit/poll shape to the model's native API.
        MediaProviderFlavor::OpenRouter
    } else if b.contains("volces.com")
        || p.contains("volcengine")
        || ark_token
        || bare.contains("doubao-seed")
        || bare.contains("seedream")
        || bare.contains("seedance")
    {
        MediaProviderFlavor::VolcengineArk
    } else if b.contains("minimax.io")
        || b.contains("minimaxi.com")
        || p.contains("minimax")
        || bare.contains("hailuo")
        || bare.contains("minimax-h3")
    {
        MediaProviderFlavor::MiniMax
    } else if (b.contains("x.ai") || p.contains("xai")) && bare.contains("grok-imagine") {
        MediaProviderFlavor::XaiVideo
    } else if bare.starts_with("kling-") || b.contains("klingai.com") || p.contains("klingai") {
        MediaProviderFlavor::KlingVideo
    } else if bare.starts_with("gen4")
        || bare == "aleph2"
        || bare == "act_two"
        || b.contains("runwayml.com")
        || p.contains("runway")
    {
        MediaProviderFlavor::RunwayVideo
    } else if b.contains("pixverse") || p.contains("pixverse") || bare == "v6-max" {
        // Generic bare ids (v5/v6/c1 from arbitrary relays) are not
        // PixVerse evidence; only the host/provider identity or the
        // distinctive v6-max wire selects this flavor.
        MediaProviderFlavor::PixVerseVideo
    } else if bare.starts_with("wan")
        || b.contains("maas.aliyuncs.com")
        || b.contains("dashscope.aliyuncs.com")
    {
        MediaProviderFlavor::DashScopeVideo
    } else if b.contains("googleapis.com")
        || p.contains("google")
        || p.contains("gemini")
        || bare.starts_with("veo-")
        || bare.starts_with("lyria-")
        || bare.starts_with("gemini-")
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
    let resolution = if resolution.is_empty() {
        "720p".to_owned()
    } else {
        resolution.to_ascii_lowercase()
    };
    let max_duration = if wire_model.to_ascii_lowercase().contains("seedance-2-5") {
        30
    } else {
        15
    };
    json!({
        "model": wire_model,
        "content": content,
        "resolution": resolution,
        "ratio": if ratio.is_empty() { "adaptive" } else { ratio },
        "duration": duration_s.clamp(4, max_duration),
        "generate_audio": true,
        "watermark": false,
    })
}

/// MiniMax V2 video routes live at the API host root (`/v2/...`), while the
/// chat connection base URL carries the `/v1` prefix.
pub fn minimax_video_host(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    base.strip_suffix("/v1")
        .unwrap_or(base)
        .trim_end_matches('/')
        .to_owned()
}

fn minimax_resolution(wire_model: &str, resolution: &str) -> &'static str {
    let wire = wire_model.to_ascii_lowercase();
    let supports_2k =
        !(wire.contains("highspeed") || wire.contains("-lite") || wire.contains("max"));
    match resolution.trim().to_ascii_uppercase().as_str() {
        "2K" | "1440P" | "4K" | "2160P" if supports_2k => "2K",
        "480P" => "480P",
        _ => "768P",
    }
}

/// Build a MiniMax V2 video task body (`POST /v2/video_generation`). Text-only
/// tasks require a concrete ratio; frame tasks accept `adaptive`.
pub fn build_minimax_video_body(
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
    let concrete_ratio = ["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"].contains(&ratio);
    let ratio = if concrete_ratio {
        ratio
    } else if first_frame_uri.is_some() {
        "adaptive"
    } else {
        "16:9"
    };
    json!({
        "model": wire_model,
        "content": content,
        "resolution": minimax_resolution(wire_model, resolution),
        "duration": duration_s.clamp(4, 15),
        "ratio": ratio,
        "generate_audio": true,
    })
}

/// One MiniMax task poll: `Ok(None)` still running, `Ok(Some(url))` done,
/// `Err` failed/cancelled or a malformed success.
pub fn parse_minimax_video_task(data: &Value) -> Result<Option<String>, String> {
    let task = data.get("task").unwrap_or(data);
    let status = task
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    match status.as_str() {
        "succeeded" => {
            let url = task["content"]["url"]
                .as_str()
                .ok_or_else(|| "MiniMax video task succeeded without content.url".to_string())?;
            Ok(Some(url.to_string()))
        }
        "failed" | "cancelled" => Err(format!(
            "MiniMax video task {status}: {}",
            task.get("error").cloned().unwrap_or(Value::Null)
        )),
        _ => Ok(None),
    }
}

async fn poll_minimax_video_task(
    poll_url: &str,
    headers: &[(String, String)],
    timeout_s: u64,
) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(timeout_s), async {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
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
            if let Some(url) = parse_minimax_video_task(&data)? {
                return Ok(url);
            }
        }
    })
    .await
    .map_err(|_| format!("MiniMax video task timed out after {timeout_s}s"))?
}

/// Build a legacy Hailuo V1 task body (`POST /v1/video_generation`). Legacy
/// pricing is per clip: only 6s/10s durations exist, so snap to the nearest.
pub fn build_hailuo_video_body(
    wire_model: &str,
    prompt: &str,
    first_frame_uri: Option<&str>,
    last_frame_uri: Option<&str>,
    resolution: &str,
    duration_s: i64,
) -> Value {
    let requested = resolution.trim().to_ascii_uppercase();
    let is_02 = wire_model.to_ascii_lowercase().contains("hailuo-02");
    let resolution = match requested.as_str() {
        "1080P" => "1080P",
        "512P" if is_02 => "512P",
        _ => "768P",
    };
    let mut body = json!({
        "model": wire_model,
        "prompt": prompt,
        "duration": if duration_s <= 8 { 6 } else { 10 },
        "resolution": resolution,
    });
    if let Some(ff) = first_frame_uri {
        body["first_frame_image"] = json!(ff);
    }
    if let Some(lf) = last_frame_uri {
        body["last_frame_image"] = json!(lf);
    }
    body
}

/// One Hailuo V1 query response: `Ok(Some(file_id))` on Success (the file
/// retrieval step follows), `Err` on Fail, `Ok(None)` while preparing.
pub fn parse_hailuo_query(data: &Value) -> Result<Option<String>, String> {
    let status = data
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    match status.as_str() {
        "success" => {
            let file_id = data
                .get("file_id")
                .map(|value| match value {
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.clone(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            if file_id.is_empty() {
                return Err("MiniMax Hailuo task succeeded without file_id".to_string());
            }
            Ok(Some(file_id))
        }
        "fail" => Err(format!(
            "MiniMax Hailuo task failed: {}",
            data.get("base_resp").cloned().unwrap_or(Value::Null)
        )),
        _ => Ok(None),
    }
}

/// Hailuo V1 file retrieval (`GET /v1/files/retrieve`): the download URL.
pub fn parse_hailuo_file(data: &Value) -> Result<String, String> {
    data["file"]["download_url"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "MiniMax Hailuo file response contained no download_url".to_string())
}

async fn poll_hailuo_video_task(
    host: &str,
    task_id: &str,
    headers: &[(String, String)],
    timeout_s: u64,
) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(timeout_s), async {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let query_url = format!("{host}/v1/query/video_generation?task_id={task_id}");
            let resp = request_bytes(
                "GET",
                &query_url,
                headers,
                None,
                30,
                false,
                TASK_RESPONSE_BYTES,
            )
            .await
            .map_err(|e| e.detail)?;
            let data: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            if let Some(file_id) = parse_hailuo_query(&data)? {
                let retrieve_url = format!("{host}/v1/files/retrieve?file_id={file_id}");
                let file_resp = request_bytes(
                    "GET",
                    &retrieve_url,
                    headers,
                    None,
                    30,
                    false,
                    TASK_RESPONSE_BYTES,
                )
                .await
                .map_err(|e| e.detail)?;
                let file_data: Value =
                    serde_json::from_slice(&file_resp.body).map_err(|e| e.to_string())?;
                return parse_hailuo_file(&file_data);
            }
        }
    })
    .await
    .map_err(|_| format!("MiniMax Hailuo task timed out after {timeout_s}s"))?
}

/// Build an xAI Grok Imagine video body (`POST /v1/videos/generations`).
pub fn build_xai_video_body(
    wire_model: &str,
    prompt: &str,
    first_frame_uri: Option<&str>,
    resolution: &str,
    ratio: &str,
    duration_s: i64,
) -> Value {
    let mut body = json!({
        "model": wire_model,
        "prompt": prompt,
        "duration": duration_s.clamp(1, 15),
        "generate_audio": true,
    });
    match resolution.trim().to_ascii_lowercase().as_str() {
        "1080p" => body["resolution"] = json!("1080p"),
        "720p" => body["resolution"] = json!("720p"),
        "480p" => body["resolution"] = json!("480p"),
        _ => {}
    }
    if [
        "21:9", "16:9", "4:3", "3:2", "1:1", "2:3", "3:4", "9:16", "5:2",
    ]
    .contains(&ratio)
    {
        body["aspect_ratio"] = json!(ratio);
    }
    if let Some(ff) = first_frame_uri {
        body["image"] = json!({"url": ff});
    }
    body
}

/// One xAI poll response: `Ok(None)` pending, `Ok(Some(url))` done.
pub fn parse_xai_video_task(data: &Value) -> Result<Option<String>, String> {
    let status = data
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    match status.as_str() {
        "done" => {
            let url = data["video"]["url"]
                .as_str()
                .ok_or_else(|| "xAI video task done without video.url".to_string())?;
            Ok(Some(url.to_string()))
        }
        "failed" | "expired" => Err(format!(
            "xAI video task {status}: {}",
            data.get("error").cloned().unwrap_or(Value::Null)
        )),
        _ => Ok(None),
    }
}

async fn poll_xai_video_task(
    poll_url: &str,
    headers: &[(String, String)],
    timeout_s: u64,
) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(timeout_s), async {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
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
            if let Some(url) = parse_xai_video_task(&data)? {
                return Ok(url);
            }
        }
    })
    .await
    .map_err(|_| format!("xAI video task timed out after {timeout_s}s"))?
}

/// Legacy `model_name` spellings mapped to the new-API path segments.
pub fn kling_path_model(wire_model: &str) -> &str {
    match wire_model.trim() {
        "kling-v2-6" => "kling-2.6",
        "kling-v2-5-turbo" => "kling-2.5-turbo",
        "kling-v3-omni" => "kling-3.0-omni",
        "kling-v3" => "kling-3.0",
        "kling-video-o1" => "kling-o1",
        other => other,
    }
}

fn kling_duration(wire_model: &str, duration_s: i64) -> i64 {
    let wire = wire_model.to_ascii_lowercase().replace('.', "-");
    if wire.contains("2-6") || wire.contains("2-5") {
        // 2.6 / 2.5 Turbo only offer 5s and 10s.
        if duration_s <= 7 {
            5
        } else {
            10
        }
    } else if wire.contains("kling-o1") {
        duration_s.clamp(3, 10)
    } else if wire.contains("4-0-flash") {
        duration_s.clamp(3, 20)
    } else if wire.contains("4-0") {
        duration_s.clamp(3, 30)
    } else {
        duration_s.clamp(3, 15)
    }
}

fn kling_resolution(resolution: &str) -> &'static str {
    match resolution.trim().to_ascii_lowercase().as_str() {
        "1080p" => "1080p",
        "4k" => "4k",
        _ => "720p",
    }
}

pub fn build_kling_t2v_body(
    wire_model: &str,
    prompt: &str,
    resolution: &str,
    ratio: &str,
    duration_s: i64,
) -> Value {
    let mut settings = json!({
        "resolution": kling_resolution(resolution),
        "duration": kling_duration(wire_model, duration_s),
    });
    if ["21:9", "16:9", "1:1", "9:16", "4:3", "3:4"].contains(&ratio) {
        settings["aspect_ratio"] = json!(ratio);
    }
    json!({
        "prompt": prompt,
        "settings": settings,
        "options": {"watermark_info": {"enabled": false}},
    })
}

pub fn build_kling_i2v_body(
    wire_model: &str,
    prompt: &str,
    first_frame_uri: Option<&str>,
    last_frame_uri: Option<&str>,
    resolution: &str,
    duration_s: i64,
) -> Value {
    let mut contents = vec![json!({"type": "prompt", "text": prompt})];
    if let Some(ff) = first_frame_uri {
        contents.push(json!({"type": "first_frame", "url": ff}));
    }
    if let Some(lf) = last_frame_uri {
        contents.push(json!({"type": "last_frame", "url": lf}));
    }
    json!({
        "contents": contents,
        "settings": {
            "resolution": kling_resolution(resolution),
            "duration": kling_duration(wire_model, duration_s),
        },
        "options": {"watermark_info": {"enabled": false}},
    })
}

/// One Kling poll response (`GET /tasks?task_ids=…`): `Ok(None)` pending,
/// `Ok(Some(url))` done, `Err` failed.
pub fn parse_kling_task(data: &Value) -> Result<Option<String>, String> {
    let items: Vec<&Value> = match data.get("data") {
        Some(Value::Array(rows)) => rows.iter().collect(),
        Some(single @ Value::Object(_)) => vec![single],
        _ => vec![data],
    };
    let Some(item) = items.first() else {
        return Ok(None);
    };
    let status = item
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    match status.as_str() {
        "succeeded" | "succeed" => {
            let outputs = item.get("outputs").and_then(Value::as_array);
            let url = outputs
                .and_then(|rows| {
                    rows.iter()
                        .find(|row| row.get("type").and_then(Value::as_str) == Some("video"))
                        .or_else(|| rows.first())
                })
                .and_then(|row| row.get("url"))
                .and_then(Value::as_str)
                .ok_or_else(|| "Kling task succeeded without a video output url".to_string())?;
            Ok(Some(url.to_string()))
        }
        "failed" => Err(format!("Kling task failed: {item}")),
        _ => Ok(None),
    }
}

async fn poll_kling_video_task(
    base: &str,
    task_id: &str,
    headers: &[(String, String)],
    timeout_s: u64,
) -> Result<String, String> {
    let poll_url = format!("{base}/tasks?task_ids={task_id}");
    tokio::time::timeout(Duration::from_secs(timeout_s), async {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let resp = request_bytes(
                "GET",
                &poll_url,
                headers,
                None,
                30,
                false,
                TASK_RESPONSE_BYTES,
            )
            .await
            .map_err(|e| e.detail)?;
            let data: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            if let Some(url) = parse_kling_task(&data)? {
                return Ok(url);
            }
        }
    })
    .await
    .map_err(|_| format!("Kling task timed out after {timeout_s}s"))?
}

pub fn runway_ratio(ratio: &str) -> &'static str {
    match ratio {
        "9:16" => "720:1280",
        "1:1" => "960:960",
        "4:3" => "1104:832",
        "3:4" => "832:1104",
        "21:9" => "1584:672",
        _ => "1280:720",
    }
}

pub fn build_runway_t2v_body(
    wire_model: &str,
    prompt: &str,
    ratio: &str,
    duration_s: i64,
) -> Value {
    json!({
        "model": wire_model,
        "promptText": prompt,
        "ratio": runway_ratio(ratio),
        "duration": duration_s.clamp(2, 10),
    })
}

pub fn build_runway_i2v_body(
    wire_model: &str,
    prompt: &str,
    first_frame_uri: &str,
    ratio: &str,
    duration_s: i64,
) -> Value {
    json!({
        "model": wire_model,
        "promptImage": first_frame_uri,
        "promptText": prompt,
        "ratio": runway_ratio(ratio),
        "duration": duration_s.clamp(2, 10),
    })
}

/// One Runway poll response (`GET /v1/tasks/{id}`).
pub fn parse_runway_task(data: &Value) -> Result<Option<String>, String> {
    let status = data
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_uppercase();
    match status.as_str() {
        "SUCCEEDED" => {
            let url = data["output"][0]
                .as_str()
                .ok_or_else(|| "Runway task succeeded without an output url".to_string())?;
            Ok(Some(url.to_string()))
        }
        "FAILED" | "CANCELLED" => Err(format!(
            "Runway task {status}: {} ({})",
            data.get("failure").and_then(Value::as_str).unwrap_or(""),
            data.get("failureCode")
                .and_then(Value::as_str)
                .unwrap_or("")
        )),
        _ => Ok(None),
    }
}

async fn poll_runway_video_task(
    poll_url: &str,
    headers: &[(String, String)],
    timeout_s: u64,
) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(timeout_s), async {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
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
            if let Some(url) = parse_runway_task(&data)? {
                return Ok(url);
            }
        }
    })
    .await
    .map_err(|_| format!("Runway task timed out after {timeout_s}s"))?
}

fn pixverse_trace_id() -> String {
    let hex = crate::routes::random_hex(16).unwrap_or_else(|_| "0".repeat(32));
    if hex.len() >= 32 {
        format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    } else {
        hex
    }
}

fn pixverse_headers(api_key: &str, content_type: &str) -> Vec<(String, String)> {
    vec![
        ("Content-Type".to_owned(), content_type.to_owned()),
        ("API-KEY".to_owned(), api_key.to_owned()),
        ("Ai-trace-id".to_owned(), pixverse_trace_id()),
    ]
}

fn pixverse_duration(wire_model: &str, duration_s: i64) -> i64 {
    let wire = wire_model.trim();
    if wire == "v5" {
        if duration_s <= 6 {
            5
        } else {
            8
        }
    } else if wire == "v5.6" || wire == "v5.5" {
        if duration_s <= 5 {
            5
        } else if duration_s <= 8 {
            8
        } else {
            10
        }
    } else {
        duration_s.clamp(1, 15)
    }
}

fn pixverse_quality(resolution: &str) -> &'static str {
    match resolution.trim().to_ascii_lowercase().as_str() {
        "360p" => "360p",
        "540p" => "540p",
        "1080p" | "2k" => "1080p",
        _ => "720p",
    }
}

pub fn build_pixverse_t2v_body(
    wire_model: &str,
    prompt: &str,
    resolution: &str,
    ratio: &str,
    duration_s: i64,
) -> Value {
    let mut body = json!({
        "model": wire_model,
        "prompt": prompt,
        "duration": pixverse_duration(wire_model, duration_s),
        "quality": pixverse_quality(resolution),
        "generate_audio_switch": true,
    });
    if ["21:9", "16:9", "4:3", "3:2", "1:1", "2:3", "3:4", "9:16"].contains(&ratio) {
        body["aspect_ratio"] = json!(ratio);
    }
    body
}

pub fn build_pixverse_i2v_body(
    wire_model: &str,
    prompt: &str,
    img_id: i64,
    resolution: &str,
    duration_s: i64,
) -> Value {
    json!({
        "model": wire_model,
        "prompt": prompt,
        "duration": pixverse_duration(wire_model, duration_s),
        "quality": pixverse_quality(resolution),
        "img_id": img_id,
        "generate_audio_switch": true,
    })
}

pub fn build_pixverse_transition_body(
    wire_model: &str,
    prompt: &str,
    first_frame_img: i64,
    last_frame_img: i64,
    resolution: &str,
    duration_s: i64,
) -> Value {
    json!({
        "model": wire_model,
        "prompt": prompt,
        "duration": pixverse_duration(wire_model, duration_s),
        "quality": pixverse_quality(resolution),
        "first_frame_img": first_frame_img,
        "last_frame_img": last_frame_img,
        "generate_audio_switch": true,
    })
}

fn pixverse_err_code(data: &Value) -> Result<(), String> {
    let code = data.get("ErrCode").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        let msg = data
            .get("ErrMsg")
            .and_then(Value::as_str)
            .unwrap_or("PixVerse request failed");
        return Err(format!("PixVerse error {code}: {msg}"));
    }
    Ok(())
}

/// One PixVerse poll response (`GET /openapi/v2/video/result/{id}`):
/// HTTP 200 with nonzero ErrCode is a failure; status 1 is done.
pub fn parse_pixverse_result(data: &Value) -> Result<Option<String>, String> {
    pixverse_err_code(data)?;
    let resp = data.get("Resp").cloned().unwrap_or(Value::Null);
    let status = resp.get("status").and_then(Value::as_i64).unwrap_or(5);
    match status {
        1 => {
            let url = resp["url"]
                .as_str()
                .ok_or_else(|| "PixVerse task completed without Resp.url".to_string())?;
            Ok(Some(url.to_string()))
        }
        7 => Err("PixVerse task failed content moderation (status 7)".to_string()),
        8 => Err("PixVerse task generation failed (status 8)".to_string()),
        _ => Ok(None),
    }
}

async fn pixverse_upload_image(base: &str, api_key: &str, data_uri: &str) -> Result<i64, String> {
    let (meta, b64) = data_uri
        .split_once(";base64,")
        .ok_or_else(|| "PixVerse upload requires a base64 image data URI".to_string())?;
    let bytes = STANDARD
        .decode(b64)
        .map_err(|e| format!("PixVerse frame is not valid base64: {e}"))?;
    let (mime, ext) = if meta.contains("image/jpeg") || meta.contains("image/jpg") {
        ("image/jpeg", "jpg")
    } else if meta.contains("image/webp") {
        ("image/webp", "webp")
    } else {
        ("image/png", "png")
    };
    let boundary = format!(
        "----tofu{}",
        crate::routes::random_hex(12).unwrap_or_else(|_| "0".repeat(24))
    );
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"frame.{ext}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let headers = pixverse_headers(
        api_key,
        &format!("multipart/form-data; boundary={boundary}"),
    );
    let url = format!("{base}/openapi/v2/image/upload");
    let resp = request_bytes(
        "POST",
        &url,
        &headers,
        Some(body),
        60,
        false,
        TASK_RESPONSE_BYTES,
    )
    .await
    .map_err(|e| format!("PixVerse image upload failed: {}", e.detail))?;
    if resp.status / 100 != 2 {
        return Err(format!(
            "PixVerse image upload returned HTTP {}",
            resp.status
        ));
    }
    let data: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
    pixverse_err_code(&data)?;
    data["Resp"]["img_id"]
        .as_i64()
        .ok_or_else(|| "PixVerse upload returned no img_id".to_string())
}

async fn poll_pixverse_video_task(
    base: &str,
    video_id: &str,
    api_key: &str,
    timeout_s: u64,
) -> Result<String, String> {
    tokio::time::timeout(Duration::from_secs(timeout_s), async {
        loop {
            tokio::time::sleep(Duration::from_secs(4)).await;
            let poll_url = format!("{base}/openapi/v2/video/result/{video_id}");
            let headers = pixverse_headers(api_key, "application/json");
            let resp = request_bytes(
                "GET",
                &poll_url,
                &headers,
                None,
                30,
                false,
                TASK_RESPONSE_BYTES,
            )
            .await
            .map_err(|e| e.detail)?;
            let data: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            if let Some(url) = parse_pixverse_result(&data)? {
                return Ok(url);
            }
        }
    })
    .await
    .map_err(|_| format!("PixVerse task timed out after {timeout_s}s"))?
}

/// DashScope native video routes live under `/api/v1/...` on the same host as
/// a compatible-mode connection (`.../compatible-mode/v1`).
pub fn dashscope_video_base(base_url: &str) -> String {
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

fn dashscope_resolution_tier(resolution: &str) -> &'static str {
    match resolution.trim().to_ascii_lowercase().as_str() {
        "480p" => "480P",
        "1080p" | "2k" | "4k" | "1440p" | "2160p" => "1080P",
        _ => "720P",
    }
}

fn dashscope_size(resolution: &str, ratio: &str) -> &'static str {
    match (dashscope_resolution_tier(resolution), ratio) {
        ("480P", "9:16") => "480*832",
        ("480P", "1:1") => "624*624",
        ("480P", _) => "832*480",
        ("1080P", "9:16") => "1080*1920",
        ("1080P", "1:1") => "1440*1440",
        ("1080P", "4:3") => "1632*1248",
        ("1080P", "3:4") => "1248*1632",
        ("1080P", _) => "1920*1080",
        (_, "9:16") => "720*1280",
        (_, "1:1") => "960*960",
        (_, "4:3") => "1088*832",
        (_, "3:4") => "832*1088",
        _ => "1280*720",
    }
}

fn dashscope_legacy_duration(wire_lower: &str, duration_s: i64) -> i64 {
    if wire_lower.contains("i2v-turbo") {
        duration_s.clamp(3, 5)
    } else if wire_lower.contains("2.5") {
        if duration_s <= 7 {
            5
        } else {
            10
        }
    } else if wire_lower.contains("2.6") {
        duration_s.clamp(2, 15)
    } else {
        5
    }
}

/// Build a DashScope native video-synthesis body. Reference/editing families
/// (r2v, videoedit, vace, animate) need source-media inputs the prompt+frame
/// cinema flow cannot supply and fail here instead of submitting nonsense.
pub fn build_dashscope_video_body(
    wire_model: &str,
    prompt: &str,
    first_frame_uri: Option<&str>,
    last_frame_uri: Option<&str>,
    resolution: &str,
    ratio: &str,
    duration_s: i64,
) -> Result<Value, String> {
    let wire = wire_model.to_ascii_lowercase();
    if wire.contains("r2v")
        || wire.contains("videoedit")
        || wire.contains("vace")
        || wire.contains("animate")
    {
        return Err(format!(
            "DashScope model {wire_model} needs reference/source media inputs that prompt+frame generation does not supply"
        ));
    }
    let tier = dashscope_resolution_tier(resolution);
    if wire.contains("kf2v") {
        let mut input = json!({"prompt": prompt});
        if let Some(ff) = first_frame_uri {
            input["first_frame_url"] = json!(ff);
        }
        if let Some(lf) = last_frame_uri {
            input["last_frame_url"] = json!(lf);
        }
        return Ok(json!({
            "model": wire_model,
            "input": input,
            "parameters": {"resolution": tier, "duration": 5},
        }));
    }
    if wire.starts_with("wan3") {
        let mut input = json!({"prompt": prompt});
        let mut media = Vec::new();
        if let Some(ff) = first_frame_uri {
            media.push(json!({"type": "first_frame", "url": ff}));
        }
        if let Some(lf) = last_frame_uri {
            media.push(json!({"type": "last_frame", "url": lf}));
        }
        if !media.is_empty() {
            input["media"] = json!(media);
        }
        let ratio = if ["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"].contains(&ratio) {
            ratio
        } else {
            "adaptive"
        };
        return Ok(json!({
            "model": wire_model,
            "input": input,
            "parameters": {
                "resolution": tier,
                "ratio": ratio,
                "duration": duration_s.clamp(2, 30),
                "audio": true,
            },
        }));
    }
    if wire.starts_with("wan2.7") {
        if first_frame_uri.is_some() {
            let mut media = Vec::new();
            if let Some(ff) = first_frame_uri {
                media.push(json!({"type": "first_frame", "url": ff}));
            }
            if let Some(lf) = last_frame_uri {
                media.push(json!({"type": "last_frame", "url": lf}));
            }
            return Ok(json!({
                "model": wire_model,
                "input": {"prompt": prompt, "media": media},
                "parameters": {
                    "resolution": tier,
                    "duration": duration_s.clamp(2, 15),
                },
            }));
        }
        let ratio = if ["16:9", "9:16", "1:1", "4:3", "3:4"].contains(&ratio) {
            ratio
        } else {
            "16:9"
        };
        return Ok(json!({
            "model": wire_model,
            "input": {"prompt": prompt},
            "parameters": {
                "resolution": tier,
                "ratio": ratio,
                "duration": duration_s.clamp(2, 15),
            },
        }));
    }
    // Legacy Wan 2.6/2.5/2.2/2.1 protocol.
    let duration = dashscope_legacy_duration(&wire, duration_s);
    if let Some(ff) = first_frame_uri {
        let mut parameters = json!({
            "resolution": tier,
            "duration": duration,
        });
        if wire.contains("i2v-flash") {
            parameters["audio"] = json!(true);
        }
        return Ok(json!({
            "model": wire_model,
            "input": {"prompt": prompt, "img_url": ff},
            "parameters": parameters,
        }));
    }
    Ok(json!({
        "model": wire_model,
        "input": {"prompt": prompt},
        "parameters": {
            "size": dashscope_size(resolution, ratio),
            "duration": duration,
        },
    }))
}

/// One DashScope poll response (`GET /api/v1/tasks/{id}`).
pub fn parse_dashscope_task(data: &Value) -> Result<Option<String>, String> {
    let output = data.get("output").cloned().unwrap_or(Value::Null);
    let status = output
        .get("task_status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_uppercase();
    match status.as_str() {
        "SUCCEEDED" => {
            let url = output["video_url"]
                .as_str()
                .ok_or_else(|| "DashScope task succeeded without output.video_url".to_string())?;
            Ok(Some(url.to_string()))
        }
        "FAILED" | "CANCELED" | "UNKNOWN" => Err(format!(
            "DashScope task {status}: {} {}",
            output.get("code").and_then(Value::as_str).unwrap_or(""),
            output.get("message").and_then(Value::as_str).unwrap_or("")
        )),
        _ => Ok(None),
    }
}

async fn poll_dashscope_video_task(
    host: &str,
    task_id: &str,
    headers: &[(String, String)],
    timeout_s: u64,
) -> Result<String, String> {
    let poll_url = format!("{host}/tasks/{task_id}");
    tokio::time::timeout(Duration::from_secs(timeout_s), async {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let resp = request_bytes(
                "GET",
                &poll_url,
                headers,
                None,
                30,
                false,
                TASK_RESPONSE_BYTES,
            )
            .await
            .map_err(|e| e.detail)?;
            let data: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            if let Some(url) = parse_dashscope_task(&data)? {
                return Ok(url);
            }
        }
    })
    .await
    .map_err(|_| format!("DashScope task timed out after {timeout_s}s"))?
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
        MediaProviderFlavor::MiniMax => {
            return Err(
                "MiniMax image generation has no adapter in this media pipeline".to_string(),
            )
        }
        MediaProviderFlavor::XaiVideo => {
            return Err(
                "xAI video models are not an image adapter in this media pipeline".to_string(),
            )
        }
        MediaProviderFlavor::KlingVideo => {
            return Err(
                "Kling video models are not an image adapter in this media pipeline".to_string(),
            )
        }
        MediaProviderFlavor::RunwayVideo => {
            return Err(
                "Runway video models are not an image adapter in this media pipeline".to_string(),
            )
        }
        MediaProviderFlavor::PixVerseVideo => {
            return Err(
                "PixVerse video models are not an image adapter in this media pipeline".to_string(),
            )
        }
        MediaProviderFlavor::DashScopeVideo => {
            return Err(
                "DashScope video models are not an image adapter in this media pipeline"
                    .to_string(),
            )
        }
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
        MediaProviderFlavor::MiniMax => {
            let host = minimax_video_host(&base);
            // Legacy Hailuo models speak the V1 task protocol; H3 speaks V2.
            if target.wire_model.to_ascii_lowercase().contains("hailuo") {
                let submit_url = format!("{host}/v1/video_generation");
                let body = build_hailuo_video_body(
                    &target.wire_model,
                    prompt,
                    first_frame_uri.as_deref(),
                    last_frame_uri.as_deref(),
                    resolution,
                    duration_s,
                );
                let resp = post_json(&submit_url, &headers, &body, 60, TASK_RESPONSE_BYTES).await?;
                let sub: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
                let tid = sub
                    .get("task_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "MiniMax Hailuo submit returned no task_id".to_string())?
                    .to_string();
                let vurl = poll_hailuo_video_task(&host, &tid, &headers, timeout_s).await?;
                (vurl, tid)
            } else {
                let submit_url = format!("{host}/v2/video_generation");
                let body = build_minimax_video_body(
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
                let tid = sub
                    .get("task_id")
                    .and_then(Value::as_str)
                    .or_else(|| sub["task"]["id"].as_str())
                    .ok_or_else(|| "MiniMax video submit returned no task_id".to_string())?
                    .to_string();
                let poll_url = format!("{host}/v2/query/video_generation/{tid}");
                let vurl = poll_minimax_video_task(&poll_url, &headers, timeout_s).await?;
                (vurl, tid)
            }
        }
        MediaProviderFlavor::XaiVideo => {
            let submit_url = format!("{base}/videos/generations");
            let body = build_xai_video_body(
                &target.wire_model,
                prompt,
                first_frame_uri.as_deref(),
                resolution,
                ratio,
                duration_s,
            );
            let resp = post_json(&submit_url, &headers, &body, 60, TASK_RESPONSE_BYTES).await?;
            let sub: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            let tid = sub
                .get("request_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "xAI video submit returned no request_id".to_string())?
                .to_string();
            let poll_url = format!("{base}/videos/{tid}");
            let vurl = poll_xai_video_task(&poll_url, &headers, timeout_s).await?;
            (vurl, tid)
        }
        MediaProviderFlavor::KlingVideo => {
            let path_model = kling_path_model(&target.wire_model);
            let (submit_url, body) = if first_frame_uri.is_some() {
                (
                    format!("{base}/image-to-video/{path_model}"),
                    build_kling_i2v_body(
                        &target.wire_model,
                        prompt,
                        first_frame_uri.as_deref(),
                        last_frame_uri.as_deref(),
                        resolution,
                        duration_s,
                    ),
                )
            } else {
                (
                    format!("{base}/text-to-video/{path_model}"),
                    build_kling_t2v_body(&target.wire_model, prompt, resolution, ratio, duration_s),
                )
            };
            let resp = post_json(&submit_url, &headers, &body, 60, TASK_RESPONSE_BYTES).await?;
            let sub: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            let tid = sub["data"]["id"]
                .as_str()
                .ok_or_else(|| "Kling submit returned no task id".to_string())?
                .to_string();
            let vurl = poll_kling_video_task(&base, &tid, &headers, timeout_s).await?;
            (vurl, tid)
        }
        MediaProviderFlavor::RunwayVideo => {
            let wire_lower = target.wire_model.to_ascii_lowercase();
            if wire_lower == "aleph2" || wire_lower == "act_two" {
                return Err(
                    "Runway Aleph/Act-Two require a source or reference video, which prompt+frame generation does not supply"
                        .to_string(),
                );
            }
            let mut headers = bearer_headers(&target);
            headers.push(("X-Runway-Version".to_owned(), "2024-11-06".to_owned()));
            let (submit_url, body) = if let Some(ff) = &first_frame_uri {
                (
                    format!("{base}/image_to_video"),
                    build_runway_i2v_body(&target.wire_model, prompt, ff, ratio, duration_s),
                )
            } else if wire_lower == "gen4_turbo" {
                return Err(
                    "Runway Gen-4 Turbo is image-to-video only on Runway Dev; supply a first frame"
                        .to_string(),
                );
            } else {
                (
                    format!("{base}/text_to_video"),
                    build_runway_t2v_body(&target.wire_model, prompt, ratio, duration_s),
                )
            };
            let resp = post_json(&submit_url, &headers, &body, 60, TASK_RESPONSE_BYTES).await?;
            let sub: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            let tid = sub["id"]
                .as_str()
                .ok_or_else(|| "Runway submit returned no task id".to_string())?
                .to_string();
            let poll_url = format!("{base}/tasks/{tid}");
            let vurl = poll_runway_video_task(&poll_url, &headers, timeout_s).await?;
            (vurl, tid)
        }
        MediaProviderFlavor::PixVerseVideo => {
            let api_key = target.api_key.clone();
            if last_frame_uri.is_some() && target.wire_model.trim() == "v6-max" {
                return Err(
                    "PixVerse V6 Max does not support first-and-last-frame generation".to_string(),
                );
            }
            let first_img_id = match &first_frame_uri {
                Some(uri) => Some(pixverse_upload_image(&base, &api_key, uri).await?),
                None => None,
            };
            let last_img_id = match &last_frame_uri {
                Some(uri) => Some(pixverse_upload_image(&base, &api_key, uri).await?),
                None => None,
            };
            let (path, body) = match (first_img_id, last_img_id) {
                (Some(first), Some(last)) => (
                    "/openapi/v2/video/transition/generate",
                    build_pixverse_transition_body(
                        &target.wire_model,
                        prompt,
                        first,
                        last,
                        resolution,
                        duration_s,
                    ),
                ),
                (Some(first), None) => (
                    "/openapi/v2/video/img/generate",
                    build_pixverse_i2v_body(
                        &target.wire_model,
                        prompt,
                        first,
                        resolution,
                        duration_s,
                    ),
                ),
                _ => (
                    "/openapi/v2/video/text/generate",
                    build_pixverse_t2v_body(
                        &target.wire_model,
                        prompt,
                        resolution,
                        ratio,
                        duration_s,
                    ),
                ),
            };
            let submit_url = format!("{base}{path}");
            let headers = pixverse_headers(&api_key, "application/json");
            let resp = post_json(&submit_url, &headers, &body, 60, TASK_RESPONSE_BYTES).await?;
            let sub: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            pixverse_err_code(&sub)?;
            let tid = sub["Resp"]["video_id"].to_string();
            if tid == "null" || tid.is_empty() {
                return Err("PixVerse submit returned no video_id".to_string());
            }
            let vurl = poll_pixverse_video_task(&base, &tid, &api_key, timeout_s).await?;
            (vurl, tid)
        }
        MediaProviderFlavor::DashScopeVideo => {
            let host = dashscope_video_base(&base);
            let body = build_dashscope_video_body(
                &target.wire_model,
                prompt,
                first_frame_uri.as_deref(),
                last_frame_uri.as_deref(),
                resolution,
                ratio,
                duration_s,
            )?;
            let path = if target.wire_model.to_ascii_lowercase().contains("kf2v") {
                "services/aigc/image2video/video-synthesis"
            } else {
                "services/aigc/video-generation/video-synthesis"
            };
            let submit_url = format!("{host}/{path}");
            let mut headers = bearer_headers(&target);
            headers.push(("X-DashScope-Async".to_owned(), "enable".to_owned()));
            let resp = post_json(&submit_url, &headers, &body, 60, TASK_RESPONSE_BYTES).await?;
            let sub: Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
            let tid = sub["output"]["task_id"]
                .as_str()
                .ok_or_else(|| "DashScope submit returned no output.task_id".to_string())?
                .to_string();
            let poll_headers = bearer_headers(&target);
            let vurl = poll_dashscope_video_task(&host, &tid, &poll_headers, timeout_s).await?;
            (vurl, tid)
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
        MediaProviderFlavor::MiniMax => {
            return Err(
                "MiniMax audio-stem generation has no adapter in this media pipeline".to_string(),
            )
        }
        MediaProviderFlavor::XaiVideo => {
            return Err(
                "xAI video models are not an audio adapter in this media pipeline".to_string(),
            )
        }
        MediaProviderFlavor::KlingVideo => {
            return Err(
                "Kling video models are not an audio adapter in this media pipeline".to_string(),
            )
        }
        MediaProviderFlavor::RunwayVideo => {
            return Err(
                "Runway video models are not an audio adapter in this media pipeline".to_string(),
            )
        }
        MediaProviderFlavor::PixVerseVideo => {
            return Err(
                "PixVerse video models are not an audio adapter in this media pipeline".to_string(),
            )
        }
        MediaProviderFlavor::DashScopeVideo => {
            return Err(
                "DashScope video models are not an audio adapter in this media pipeline"
                    .to_string(),
            )
        }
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
        assert_eq!(i2v["generate_audio"], true);
        assert_eq!(i2v["duration"], 5);
        let long25 = build_ark_seedance_body(
            "doubao-seedance-2-5-260628",
            "p",
            None,
            None,
            "720p",
            "16:9",
            20,
        );
        assert_eq!(long25["duration"], 20);
        let long20 = build_ark_seedance_body(
            "doubao-seedance-2-0-260128",
            "p",
            None,
            None,
            "720p",
            "16:9",
            20,
        );
        assert_eq!(long20["duration"], 15);
        assert_eq!(i2v["content"][1]["role"], "first_frame");
        assert_eq!(i2v["content"][2]["role"], "last_frame");
    }

    #[test]
    fn flavor_detection_uses_bare_wire_and_relay_host_wins() {
        // Namespaced relay wires match on the bare segment.
        assert_eq!(
            detect_provider_flavor("https://relay.example/v1", "klingai/kling-4.0", "custom"),
            MediaProviderFlavor::KlingVideo
        );
        assert_eq!(
            detect_provider_flavor("https://relay.example/v1", "runway/gen4.5", "custom"),
            MediaProviderFlavor::RunwayVideo
        );
        assert_eq!(
            detect_provider_flavor("https://relay.example/v1", "alibaba/wan3.0-video", "custom"),
            MediaProviderFlavor::DashScopeVideo
        );
        // OpenRouter's host protocol wins over a native model flavor.
        assert_eq!(
            detect_provider_flavor(
                "https://openrouter.ai/api/v1",
                "x-ai/grok-imagine-video",
                "openrouter"
            ),
            MediaProviderFlavor::OpenRouter
        );
        // xAI native flavor needs the xAI host/provider identity.
        assert_eq!(
            detect_provider_flavor("https://api.x.ai/v1", "grok-imagine-video", "xai"),
            MediaProviderFlavor::XaiVideo
        );
        assert_eq!(
            detect_provider_flavor("https://relay.example/v1", "grok-imagine-video", "custom"),
            MediaProviderFlavor::OpenAiCompat
        );
        // "ark" substring inside an unrelated provider id is not Ark.
        assert_eq!(
            detect_provider_flavor("https://relay.example/v1", "some-model", "marketscope"),
            MediaProviderFlavor::OpenAiCompat
        );
        assert_eq!(
            detect_provider_flavor(
                "https://relay.example/v1",
                "doubao-seedream-4.0",
                "ark_coding_plan"
            ),
            MediaProviderFlavor::VolcengineArk
        );
        // Generic bare PixVerse-style ids from arbitrary providers do
        // not hijack the PixVerse flavor; the distinctive wire does.
        assert_eq!(
            detect_provider_flavor("https://relay.example/v1", "v6", "custom"),
            MediaProviderFlavor::OpenAiCompat
        );
        assert_eq!(
            detect_provider_flavor("https://relay.example/v1", "pixverse/v6-max", "custom"),
            MediaProviderFlavor::PixVerseVideo
        );
    }

    #[test]
    fn minimax_flavor_host_and_payloads_match_v2_contract() {
        assert_eq!(
            detect_provider_flavor("https://api.minimax.io/v1", "MiniMax-H3", "minimax"),
            MediaProviderFlavor::MiniMax
        );
        assert_eq!(
            detect_provider_flavor("https://api.minimax.cn/v1", "MiniMax-H3-Lite", "custom"),
            MediaProviderFlavor::MiniMax
        );
        assert_eq!(
            minimax_video_host("https://api.minimax.io/v1/"),
            "https://api.minimax.io"
        );

        // Text-only: 720p cinema default maps to 768P and adaptive becomes the
        // concrete 16:9 the V2 API requires for t2v.
        let t2v =
            build_minimax_video_body("MiniMax-H3", "a boat", None, None, "720p", "adaptive", 20);
        assert_eq!(t2v["resolution"], "768P");
        assert_eq!(t2v["ratio"], "16:9");
        assert_eq!(t2v["duration"], 15);
        assert_eq!(t2v["generate_audio"], true);

        // Lite has no 2K; frame tasks keep the adaptive ratio.
        let i2v = build_minimax_video_body(
            "MiniMax-H3-Lite",
            "move closer",
            Some("data:image/png;base64,FIRST"),
            Some("data:image/png;base64,LAST"),
            "2K",
            "adaptive",
            5,
        );
        assert_eq!(i2v["resolution"], "768P");
        assert_eq!(i2v["ratio"], "adaptive");
        assert_eq!(i2v["content"][1]["role"], "first_frame");
        assert_eq!(i2v["content"][2]["role"], "last_frame");

        let running = json!({"task": {"id": "1", "status": "running"}});
        assert_eq!(parse_minimax_video_task(&running).unwrap(), None);
        let done = json!({"task": {"id": "1", "status": "succeeded", "content": {"url": "https://cdn.example.com/v.mp4"}}});
        assert_eq!(
            parse_minimax_video_task(&done).unwrap(),
            Some("https://cdn.example.com/v.mp4".to_string())
        );
        let failed = json!({"task": {"id": "1", "status": "failed", "error": {"code": "1026", "message": "sensitive"}}});
        assert!(parse_minimax_video_task(&failed)
            .unwrap_err()
            .contains("1026"));
    }

    #[test]
    fn hailuo_v1_and_xai_video_payloads_match_official_shapes() {
        assert_eq!(
            detect_provider_flavor("https://api.minimax.io/v1", "MiniMax-Hailuo-02", "minimax"),
            MediaProviderFlavor::MiniMax
        );
        let legacy = build_hailuo_video_body(
            "MiniMax-Hailuo-02",
            "waves",
            Some("data:image/png;base64,FIRST"),
            None,
            "1080p",
            12,
        );
        assert_eq!(legacy["duration"], 10);
        assert_eq!(legacy["resolution"], "1080P");
        assert_eq!(legacy["first_frame_image"], "data:image/png;base64,FIRST");
        let fast = build_hailuo_video_body(
            "MiniMax-Hailuo-2.3-Fast",
            "waves",
            Some("x"),
            None,
            "512p",
            3,
        );
        assert_eq!(fast["duration"], 6);
        assert_eq!(fast["resolution"], "768P");

        let processing = json!({"task_id": "1", "status": "Processing"});
        assert_eq!(parse_hailuo_query(&processing).unwrap(), None);
        let success = json!({"task_id": "1", "status": "Success", "file_id": 4242});
        assert_eq!(
            parse_hailuo_query(&success).unwrap(),
            Some("4242".to_string())
        );
        let fail = json!({"task_id": "1", "status": "Fail", "base_resp": {"status_msg": "bad"}});
        assert!(parse_hailuo_query(&fail).unwrap_err().contains("bad"));
        let file =
            json!({"file": {"file_id": 4242, "download_url": "https://cdn.example.com/v.mp4"}});
        assert_eq!(
            parse_hailuo_file(&file).unwrap(),
            "https://cdn.example.com/v.mp4"
        );

        assert_eq!(
            detect_provider_flavor("https://api.x.ai/v1", "grok-imagine-video-1.5", "xai"),
            MediaProviderFlavor::XaiVideo
        );
        let xai = build_xai_video_body(
            "grok-imagine-video-1.5",
            "boat",
            Some("data:image/png;base64,FIRST"),
            "720p",
            "16:9",
            20,
        );
        assert_eq!(xai["duration"], 15);
        assert_eq!(xai["resolution"], "720p");
        assert_eq!(xai["aspect_ratio"], "16:9");
        assert_eq!(xai["image"]["url"], "data:image/png;base64,FIRST");
        let pending = json!({"status": "pending"});
        assert_eq!(parse_xai_video_task(&pending).unwrap(), None);
        let done = json!({"status": "done", "video": {"url": "https://vidgen.example.com/v.mp4"}});
        assert_eq!(
            parse_xai_video_task(&done).unwrap(),
            Some("https://vidgen.example.com/v.mp4".to_string())
        );
    }

    #[test]
    fn kling_payloads_and_poll_parse_match_new_api() {
        assert_eq!(
            detect_provider_flavor("https://api-singapore.klingai.com", "kling-4.0", "klingai"),
            MediaProviderFlavor::KlingVideo
        );
        assert_eq!(kling_path_model("kling-v2-6"), "kling-2.6");
        assert_eq!(kling_path_model("kling-video-o1"), "kling-o1");

        let t2v = build_kling_t2v_body("kling-4.0", "a boat", "1080p", "16:9", 20);
        assert_eq!(t2v["settings"]["resolution"], "1080p");
        assert_eq!(t2v["settings"]["aspect_ratio"], "16:9");
        assert_eq!(t2v["settings"]["duration"], 20);
        assert_eq!(t2v["options"]["watermark_info"]["enabled"], false);

        let i2v = build_kling_i2v_body(
            "kling-2.6",
            "move",
            Some("data:image/png;base64,FIRST"),
            Some("data:image/png;base64,LAST"),
            "1080p",
            8,
        );
        assert_eq!(i2v["contents"][0]["type"], "prompt");
        assert_eq!(i2v["contents"][1]["type"], "first_frame");
        assert_eq!(i2v["contents"][2]["type"], "last_frame");
        assert_eq!(i2v["settings"]["duration"], 10);

        let running = json!({"code": 0, "data": [{"id": "t1", "status": "processing"}]});
        assert_eq!(parse_kling_task(&running).unwrap(), None);
        let done = json!({"code": 0, "data": [{"id": "t1", "status": "succeeded", "outputs": [{"type": "video", "url": "https://cdn.example.com/v.mp4"}]}]});
        assert_eq!(
            parse_kling_task(&done).unwrap(),
            Some("https://cdn.example.com/v.mp4".to_string())
        );
        let failed = json!({"code": 0, "data": [{"id": "t1", "status": "failed"}]});
        assert!(parse_kling_task(&failed).is_err());
    }

    #[test]
    fn runway_and_pixverse_payloads_match_official_shapes() {
        assert_eq!(
            detect_provider_flavor("https://api.dev.runwayml.com/v1", "gen4.5", "runway"),
            MediaProviderFlavor::RunwayVideo
        );
        let t2v = build_runway_t2v_body("gen4.5", "waves", "9:16", 20);
        assert_eq!(t2v["ratio"], "720:1280");
        assert_eq!(t2v["duration"], 10);
        let i2v = build_runway_i2v_body(
            "gen4_turbo",
            "move",
            "data:image/png;base64,FIRST",
            "21:9",
            5,
        );
        assert_eq!(i2v["ratio"], "1584:672");
        assert_eq!(i2v["promptImage"], "data:image/png;base64,FIRST");
        let running = json!({"id": "t1", "status": "RUNNING"});
        assert_eq!(parse_runway_task(&running).unwrap(), None);
        let done =
            json!({"id": "t1", "status": "SUCCEEDED", "output": ["https://cdn.example.com/v.mp4"]});
        assert_eq!(
            parse_runway_task(&done).unwrap(),
            Some("https://cdn.example.com/v.mp4".to_string())
        );
        let failed = json!({"id": "t1", "status": "FAILED", "failure": "bad prompt", "failureCode": "bad_prompt"});
        assert!(parse_runway_task(&failed)
            .unwrap_err()
            .contains("bad_prompt"));

        assert_eq!(
            detect_provider_flavor("https://app-api.pixverse.ai", "v6", "pixverse"),
            MediaProviderFlavor::PixVerseVideo
        );
        let t2v = build_pixverse_t2v_body("v6", "boat", "1080p", "16:9", 20);
        assert_eq!(t2v["quality"], "1080p");
        assert_eq!(t2v["duration"], 15);
        assert_eq!(t2v["generate_audio_switch"], true);
        let legacy = build_pixverse_t2v_body("v5", "boat", "720p", "16:9", 20);
        assert_eq!(legacy["duration"], 8);
        let i2v = build_pixverse_i2v_body("c1", "move", 4242, "540p", 5);
        assert_eq!(i2v["img_id"], 4242);
        let transition = build_pixverse_transition_body("v6", "morph", 1, 2, "720p", 5);
        assert_eq!(transition["first_frame_img"], 1);
        assert_eq!(transition["last_frame_img"], 2);
        assert_eq!(pixverse_trace_id().len(), 36);

        let generating = json!({"ErrCode": 0, "Resp": {"status": 5}});
        assert_eq!(parse_pixverse_result(&generating).unwrap(), None);
        let done =
            json!({"ErrCode": 0, "Resp": {"status": 1, "url": "https://cdn.example.com/v.mp4"}});
        assert_eq!(
            parse_pixverse_result(&done).unwrap(),
            Some("https://cdn.example.com/v.mp4".to_string())
        );
        let moderated = json!({"ErrCode": 0, "Resp": {"status": 7}});
        assert!(parse_pixverse_result(&moderated).is_err());
        let biz_fail = json!({"ErrCode": 500, "ErrMsg": "insufficient credits"});
        assert!(parse_pixverse_result(&biz_fail)
            .unwrap_err()
            .contains("insufficient credits"));
    }

    #[test]
    fn dashscope_video_payloads_match_official_shapes() {
        assert_eq!(
            dashscope_video_base(
                "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1"
            ),
            "https://token-plan.cn-beijing.maas.aliyuncs.com/api/v1"
        );
        assert_eq!(
            dashscope_video_base("https://dashscope.aliyuncs.com/compatible-mode/v1"),
            "https://dashscope.aliyuncs.com/api/v1"
        );
        assert_eq!(
            dashscope_video_base("https://ws.cn-beijing.maas.aliyuncs.com"),
            "https://ws.cn-beijing.maas.aliyuncs.com/api/v1"
        );
        assert_eq!(
            detect_provider_flavor(
                "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
                "wan3.0-video",
                "bailian_token_plan"
            ),
            MediaProviderFlavor::DashScopeVideo
        );

        let wan3 = build_dashscope_video_body(
            "wan3.0-video",
            "waves",
            Some("data:image/png;base64,FIRST"),
            None,
            "720p",
            "16:9",
            20,
        )
        .unwrap();
        assert_eq!(wan3["input"]["media"][0]["type"], "first_frame");
        assert_eq!(wan3["parameters"]["resolution"], "720P");
        assert_eq!(wan3["parameters"]["duration"], 20);
        assert_eq!(wan3["parameters"]["audio"], true);

        let t2v27 =
            build_dashscope_video_body("wan2.7-t2v", "boat", None, None, "1080p", "adaptive", 20)
                .unwrap();
        assert_eq!(t2v27["parameters"]["resolution"], "1080P");
        assert_eq!(t2v27["parameters"]["ratio"], "16:9");
        assert_eq!(t2v27["parameters"]["duration"], 15);

        let legacy =
            build_dashscope_video_body("wan2.6-t2v", "boat", None, None, "720p", "9:16", 5)
                .unwrap();
        assert_eq!(legacy["parameters"]["size"], "720*1280");

        let kf2v = build_dashscope_video_body(
            "wan2.2-kf2v-flash",
            "morph",
            Some("data:image/png;base64,FIRST"),
            Some("data:image/png;base64,LAST"),
            "720p",
            "16:9",
            12,
        )
        .unwrap();
        assert_eq!(
            kf2v["input"]["first_frame_url"],
            "data:image/png;base64,FIRST"
        );
        assert_eq!(
            kf2v["input"]["last_frame_url"],
            "data:image/png;base64,LAST"
        );
        assert_eq!(kf2v["parameters"]["duration"], 5);

        assert!(
            build_dashscope_video_body("wan2.7-r2v", "x", None, None, "720p", "16:9", 5).is_err()
        );
        assert!(
            build_dashscope_video_body("wan2.7-videoedit", "x", None, None, "720p", "16:9", 5)
                .is_err()
        );

        let running = json!({"output": {"task_status": "RUNNING"}});
        assert_eq!(parse_dashscope_task(&running).unwrap(), None);
        let done = json!({"output": {"task_status": "SUCCEEDED", "video_url": "https://cdn.example.com/v.mp4"}});
        assert_eq!(
            parse_dashscope_task(&done).unwrap(),
            Some("https://cdn.example.com/v.mp4".to_string())
        );
        let failed = json!({"output": {"task_status": "FAILED", "code": "InvalidParameter", "message": "bad size"}});
        assert!(parse_dashscope_task(&failed)
            .unwrap_err()
            .contains("bad size"));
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
