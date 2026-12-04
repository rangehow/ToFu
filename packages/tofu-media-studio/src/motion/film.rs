//! Render and publish a native motion film from timed scenes.

use super::scene_publication::{self, Replacement, Source};
use super::subtitle_publication::{locked_job, sync_directory};
use super::subtitle_revision::{owned_manifest, probe, stage_subtitle_filter, verify_media};
use super::{
    audio_cues, concat, gates, runtime_assets, srt, storyboard, subtitle, template, timeline,
};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::process::{Command, Output};

const FPS: f64 = 30.0;
const FILM_PUBLICATION_STAGE: &str = ".film-publication-stage";

pub struct FilmRequest<'a> {
    pub directory: &'a Path,
    pub manifest: &'a Value,
    pub scenes: &'a [Value],
    pub renderer: &'a Path,
    pub ffmpeg: &'a Path,
    pub ffprobe: &'a Path,
    pub audio_plan: Option<(&'a Value, &'a Path)>,
}

pub fn storyboard_from_subtitles(text: &str) -> io::Result<Vec<Value>> {
    let (entries, skipped) = srt::parse_srt(text);
    if entries.is_empty() || skipped != 0 {
        return Err(invalid("expected timed SRT captions"));
    }
    let entries = entries
        .iter()
        .map(srt::SrtEntry::to_value)
        .collect::<Vec<_>>();
    Ok(storyboard::build_storyboard(&entries, 3.0, 6.0, 12.0))
}

pub fn render_film(
    request: &FilmRequest<'_>,
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
    author: &mut dyn FnMut(&Value, &str) -> io::Result<Option<String>>,
    speak: &mut dyn FnMut(&str) -> io::Result<Option<Vec<u8>>>,
    announce: impl Fn(&str),
    begin_publication: impl FnOnce() -> bool,
) -> io::Result<Value> {
    let mut manifest = request.manifest.clone();
    let width = manifest["width"].as_i64().unwrap_or_default();
    let height = manifest["height"].as_i64().unwrap_or_default();
    if width <= 0 || height <= 0 || request.scenes.is_empty() {
        return Err(invalid("motion film needs dimensions and timed scenes"));
    }
    let mut identities = std::collections::HashSet::new();
    for scene in request.scenes {
        let valid_id = scene["id"].as_str().is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
                && identities.insert(id)
        });
        let valid_span = matches!((scene["start"].as_f64(), scene["end"].as_f64()),
            (Some(start), Some(end)) if start >= 0.0 && end - start >= 0.5);
        if !valid_id || !valid_span || !scene["text"].is_string() {
            return Err(invalid("invalid motion storyboard scene"));
        }
    }

    let (scenes, timing) = timeline::normalise_timeline_contract(request.scenes, None, FPS);
    let duration = timing["duration_s"]
        .as_f64()
        .ok_or_else(|| invalid("missing film duration"))?;
    let quality = manifest["quality"].as_str().unwrap_or("standard");
    let scene_root = request.directory.join("scenes");
    fs::create_dir(&scene_root)?;
    let mut clips = Vec::with_capacity(scenes.len());
    let mut probes = Vec::with_capacity(scenes.len());
    let mut authored = 0;
    for (index, scene) in scenes.iter().enumerate() {
        let id = scene["id"].as_str().expect("validated scene id");
        let dir = scene_root.join(id);
        fs::create_dir(&dir)?;
        runtime_assets::stage_vendored_gsap(&dir)?;
        let seconds = scene["render_duration_s"]
            .as_f64()
            .ok_or_else(|| invalid("missing scene duration"))?;
        let baseline = template::render_scene_html(
            scene,
            width,
            height,
            Some(seconds),
            index + 1,
            scenes.len(),
            None,
        );
        let proposed = author(scene, &baseline)?;
        let composition = if let Some(html) = proposed.filter(|html| {
            gates::check_composition_html(html).is_empty()
                && gates::check_text_fidelity(html, scene).is_empty()
        }) {
            authored += 1;
            html
        } else {
            baseline
        };
        let composition = runtime_assets::localise_gsap_html_rewrite(
            &composition,
            runtime_assets::GSAP_RELATIVE_PATH,
        );
        write_file(&dir.join("index.html"), composition.as_bytes())?;
        let clip = dir.join(format!("{id}.mp4"));
        execute(
            run,
            Command::new(request.renderer)
                .current_dir(&dir)
                .arg("render")
                .arg(&dir)
                .args(["--quality", quality, "--fps", "30", "-o"])
                .arg(&clip),
            "motion renderer failed",
        )?;
        let media = probe(request.ffprobe, &clip, run)?;
        verify_media(&media, width, height, seconds, false)?;
        File::open(&clip)?.sync_all()?;
        sync_directory(&dir)?;
        clips.push(clip);
        probes.push(media);
        announce(id);
    }

    let master = request.directory.join("final_silent.mp4");
    if clips.len() == 1 {
        fs::copy(&clips[0], &master)?;
    } else {
        let inputs = clips
            .iter()
            .map(|clip| clip.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let transition_plan = Value::Array(timeline::transition_plan(&scenes));
        let transitions = concat::normalise_transitions(Some(&transition_plan), clips.len())
            .map_err(|error| invalid(error.message))?;
        let (args, _) = concat::transition_args(
            "",
            &inputs,
            &probes,
            &transitions,
            &master.to_string_lossy(),
        )
        .map_err(|error| invalid(error.message))?;
        execute(
            run,
            Command::new(request.ffmpeg)
                .arg("-nostdin")
                .args(&args[1..]),
            "motion film assembly failed",
        )?;
    }
    verify_media(
        &probe(request.ffprobe, &master, run)?,
        width,
        height,
        duration,
        false,
    )?;
    File::open(&master)?.sync_all()?;

    let mut captions = String::new();
    let mut cues = Vec::with_capacity(scenes.len());
    for (index, scene) in scenes.iter().enumerate() {
        let start = scene["timeline_start_s"]
            .as_f64()
            .expect("normalized scene start");
        let end = scene["timeline_end_s"]
            .as_f64()
            .expect("normalized scene end");
        let text = scene["text"].as_str().expect("validated scene caption");
        use std::fmt::Write;
        writeln!(
            &mut captions,
            "{}\n{} --> {}\n{}\n",
            index + 1,
            srt::format_timestamp(start),
            srt::format_timestamp(end),
            text
        )
        .expect("string write");
        cues.push(json!({"start":start,"end":end,"text":text}));
    }
    write_file(
        &request.directory.join("scenes.json"),
        &serde_json::to_vec(&scenes)?,
    )?;
    write_file(&request.directory.join("final.srt"), captions.as_bytes())?;

    let muted = request.directory.join(".video-candidate.mp4");
    if manifest["burn_in"] == true {
        let style = subtitle::style_geometry(width, height, "", "");
        let ass = subtitle::build_ass_from_cues(&cues, &style);
        write_file(
            &request.directory.join("subtitles.ass"),
            ass["ass"]
                .as_str()
                .ok_or_else(|| invalid("subtitle compilation failed"))?
                .as_bytes(),
        )?;
        let filter = stage_subtitle_filter(request.directory, &manifest)?;
        let rendered = execute(
            run,
            Command::new(request.ffmpeg)
                .current_dir(request.directory)
                .args(["-nostdin", "-loglevel", "warning", "-n", "-i"])
                .arg(&master)
                .args(["-vf", filter, "-c:v", "libx264", "-pix_fmt", "yuv420p"])
                .arg(&muted),
            "motion film subtitle render failed",
        )?;
        if concat::font_burn_failed(&String::from_utf8_lossy(&rendered.stderr)) {
            return Err(invalid("subtitle renderer could not find a fallback font"));
        }
        let (entries, _) = srt::parse_srt(&captions);
        super::subtitle_frames::verify_subtitle_frames(
            request.ffmpeg,
            &master,
            &muted,
            &entries,
            &style,
            run,
        )?;
    } else {
        fs::copy(&master, &muted)?;
    }
    let narration_requested = manifest["narration"] == true;
    let narration = if narration_requested {
        super::film_audio::narration(
            request.directory,
            &scenes,
            duration,
            request.ffmpeg,
            request.ffprobe,
            &mut |scene| speak(scene["text"].as_str().expect("validated scene caption")),
            run,
        )?
    } else {
        None
    };
    let candidate = request.directory.join(".film-candidate.mp4");
    let audio = if let Some((plan, base)) = request.audio_plan {
        let plan = audio_cues::normalise_audio_plan(
            plan,
            &scenes,
            &base.to_string_lossy(),
            &request.directory.to_string_lossy(),
            duration,
        )
        .map_err(|error| invalid(error.message))?;
        let findings = audio_cues::audio_plan_errors(Some(&plan));
        if !findings.is_empty() {
            return Err(invalid(findings.join(" | ")));
        }
        let audio = narration.is_some()
            || !plan["bgm"].is_null()
            || plan["cues"].as_array().is_some_and(|cues| !cues.is_empty());
        if audio {
            let (args, _) = audio_cues::mix_args(
                "",
                &muted.to_string_lossy(),
                &narration
                    .as_deref()
                    .map(Path::to_string_lossy)
                    .unwrap_or_default(),
                &plan,
                &candidate.to_string_lossy(),
            )
            .map_err(|error| invalid(error.message))?;
            execute(
                run,
                Command::new(request.ffmpeg)
                    .arg("-nostdin")
                    .args(&args[1..]),
                "motion soundtrack assembly failed",
            )?;
            write_file(
                &request.directory.join("audio_plan.json"),
                &serde_json::to_vec(&plan)?,
            )?;
            write_file(
                &request.directory.join("audio_attribution.txt"),
                audio_cues::format_audio_attribution(&plan).as_bytes(),
            )?;
        } else {
            fs::rename(&muted, &candidate)?;
        }
        audio
    } else if let Some(narration) = &narration {
        execute(
            run,
            Command::new(request.ffmpeg)
                .args(["-nostdin", "-n", "-i"])
                .arg(&muted)
                .arg("-i")
                .arg(narration)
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
                .arg(&candidate),
            "motion narration mux failed",
        )?;
        true
    } else {
        fs::rename(&muted, &candidate)?;
        false
    };
    let final_probe = probe(request.ffprobe, &candidate, run)?;
    verify_media(&final_probe, width, height, duration, audio)?;
    File::open(&candidate)?.sync_all()?;
    sync_directory(&scene_root)?;
    sync_directory(request.directory)?;
    let degraded = narration_requested && narration.is_none();
    manifest["narration"] = json!(narration.is_some());
    manifest["state"] = json!(if degraded { "degraded" } else { "done" });
    manifest["duration"] = json!(duration);
    manifest["authored_scenes"] = json!(authored);
    manifest["total_scenes"] = json!(scenes.len());
    if degraded {
        manifest["quality_summary"] = json!({"findings":["requested narration unavailable"]});
    }
    publish_film(request.directory, &candidate, &manifest, begin_publication)?;
    film_result(request.directory, &manifest)
}

fn publish_film(
    directory: &Path,
    candidate: &Path,
    manifest: &Value,
    begin_publication: impl FnOnce() -> bool,
) -> io::Result<()> {
    let owner = manifest["user_id"]
        .as_u64()
        .ok_or_else(|| invalid("missing motion film owner"))?;
    let stage = directory.join(FILM_PUBLICATION_STAGE);
    fs::create_dir(&stage)?;
    let result = (|| {
        fs::rename(candidate, stage.join("final.mp4"))?;
        write_file(&stage.join("job.json"), &serde_json::to_vec(manifest)?)?;
        let replacements = ["final.mp4", "job.json"]
            .into_iter()
            .map(|name| {
                let name = Path::new(name).to_path_buf();
                Replacement::prepare(Source::capture(directory, name.clone())?, &stage, name)
            })
            .collect::<io::Result<Vec<_>>>()?;
        scene_publication::publish(directory, &stage, owner, Vec::new(), replacements, || {
            !begin_publication()
        })
    })();
    // The published receipt owns this directory once the commit starts.
    let _ = fs::remove_dir_all(stage);
    result
}

fn scoped_film_manifest(directory: &Path, owner: u64, tenant: &str) -> io::Result<Value> {
    let manifest = owned_manifest(directory, owner)?;
    if tenant.is_empty()
        || manifest["tenant_id"].as_str() != Some(tenant)
        || manifest["film_publication_version"] != 1
        || directory.file_name().and_then(|name| name.to_str()) != manifest["task_id"].as_str()
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "motion film not found",
        ));
    }
    Ok(manifest)
}

/// Finish only a previously committed publication for the original owner and
/// tenant. The manifest remains running if no durable publication began.
pub fn recover_film_publication(directory: &Path, owner: u64, tenant: &str) -> io::Result<Value> {
    if !fs::symlink_metadata(directory)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "motion film not found",
        ));
    }
    let directory = directory.canonicalize()?;
    let manifest = scoped_film_manifest(&directory, owner, tenant)?;
    if manifest["state"] != "running" {
        return Ok(manifest);
    }
    let _lock = locked_job(&directory, owner)?;
    scoped_film_manifest(&directory, owner, tenant)?;
    scene_publication::recover(&directory, owner)?;
    scoped_film_manifest(&directory, owner, tenant)
}

/// Record a worker failure only while no committed publication can determine
/// the outcome. A recovered success uses the same result as the live renderer.
pub fn settle_film_failure(
    directory: &Path,
    owner: u64,
    tenant: &str,
    aborted: bool,
) -> io::Result<Option<Value>> {
    let directory = directory.canonicalize()?;
    scoped_film_manifest(&directory, owner, tenant)?;
    let _lock = locked_job(&directory, owner)?;
    scene_publication::recover(&directory, owner)?;
    let mut manifest = scoped_film_manifest(&directory, owner, tenant)?;
    match manifest["state"].as_str() {
        Some("done" | "degraded") => film_result(&directory, &manifest).map(Some),
        Some("running") => {
            manifest["state"] = json!(if aborted { "aborted" } else { "error" });
            write_manifest(&directory, &manifest)?;
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn film_result(directory: &Path, manifest: &Value) -> io::Result<Value> {
    let media = fs::symlink_metadata(directory.join("final.mp4"))?;
    if !media.is_file() || media.len() == 0 {
        return Err(invalid("missing verified published film"));
    }
    Ok(json!({
        "task_id":manifest["task_id"], "final_path":"final.mp4", "duration":manifest["duration"],
        "scene_count":manifest["total_scenes"], "authored_scenes":manifest["authored_scenes"],
        "narration":manifest["narration"],
        "artifact_quality": if manifest["state"] == "degraded" { "degraded" } else { "verified" },
    }))
}

pub fn write_manifest(directory: &Path, manifest: &Value) -> io::Result<()> {
    let candidate = directory.join(".job.json.tmp");
    write_file(&candidate, &serde_json::to_vec(manifest)?)?;
    fs::rename(candidate, directory.join("job.json"))?;
    sync_directory(directory)
}

fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut file = File::create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn execute(
    run: &mut dyn FnMut(&mut Command) -> io::Result<Output>,
    command: &mut Command,
    error: &str,
) -> io::Result<Output> {
    let output = run(command)?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(io::Error::other(error.to_owned()))
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
#[path = "film_publication_tests.rs"]
mod tests;
