//! Motion narration over the owner's exact speech route and shared HTTP client.

use crate::routes::http_client::{request_wav_speech, resolve_owner_provider_target};
use crate::routes::NativeRoutes;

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
    request_wav_speech(&target?, text, voice, speed, None)
        .await
        .ok()
        .flatten()
}
