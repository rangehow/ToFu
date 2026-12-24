//! Read a completed, owner-scoped Motion artifact into an initial-production request.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path};

use serde_json::{json, Value};

use super::super::{gates, scene_publication, subtitle_publication, timeline};
use super::{
    admit_initial_video, invalid, is_initial_task_id, job_manifest, missing, require_file,
    InitialVideoAcceptance, InitialVideoSpec,
};

// File submissions use the existing 2 MiB Motion request text budget.
const SOURCE_BYTES: u64 = 2 * 1024 * 1024;

pub enum InitialVideoArtifact<'a> {
    Subtitles(&'a Path),
    Storyboard(&'a Path),
}

/// Snapshot the fixed artifact of a completed Motion job owned by this caller.
/// Accepts a data-directory-relative path or its absolute equivalent.
pub fn accept_initial_video_from_artifact(
    data_dir: &Path,
    tenant_id: u64,
    owner_user_id: u64,
    spec: &InitialVideoSpec,
    burn_in: bool,
    artifact: InitialVideoArtifact<'_>,
) -> io::Result<InitialVideoAcceptance> {
    if !spec.srt.is_empty() {
        return Err(invalid("provide a saved Motion source or inline SRT"));
    }
    let mut spec = spec.clone();
    let storyboard = match artifact {
        InitialVideoArtifact::Subtitles(path) => {
            let bytes =
                snapshot_owned_artifact(data_dir, tenant_id, owner_user_id, path, "final.srt")?;
            spec.srt = String::from_utf8(bytes)
                .map_err(|_| invalid("invalid UTF-8 in motion subtitles"))?;
            None
        }
        InitialVideoArtifact::Storyboard(path) => {
            let bytes =
                snapshot_owned_artifact(data_dir, tenant_id, owner_user_id, path, "scenes.json")?;
            let scenes: Vec<Value> = serde_json::from_slice(&bytes)
                .map_err(|_| invalid("invalid saved motion storyboard"))?;
            Some(checked_storyboard(&scenes)?)
        }
    };
    admit_initial_video(
        data_dir,
        tenant_id,
        owner_user_id,
        &spec,
        burn_in,
        storyboard,
    )
}

fn snapshot_owned_artifact(
    data_dir: &Path,
    tenant_id: u64,
    owner_user_id: u64,
    path: &Path,
    file_name: &str,
) -> io::Result<Vec<u8>> {
    let root = data_dir.canonicalize()?;
    let unavailable = || missing("owned motion source was not found");
    let relative = if path.is_absolute() {
        path.strip_prefix(&root)
            .or_else(|_| path.strip_prefix(data_dir))
            .map_err(|_| unavailable())?
    } else {
        path
    };
    let base = Path::new("motion_video/jobs");
    let suffix = relative.strip_prefix(base).map_err(|_| unavailable())?;
    let mut components = suffix.components();
    let Some(Component::Normal(task)) = components.next() else {
        return Err(unavailable());
    };
    if !task.to_str().is_some_and(is_initial_task_id)
        || components.next() != Some(Component::Normal(file_name.as_ref()))
        || components.next().is_some()
    {
        return Err(unavailable());
    }
    let job = root.join(base).join(task);
    if job.canonicalize().ok().as_ref() != Some(&job) {
        return Err(unavailable());
    }
    job_manifest(&job, tenant_id, owner_user_id).map_err(|_| unavailable())?;
    let _lock = subtitle_publication::locked_job(&job, owner_user_id).map_err(|_| unavailable())?;
    let manifest = job_manifest(&job, tenant_id, owner_user_id).map_err(|_| unavailable())?;
    if manifest["state"] != "done" {
        return Err(unavailable());
    }
    scene_publication::recover(&job, owner_user_id)?;
    subtitle_publication::finish_pending(&job, owner_user_id)?;
    let resource =
        scene_publication::artifact(&job, Path::new(file_name)).map_err(|_| unavailable())?;
    require_file(&resource).map_err(|_| unavailable())?;
    let mut bytes = Vec::new();
    File::open(resource)
        .map_err(|_| unavailable())?
        .take(SOURCE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > SOURCE_BYTES {
        return Err(invalid("motion source exceeds the 2 MiB request limit"));
    }
    Ok(bytes)
}

fn checked_storyboard(scenes: &[Value]) -> io::Result<Vec<Value>> {
    let first = scenes
        .first()
        .ok_or_else(|| invalid("empty saved motion storyboard"))?;
    let origin = first["start"]
        .as_f64()
        .filter(|time| *time >= 0.0)
        .ok_or_else(|| invalid("invalid saved motion storyboard origin"))?;
    let mut ids = HashSet::new();
    let mut checked = Vec::with_capacity(scenes.len());
    for scene in scenes {
        let id = scene["id"]
            .as_str()
            .filter(|id| {
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                    && ids.insert(*id)
            })
            .ok_or_else(|| invalid("invalid or duplicate saved motion scene ID"))?;
        let start = scene["start"]
            .as_f64()
            .filter(|time| *time >= origin)
            .ok_or_else(|| invalid("invalid saved motion scene start"))?;
        let end = scene["end"]
            .as_f64()
            .filter(|time| *time > start)
            .ok_or_else(|| invalid("invalid saved motion scene end"))?;
        let text = scene["text"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| invalid("missing saved motion scene text"))?;
        // Only authored text, timing and timeline transitions survive the snapshot.
        let mut saved = json!({ "id": id, "start": start - origin, "end": end - origin, "text": text, "visual": "" });
        if let Some(caption) = scene["on_screen"].as_str() {
            saved["on_screen"] = json!(caption);
        }
        if let Some(transition) = scene["transition_in"]
            .as_str()
            .filter(|name| timeline::transition_spec(name).is_some())
        {
            saved["transition_in"] = json!(transition);
            if let Some(duration) = scene["transition_in_duration_s"]
                .as_f64()
                .filter(|duration| *duration >= 0.0)
            {
                saved["transition_duration_s"] = json!(duration);
            }
        }
        checked.push(saved);
    }
    let Some(span_end) = checked.last().and_then(|scene| scene["end"].as_f64()) else {
        return Err(invalid(
            "storyboard requires at least one scene with an end timestamp",
        ));
    };
    let checked = Value::Array(checked);
    let findings = gates::check_storyboard(&checked, [0.0, span_end], 0.1);
    if !findings.is_empty() {
        return Err(invalid(findings.join(" | ")));
    }
    match checked {
        Value::Array(rows) => Ok(rows),
        _ => Err(invalid("storyboard must be an array")),
    }
}
