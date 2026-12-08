//! Serialize subtitle revisions and recover any interrupted film/style commit.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

use super::audio_cues::sha256_file;
use super::subtitle_revision::{owned_manifest, SubtitleRevision};

const MEDIA: &str = "final.mp4";
const STYLE: &str = "subtitle_style.json";
const PENDING: &str = ".subtitle_publication";
const RETIRED: &str = ".subtitle_publication_retired";
const RECEIPT: &str = "publication.json";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(super) struct SourceState {
    media: String,
    style: Option<String>,
    master: String,
    sidecar: String,
    manifest: String,
}

impl SourceState {
    pub(super) fn capture(job: &Path) -> io::Result<Self> {
        Ok(Self {
            media: required_digest(&job.join(MEDIA))?,
            style: digest(&job.join(STYLE))?,
            master: required_digest(&job.join("final_silent.mp4"))?,
            sidecar: required_digest(&job.join("final.srt"))?,
            manifest: required_digest(&job.join("job.json"))?,
        })
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct Publication {
    owner: u64,
    duration: f64,
    before: SourceState,
    media: String,
    style: String,
}

pub struct PublishedSubtitleRevision {
    pub media: PathBuf,
    pub style: PathBuf,
    pub duration: f64,
}

/// Install the candidate under the job's publication lock. A durable receipt
/// precedes either replacement so a restart can finish the exact same commit.
pub fn publish_subtitle_revision(
    revision: &SubtitleRevision,
    is_cancelled: impl FnOnce() -> bool,
) -> io::Result<PublishedSubtitleRevision> {
    let (job, stage) = paths(revision)?;
    let _lock = locked_job(&job, revision.owner)?;
    super::scene_publication::recover(&job, revision.owner)?;
    finish_pending(&job, revision.owner)?;
    if SourceState::capture(&job)? != revision.source {
        return Err(conflict(
            "the source film changed before subtitle publication",
        ));
    }
    let media = required_digest(&stage.join(MEDIA))?;
    if media != revision.media_digest {
        return Err(invalid(
            "the verified subtitle media changed before publication",
        ));
    }
    let style = required_digest(&stage.join(STYLE))?;
    if style != revision.style_digest {
        return Err(invalid(
            "the verified subtitle style changed before publication",
        ));
    }
    let receipt = Publication {
        owner: revision.owner,
        duration: revision.duration,
        before: revision.source.clone(),
        media,
        style,
    };
    sync_candidate(&stage, &receipt)?;
    if is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "subtitle revision was cancelled before publication",
        ));
    }
    fs::rename(stage, job.join(PENDING))?;
    sync_directory(&job)?;
    finish_pending(&job, revision.owner)?
        .ok_or_else(|| invalid("subtitle publication receipt disappeared"))
}

/// Complete a commit that was already made durable before a replica stopped.
pub fn recover_subtitle_publication(
    workdir: &Path,
    owner: u64,
) -> io::Result<Option<PublishedSubtitleRevision>> {
    let job = workdir.canonicalize()?;
    let _lock = locked_job(&job, owner)?;
    super::scene_publication::recover(&job, owner)?;
    finish_pending(&job, owner)
}

fn paths(revision: &SubtitleRevision) -> io::Result<(PathBuf, PathBuf)> {
    if !revision.duration.is_finite() || revision.duration <= 0.0 {
        return Err(invalid("invalid verified film duration"));
    }
    let folder = revision
        .media
        .parent()
        .ok_or_else(|| invalid("missing subtitle candidate directory"))?;
    let stage = folder.canonicalize()?;
    let job = stage
        .parent()
        .ok_or_else(|| invalid("missing motion job directory"))?
        .to_owned();
    if !fs::symlink_metadata(folder)?.is_dir()
        || revision.style != folder.join(STYLE)
        || revision.media.file_name().and_then(|name| name.to_str()) != Some(MEDIA)
        || [PENDING, RETIRED]
            .into_iter()
            .any(|name| stage == job.join(name))
    {
        return Err(invalid("invalid subtitle candidate paths"));
    }
    Ok((job, stage))
}

pub(super) fn locked_job(job: &Path, owner: u64) -> io::Result<File> {
    owned_manifest(job, owner)?;
    let path = job.join(".subtitle_publication.lock");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(invalid("invalid subtitle publication lock"))
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    FileExt::lock_exclusive(&lock)?;
    owned_manifest(job, owner)?;
    Ok(lock)
}

fn sync_candidate(stage: &Path, receipt: &Publication) -> io::Result<()> {
    File::open(stage.join(MEDIA))?.sync_all()?;
    File::open(stage.join(STYLE))?.sync_all()?;
    let path = stage.join(RECEIPT);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_file() => {
            return Err(invalid("invalid subtitle commit receipt"))
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::write(&path, serde_json::to_vec(receipt)?)?;
    File::open(path)?.sync_all()?;
    sync_directory(stage)
}

pub(super) fn finish_pending(
    job: &Path,
    owner: u64,
) -> io::Result<Option<PublishedSubtitleRevision>> {
    let pending = job.join(PENDING);
    let retired = job.join(RETIRED);
    // Detaching the directory first protects the receipt from a restart during cleanup.
    match fs::symlink_metadata(&retired) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(&retired)?,
        Ok(_) => return Err(invalid("invalid retired subtitle publication")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match fs::symlink_metadata(&pending) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(invalid("invalid pending subtitle publication")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let path = pending.join(RECEIPT);
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(invalid("invalid pending subtitle receipt"));
    }
    let receipt: Publication = serde_json::from_slice(&fs::read(path)?)?;
    if receipt.owner != owner || !receipt.duration.is_finite() || receipt.duration <= 0.0 {
        return Err(invalid("invalid pending subtitle identity"));
    }
    if required_digest(&job.join("final_silent.mp4"))? != receipt.before.master
        || required_digest(&job.join("final.srt"))? != receipt.before.sidecar
        || required_digest(&job.join("job.json"))? != receipt.before.manifest
    {
        return Err(conflict(
            "the job sources changed during subtitle publication",
        ));
    }

    // Validate both replacements before the first rename. Recovery preserves
    // newer publications and recognizes renames that already took effect.
    let media = job.join(MEDIA);
    let style = job.join(STYLE);
    let pending_media = pending.join(MEDIA);
    let pending_style = pending.join(STYLE);
    let install_media = needs_install(
        &media,
        &pending_media,
        Some(&receipt.before.media),
        &receipt.media,
    )?;
    let install_style = needs_install(
        &style,
        &pending_style,
        receipt.before.style.as_deref(),
        &receipt.style,
    )?;
    if install_media {
        fs::rename(pending_media, &media)?;
        sync_directory(job)?;
    }
    if install_style {
        fs::rename(pending_style, &style)?;
        sync_directory(job)?;
    }
    sync_directory(&pending)?;
    fs::rename(&pending, &retired)?;
    sync_directory(job)?;
    let _ = fs::remove_dir_all(retired);
    Ok(Some(PublishedSubtitleRevision {
        media,
        style,
        duration: receipt.duration,
    }))
}

pub(super) fn needs_install(
    target: &Path,
    staged: &Path,
    prior: Option<&str>,
    next: &str,
) -> io::Result<bool> {
    let current = digest(target)?;
    if current.as_deref() == Some(next) {
        return Ok(false);
    }
    if current.as_deref() != prior {
        return Err(conflict("the job changed during subtitle publication"));
    }
    if digest(staged)?.as_deref() != Some(next) {
        return Err(invalid(
            "the staged subtitle artifact no longer matches its receipt",
        ));
    }
    Ok(true)
}

fn required_digest(path: &Path) -> io::Result<String> {
    digest(path)?.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing motion artifact"))
}

pub(super) fn digest(path: &Path) -> io::Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => sha256_file(path).map(Some),
        Ok(_) => Err(invalid(
            "a subtitle publication artifact is not a regular file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

fn conflict(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, message)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
#[path = "subtitle_publication_tests.rs"]
mod tests;
