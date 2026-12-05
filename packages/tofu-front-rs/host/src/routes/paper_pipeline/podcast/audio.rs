//! Request owned speech and install a complete PCM Podcast artifact before its storage receipt.

use crate::routes::http_client::{request_wav_speech, ResolvedProviderTarget};
use rustix::fs::{fsync, mkdirat, open, openat, unlinkat, AtFlags, Mode, OFlags};
use rustix::io::Errno;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tofu_lib_tail::media_lang::{join_pcm_wavs, pcm_wav_params, speech_input_limit, speech_speed};
use tofu_paper::podcast::{
    plan_podcast_audio_stitch, plan_podcast_audio_synthesis, MAX_AUDIO_INPUT_BYTES,
};

pub(super) struct SpeechRequest {
    pub(super) target: ResolvedProviderTarget,
    pub(super) uploads: PathBuf,
    max_chars: usize,
    speed: f64,
}

impl SpeechRequest {
    pub(super) fn from_config(
        target: ResolvedProviderTarget,
        uploads: PathBuf,
        config_dir: &Path,
    ) -> Self {
        let config = fs::read_to_string(config_dir.join("tts.json"))
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or(Value::Null);
        let environment = std::env::var("TOFU_TTS_MAX_INPUT_CHARS").unwrap_or_default();
        Self {
            target,
            uploads,
            max_chars: speech_input_limit(config.get("max_input_chars"), &environment),
            speed: speech_speed(config.get("speed")),
        }
    }
}

pub(super) struct RenderedAudio {
    pub(super) wav: Vec<u8>,
    pub(super) metadata: Value,
}

pub(super) async fn synthesize(
    request: &SpeechRequest,
    script: &Value,
    voice: &str,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Option<RenderedAudio>, String> {
    let plan = plan_podcast_audio_synthesis(script, request.max_chars, None, None)
        .map_err(|_| "Podcast speech could not be planned".to_owned())?;
    let plans = plan["segment_plans"]
        .as_array()
        .filter(|_| plan["ok"] == true)
        .ok_or_else(|| "Podcast speech exceeds the synthesis contract".to_owned())?;
    let mut audio_parts = Vec::new();
    let mut segment_results = Vec::with_capacity(plans.len());
    let mut retained_bytes: usize = 0;
    for plan in plans {
        let chunks = plan["chunks"]
            .as_array()
            .filter(|chunks| !chunks.is_empty())
            .ok_or_else(|| "Podcast speech plan has an empty segment".to_owned())?;
        let mut parts = Vec::with_capacity(chunks.len());
        for text in chunks.iter().filter_map(Value::as_str) {
            let Some(wav) = request_wav_speech(
                &request.target,
                text,
                voice,
                Some(request.speed),
                Some(&mut *stop),
            )
            .await
            .map_err(|_| "Podcast speech provider request failed".to_owned())?
            else {
                return Ok(None);
            };
            let params = pcm_wav_params(&wav)
                .map_err(|_| "Podcast speech provider returned incomplete PCM WAV".to_owned())?;
            if params[1] != 2 {
                return Err("Podcast speech requires 16-bit PCM WAV".to_owned());
            }
            retained_bytes = retained_bytes.saturating_add(wav.len());
            if retained_bytes > MAX_AUDIO_INPUT_BYTES {
                return Err("Podcast speech exceeds the audio assembly limit".to_owned());
            }
            parts.push(json!({
                "bytes_len":wav.len(), "wav_params":params,"container":"wav","model":request.target.model_id,
            }));
            audio_parts.push(wav);
        }
        segment_results.push(json!({"section":plan["section"],"parts":parts}));
    }
    if *stop.borrow() {
        return Ok(None);
    }
    let segments = script["segments"].as_array().expect("script validated");
    let stitch = plan_podcast_audio_stitch(&segment_results, segments, None);
    let pauses = stitch["pauses"]
        .as_array()
        .filter(|_| stitch["ok"] == true && !stitch["timelineV1"].is_null())
        .ok_or_else(|| "Podcast speech has inconsistent PCM parts".to_owned())?
        .iter()
        .map(|value| value.as_i64().expect("signed pause"))
        .collect::<Vec<_>>();
    let wav = join_pcm_wavs(&audio_parts, &pauses, MAX_AUDIO_INPUT_BYTES)
        .map_err(|_| "Podcast PCM assembly failed".to_owned())?;
    let [_, _, rate, frames] = pcm_wav_params(&wav)
        .map_err(|_| "Podcast PCM assembly did not produce usable audio".to_owned())?;
    let duration = frames as f64 / rate as f64;
    if stitch["timelineV1"]["durationSec"].as_f64() != Some(duration) {
        return Err("Podcast audio duration disagrees with its measured timeline".into());
    }
    Ok(Some(RenderedAudio {
        wav,
        metadata: json!({
            "ext":"wav", "container":"wav", "duration_sec":duration,
            "duration_estimated":false, "timelineV1":stitch["timelineV1"],
        }),
    }))
}

pub(super) fn install(
    uploads: &Path,
    owner: i64,
    hash: &str,
    task_id: &str,
    wav: Vec<u8>,
) -> io::Result<PathBuf> {
    fs::create_dir_all(uploads)?;
    let mut path = uploads.canonicalize()?;
    let directory_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut directory = open(&path, directory_flags, Mode::empty())?;
    if let Some(parent) = path.parent() {
        fsync(open(parent, directory_flags, Mode::empty())?)?;
    }
    let owner = owner.to_string();
    for segment in ["papers", "podcast", owner.as_str(), hash] {
        match mkdirat(&directory, segment, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
            Ok(()) => fsync(&directory)?,
            Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        directory = openat(&directory, segment, directory_flags, Mode::empty())?;
        path.push(segment);
    }
    let name = format!("{task_id}.wav");
    let mut file = File::from(openat(
        &directory,
        &name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    // The file remains private until the exact storage row names this durable artifact.
    if let Err(error) = file
        .write_all(&wav)
        .and_then(|()| file.sync_all())
        .and_then(|()| fsync(&directory).map_err(io::Error::from))
    {
        let _ = unlinkat(&directory, &name, AtFlags::empty());
        let _ = fsync(&directory);
        return Err(error);
    }
    Ok(path.join(name))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn podcast_writer_refuses_a_symlinked_owner_directory() {
        let root = tempfile::tempdir().unwrap();
        let uploads = root.path().join("uploads");
        let podcasts = uploads.join("papers").join("podcast");
        let foreign = root.path().join("foreign");
        fs::create_dir_all(&podcasts).unwrap();
        fs::create_dir(&foreign).unwrap();
        std::os::unix::fs::symlink(&foreign, podcasts.join("1")).unwrap();
        assert!(install(&uploads, 1, "abcdef01", "paper_podcast_a1", vec![1]).is_err());
        assert_eq!(fs::read_dir(foreign).unwrap().count(), 0);
    }
}
