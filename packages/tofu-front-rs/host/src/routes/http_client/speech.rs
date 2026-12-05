//! WAV speech calls through an already-authorized owner model target.

use super::{post_bytes_until_stopped, request_bytes, ResolvedProviderTarget};
use serde_json::json;

const SPEECH_REQUEST_SECONDS: u64 = 180;
const SPEECH_WAV_BYTES: usize = 32 * 1024 * 1024;

pub(in crate::routes) async fn request_wav_speech(
    target: &ResolvedProviderTarget,
    text: &str,
    voice: &str,
    speed: Option<f64>,
    stop: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> Result<Option<Vec<u8>>, String> {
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
    for (name, value) in &target.extra_headers {
        headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        headers.push((name.clone(), value.clone()));
    }
    let mut payload = json!({
        "model":target.wire_model, "input":text,
        "voice": if voice.is_empty() { "alloy" } else { voice },
        "response_format":"wav",
    });
    if let Some(speed) = speed.filter(|speed| speed.is_finite() && *speed > 0.0) {
        payload["speed"] = json!(speed);
    }
    let body = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
    let response = match stop {
        Some(stop) => {
            post_bytes_until_stopped(
                &endpoint,
                &headers,
                body,
                SPEECH_REQUEST_SECONDS,
                SPEECH_WAV_BYTES,
                stop,
            )
            .await
        }
        None => request_bytes(
            "POST",
            &endpoint,
            &headers,
            Some(body),
            SPEECH_REQUEST_SECONDS,
            false,
            SPEECH_WAV_BYTES,
        )
        .await
        .map(Some),
    }
    .map_err(|error| error.detail)?;
    let Some(response) = response else {
        return Ok(None);
    };
    if response.status != 200
        || !response.body.starts_with(b"RIFF")
        || response.body.get(8..12) != Some(b"WAVE")
    {
        return Err("Speech provider did not return WAV audio".to_owned());
    }
    Ok(Some(response.body))
}
