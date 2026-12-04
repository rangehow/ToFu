//! Replace one spoken scene and publish its soundtrack, subtitle and film as one revision.

use super::film_audio;
use super::scene_publication::{self, artifact, Replacement, Source};
use super::subtitle_publication::recover_subtitle_publication;
use super::subtitle_revision::{owned_manifest, probe, stage_subtitle_filter, verify_media};
use super::{audio_cues, concat, srt, subtitle, subtitle_frames, timeline};
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub struct NarrationRevision<'a> {
    pub job: &'a Path,
    pub task: &'a str,
    pub owner: u64,
    pub scene: &'a str,
    pub text: &'a str,
    pub ffmpeg: &'a Path,
    pub ffprobe: &'a Path,
}

pub fn revise_narration(
    request: &NarrationRevision<'_>,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
    speak: &mut dyn FnMut(&Value, &str) -> io::Result<Option<Vec<u8>>>,
    begin_publication: impl FnOnce() -> bool,
) -> io::Result<f64> {
    if !valid_id(request.task) || !valid_id(request.scene) || request.text.trim().is_empty() {
        return Err(invalid("invalid narration revision"));
    }
    let job = request.job.canonicalize()?;
    recover_subtitle_publication(&job, request.owner)?;
    let manifest = owned_manifest(&job, request.owner)?;
    if !matches!(manifest["state"].as_str(), Some("done" | "degraded"))
        || manifest["narration"] != true
    {
        return Err(invalid(
            "narration revision requires a finished film with speech",
        ));
    }
    let stage = job.join(format!(".narration-{}", request.task));
    fs::create_dir(&stage)?;
    let result = prepare_and_publish(
        request,
        &job,
        &stage,
        &manifest,
        run,
        speak,
        begin_publication,
    );
    let _ = fs::remove_dir_all(stage);
    result
}

#[allow(clippy::too_many_arguments)]
fn prepare_and_publish(
    request: &NarrationRevision<'_>,
    job: &Path,
    stage: &Path,
    manifest: &Value,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
    speak: &mut dyn FnMut(&Value, &str) -> io::Result<Option<Vec<u8>>>,
    begin_publication: impl FnOnce() -> bool,
) -> io::Result<f64> {
    let mut sources = [
        "job.json",
        "final_silent.mp4",
        "subtitle_style.json",
        "audio_plan.json",
    ]
    .into_iter()
    .map(|path| Source::capture(job, path.into()))
    .collect::<io::Result<Vec<_>>>()?;
    let scene_voice = PathBuf::from(format!("audio/{}.wav", request.scene));
    let replacements = [
        "scenes.json".into(),
        "final.srt".into(),
        "final.mp4".into(),
        "audio/narration.wav".into(),
        scene_voice.clone(),
    ]
    .into_iter()
    .map(|path| Source::capture(job, path))
    .collect::<io::Result<Vec<_>>>()?;
    let mut scenes: Vec<Value> = serde_json::from_slice(&read(job, Path::new("scenes.json"))?)?;
    let target = scenes
        .iter_mut()
        .find(|scene| scene["id"] == request.scene)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "motion scene not found"))?;
    target["text"] = json!(request.text);
    if scenes
        .iter()
        .any(|scene| !scene["id"].as_str().is_some_and(valid_id))
    {
        return Err(invalid("invalid persisted motion scene id"));
    }
    let (timing, program) = timeline::normalise_timeline_contract(&scenes, None, 30.0);
    let duration = program["duration_s"]
        .as_f64()
        .filter(|value| *value > 0.0)
        .ok_or_else(|| invalid("invalid motion film duration"))?;
    let width = manifest["width"].as_i64().unwrap_or_default();
    let height = manifest["height"].as_i64().unwrap_or_default();
    let narration = film_audio::narration(
        stage,
        &timing,
        duration,
        request.ffmpeg,
        request.ffprobe,
        &mut |scene| {
            if scene["id"] == request.scene {
                return speak(manifest, request.text);
            }
            let id = scene["id"].as_str().expect("validated scene id");
            let path = PathBuf::from(format!("audio/{id}.wav"));
            sources.push(Source::capture(job, path.clone())?);
            Ok(Some(read(job, &path)?))
        },
        run,
    )?
    .ok_or_else(|| io::Error::other("owner speech route unavailable"))?;
    fs::write(stage.join("scenes.json"), serde_json::to_vec(&scenes)?)?;
    let mut cues = Vec::new();
    let mut captions = String::new();
    for (index, scene) in timing.iter().enumerate() {
        let from = scene["timeline_start_s"]
            .as_f64()
            .expect("normalized start");
        let until = scene["timeline_end_s"].as_f64().expect("normalized end");
        let text = scene["text"].as_str().unwrap_or_default();
        use std::fmt::Write;
        writeln!(
            &mut captions,
            "{}\n{} --> {}\n{}\n",
            index + 1,
            srt::format_timestamp(from),
            srt::format_timestamp(until),
            text
        )
        .expect("string write");
        cues.push(json!({"start":from,"end":until,"text":text}));
    }
    fs::write(stage.join("final.srt"), &captions)?;

    let master = artifact(job, Path::new("final_silent.mp4"))?;
    let video = if manifest["burn_in"] == true {
        let mut style = subtitle::style_geometry(width, height, "", "");
        match read(job, Path::new("subtitle_style.json")) {
            Ok(bytes) => {
                let saved: Value = serde_json::from_slice(&bytes)?;
                style = subtitle::apply_style_overrides(&style, &saved["overrides"])
                    .map_err(|error| invalid(error.message))?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let ass = subtitle::build_ass_from_cues(&cues, &style);
        fs::write(
            stage.join("subtitles.ass"),
            ass["ass"]
                .as_str()
                .ok_or_else(|| invalid("subtitle compilation failed"))?,
        )?;
        let candidate = stage.join("burned.mp4");
        let output = run(Command::new(request.ffmpeg)
            .current_dir(stage)
            .args(["-nostdin", "-n", "-i"])
            .arg(&master)
            .args([
                "-vf",
                stage_subtitle_filter(stage, manifest)?,
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&candidate))?;
        if !output.status.success()
            || concat::font_burn_failed(&String::from_utf8_lossy(&output.stderr))
        {
            return Err(invalid("motion subtitle render failed"));
        }
        let (entries, _) = srt::parse_srt(&captions);
        subtitle_frames::verify_subtitle_frames(
            request.ffmpeg,
            &master,
            &candidate,
            &entries,
            &style,
            run,
        )?;
        candidate
    } else {
        master
    };
    let output = stage.join("final.mp4");
    let mut command = Command::new(request.ffmpeg);
    let plan = match read(job, Path::new("audio_plan.json")) {
        Ok(data) => Some(serde_json::from_slice::<Value>(&data)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(plan) = plan {
        let (args, _) = audio_cues::mix_args(
            "",
            &video.to_string_lossy(),
            &narration.to_string_lossy(),
            &plan,
            &output.to_string_lossy(),
        )
        .map_err(|error| invalid(error.message))?;
        command.arg("-nostdin").args(&args[1..]);
    } else {
        command
            .args(["-nostdin", "-n", "-i"])
            .arg(&video)
            .arg("-i")
            .arg(&narration)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart",
            ])
            .arg(&output);
    }
    if !run(&mut command)?.status.success() {
        return Err(invalid("motion narration mux failed"));
    }
    let media = probe(request.ffprobe, &output, run)?;
    verify_media(&media, width, height, duration, true)?;
    let published = replacements
        .into_iter()
        .zip([
            "scenes.json".into(),
            "final.srt".into(),
            "final.mp4".into(),
            "audio/narration.wav".into(),
            scene_voice,
        ])
        .map(|(source, path)| Replacement::prepare(source, stage, path))
        .collect::<io::Result<_>>()?;
    scene_publication::publish(job, stage, request.owner, sources, published, || {
        !begin_publication()
    })?;
    Ok(duration)
}

fn read(job: &Path, relative: &Path) -> io::Result<Vec<u8>> {
    let path = artifact(job, relative)?;
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(invalid("motion artifact is not a regular file"));
    }
    fs::read(path)
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn resynthesizes_only_the_selected_scene_and_keeps_visual_media() {
        let scratch = std::env::temp_dir().join(format!(
            "tofu-narration-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(scratch.join("audio")).unwrap();
        let job = scratch.canonicalize().unwrap();
        for (path, content) in [
            (
                "job.json",
                r#"{"user_id":1,"state":"done","narration":true,"width":640,"height":360}"#,
            ),
            (
                "scenes.json",
                r#"[{"id":"scene-1","start":0,"end":1.5,"text":"Before"},{"id":"scene-2","start":1.5,"end":3,"text":"Keep"}]"#,
            ),
            ("audio/scene-1.wav", "original voice"),
            ("audio/scene-2.wav", "other original voice"),
            ("audio/narration.wav", "original soundtrack"),
            ("final_silent.mp4", "original silent frames"),
            ("final.mp4", "original movie"),
            ("final.srt", "original captions"),
        ] {
            fs::write(job.join(path), content).unwrap();
        }
        let input = NarrationRevision {
            job: &job,
            task: "revision",
            owner: 1,
            scene: "scene-1",
            text: "After",
            ffmpeg: Path::new("fake-codec"),
            ffprobe: Path::new("fake-probe"),
        };
        let mut spoken = Vec::new();
        let duration = revise_narration(&input, &mut |command| {
            let output = Path::new(command.get_args().last().unwrap());
            let stdout = if command.get_program() == "fake-probe" {
                if output.extension().and_then(|ext| ext.to_str()) == Some("wav") {
                    br#"{"streams":[{"codec_type":"audio","codec_name":"pcm_s16le","duration":"1.0"}]}"#.to_vec()
                } else {
                    br#"{"streams":[{"codec_type":"video","codec_name":"h264","width":640,"height":360,"r_frame_rate":"30/1","duration":"3.0"},{"codec_type":"audio","codec_name":"aac","duration":"3.0"}]}"#.to_vec()
                }
            } else {
                fs::write(output, b"revised media")?;
                Vec::new()
            };
            Ok(Output { status:ExitStatus::from_raw(0),stdout,stderr:Vec::new() })
        }, &mut |_, text| {
            spoken.push(text.to_owned());
            Ok(Some(b"replacement voice".to_vec()))
        }, || true).unwrap();
        assert_eq!(duration, 3.0);
        assert_eq!(spoken, ["After"]);
        assert_eq!(
            fs::read(job.join("audio/scene-1.wav")).unwrap(),
            b"replacement voice"
        );
        assert_eq!(
            fs::read(job.join("audio/scene-2.wav")).unwrap(),
            b"other original voice"
        );
        assert_eq!(
            fs::read(job.join("final_silent.mp4")).unwrap(),
            b"original silent frames"
        );
        assert_eq!(fs::read(job.join("final.mp4")).unwrap(), b"revised media");
        assert!(fs::read_to_string(job.join("final.srt"))
            .unwrap()
            .contains("After"));
        fs::remove_dir_all(job).unwrap();
    }
}
