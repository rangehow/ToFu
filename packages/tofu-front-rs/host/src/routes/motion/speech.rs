//! Motion narration over the owner's exact speech route and shared HTTP client.

use crate::routes::http_client::{request_bytes, resolve_owner_provider_target};
use crate::routes::NativeRoutes;
use serde_json::json;

const SPEECH_REQUEST_SECONDS: u64 = 180;
const SPEECH_WAV_BYTES: usize = 32 * 1024 * 1024;

pub async fn synthesize_motion_speech(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    text: &str,
    voice: &str,
    speed: Option<f64>,
) -> Option<Vec<u8>> {
    let mut target = None;
    for capability in ["tts", "audio_speech", "speech"] {
        if let Ok(resolved) =
            resolve_owner_provider_target(routes, owner, tenant, None, None, capability).await
        {
            target = Some(resolved);
            break;
        }
    }
    let target = target?;
    let base = target.base_url.trim_end_matches('/');
    let endpoint = if base.ends_with("/audio/speech") {
        base.to_owned()
    } else {
        format!("{base}/audio/speech")
    };
    let mut headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    if !target.api_key.is_empty() {
        headers.push((
            "Authorization".to_owned(),
            format!("Bearer {}", target.api_key),
        ));
    }
    for (name, value) in target.extra_headers {
        headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(&name));
        headers.push((name, value));
    }
    let mut payload = json!({
        "model":target.wire_model, "input":text,
        "voice": if voice.is_empty() { "alloy" } else { voice },
        "response_format":"wav",
    });
    if let Some(speed) = speed.filter(|speed| speed.is_finite() && *speed > 0.0) {
        payload["speed"] = json!(speed);
    }
    let response = request_bytes(
        "POST",
        &endpoint,
        &headers,
        Some(serde_json::to_vec(&payload).ok()?),
        SPEECH_REQUEST_SECONDS,
        false,
        SPEECH_WAV_BYTES,
    )
    .await
    .ok()?;
    (response.status == 200
        && response.body.starts_with(b"RIFF")
        && response.body.get(8..12) == Some(b"WAVE"))
    .then_some(response.body)
}
