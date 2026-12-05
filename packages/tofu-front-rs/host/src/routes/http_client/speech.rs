//! WAV speech calls through an already-authorized owner model target.

use super::{post_bytes_until_stopped, request_bytes, ResolvedProviderTarget};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use tofu_model_routing::{
    inference::validate_media_pricing, registration::media_pricing_unit_issues,
};

const SPEECH_REQUEST_SECONDS: u64 = 180;
const SPEECH_WAV_BYTES: usize = 32 * 1024 * 1024;

pub(super) fn permits_free_speech(model: &Value) -> bool {
    let pricing = model
        .get("media_pricing")
        .or_else(|| model.get("official_media_pricing"));
    let Some(pricing) = pricing else {
        return true;
    };
    let Ok(pricing) = validate_media_pricing(pricing, "media_pricing") else {
        return false;
    };
    let speech = BTreeSet::from(["tts".to_owned()]);
    media_pricing_unit_issues(Some(&pricing), &speech).is_empty()
        && pricing["rates"].as_array().is_some_and(|rates| {
            rates
                .iter()
                .all(|rate| rate["price"].as_f64() == Some(0.0) && rate["estimated"] != true)
        })
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_speech_requires_every_declared_media_rate_to_be_exact_zero() {
        assert!(permits_free_speech(&json!({"capabilities":["tts"]})));
        for (unit, amount, estimated, allowed) in [
            ("per_second", 0.0, false, true),
            ("per_million_characters", 0.0, false, true),
            ("per_million_characters", 8.0, false, false),
            ("per_second", 0.1, false, false),
            ("per_second", 0.0, true, false),
            ("per_image", 0.0, false, false),
            ("unknown", 0.0, false, false),
        ] {
            let model = json!({"media_pricing":{"currency":"USD","rates":[
                {"unit":unit,"price":amount,"estimated":estimated}
            ]}});
            assert_eq!(permits_free_speech(&model), allowed, "{model}");
        }
        assert!(!permits_free_speech(&json!({"media_pricing":null})));
        let official = json!({"official_media_pricing":{"currency":"USD","rates":[
            {"unit":"per_second","price":0.25}
        ]}});
        assert!(!permits_free_speech(&official));
    }
}
