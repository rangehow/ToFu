//! Fit owned narration clips to the verified video timeline.

use super::gates;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Pre-synthesized narration clip paired with its probed duration (seconds).
pub(super) struct SynthesizedClip {
    pub path: PathBuf,
    pub duration_s: f64,
}

/// Synthesize scene TTS clips BEFORE visual rendering (for `alignment == "loose"`)
/// so scene durations can expand to fit natural speech without crushing `atempo > 2.0x`.
pub(super) fn synthesize_scene_clips(
    directory: &Path,
    scenes: &[Value],
    ffprobe: &Path,
    speak: &mut dyn FnMut(&Value) -> io::Result<Option<Vec<u8>>>,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
) -> io::Result<Option<HashMap<String, SynthesizedClip>>> {
    let audio = directory.join("audio");
    if !audio.exists() {
        fs::create_dir(&audio)?;
    }
    let mut clips = HashMap::new();
    for scene in scenes {
        let text = scene["text"].as_str().unwrap_or_default().trim();
        if text.is_empty() {
            continue;
        }
        let Some(bytes) = speak(scene)? else {
            let _ = fs::remove_dir_all(&audio);
            return Ok(None);
        };
        let id = scene["id"].as_str().expect("validated scene id");
        let file = audio.join(format!("{id}.wav"));
        fs::write(&file, bytes)?;
        let probe = run(Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-show_streams",
                "-show_format",
                "-of",
                "json",
            ])
            .arg(&file))?;
        let source_duration =
            gates::parse_ffprobe_json(&String::from_utf8_lossy(&probe.stdout), true)
                .and_then(|value| value["duration"].as_f64())
                .filter(|time| probe.status.success() && time.is_finite() && *time > 0.0)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "speech response is not usable audio",
                    )
                })?;
        clips.insert(
            id.to_owned(),
            SynthesizedClip {
                path: file,
                duration_s: source_duration,
            },
        );
    }
    if clips.is_empty() {
        let _ = fs::remove_dir_all(&audio);
        return Ok(None);
    }
    Ok(Some(clips))
}

/// Mix already-synthesized scene clips onto the verified film timeline.
pub(super) fn assemble_pre_synthesized_narration(
    directory: &Path,
    scenes: &[Value],
    clips: &HashMap<String, SynthesizedClip>,
    duration: f64,
    ffmpeg: &Path,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
) -> io::Result<Option<PathBuf>> {
    let audio = directory.join("audio");
    let mut command = Command::new(ffmpeg);
    command.args(["-nostdin", "-loglevel", "warning", "-n"]);
    let mut filters = Vec::new();
    let mut inputs = String::new();
    for scene in scenes {
        let id = scene["id"].as_str().expect("validated scene id");
        let Some(clip) = clips.get(id) else {
            continue;
        };
        let start = scene["timeline_start_s"]
            .as_f64()
            .expect("normalized scene start");
        let end = scene["timeline_end_s"]
            .as_f64()
            .expect("normalized scene end");
        let span = (end - start).max(0.5);
        let tempo = (clip.duration_s / span).max(1.0);
        if tempo > 2.0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "narration cannot fit the scene timeline",
            ));
        }
        let index = filters.len();
        let offset_ms = (start * 1000.0).round() as u64;
        command.arg("-i").arg(&clip.path);
        filters.push(format!(
            "[{index}:a]aresample=44100,aformat=channel_layouts=mono,atempo={tempo:.6},adelay={offset_ms}:all=1[n{index}]"
        ));
        inputs.push_str(&format!("[n{index}]"));
    }
    if filters.is_empty() {
        return Ok(None);
    }
    filters.push(format!(
        "{inputs}amix=inputs={}:normalize=0,apad,atrim=duration={duration:.6}[narration]",
        filters.len()
    ));
    let output = audio.join("narration.wav");
    let rendered = run(command
        .args([
            "-filter_complex",
            &filters.join(";"),
            "-map",
            "[narration]",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&output))?;
    if !rendered.status.success() || !fs::metadata(&output)?.is_file() {
        return Err(io::Error::other("motion narration assembly failed"));
    }
    Ok(Some(output))
}

pub(super) fn narration(
    directory: &Path,
    scenes: &[Value],
    duration: f64,
    ffmpeg: &Path,
    ffprobe: &Path,
    speak: &mut dyn FnMut(&Value) -> io::Result<Option<Vec<u8>>>,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
) -> io::Result<Option<PathBuf>> {
    let audio = directory.join("audio");
    fs::create_dir(&audio)?;
    let mut command = Command::new(ffmpeg);
    command.args(["-nostdin", "-loglevel", "warning", "-n"]);
    let mut filters = Vec::new();
    let mut inputs = String::new();
    for scene in scenes {
        let text = scene["text"].as_str().unwrap_or_default().trim();
        if text.is_empty() {
            continue;
        }
        let Some(bytes) = speak(scene)? else {
            let _ = fs::remove_dir_all(&audio);
            return Ok(None);
        };
        let id = scene["id"].as_str().expect("validated scene id");
        let file = audio.join(format!("{id}.wav"));
        fs::write(&file, bytes)?;
        let probe = run(Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-show_streams",
                "-show_format",
                "-of",
                "json",
            ])
            .arg(&file))?;
        let source_duration =
            gates::parse_ffprobe_json(&String::from_utf8_lossy(&probe.stdout), true)
                .and_then(|value| value["duration"].as_f64())
                .filter(|time| probe.status.success() && time.is_finite() && *time > 0.0)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "speech response is not usable audio",
                    )
                })?;
        let start = scene["timeline_start_s"]
            .as_f64()
            .expect("normalized scene start");
        let end = scene["timeline_end_s"]
            .as_f64()
            .expect("normalized scene end");
        let span = end - start;
        // Keep every spoken sample inside the scene without changing the visual timeline.
        let tempo = (source_duration / span).max(1.0);
        if tempo > 2.0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "narration cannot fit the scene timeline",
            ));
        }
        let index = filters.len();
        let offset_ms = (start * 1000.0).round() as u64;
        command.arg("-i").arg(file);
        filters.push(format!(
            "[{index}:a]aresample=44100,aformat=channel_layouts=mono,atempo={tempo:.6},adelay={offset_ms}:all=1[n{index}]"
        ));
        inputs.push_str(&format!("[n{index}]"));
    }
    if filters.is_empty() {
        let _ = fs::remove_dir_all(&audio);
        return Ok(None);
    }
    filters.push(format!(
        "{inputs}amix=inputs={}:normalize=0,apad,atrim=duration={duration:.6}[narration]",
        filters.len()
    ));
    let output = audio.join("narration.wav");
    let rendered = run(command
        .args([
            "-filter_complex",
            &filters.join(";"),
            "-map",
            "[narration]",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&output))?;
    if !rendered.status.success() || !fs::metadata(&output)?.is_file() {
        return Err(io::Error::other("motion narration assembly failed"));
    }
    Ok(Some(output))
}
