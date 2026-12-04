//! Stage an owned film's subtitle re-burn for the job publisher.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{json, Value};

use super::subtitle_publication::{
    publish_subtitle_revision, recover_subtitle_publication, PublishedSubtitleRevision, SourceState,
};
use super::{audio_cues::sha256_file, concat, gates, srt, subtitle, subtitle_frames};

const FILM_DURATION_TOLERANCE_S: f64 = 0.15;

pub struct SubtitleRevision {
    pub media: PathBuf,
    pub style: PathBuf,
    pub duration: f64,
    pub media_digest: String,
    pub(super) source: SourceState,
    pub(super) style_digest: String,
    pub(super) owner: u64,
}

pub struct SubtitleRevisionRequest<'a> {
    pub workdir: &'a Path,
    pub candidate_dir: &'a Path,
    pub task_id: &'a str,
    pub owner_user_id: u64,
    pub overrides: &'a Value,
    pub font_name: &'a str,
    pub ffmpeg: &'a Path,
    pub ffprobe: &'a Path,
}

/// Run one admitted revision through recovery, codec verification, and publication.
/// The resident caller supplies its owned subprocess port and cancellation token.
pub fn revise_subtitles(
    request: &SubtitleRevisionRequest<'_>,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
    is_cancelled: impl Fn() -> bool,
) -> io::Result<PublishedSubtitleRevision> {
    revise_subtitles_controlled(request, run, &is_cancelled, || !is_cancelled())
}

/// The task owner grants publication once. Abort must refuse once this callback
/// grants publication, so a successful abort and a committed film cannot race.
pub fn revise_subtitles_controlled(
    request: &SubtitleRevisionRequest<'_>,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
    is_cancelled: impl Fn() -> bool,
    begin_publication: impl FnOnce() -> bool,
) -> io::Result<PublishedSubtitleRevision> {
    recover_subtitle_publication(request.workdir, request.owner_user_id)?;
    if is_cancelled() {
        return Err(cancelled());
    }
    let revision = prepare_subtitle_revision(request, &mut |command| {
        if is_cancelled() {
            return Err(cancelled());
        }
        run(command)
    })?;
    let result = publish_subtitle_revision(&revision, || !begin_publication());
    // The durable receipt owns files once publication starts. The supplied
    // staging path is unique to this attempt and may already have moved.
    let _ = fs::remove_dir_all(request.candidate_dir);
    result
}

fn cancelled() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "subtitle revision was cancelled",
    )
}

/// The caller supplies the media job's subprocess and cancellation port.
/// The candidate directory must be a new private child of the completed job.
pub fn prepare_subtitle_revision(
    request: &SubtitleRevisionRequest<'_>,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
) -> io::Result<SubtitleRevision> {
    let job = request.workdir.canonicalize()?;
    let parent = request
        .candidate_dir
        .parent()
        .ok_or_else(|| invalid("missing candidate parent"))?;
    if parent.canonicalize()? != job {
        return Err(invalid(
            "subtitle candidates must stay in the owned job directory",
        ));
    }
    let manifest = owned_manifest(&job, request.owner_user_id)?;
    let source = SourceState::capture(&job)?;
    let (width, height, style) = checked_style(&manifest, request.font_name, request.overrides)?;
    let published = owned_input(&job, "final.mp4")?;
    let master = owned_input(&job, "final_silent.mp4")?;
    let (entries, skipped) = srt::parse_srt(&fs::read_to_string(owned_input(&job, "final.srt")?)?);
    if entries.is_empty() || skipped != 0 {
        return Err(invalid("the film has no valid timed subtitle sidecar"));
    }
    let previous = probe(request.ffprobe, &published, run)?;
    let duration = previous["duration"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .ok_or_else(|| invalid("the published film has no valid duration"))?;
    let audio = previous["has_audio"] == true;
    if !audio && (manifest["narration"] == true || job.join("audio_plan.json").is_file()) {
        return Err(invalid(
            "the published film is missing its requested soundtrack",
        ));
    }
    verify_media(&previous, width, height, duration, audio)?;

    fs::create_dir(request.candidate_dir)?;
    let result = (|| {
        let stage = request.candidate_dir.canonicalize()?;
        let verified = burn_verified_subtitles(
            &SubtitleBurn {
                stage: &stage,
                master: &master,
                previous: Some(&published),
                audio,
                duration,
                manifest: &manifest,
                style: &style,
                ffmpeg: request.ffmpeg,
                ffprobe: request.ffprobe,
            },
            &entries,
            run,
        )?;
        let style = stage.join("subtitle_style.json");
        fs::write(
            &style,
            serde_json::to_vec(
                &json!({"overrides": request.overrides, "edit_of": request.task_id}),
            )?,
        )?;
        File::open(&style)?.sync_all()?;
        Ok(SubtitleRevision {
            media: verified.media,
            style,
            media_digest: verified.digest,
            source,
            style_digest: sha256_file(&stage.join("subtitle_style.json"))?,
            owner: request.owner_user_id,
            duration: verified.duration,
        })
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(request.candidate_dir);
    }
    result
}

pub(super) struct SubtitleBurn<'a> {
    pub(super) stage: &'a Path,
    pub(super) master: &'a Path,
    pub(super) previous: Option<&'a Path>,
    pub(super) audio: bool,
    pub(super) duration: f64,
    pub(super) manifest: &'a Value,
    pub(super) style: &'a Value,
    pub(super) ffmpeg: &'a Path,
    pub(super) ffprobe: &'a Path,
}

pub(super) struct VerifiedSubtitleBurn {
    media: PathBuf,
    digest: String,
    pub(super) duration: f64,
}

pub(super) fn burn_verified_subtitles(
    request: &SubtitleBurn<'_>,
    entries: &[srt::SrtEntry],
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
) -> io::Result<VerifiedSubtitleBurn> {
    let cues: Vec<_> = entries.iter().map(srt::SrtEntry::to_value).collect();
    let subtitles = subtitle::build_ass_from_cues(&cues, request.style);
    let ass = subtitles["ass"]
        .as_str()
        .ok_or_else(|| invalid("ASS compilation failed"))?;
    fs::write(request.stage.join("subtitles.ass"), ass)?;
    let media = request.stage.join("final.mp4");
    let subtitle_filter = stage_subtitle_filter(request.stage, request.manifest)?;
    let mut command = Command::new(request.ffmpeg);
    command
        .current_dir(request.stage)
        .args(["-nostdin", "-loglevel", "warning", "-n", "-i"])
        .arg(request.master);
    if let Some(previous) = request.previous {
        command.arg("-i").arg(previous);
    }
    command.args(["-map", "0:v:0"]);
    if request.previous.is_some() {
        command.args(["-map", "1:a?", "-c:a", "copy"]);
    } else {
        command.arg("-an");
    }
    let output = run(command
        .args([
            "-vf",
            subtitle_filter,
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-crf",
            "18",
            "-preset",
            "medium",
            "-movflags",
            "+faststart",
        ])
        .arg(&media))?;
    if !output.status.success() {
        return Err(io::Error::other("subtitle codec failed"));
    }
    if concat::font_burn_failed(&String::from_utf8_lossy(&output.stderr)) {
        return Err(invalid("subtitle renderer could not find a fallback font"));
    }
    let digest = sha256_file(&owned_input(request.stage, "final.mp4")?)?;
    let verified = probe(request.ffprobe, &media, run)?;
    verify_media(
        &verified,
        request.style["width"].as_i64().unwrap_or_default(),
        request.style["height"].as_i64().unwrap_or_default(),
        request.duration,
        request.audio,
    )?;
    subtitle_frames::verify_subtitle_frames(
        request.ffmpeg,
        request.master,
        &media,
        entries,
        request.style,
        run,
    )?;
    if sha256_file(&media)? != digest {
        return Err(invalid(
            "the subtitle candidate changed during codec verification",
        ));
    }
    File::open(&media)?.sync_all()?;
    Ok(VerifiedSubtitleBurn {
        media,
        digest,
        duration: verified["duration"].as_f64().unwrap_or(request.duration),
    })
}

pub(super) fn stage_subtitle_filter(stage: &Path, manifest: &Value) -> io::Result<&'static str> {
    let fontsdir = match manifest.get("burn_in_fontsdir") {
        None | Some(Value::Null) => "",
        Some(Value::String(path)) => path.trim(),
        Some(_) => return Err(invalid("invalid subtitle font directory")),
    };
    if fontsdir.is_empty() {
        return Ok("ass=subtitles.ass");
    }
    let source = Path::new(fontsdir).canonicalize()?;
    if !source.is_dir() {
        return Err(invalid("subtitle font path is not a directory"));
    }
    // Pass a fixed local name instead of embedding a path in FFmpeg's filter grammar.
    #[cfg(unix)]
    std::os::unix::fs::symlink(source, stage.join("fonts"))?;
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(source, stage.join("fonts"))?;
    #[cfg(any(unix, windows))]
    return Ok("ass=subtitles.ass:fontsdir=fonts");
    #[cfg(not(any(unix, windows)))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "subtitle font directory requires symbolic links",
    ))
}

/// Validate the owner and the prerequisites before accepting a restyle task.
pub fn admit_subtitle_revision(workdir: &Path, owner_id: u64, overrides: &Value) -> io::Result<()> {
    if !fs::symlink_metadata(workdir)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "motion job not found",
        ));
    }
    let manifest = owned_manifest(workdir, owner_id)?;
    checked_style(&manifest, "", overrides)?;
    for name in ["final.mp4", "final_silent.mp4", "final.srt"] {
        owned_input(workdir, name)?;
    }
    Ok(())
}

fn checked_style(
    manifest: &Value,
    font_name: &str,
    overrides: &Value,
) -> io::Result<(i64, i64, Value)> {
    if !matches!(manifest["state"].as_str(), Some("done" | "degraded"))
        || manifest["burn_in"] != true
    {
        return Err(invalid(
            "subtitle revision requires a completed job with burned captions",
        ));
    }
    let width = manifest["width"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or_else(|| invalid("invalid frame width"))?;
    let height = manifest["height"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or_else(|| invalid("invalid frame height"))?;
    let style = subtitle::apply_style_overrides(
        &subtitle::style_geometry(width, height, font_name, ""),
        overrides,
    )
    .map_err(|error| invalid(error.message))?;
    if style["font_name"]
        .as_str()
        .is_some_and(|font| font.contains([',', '\r', '\n', '\0']))
    {
        return Err(invalid("invalid ASS font name"));
    }
    Ok((width, height, style))
}

pub(super) fn owned_manifest(job: &Path, owner_id: u64) -> io::Result<Value> {
    let manifest: Value = serde_json::from_slice(&fs::read(owned_input(job, "job.json")?)?)?;
    let owner = manifest["user_id"].as_u64().or_else(|| {
        manifest["user_id"]
            .as_str()
            .and_then(|value| value.trim().parse().ok())
    });
    if owner_id == 0 || owner != Some(owner_id) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "motion job not found",
        ));
    }
    Ok(manifest)
}

fn owned_input(job: &Path, name: &str) -> io::Result<PathBuf> {
    let path = job.join(name);
    if !fs::symlink_metadata(&path)?.file_type().is_file() {
        return Err(invalid(format!("{name} is not a regular job artifact")));
    }
    Ok(path)
}

pub(super) fn verify_media(
    probe: &Value,
    width: i64,
    height: i64,
    duration: f64,
    audio: bool,
) -> io::Result<()> {
    let mut findings = gates::verify_spec(
        probe,
        width,
        height,
        30.0,
        duration,
        FILM_DURATION_TOLERANCE_S,
        !audio,
    );
    if audio && probe["has_audio"] != true {
        findings.push("the revised film is missing its soundtrack".into());
    }
    if findings.is_empty() {
        Ok(())
    } else {
        Err(invalid(findings.join("; ")))
    }
}

pub(super) fn probe(
    ffprobe: &Path,
    input: &Path,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
) -> io::Result<Value> {
    let output = run(Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(input))?;
    if !output.status.success() {
        return Err(io::Error::other("film probe failed"));
    }
    let raw = std::str::from_utf8(&output.stdout)
        .map_err(|_| invalid("film probe returned invalid UTF-8"))?;
    gates::parse_ffprobe_json(raw, false).ok_or_else(|| invalid("film probe returned no video"))
}

fn invalid(detail: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail.into())
}

#[cfg(all(test, unix))]
#[path = "subtitle_revision_tests.rs"]
mod tests;
