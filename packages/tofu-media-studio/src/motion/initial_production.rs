//! Durable initial production of a silent film from inline SRT.
//! Only the shared media publisher can expose a verified finished film.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::scene_publication::{self, Replacement, Source};
use super::subtitle_publication::{recover_subtitle_publication, sync_directory};
use super::subtitle_revision::{burn_verified_subtitles, probe, verify_media, SubtitleBurn};
use super::{
    concat, engine_helpers, gates, runtime_assets, srt, storyboard, subtitle, template, timeline,
};

#[path = "initial_sources.rs"]
mod initial_sources;
pub use initial_sources::{accept_initial_video_from_artifact, InitialVideoArtifact};

pub const INITIAL_TASK_PREFIX: &str = "motion-initial-";
/// Use this boundary before entering the native initial-motion job namespace.
pub fn is_initial_task_id(task: &str) -> bool {
    task.strip_prefix(INITIAL_TASK_PREFIX)
        .is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
}

const REQUEST: &str = "initial_request.json";
const MANIFEST: &str = "job.json";
const STAGE: &str = ".initial-render";
const FPS: f64 = 30.0;
const GSAP_NAME: &str = "gsap-3.14.2.min.js";
const GSAP: &[u8] = include_bytes!("../../../../lib/motion_video/vendor/gsap-3.14.2.min.js");

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InitialVideoSpec {
    pub srt: String,
    pub width: i64,
    pub height: i64,
    pub quality: String,
}

#[derive(PartialEq, Serialize, Deserialize)]
struct StoredRequest {
    version: u64,
    tenant_id: u64,
    owner_user_id: u64,
    spec: InitialVideoSpec,
    // Keep the original request encoding and task ID when burning is disabled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    burn_in: bool,
    #[serde(default, skip_serializing_if = "is_first_attempt")]
    attempt: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    storyboard: Option<Vec<Value>>,
}

fn is_first_attempt(attempt: &u64) -> bool {
    *attempt == 0
}

#[derive(Debug)]
pub struct InitialVideoAcceptance {
    pub task_id: String,
    pub workdir: PathBuf,
    pub deduped: bool,
    pub terminal: bool,
}

pub struct InitialVideoRender<'a> {
    pub workdir: &'a Path,
    pub tenant_id: u64,
    pub owner_user_id: u64,
    pub hyperframes: &'a Path,
    pub ffmpeg: &'a Path,
    pub ffprobe: &'a Path,
}

#[derive(Debug)]
pub struct InitialVideoResult {
    pub path: PathBuf,
    pub duration: f64,
    pub scenes: usize,
}

/// The scope and exact input identify a durable sequence of attempts. Repeat
/// submissions reuse an unfinished or successful attempt and open a new
/// attempt after a durable failure or cancellation.
pub fn accept_initial_video(
    data_dir: &Path,
    tenant_id: u64,
    owner_user_id: u64,
    spec: &InitialVideoSpec,
) -> io::Result<InitialVideoAcceptance> {
    accept_initial_video_with_subtitles(data_dir, tenant_id, owner_user_id, spec, false)
}

pub fn accept_initial_video_with_subtitles(
    data_dir: &Path,
    tenant_id: u64,
    owner_user_id: u64,
    spec: &InitialVideoSpec,
    burn_in: bool,
) -> io::Result<InitialVideoAcceptance> {
    admit_initial_video(data_dir, tenant_id, owner_user_id, spec, burn_in, None)
}

fn admit_initial_video(
    data_dir: &Path,
    tenant_id: u64,
    owner_user_id: u64,
    spec: &InitialVideoSpec,
    burn_in: bool,
    storyboard: Option<Vec<Value>>,
) -> io::Result<InitialVideoAcceptance> {
    if tenant_id == 0 || owner_user_id == 0 {
        return Err(invalid(
            "motion production requires an owning tenant and user",
        ));
    }
    let mut request = StoredRequest {
        version: 1,
        tenant_id,
        owner_user_id,
        spec: spec.clone(),
        burn_in,
        attempt: 0,
        storyboard,
    };
    let (scenes, _) = storyboard_for(&request)?;
    let mut encoded = serde_json::to_vec(&request)?;
    let first_task_id = task_id_for(&encoded);
    let jobs = directory(
        &directory(&data_dir.canonicalize()?, "motion_video")?,
        "jobs",
    )?;
    let _lock = lock(&jobs.join(".initial-admission.lock"), false)?;
    // The atomically admitted jobs are the lineage. Walking it under the
    // admission lock avoids a separate head pointer that can lag on restart.
    let (task_id, workdir) = loop {
        let task_id = task_id_for(&encoded);
        let workdir = jobs.join(&task_id);
        let Some(meta) = metadata(&workdir)? else {
            break (task_id, workdir);
        };
        if !meta.is_dir()
            || serde_json::from_slice::<StoredRequest>(&read(&workdir.join(REQUEST))?)? != request
        {
            return Err(invalid("motion production request identity changed"));
        }
        let state = job_manifest(&workdir, tenant_id, owner_user_id)?;
        match state["state"].as_str() {
            Some("queued" | "running" | "done") => {
                return Ok(InitialVideoAcceptance {
                    task_id,
                    workdir,
                    deduped: true,
                    terminal: is_terminal(&state),
                });
            }
            Some("failed" | "aborted") => {
                request.attempt = request
                    .attempt
                    .checked_add(1)
                    .ok_or_else(|| invalid("motion production attempt number overflow"))?;
                encoded = serde_json::to_vec(&request)?;
            }
            _ => return Err(invalid("invalid motion production state")),
        }
    };
    let staging_name = format!(".{task_id}.accept");
    clear_directory(&jobs.join(&staging_name))?;
    let staging = directory(&jobs, &staging_name)?;
    let result = (|| {
        write_new(&staging.join(REQUEST), &encoded)?;
        let storyboard_subtitles;
        let source_subtitles = if request.storyboard.is_some() {
            storyboard_subtitles = engine_helpers::build_sidecar_srt(&scenes);
            &storyboard_subtitles
        } else {
            &spec.srt
        };
        write_new(
            &staging.join("transcription.srt"),
            source_subtitles.as_bytes(),
        )?;
        let mut manifest = json!({
            "schema_version":1, "task_id":task_id, "user_id":owner_user_id, "tenant_id":tenant_id,
            "source_kind":"scenes", "width":spec.width, "height":spec.height, "quality":spec.quality,
            "narration":false, "burn_in":burn_in, "state":"queued", "initial_production_version":1,
        });
        if request.attempt > 0 {
            manifest["initial_attempt"] = json!(request.attempt);
            manifest["initial_request_task_id"] = json!(first_task_id);
        }
        write_new(&staging.join(MANIFEST), &serde_json::to_vec(&manifest)?)?;
        sync_directory(&staging)?;
        fs::rename(&staging, &workdir)?;
        sync_directory(&jobs)
    })();
    if result.is_err() {
        let _ = clear_directory(&staging);
    }
    result?;
    Ok(InitialVideoAcceptance {
        task_id,
        workdir,
        deduped: false,
        terminal: false,
    })
}

fn task_id_for(encoded: &[u8]) -> String {
    format!("{INITIAL_TASK_PREFIX}{:x}", Sha256::digest(encoded))
}

/// A second executor receives WouldBlock while the original worker holds the
/// job lock. After executor exit, the lock is reusable and the unchanged job
/// can be recovered. The writer holds this lock until it has settled.
pub fn render_initial_video(
    request: &InitialVideoRender<'_>,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
    is_cancelled: impl Fn() -> bool,
    begin_publication: impl FnOnce() -> bool,
) -> io::Result<InitialVideoResult> {
    if !fs::symlink_metadata(request.workdir)?.is_dir() {
        return Err(missing("motion production job was not found"));
    }
    let job = request.workdir.canonicalize()?;
    job_manifest(&job, request.tenant_id, request.owner_user_id)?;
    let _run_lock = lock(&job.join(".initial-worker.lock"), true)?;
    recover_subtitle_publication(&job, request.owner_user_id)?;
    let mut manifest = job_manifest(&job, request.tenant_id, request.owner_user_id)?;
    if is_terminal(&manifest) {
        return finished_result(&job, &manifest);
    }
    let stored: StoredRequest = serde_json::from_slice(&read(&job.join(REQUEST))?)?;
    if stored.version != 1
        || stored.owner_user_id != request.owner_user_id
        || stored.tenant_id != request.tenant_id
        || manifest["width"] != stored.spec.width
        || manifest["height"] != stored.spec.height
        || manifest["quality"] != stored.spec.quality
        || manifest["burn_in"] != stored.burn_in
        || manifest["initial_attempt"].as_u64().unwrap_or(0) != stored.attempt
        || manifest["task_id"] != task_id_for(&serde_json::to_vec(&stored)?)
    {
        return Err(invalid("motion production inputs changed after admission"));
    }

    let stage = job.join(STAGE);
    clear_directory(&stage)?;
    fs::create_dir(&stage)?;
    manifest["state"] = json!("running");
    replace_manifest(&job, &manifest)?;
    let result = render_and_publish(
        request,
        &job,
        &stage,
        &stored,
        &manifest,
        &mut |command| {
            if is_cancelled() {
                return Err(cancelled());
            }
            run(command)
        },
        || !is_cancelled() && begin_publication(),
    );
    if let Err(error) = &result {
        // A durable publication receipt retains control of its verdict.
        if !scene_publication::is_pending(&job)?
            && !is_terminal(&job_manifest(
                &job,
                request.tenant_id,
                request.owner_user_id,
            )?)
        {
            manifest["state"] = json!(if error.kind() == io::ErrorKind::Interrupted {
                "aborted"
            } else {
                "failed"
            });
            replace_manifest(&job, &manifest)?;
        }
        let _ = clear_directory(&stage);
    }
    result
}

fn storyboard_for(request: &StoredRequest) -> io::Result<(Vec<Value>, Value)> {
    let spec = &request.spec;
    if !matches!(
        (spec.width, spec.height),
        (1080, 1440 | 1920 | 1080) | (1920, 1080)
    ) || !matches!(spec.quality.as_str(), "draft" | "standard" | "high")
    {
        return Err(invalid("invalid motion production aspect or quality"));
    }
    if let Some(saved) = &request.storyboard {
        return Ok(with_timeline(saved.clone()));
    }
    let (entries, skipped) = srt::parse_srt(&spec.srt);
    if entries.is_empty() || skipped != 0 {
        return Err(invalid(
            "motion production requires well-formed timed SRT cues",
        ));
    }
    let mut entries: Vec<_> = entries.iter().map(srt::SrtEntry::to_value).collect();
    let (start, _) = srt::total_span(&entries);
    for cue in &mut entries {
        cue["start"] = json!(cue["start"].as_f64().unwrap_or_default() - start);
        cue["end"] = json!(cue["end"].as_f64().unwrap_or_default() - start);
    }
    let span = srt::total_span(&entries);
    // Original fallback storyboard defaults and template duration floor.
    let scenes = storyboard::build_storyboard(&entries, 2.0, 6.0, 12.0);
    let findings = gates::check_storyboard(&json!(scenes), [span.0, span.1], 0.1);
    if !findings.is_empty() {
        return Err(invalid(findings.join(" | ")));
    }
    Ok(with_timeline(scenes))
}

fn with_timeline(mut scenes: Vec<Value>) -> (Vec<Value>, Value) {
    for scene in &mut scenes {
        let duration =
            scene["end"].as_f64().unwrap_or_default() - scene["start"].as_f64().unwrap_or_default();
        scene["content_duration_s"] = json!(duration.max(0.5));
    }
    timeline::normalise_timeline_contract(&scenes, None, FPS)
}

fn render_and_publish(
    request: &InitialVideoRender<'_>,
    job: &Path,
    stage: &Path,
    stored: &StoredRequest,
    manifest: &Value,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
    begin_publication: impl FnOnce() -> bool,
) -> io::Result<InitialVideoResult> {
    let spec = &stored.spec;
    let (scenes, timeline) = storyboard_for(stored)?;
    if format!("{:x}", Sha256::digest(GSAP)) != runtime_assets::GSAP_SHA256 {
        return Err(invalid(
            "embedded GSAP does not match the verified runtime asset",
        ));
    }
    let staged_scenes = directory(stage, "scenes")?;
    let job_scenes = directory(job, "scenes")?;
    let mut replacements = Vec::new();
    let mut clips = Vec::new();
    let mut probes = Vec::new();
    for (index, scene) in scenes.iter().enumerate() {
        let id = scene["id"].as_str().expect("generated scene id");
        let local = directory(&staged_scenes, id)?;
        let target = directory(&job_scenes, id)?;
        let duration = scene["render_duration_s"]
            .as_f64()
            .expect("generated scene duration");
        let html = template::render_scene_html(
            scene,
            spec.width,
            spec.height,
            Some(duration),
            index + 1,
            scenes.len(),
            None,
        );
        let findings = gates::check_composition_html(&html);
        if !findings.is_empty() {
            return Err(invalid(findings.join(" | ")));
        }
        write_new(&directory(&local, "assets")?.join(GSAP_NAME), GSAP)?;
        write_new(&local.join("index.html"), html.as_bytes())?;
        directory(&target, "assets")?;
        let clip_name = format!("{id}.mp4");
        let clip = local.join(&clip_name);
        checked(
            run(Command::new(request.hyperframes)
                .current_dir(&local)
                .arg("render")
                .arg(&local)
                .args(["--quality", &spec.quality, "--fps", "30", "-o"])
                .arg(&clip))?,
            "film scene render failed",
        )?;
        require_file(&clip)?;
        let info = probe(request.ffprobe, &clip, run)?;
        verify_media(&info, spec.width, spec.height, duration, false)?;
        let relative = Path::new("scenes").join(id);
        for path in [
            relative.join("index.html"),
            relative.join("assets").join(GSAP_NAME),
            relative.join(&clip_name),
        ] {
            replacements.push(replacement(job, stage, path)?);
        }
        clips.push(clip);
        probes.push(info);
    }
    let master = stage.join("final_silent.mp4");
    if let [clip] = clips.as_slice() {
        fs::copy(clip, &master)?;
    } else {
        let transitions = concat::normalise_transitions(timeline.get("transitions"), clips.len())
            .map_err(|error| invalid(error.to_string()))?;
        let input_paths = clips
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let (args, _) = concat::transition_args(
            "",
            &input_paths,
            &probes,
            &transitions,
            &master.to_string_lossy(),
        )
        .map_err(|error| invalid(error.to_string()))?;
        checked(
            run(Command::new(request.ffmpeg)
                .arg("-nostdin")
                .args(&args[1..]))?,
            "film composition failed",
        )?;
    }
    require_file(&master)?;
    let info = probe(request.ffprobe, &master, run)?;
    let expected = timeline["duration_s"]
        .as_f64()
        .expect("generated film duration");
    verify_media(&info, spec.width, spec.height, expected, false)?;
    let duration = info["duration"].as_f64().expect("verified film duration");
    let sidecar = engine_helpers::build_sidecar_srt(&scenes);
    write_new(&stage.join("final.srt"), sidecar.as_bytes())?;
    let duration = if manifest["burn_in"] == true {
        let (cues, skipped) = srt::parse_srt(&sidecar);
        if cues.is_empty() || skipped != 0 {
            return Err(invalid("the film has no valid timed subtitle sidecar"));
        }
        let style = subtitle::style_geometry(spec.width, spec.height, "", "");
        let verified = burn_verified_subtitles(
            &SubtitleBurn {
                stage,
                master: &master,
                previous: None,
                duration,
                audio: false,
                // Initial inline production uses the installed default fonts.
                manifest: &Value::Null,
                style: &style,
                ffmpeg: request.ffmpeg,
                ffprobe: request.ffprobe,
            },
            &cues,
            run,
        )?;
        let style_snapshot = json!({"overrides": {
            "font_name":style["font_name"], "font_px":style["font_px"],
            "margin_v":style["margin_v"], "outline":style["outline"],
        }});
        write_new(
            &stage.join("subtitle_style.json"),
            &serde_json::to_vec(&style_snapshot)?,
        )?;
        replacements.push(replacement(
            job,
            stage,
            PathBuf::from("subtitle_style.json"),
        )?);
        verified.duration
    } else {
        fs::copy(master, stage.join("final.mp4"))?;
        duration
    };
    write_new(&stage.join("scenes.json"), &serde_json::to_vec(&scenes)?)?;
    let mut final_manifest = manifest.clone();
    final_manifest["state"] = json!("done");
    final_manifest["duration"] = json!(duration);
    final_manifest["total_scenes"] = json!(scenes.len());
    final_manifest["final_path"] = json!("final.mp4");
    write_new(&stage.join(MANIFEST), &serde_json::to_vec(&final_manifest)?)?;
    for path in [
        "final_silent.mp4",
        "final.mp4",
        "final.srt",
        "scenes.json",
        MANIFEST,
    ] {
        replacements.push(replacement(job, stage, PathBuf::from(path))?);
    }
    scene_publication::publish(
        job,
        stage,
        request.owner_user_id,
        Vec::new(),
        replacements,
        || !begin_publication(),
    )?;
    finished_result(job, &final_manifest)
}

fn replacement(job: &Path, stage: &Path, path: PathBuf) -> io::Result<Replacement> {
    Replacement::prepare(Source::capture(job, path.clone())?, stage, path)
}

fn finished_result(job: &Path, manifest: &Value) -> io::Result<InitialVideoResult> {
    match manifest["state"].as_str() {
        Some("done") => {
            let path = job.join("final.mp4");
            require_file(&path)?;
            let duration = manifest["duration"]
                .as_f64()
                .filter(|value| *value > 0.0)
                .ok_or_else(|| invalid("invalid published film duration"))?;
            let scenes = manifest["total_scenes"]
                .as_u64()
                .and_then(|count| usize::try_from(count).ok())
                .filter(|count| *count != 0)
                .ok_or_else(|| invalid("invalid published scene count"))?;
            Ok(InitialVideoResult {
                path,
                duration,
                scenes,
            })
        }
        Some("aborted") => Err(cancelled()),
        _ => Err(io::Error::other("motion production failed")),
    }
}

fn job_manifest(job: &Path, tenant_id: u64, owner_user_id: u64) -> io::Result<Value> {
    let state: Value = serde_json::from_slice(&read(&job.join(MANIFEST))?)?;
    let task = state["task_id"].as_str().unwrap_or_default();
    if tenant_id == 0
        || owner_user_id == 0
        || state["tenant_id"] != tenant_id
        || state["user_id"] != owner_user_id
        || state["initial_production_version"] != 1
        || !is_initial_task_id(task)
        || job.file_name().and_then(|name| name.to_str()) != Some(task)
    {
        return Err(missing("motion production job was not found"));
    }
    Ok(state)
}

fn is_terminal(manifest: &Value) -> bool {
    matches!(
        manifest["state"].as_str(),
        Some("done" | "failed" | "aborted")
    )
}

fn replace_manifest(job: &Path, manifest: &Value) -> io::Result<()> {
    let staged = job.join(".initial-job.json");
    if metadata(&staged)?.is_some() {
        fs::remove_file(&staged)?;
    }
    write_new(&staged, &serde_json::to_vec(manifest)?)?;
    fs::rename(staged, job.join(MANIFEST))?;
    sync_directory(job)
}

fn checked(output: Output, failure: &str) -> io::Result<()> {
    if !output.status.success() {
        return Err(io::Error::other(failure.to_owned()));
    }
    Ok(())
}

fn lock(path: &Path, nonblocking: bool) -> io::Result<File> {
    if metadata(path)?.is_some_and(|metadata| !metadata.is_file()) {
        return Err(invalid("invalid motion lock"));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    if nonblocking {
        FileExt::try_lock_exclusive(&file)?;
    } else {
        FileExt::lock_exclusive(&file)?;
    }
    Ok(file)
}

fn directory(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let path = parent.join(name);
    match fs::create_dir(&path) {
        Ok(()) => sync_directory(parent)?,
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&path)?.is_dir() =>
        {
            ()
        }
        Err(error) => return Err(error),
    }
    Ok(path)
}

fn clear_directory(path: &Path) -> io::Result<()> {
    if let Some(metadata) = metadata(path)? {
        if !metadata.is_dir() {
            return Err(invalid("invalid motion staging directory"));
        }
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn require_file(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(invalid("invalid motion artifact file"));
    }
    Ok(())
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    require_file(path)?;
    fs::read(path)
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn missing(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, message)
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "motion production cancelled")
}

#[cfg(all(test, unix))]
#[path = "initial_production_tests.rs"]
mod tests;
