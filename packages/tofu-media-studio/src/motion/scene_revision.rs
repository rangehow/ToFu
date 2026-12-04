//! Stage one scene, verify its media, and publish the scene and film together.

use super::scene_publication::{self, artifact, Replacement, Source};
use super::subtitle_publication::recover_subtitle_publication;
use super::subtitle_revision::{owned_manifest, probe, stage_subtitle_filter, verify_media};
use super::{concat, gates, srt, subtitle, timeline};
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const FPS: f64 = 30.0;
const MAX_SCENE_VERSIONS: usize = 8;

#[derive(Clone, Copy)]
pub enum SceneChange<'a> {
    Render,
    Restore(u64),
    Rewrite(&'a str),
    SwapAsset(&'a SceneAsset),
}

pub struct SceneAsset {
    pub reference: String,
    pub query: String,
    pub bytes: Vec<u8>,
    pub suffix: String,
    pub attribution: Value,
}

pub struct SceneAssetTarget {
    pub reference: String,
    pub video: bool,
}

pub struct SceneRevisionRequest<'a> {
    pub workdir: &'a Path,
    pub attempt_id: &'a str,
    pub owner_user_id: u64,
    pub scene_id: &'a str,
    pub change: SceneChange<'a>,
    pub hyperframes: &'a Path,
    pub ffmpeg: &'a Path,
    pub ffprobe: &'a Path,
    pub subtitle_font: &'a str,
}

pub struct SceneRevisionResult {
    pub applied: bool,
    pub path: PathBuf,
    pub duration: f64,
    pub version: Option<u64>,
}

pub struct SceneAuthorInput<'a> {
    pub scene: &'a Value,
    pub current_html: &'a str,
    pub instruction: &'a str,
}

/// Verify owner, scene, and requested history before admitting background work.
/// The worker rechecks the disk state and captures the source digests.
pub fn admit_scene_revision(
    workdir: &Path,
    owner: u64,
    scene_id: &str,
    change: SceneChange<'_>,
) -> io::Result<Option<String>> {
    if !valid_id(scene_id) {
        return Err(missing("motion scene not found"));
    }
    let job = owned_job_path(workdir)?;
    let manifest = finished_manifest(&job, owner)?;
    let scenes: Vec<Value> = serde_json::from_slice(&read(&job, Path::new("scenes.json"))?)?;
    if !scenes.iter().any(|scene| scene["id"] == scene_id) {
        return Err(missing("motion scene not found"));
    }
    let scene = Path::new("scenes").join(scene_id);
    if !fs::symlink_metadata(artifact(&job, &scene.join("index.html"))?)?.is_file() {
        return Err(missing("motion scene composition not found"));
    }
    if let SceneChange::Restore(version) = change {
        let index = scene.join(".versions/versions.json");
        if !history(&job, &index)?
            .iter()
            .any(|row| row["version"].as_u64() == Some(version))
        {
            return Err(missing("requested motion scene snapshot does not exist"));
        }
    }
    Ok(manifest["model"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned))
}

pub fn scene_asset_target(
    workdir: &Path,
    owner: u64,
    scene_id: &str,
    desired: Option<&str>,
) -> io::Result<SceneAssetTarget> {
    admit_scene_revision(workdir, owner, scene_id, SceneChange::Render)?;
    let job = workdir.canonicalize()?;
    let scene = Path::new("scenes").join(scene_id);
    let html =
        String::from_utf8(read(&job, &scene.join("index.html"))?).map_err(io::Error::other)?;
    let references = super::engine_helpers::scene_media_refs(&html);
    let reference = match (desired, references.as_slice()) {
        (Some(desired), _) if references.iter().any(|reference| reference == desired) => {
            desired.to_owned()
        }
        (None, [reference]) => reference.clone(),
        _ => return Err(invalid("choose one local media reference from the scene")),
    };
    let file = artifact(&job, &scene.join(&reference))?;
    if !fs::symlink_metadata(file)?.is_file() {
        return Err(missing(
            "scene media reference does not point to an owned file",
        ));
    }
    let suffix = super::assets::ext_of(&reference).map_err(|error| invalid(error.message))?;
    let video = matches!(suffix.as_str(), ".mp4" | ".webm" | ".gif");
    Ok(SceneAssetTarget { reference, video })
}

pub fn revise_scene(
    request: &SceneRevisionRequest<'_>,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
    author: &mut dyn FnMut(SceneAuthorInput<'_>) -> io::Result<String>,
    cancelled: impl Fn() -> bool,
) -> io::Result<SceneRevisionResult> {
    revise_scene_controlled(request, run, author, &cancelled, || !cancelled())
}

pub fn revise_scene_controlled(
    request: &SceneRevisionRequest<'_>,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
    author: &mut dyn FnMut(SceneAuthorInput<'_>) -> io::Result<String>,
    cancelled: impl Fn() -> bool,
    begin_publication: impl FnOnce() -> bool,
) -> io::Result<SceneRevisionResult> {
    if !valid_id(request.scene_id) || !valid_id(request.attempt_id) {
        return Err(invalid("invalid motion scene or attempt id"));
    }
    if cancelled() {
        return Err(stopped());
    }
    let job = owned_job_path(request.workdir)?;
    recover_subtitle_publication(&job, request.owner_user_id)?;
    let stage = job.join(format!(".scene-revision-{}", request.attempt_id));
    fs::create_dir(&stage)?;
    let result = render_and_publish(
        request,
        &job,
        &stage,
        author,
        begin_publication,
        &mut |command| {
            if cancelled() {
                return Err(stopped());
            }
            run(command)
        },
    );
    let _ = fs::remove_dir_all(stage);
    result
}

fn owned_job_path(workdir: &Path) -> io::Result<PathBuf> {
    if !fs::symlink_metadata(workdir)?.is_dir() {
        return Err(missing("motion job not found"));
    }
    workdir.canonicalize()
}

fn render_and_publish(
    request: &SceneRevisionRequest<'_>,
    job: &Path,
    stage: &Path,
    author: &mut dyn FnMut(SceneAuthorInput<'_>) -> io::Result<String>,
    begin_publication: impl FnOnce() -> bool,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
) -> io::Result<SceneRevisionResult> {
    let manifest = finished_manifest(job, request.owner_user_id)?;
    let width = manifest["width"].as_i64().unwrap_or_default();
    let height = manifest["height"].as_i64().unwrap_or_default();
    if width <= 0 || height <= 0 {
        return Err(invalid("motion job has invalid frame dimensions"));
    }
    let mut sources = [
        "job.json",
        "scenes.json",
        "final.srt",
        "subtitle_style.json",
    ]
    .into_iter()
    .map(|name| Source::capture(job, name.into()))
    .collect::<io::Result<Vec<_>>>()?;
    let final_target = Source::capture(job, "final.mp4".into())?;
    let master_target = Source::capture(job, "final_silent.mp4".into())?;
    let scenes: Vec<Value> = serde_json::from_slice(&read(job, Path::new("scenes.json"))?)?;
    let scene = scenes
        .iter()
        .find(|scene| scene["id"] == request.scene_id)
        .ok_or_else(|| missing("motion scene is missing from the storyboard"))?;
    let scene_directory = Path::new("scenes").join(request.scene_id);
    let composition_target = scene_directory.join("index.html");
    let current = String::from_utf8(read(job, &composition_target)?).map_err(io::Error::other)?;
    let original_composition = Source::capture(job, composition_target.clone())?;
    let source_dir = artifact(job, &composition_target)?
        .parent()
        .expect("composition parent")
        .to_owned();
    let candidate_scene = stage.join("composition");
    copy_scene(&source_dir, &candidate_scene, request.scene_id)?;
    let mut replacements = Vec::new();
    let mut evicted = Vec::new();
    let version = match request.change {
        SceneChange::Render => {
            sources.push(original_composition);
            None
        }
        SceneChange::Restore(version) => {
            let version_directory = scene_directory.join(".versions");
            let index = version_directory.join("versions.json");
            if !history(job, &index)?
                .iter()
                .any(|row| row["version"].as_u64() == Some(version))
            {
                return Err(missing("requested motion scene snapshot does not exist"));
            }
            let version_file = version_directory.join(format!("{version}.html"));
            sources.push(Source::capture(job, index)?);
            sources.push(Source::capture(job, version_file.clone())?);
            fs::write(
                candidate_scene.join("index.html"),
                read(job, &version_file)?,
            )?;
            replacements.push(Replacement::prepare(
                original_composition,
                stage,
                "composition/index.html".into(),
            )?);
            Some(version)
        }
        SceneChange::Rewrite(instruction) => {
            let revised = author(SceneAuthorInput {
                scene,
                current_html: &current,
                instruction,
            })?;
            if revised.trim() == current.trim() {
                let published = artifact(job, Path::new("final.mp4"))?;
                let contents = probe(request.ffprobe, &published, run)?;
                let duration = contents["duration"]
                    .as_f64()
                    .filter(|duration| duration.is_finite() && *duration > 0.0)
                    .ok_or_else(|| invalid("published film has no duration"))?;
                return Ok(SceneRevisionResult {
                    applied: false,
                    path: published,
                    duration,
                    version: None,
                });
            }
            let findings = gates::check_composition_html(&revised);
            if !findings.is_empty() {
                return Err(invalid(findings.join(" | ")));
            }
            let mut new_errors = gates::check_text_fidelity(&revised, scene);
            let prior_errors = gates::check_text_fidelity(&current, scene);
            new_errors.retain(|error| !prior_errors.contains(error));
            if !new_errors.is_empty() {
                return Err(invalid(new_errors.join(" | ")));
            }
            fs::write(candidate_scene.join("index.html"), revised)?;
            replacements.push(Replacement::prepare(
                original_composition,
                stage,
                "composition/index.html".into(),
            )?);
            let (version, obsolete) = stage_snapshot(
                job,
                stage,
                &scene_directory,
                "edit",
                instruction,
                &current,
                &mut replacements,
            )?;
            evicted = obsolete;
            Some(version)
        }
        SceneChange::SwapAsset(asset) => {
            if !super::engine_helpers::scene_media_refs(&current).contains(&asset.reference)
                || asset.bytes.is_empty()
                || !matches!(
                    asset.suffix.as_str(),
                    ".mp4" | ".webm" | ".png" | ".jpg" | ".jpeg" | ".webp" | ".avif" | ".gif"
                )
            {
                return Err(invalid(
                    "the target scene asset changed or its replacement is invalid",
                ));
            }
            let old = scene_directory.join(&asset.reference);
            sources.push(Source::capture(job, old)?);
            let relative = Path::new(&asset.reference)
                .with_file_name(format!("media-{}{}", request.attempt_id, asset.suffix));
            let candidate = Path::new("composition").join(&relative);
            fs::write(artifact(stage, &candidate)?, &asset.bytes)?;
            let new_html = current.replace(
                &format!("src=\"{}\"", asset.reference),
                &format!("src=\"{}\"", relative.to_string_lossy()),
            );
            if new_html == current {
                return Err(invalid("the target scene source could not be replaced"));
            }
            fs::write(candidate_scene.join("index.html"), new_html)?;
            replacements.push(Replacement::prepare(
                Source::capture(job, scene_directory.join(relative))?,
                stage,
                candidate,
            )?);
            replacements.push(Replacement::prepare(
                original_composition,
                stage,
                "composition/index.html".into(),
            )?);
            let attribution = PathBuf::from(format!("media-{}.json", request.attempt_id));
            fs::write(
                stage.join(&attribution),
                serde_json::to_vec(&asset.attribution)?,
            )?;
            replacements.push(Replacement::prepare(
                Source::capture(job, scene_directory.join(&attribution))?,
                stage,
                attribution,
            )?);
            let (version, obsolete) = stage_snapshot(
                job,
                stage,
                &scene_directory,
                "swap_asset",
                &asset.query,
                &current,
                &mut replacements,
            )?;
            evicted = obsolete;
            Some(version)
        }
    };

    let rendered = stage.join("scene.mp4");
    let quality = manifest["quality"]
        .as_str()
        .filter(|quality| matches!(*quality, "draft" | "standard" | "high"))
        .unwrap_or("standard");
    checked(
        run,
        Command::new(request.hyperframes)
            .current_dir(&candidate_scene)
            .arg("render")
            .arg(&candidate_scene)
            .args(["--quality", quality, "--fps"])
            .arg(FPS.to_string())
            .arg("-o")
            .arg(&rendered),
        "motion scene renderer failed",
    )?;
    let rendered_probe = probe(request.ffprobe, &rendered, run)?;
    let scene_duration = scene["render_duration_s"].as_f64().unwrap_or(
        scene["end"].as_f64().unwrap_or_default() - scene["start"].as_f64().unwrap_or_default(),
    );
    verify_media(&rendered_probe, width, height, scene_duration, false)?;

    let mut clips = Vec::with_capacity(scenes.len());
    let mut probes = Vec::with_capacity(scenes.len());
    let mut seen = std::collections::HashSet::new();
    for row in &scenes {
        let id = row["id"]
            .as_str()
            .filter(|id| valid_id(id))
            .ok_or_else(|| invalid("invalid scene id in motion storyboard"))?;
        if !seen.insert(id) {
            return Err(invalid("duplicate motion storyboard scene"));
        }
        let relative = Path::new("scenes").join(id).join(format!("{id}.mp4"));
        if id == request.scene_id {
            replacements.push(Replacement::prepare(
                Source::capture(job, relative)?,
                stage,
                "scene.mp4".into(),
            )?);
            clips.push(rendered.to_string_lossy().into_owned());
            probes.push(rendered_probe.clone());
        } else {
            sources.push(Source::capture(job, relative.clone())?);
            let sibling = artifact(job, &relative)?;
            probes.push(probe(request.ffprobe, &sibling, run)?);
            clips.push(sibling.to_string_lossy().into_owned());
        }
    }

    let master = stage.join("master.mp4");
    assemble_master(request, &scenes, &clips, &probes, &rendered, &master, run)?;
    let published = artifact(job, Path::new("final.mp4"))?;
    let prior = probe(request.ffprobe, &published, run)?;
    let duration = prior["duration"]
        .as_f64()
        .filter(|value| *value > 0.0)
        .ok_or_else(|| invalid("published film has no duration"))?;
    let expected_audio = prior["has_audio"] == true;
    if !expected_audio && (manifest["narration"] == true || job.join("audio_plan.json").is_file()) {
        return Err(invalid(
            "published film is missing its requested soundtrack",
        ));
    }
    verify_media(
        &probe(request.ffprobe, &master, run)?,
        width,
        height,
        duration,
        false,
    )?;
    let final_media = stage.join("film.mp4");
    compose_final(
        request,
        job,
        stage,
        &manifest,
        &master,
        &published,
        &final_media,
        run,
    )?;
    let final_probe = probe(request.ffprobe, &final_media, run)?;
    verify_media(&final_probe, width, height, duration, expected_audio)?;
    replacements.push(Replacement::prepare(
        master_target,
        stage,
        "master.mp4".into(),
    )?);
    replacements.push(Replacement::prepare(
        final_target,
        stage,
        "film.mp4".into(),
    )?);
    scene_publication::publish(
        job,
        stage,
        request.owner_user_id,
        sources,
        replacements,
        || !begin_publication(),
    )?;
    for path in evicted {
        let _ = fs::remove_file(path);
    }
    Ok(SceneRevisionResult {
        applied: true,
        path: published,
        duration: final_probe["duration"].as_f64().unwrap_or(duration),
        version,
    })
}

fn assemble_master(
    request: &SceneRevisionRequest<'_>,
    scenes: &[Value],
    clips: &[String],
    probes: &[Value],
    rendered: &Path,
    output: &Path,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
) -> io::Result<()> {
    if clips.len() == 1 {
        fs::copy(rendered, output)?;
        return Ok(());
    }
    let specified = scenes
        .iter()
        .all(|scene| scene["timeline_contract_version"].is_string());
    let plan = specified.then(|| Value::Array(timeline::transition_plan(scenes)));
    let transitions = concat::normalise_transitions(plan.as_ref(), clips.len())
        .map_err(|error| invalid(error.message))?;
    let (args, _) =
        concat::transition_args("", clips, probes, &transitions, &output.to_string_lossy())
            .map_err(|error| invalid(error.message))?;
    checked(
        run,
        Command::new(request.ffmpeg)
            .arg("-nostdin")
            .args(&args[1..]),
        "motion scene assembly failed",
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn compose_final(
    request: &SceneRevisionRequest<'_>,
    job: &Path,
    stage: &Path,
    manifest: &Value,
    master: &Path,
    previous_film: &Path,
    output: &Path,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
) -> io::Result<()> {
    let mut command = Command::new(request.ffmpeg);
    command
        .current_dir(stage)
        .args(["-nostdin", "-loglevel", "warning", "-n", "-i"])
        .arg(master)
        .arg("-i")
        .arg(previous_film)
        .args(["-map", "0:v:0", "-map", "1:a:0?", "-c:a", "copy"]);
    if manifest["burn_in"] == true {
        let text =
            String::from_utf8(read(job, Path::new("final.srt"))?).map_err(io::Error::other)?;
        let (entries, skipped) = srt::parse_srt(&text);
        if entries.is_empty() || skipped != 0 {
            return Err(invalid("film is missing valid timed subtitles"));
        }
        let mut style = subtitle::style_geometry(
            manifest["width"].as_i64().unwrap_or_default(),
            manifest["height"].as_i64().unwrap_or_default(),
            request.subtitle_font,
            "",
        );
        match read(job, Path::new("subtitle_style.json")) {
            Ok(bytes) => {
                let saved: Value = serde_json::from_slice(&bytes)?;
                style = subtitle::apply_style_overrides(&style, &saved["overrides"])
                    .map_err(|error| invalid(error.message))?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let cues: Vec<_> = entries.iter().map(srt::SrtEntry::to_value).collect();
        let ass = subtitle::build_ass_from_cues(&cues, &style);
        fs::write(
            stage.join("subtitles.ass"),
            ass["ass"]
                .as_str()
                .ok_or_else(|| invalid("subtitle compilation failed"))?,
        )?;
        command.args([
            "-vf",
            stage_subtitle_filter(stage, manifest)?,
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-crf",
            "18",
            "-preset",
            "medium",
        ]);
        let rendered = checked(
            run,
            command.args(["-movflags", "+faststart"]).arg(output),
            "motion scene subtitle mux failed",
        )?;
        if concat::font_burn_failed(&String::from_utf8_lossy(&rendered.stderr)) {
            return Err(invalid("subtitle renderer could not find a fallback font"));
        }
        super::subtitle_frames::verify_subtitle_frames(
            request.ffmpeg,
            master,
            output,
            &entries,
            &style,
            run,
        )?;
    } else {
        checked(
            run,
            command
                .args(["-c:v", "copy", "-movflags", "+faststart"])
                .arg(output),
            "motion scene soundtrack mux failed",
        )?;
    }
    Ok(())
}

fn stage_snapshot(
    job: &Path,
    stage: &Path,
    scene: &Path,
    operation: &str,
    summary: &str,
    previous_html: &str,
    replacements: &mut Vec<Replacement>,
) -> io::Result<(u64, Vec<PathBuf>)> {
    let directory = scene.join(".versions");
    let parent = job.join(&directory);
    match fs::create_dir(&parent) {
        Ok(()) => {
            super::subtitle_publication::sync_directory(parent.parent().expect("scene folder"))?
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let index = directory.join("versions.json");
    let source = Source::capture(job, index.clone())?;
    let mut rows = history(job, &index)?;
    let version = rows
        .iter()
        .filter_map(|row| row["version"].as_u64())
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| invalid("scene version range exhausted"))?;
    let snapshot = directory.join(format!("{version}.html"));
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    rows.push(json!({
        "version": version, "op": operation, "summary": summary.chars().take(400).collect::<String>(),
        "bytes": previous_html.len(), "ts": timestamp,
    }));
    let excess = rows.len().saturating_sub(MAX_SCENE_VERSIONS);
    let mut evicted = Vec::new();
    for row in rows.drain(..excess) {
        if let Some(prior_version) = row["version"].as_u64() {
            evicted.push(artifact(
                job,
                &directory.join(format!("{prior_version}.html")),
            )?);
        }
    }
    fs::write(stage.join("snapshot.html"), previous_html)?;
    fs::write(stage.join("versions.json"), serde_json::to_vec(&rows)?)?;
    replacements.push(Replacement::prepare(
        Source::capture(job, snapshot)?,
        stage,
        "snapshot.html".into(),
    )?);
    replacements.push(Replacement::prepare(source, stage, "versions.json".into())?);
    Ok((version, evicted))
}

fn history(job: &Path, path: &Path) -> io::Result<Vec<Value>> {
    match read(job, path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(Into::into),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn copy_scene(source: &Path, destination: &Path, scene_id: &str) -> io::Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".versions" || name == format!("{scene_id}.mp4").as_str() {
            continue;
        }
        let kind = entry.file_type()?;
        let target = destination.join(&name);
        if kind.is_dir() {
            copy_scene(&entry.path(), &target, scene_id)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        } else {
            return Err(invalid(
                "motion composition contains a linked or special file",
            ));
        }
    }
    Ok(())
}

fn read(job: &Path, path: &Path) -> io::Result<Vec<u8>> {
    let file = artifact(job, path)?;
    if !fs::symlink_metadata(&file)?.is_file() {
        return Err(invalid("motion artifact is not a regular file"));
    }
    fs::read(file)
}

fn checked(
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
    command: &mut Command,
    message: &str,
) -> io::Result<Output> {
    let output = run(command)?;
    if !output.status.success() {
        return Err(io::Error::other(message.to_owned()));
    }
    Ok(output)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn missing(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, message)
}

fn finished_manifest(job: &Path, owner: u64) -> io::Result<Value> {
    let manifest = owned_manifest(job, owner)?;
    if !matches!(manifest["state"].as_str(), Some("done" | "degraded")) {
        return Err(invalid(
            "motion job must be finished before revising a scene",
        ));
    }
    Ok(manifest)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "scene revision cancelled")
}

#[cfg(test)]
#[path = "scene_revision_tests.rs"]
mod tests;
