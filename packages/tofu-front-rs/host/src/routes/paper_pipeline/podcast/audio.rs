//! Request owned speech and install a complete PCM Podcast artifact before its storage receipt.

use crate::routes::http_client::{request_wav_speech, ResolvedProviderTarget};
#[cfg(unix)]
use rustix::fs::{fsync, mkdirat, open, openat, unlinkat, AtFlags, Mode, OFlags};
#[cfg(unix)]
use rustix::io::Errno;
use serde_json::{json, Value};
#[cfg(not(unix))]
use std::fs;
#[cfg(unix)]
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;
use tofu_paper::podcast::{
    plan_podcast_audio_stitch, plan_podcast_audio_synthesis, MAX_AUDIO_INPUT_BYTES,
};

const TTS_MIN_INPUT_CHARS: i64 = 200;
const TTS_MAX_INPUT_CHARS: i64 = 4096;

fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

use tofu_contracts::py_compat::py_truthy;

fn strict_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

fn as_f64_loose(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => py_strip(s).parse::<f64>().ok().filter(|f| f.is_finite()),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn speech_speed(configured: Option<&Value>) -> f64 {
    configured
        .filter(|value| py_truthy(value))
        .and_then(as_f64_loose)
        .filter(|value| (0.25..=4.0).contains(value))
        .unwrap_or(1.0)
}

fn speech_input_limit(configured: Option<&Value>, env: &str) -> usize {
    configured
        .and_then(strict_int)
        .filter(|value| *value > 0)
        .or_else(|| py_strip(env).parse::<i64>().ok().filter(|value| *value > 0))
        .map_or(2000, |value| {
            value.clamp(TTS_MIN_INPUT_CHARS, TTS_MAX_INPUT_CHARS) as usize
        })
}

struct ParsedWav<'a> {
    channels: u16,
    sampwidth: u16,
    framerate: u32,
    nframes: usize,
    pcm: &'a [u8],
}

fn parse_wav_blob_strict(bytes: &[u8]) -> Result<ParsedWav<'_>, String> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("file does not start with RIFF/WAVE id".to_owned());
    }
    let declared = u32::from_le_bytes(bytes[4..8].try_into().expect("RIFF header"));
    if u64::from(declared) + 8 != bytes.len() as u64 {
        return Err("invalid WAV RIFF size".to_owned());
    }
    let mut channels: Option<u16> = None;
    let mut framerate: Option<u32> = None;
    let mut sampwidth: Option<u16> = None;
    let mut pcm: Option<&[u8]> = None;

    let mut pos: usize = 12;
    let n = bytes.len();
    while pos.checked_add(8).is_some_and(|end| end <= n) {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes(
            bytes[pos + 4..pos + 8]
                .try_into()
                .map_err(|_| "truncated WAV chunk header".to_owned())?,
        ) as usize;
        let body = pos + 8;
        if chunk_id == b"fmt " {
            if chunk_size < 16 || body.checked_add(16).is_none_or(|end| end > n) {
                return Err("truncated WAV fmt chunk".to_owned());
            }
            let fmt_tag = u16::from_le_bytes([bytes[body], bytes[body + 1]]);
            if fmt_tag != 1 {
                return Err(format!("unsupported WAV format {fmt_tag}"));
            }
            let ch = u16::from_le_bytes([bytes[body + 2], bytes[body + 3]]);
            let rate = u32::from_le_bytes([
                bytes[body + 4],
                bytes[body + 5],
                bytes[body + 6],
                bytes[body + 7],
            ]);
            let bits = u16::from_le_bytes([bytes[body + 14], bytes[body + 15]]);
            if ch == 0 || bits == 0 || bits % 8 != 0 {
                return Err("invalid WAV fmt parameters".to_owned());
            }
            let alignment = u16::from_le_bytes([bytes[body + 12], bytes[body + 13]]);
            let byte_rate =
                u32::from_le_bytes(bytes[body + 8..body + 12].try_into().expect("PCM format"));
            if ch.checked_mul(bits / 8) != Some(alignment)
                || rate.checked_mul(u32::from(alignment)) != Some(byte_rate)
            {
                return Err("invalid WAV byte rate or frame alignment".to_owned());
            }
            channels = Some(ch);
            framerate = Some(rate);
            sampwidth = Some(bits / 8);
        } else if chunk_id == b"data" {
            let end = body.saturating_add(chunk_size).min(n);
            pcm = Some(&bytes[body..end]);
            break;
        }
        let pad = chunk_size & 1;
        pos = match body
            .checked_add(chunk_size)
            .and_then(|v| v.checked_add(pad))
        {
            Some(next) => next,
            None => break,
        };
    }

    let ch = channels.ok_or_else(|| "WAV missing fmt chunk".to_owned())?;
    let sw = sampwidth.ok_or_else(|| "WAV missing sample width".to_owned())?;
    let rate = framerate.ok_or_else(|| "WAV missing framerate".to_owned())?;
    let data = pcm.ok_or_else(|| "WAV missing data chunk".to_owned())?;
    let frame_size = usize::from(ch) * usize::from(sw);
    let nframes = data.len().checked_div(frame_size).unwrap_or(0);
    if rate == 0 || nframes == 0 || data.len() % frame_size != 0 || !matches!(sw, 1..=4) {
        return Err("invalid WAV PCM frames".to_owned());
    }
    Ok(ParsedWav {
        channels: ch,
        sampwidth: sw,
        framerate: rate,
        nframes,
        pcm: &data[..nframes * frame_size],
    })
}

fn encode_wav_blob(
    channels: u16,
    sampwidth: u16,
    framerate: u32,
    pcm: &[u8],
) -> Result<Vec<u8>, String> {
    let data_len =
        u32::try_from(pcm.len()).map_err(|_| "WAV payload exceeds 4 GiB RIFF limit".to_owned())?;
    let riff_size = data_len
        .checked_add(36)
        .ok_or_else(|| "WAV RIFF size overflow".to_owned())?;
    let block_align = channels
        .checked_mul(sampwidth)
        .ok_or_else(|| "WAV block_align overflow".to_owned())?;
    let byte_rate = framerate
        .checked_mul(u32::from(block_align))
        .ok_or_else(|| "WAV byte_rate overflow".to_owned())?;
    let bits_per_sample = sampwidth
        .checked_mul(8)
        .ok_or_else(|| "WAV bits_per_sample overflow".to_owned())?;

    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&framerate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    Ok(out)
}

fn pcm_wav_params(bytes: &[u8]) -> Result<[u64; 4], String> {
    let wav = parse_wav_blob_strict(bytes)?;
    Ok([
        wav.channels.into(),
        wav.sampwidth.into(),
        wav.framerate.into(),
        wav.nframes as u64,
    ])
}

fn join_pcm_wavs(
    parts: &[Vec<u8>],
    pause_ms: &[i64],
    byte_limit: usize,
) -> Result<Vec<u8>, String> {
    let Some(first) = parts.first() else {
        return Err("concat_wavs: no parts".to_owned());
    };
    let first = parse_wav_blob_strict(first)?;
    let (channels, sampwidth, rate) = (first.channels, first.sampwidth, first.framerate);
    let frame_size = usize::from(channels) * usize::from(sampwidth);
    let mut pcm_out = Vec::new();
    for (i, blob) in parts.iter().enumerate() {
        let parsed = parse_wav_blob_strict(blob)?;
        if (parsed.channels, parsed.sampwidth, parsed.framerate) != (channels, sampwidth, rate) {
            return Err("inconsistent WAV PCM format".to_owned());
        }
        let silence_frames = if i == 0 {
            0
        } else {
            let pause = pause_ms.get(i).copied().unwrap_or(0).max(0);
            ((f64::from(rate) * (pause as f64)) / 1000.0) as usize
        };
        let pause_end = silence_frames
            .checked_mul(frame_size)
            .and_then(|silence| pcm_out.len().checked_add(silence))
            .ok_or_else(|| "WAV assembly size overflow".to_owned())?;
        let end = pause_end
            .checked_add(parsed.pcm.len())
            .ok_or_else(|| "WAV assembly size overflow".to_owned())?;
        if end.checked_add(44).is_none_or(|total| total > byte_limit) {
            return Err("WAV assembly exceeds the byte limit".to_owned());
        }
        pcm_out.resize(pause_end, 0u8);
        pcm_out.extend_from_slice(parsed.pcm);
    }
    encode_wav_blob(channels, sampwidth, rate, &pcm_out)
}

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
        let config = read_regular_nofollow_to_string_bounded(
            &config_dir.join("tts.json"),
            MAX_FRAME_BODY_BYTES,
        )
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
    let segments = script["segments"]
        .as_array()
        .ok_or_else(|| "Podcast script missing validated segments".to_owned())?;
    let stitch = plan_podcast_audio_stitch(&segment_results, segments, None);
    let pauses = stitch["pauses"]
        .as_array()
        .filter(|_| stitch["ok"] == true && !stitch["timelineV1"].is_null())
        .and_then(|arr| arr.iter().map(Value::as_i64).collect::<Option<Vec<_>>>())
        .ok_or_else(|| "Podcast speech has inconsistent PCM parts".to_owned())?;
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

#[cfg(unix)]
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
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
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

#[cfg(not(unix))]
pub(super) fn install(
    uploads: &Path,
    owner: i64,
    hash: &str,
    task_id: &str,
    wav: Vec<u8>,
) -> io::Result<PathBuf> {
    fs::create_dir_all(uploads)?;
    let mut path = uploads.canonicalize()?;
    let owner = owner.to_string();
    for segment in ["papers", "podcast", owner.as_str(), hash] {
        path.push(segment);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid podcast upload directory",
            ));
        }
    }
    let file_path = path.join(format!("{task_id}.wav"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file_path)?;
    // The file remains private until the exact storage row names this durable artifact.
    let write_result = file.write_all(&wav).and_then(|()| file.sync_all());
    if let Err(error) = write_result {
        drop(file);
        let _ = fs::remove_file(&file_path);
        return Err(error);
    }
    Ok(file_path)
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

    fn sample_target() -> ResolvedProviderTarget {
        ResolvedProviderTarget {
            model_id: "m".to_owned(),
            wire_model: "m".to_owned(),
            provider_id: "p".to_owned(),
            base_url: "http://127.0.0.1:9".to_owned(),
            protocol: "openai".to_owned(),
            api_key: String::new(),
            extra_headers: Vec::new(),
            paid_chat: None,
        }
    }

    #[test]
    fn podcast_speech_config_rejects_symlink_fifo_and_oversized_tts_json() {
        let root = tempfile::tempdir().unwrap();
        let cfg = root.path().join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let uploads = root.path().join("uploads");
        let tts_path = cfg.join("tts.json");

        let target = root.path().join("real-tts.json");
        fs::write(&target, r#"{"speed":2.0}"#).unwrap();
        std::os::unix::fs::symlink(&target, &tts_path).unwrap();
        let req = SpeechRequest::from_config(sample_target(), uploads.clone(), &cfg);
        assert_eq!(req.speed, 1.0);
        fs::remove_file(&tts_path).unwrap();

        let mut payload = r#"{"speed":2.0}"#.to_owned();
        payload.push_str(&" ".repeat(
            tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES + 1 - payload.len(),
        ));
        fs::write(&tts_path, payload).unwrap();
        let req = SpeechRequest::from_config(sample_target(), uploads.clone(), &cfg);
        assert_eq!(req.speed, 1.0);
        fs::remove_file(&tts_path).unwrap();

        crate::test_fs_helpers::make_fifo(&tts_path);
        let fifo_cfg = cfg.clone();
        let fifo_uploads = uploads.clone();
        let fifo_path = tts_path.clone();
        let speed = crate::test_fs_helpers::run_sync_no_fifo_block(
            &fifo_path,
            false,
            "podcast tts config FIFO",
            move || SpeechRequest::from_config(sample_target(), fifo_uploads, &fifo_cfg).speed,
        );
        assert_eq!(speed, 1.0);
    }
}
