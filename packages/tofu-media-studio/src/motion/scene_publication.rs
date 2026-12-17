//! Recoverable publication of one rendered scene and its rebuilt film.

use super::subtitle_publication::{digest, needs_install, sync_directory};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

const PENDING: &str = ".scene_publication";
const RETIRED: &str = ".scene_publication_retired";
const RECEIPT: &str = "publication.json";

#[derive(Deserialize, Serialize)]
pub(super) struct Source {
    path: PathBuf,
    digest: Option<String>,
}

impl Source {
    pub(super) fn capture(job: &Path, path: PathBuf) -> io::Result<Self> {
        let digest = digest(&artifact(job, &path)?)?;
        Ok(Self { path, digest })
    }

    fn verify(&self, job: &Path) -> io::Result<()> {
        if digest(&artifact(job, &self.path)?)? != self.digest {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "motion revision source changed",
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Replacement {
    target: Source,
    staged: PathBuf,
    digest: String,
}

impl Replacement {
    pub(super) fn prepare(target: Source, stage: &Path, staged: PathBuf) -> io::Result<Self> {
        let source = artifact(stage, &staged)?;
        let digest = digest(&source)?.ok_or_else(|| invalid("missing verified scene artifact"))?;
        File::open(source)?.sync_all()?;
        Ok(Self {
            target,
            staged,
            digest,
        })
    }
}

#[derive(Deserialize, Serialize)]
struct Receipt {
    owner: u64,
    sources: Vec<Source>,
    replacements: Vec<Replacement>,
}

pub(super) fn publish(
    job: &Path,
    stage: &Path,
    owner: u64,
    sources: Vec<Source>,
    replacements: Vec<Replacement>,
    is_cancelled: impl FnOnce() -> bool,
) -> io::Result<()> {
    if stage.parent() != Some(job) {
        return Err(invalid("staged scene is outside the motion job"));
    }
    let _lock = super::subtitle_publication::locked_job(job, owner)?;
    super::subtitle_publication::finish_pending(job, owner)?;
    recover(job, owner)?;
    let receipt = Receipt {
        owner,
        sources,
        replacements,
    };
    for check in &receipt.sources {
        check.verify(job)?;
    }
    for replacement in &receipt.replacements {
        replacement.target.verify(job)?;
    }
    let receipt_path = stage.join(RECEIPT);
    // The staging directory belongs to this attempt. Use create_new to keep a
    // renderer or author-created file from redirecting the receipt write.
    let mut file = File::create_new(receipt_path)?;
    serde_json::to_writer(&mut file, &receipt)?;
    file.sync_all()?;
    // Prepare has flushed each staged file. Flush its directory links
    // once, bottom-up, before attaching the durable receipt.
    let mut staged_directories = BTreeSet::new();
    for replacement in &receipt.replacements {
        let parent = artifact_parent(stage, &replacement.staged)?;
        staged_directories.extend(
            parent
                .ancestors()
                .take_while(|ancestor| *ancestor != stage)
                .map(Path::to_path_buf),
        );
    }
    for path in staged_directories.iter().rev() {
        sync_directory(path)?;
    }
    sync_directory(stage)?;
    if is_cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "scene revision cancelled",
        ));
    }
    fs::rename(stage, job.join(PENDING))?;
    sync_directory(job)?;
    recover(job, owner)
}

/// The caller holds the same per-film lock as subtitle publication.
pub(super) fn recover(job: &Path, owner: u64) -> io::Result<()> {
    recover_with_sync(job, owner, sync_directory)
}

fn recover_with_sync(
    job: &Path,
    owner: u64,
    mut sync: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let pending = job.join(PENDING);
    let retired = job.join(RETIRED);
    if folder_exists(&retired)? {
        fs::remove_dir_all(&retired)?;
    }
    if !folder_exists(&pending)? {
        return Ok(());
    }
    let receipt = read_receipt(&pending.join(RECEIPT))?;
    if receipt.owner != owner {
        return Err(invalid("scene publication owner changed"));
    }
    for source in &receipt.sources {
        source.verify(job)?;
    }
    let mut installs = Vec::new();
    let mut target_directories = BTreeSet::new();
    let mut staged_directories = BTreeSet::new();
    for replacement in &receipt.replacements {
        let target = artifact(job, &replacement.target.path)?;
        let staged = artifact(&pending, &replacement.staged)?;
        let install = needs_install(
            &target,
            &staged,
            replacement.target.digest.as_deref(),
            &replacement.digest,
        )?;
        if replacement.target.digest.as_deref() != Some(replacement.digest.as_str()) {
            // An earlier rename can be visible after a crash even when
            // neither of its directory syncs was acknowledged.
            target_directories.insert(target.parent().expect("job artifact parent").to_path_buf());
            staged_directories.insert(
                staged
                    .parent()
                    .expect("staged artifact parent")
                    .to_path_buf(),
            );
        }
        if install {
            installs.push((staged, target));
        }
    }
    for (staged, target) in installs {
        fs::rename(staged, target)?;
    }
    // Keep the receipt until all renames and their directory entries are
    // durable. Destinations are flushed before the staged source removals.
    for path in target_directories.iter().chain(&staged_directories) {
        sync(path)?;
    }
    fs::rename(&pending, &retired)?;
    sync(job)?;
    let _ = fs::remove_dir_all(retired);
    Ok(())
}

pub(super) fn is_pending(job: &Path) -> io::Result<bool> {
    folder_exists(&job.join(PENDING))
}

fn read_receipt(receipt_path: &Path) -> io::Result<Receipt> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        use rustix::io::Errno;
        let fd = open(
            receipt_path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| match error {
            Errno::LOOP | Errno::ISDIR | Errno::NXIO => {
                invalid("invalid scene publication receipt")
            }
            other => io::Error::from(other),
        })?;
        File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        let link_meta = fs::symlink_metadata(receipt_path)?;
        if link_meta.file_type().is_symlink() || !link_meta.is_file() {
            return Err(invalid("invalid scene publication receipt"));
        }
        File::open(receipt_path)?
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(invalid("invalid scene publication receipt"));
    }
    let limit = crate::slides::pptx_qa::MAX_XML_BYTES;
    if meta.len() > limit {
        return Err(invalid("scene publication receipt exceeds byte limit"));
    }
    let mut buf = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Err(invalid("scene publication receipt exceeds byte limit"));
    }
    serde_json::from_slice(&buf).map_err(Into::into)
}

fn folder_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(invalid("scene publication path is not a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn artifact(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let parent = artifact_parent(root, path)?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("empty motion artifact path"))?;
    Ok(parent.join(name))
}

fn artifact_parent(root: &Path, path: &Path) -> io::Result<PathBuf> {
    if path
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(invalid("invalid motion artifact path"));
    }
    let parent = root.join(path.parent().unwrap_or_else(|| Path::new("")));
    if parent.canonicalize()? != parent {
        return Err(invalid(
            "motion artifact directory is linked outside its job",
        ));
    }
    Ok(parent)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn replays_remaining_replacements_after_one_rename() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch =
            std::env::temp_dir().join(format!("tofu-replay-{}-{nonce}", std::process::id()));
        fs::create_dir(&scratch).unwrap();
        let job = scratch.canonicalize().unwrap();
        let pending = job.join(PENDING);
        fs::create_dir(&pending).unwrap();
        fs::write(job.join("clip.mp4"), b"before clip").unwrap();
        fs::write(job.join("film.mp4"), b"before film").unwrap();
        fs::write(pending.join("clip.mp4"), b"after clip").unwrap();
        fs::write(pending.join("film.mp4"), b"after film").unwrap();
        let receipt = Receipt {
            owner: 1,
            sources: vec![],
            replacements: ["clip.mp4", "film.mp4"]
                .into_iter()
                .map(|name| {
                    Replacement::prepare(
                        Source::capture(&job, name.into()).unwrap(),
                        &pending,
                        name.into(),
                    )
                    .unwrap()
                })
                .collect(),
        };
        serde_json::to_writer(File::create(pending.join(RECEIPT)).unwrap(), &receipt).unwrap();
        fs::rename(pending.join("clip.mp4"), job.join("clip.mp4")).unwrap();
        let mut barriers = Vec::new();
        recover_with_sync(&job, 1, |directory| {
            barriers.push(directory.to_path_buf());
            sync_directory(directory)
        })
        .unwrap();
        assert_eq!(barriers, [job.clone(), pending.clone(), job.clone()]);
        assert_eq!(fs::read(job.join("clip.mp4")).unwrap(), b"after clip");
        assert_eq!(fs::read(job.join("film.mp4")).unwrap(), b"after film");
        assert!(!pending.exists());

        fs::remove_dir_all(&job).unwrap();
    }

    #[test]
    fn keeps_receipt_until_every_replayed_directory_is_durable() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let scratch =
            std::env::temp_dir().join(format!("tofu-durable-scene-{}-{nonce}", std::process::id()));
        fs::create_dir(&scratch).unwrap();
        let job = scratch.canonicalize().unwrap();
        let pending = job.join(PENDING);
        fs::create_dir(&pending).unwrap();
        fs::create_dir(job.join("scenes")).unwrap();
        let target = "scenes/clip.mp4";
        fs::write(job.join(target), b"before scene").unwrap();
        fs::write(pending.join("clip.mp4"), b"after scene").unwrap();
        let receipt = Receipt {
            owner: 1,
            sources: vec![],
            replacements: vec![Replacement::prepare(
                Source::capture(&job, target.into()).unwrap(),
                &pending,
                "clip.mp4".into(),
            )
            .unwrap()],
        };
        serde_json::to_writer(File::create(pending.join(RECEIPT)).unwrap(), &receipt).unwrap();

        let error = recover_with_sync(&job, 1, |directory| {
            assert_eq!(directory, job.join("scenes"));
            Err(io::Error::other("injected directory flush failure"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "injected directory flush failure");
        assert_eq!(fs::read(job.join(target)).unwrap(), b"after scene");
        assert!(pending.join(RECEIPT).is_file());
        assert!(!pending.join("clip.mp4").exists());

        let mut barriers = Vec::new();
        recover_with_sync(&job, 1, |directory| {
            barriers.push(directory.to_path_buf());
            sync_directory(directory)
        })
        .unwrap();
        assert_eq!(barriers, [job.join("scenes"), pending, job.clone()]);
        assert!(!job.join(PENDING).exists());
        assert_eq!(fs::read(job.join(target)).unwrap(), b"after scene");
        fs::remove_dir_all(job).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recover_rejects_symlink_fifo_and_oversize_receipt_and_preserves_not_found() {
        use std::os::unix::fs::symlink;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::mpsc;
        use std::time::Duration;

        static SEQ: AtomicU64 = AtomicU64::new(0);
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let make_job = |tag: &str| -> (Cleanup, PathBuf, PathBuf) {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let scratch = std::env::temp_dir().join(format!(
                "tofu-scene-receipt-{tag}-{}-{nonce}-{seq}",
                std::process::id()
            ));
            fs::create_dir(&scratch).unwrap();
            let job = scratch.canonicalize().unwrap();
            let pending = job.join(PENDING);
            fs::create_dir(&pending).unwrap();
            (Cleanup(job.clone()), job, pending)
        };

        let valid_bytes = serde_json::to_vec(&Receipt {
            owner: 1,
            sources: vec![],
            replacements: vec![],
        })
        .unwrap();

        // Missing receipt -> NotFound.
        let (_guard, job, _pending) = make_job("missing");
        assert_eq!(
            recover(&job, 1)
                .expect_err("missing receipt must fail")
                .kind(),
            io::ErrorKind::NotFound
        );

        // Symlink receipt -> InvalidData.
        let (_guard, job, pending) = make_job("symlink");
        let outside = job.join("outside.json");
        fs::write(&outside, &valid_bytes).unwrap();
        symlink(&outside, pending.join(RECEIPT)).unwrap();
        assert_eq!(
            recover(&job, 1)
                .expect_err("symlink receipt must fail")
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(pending.exists());

        // FIFO receipt -> InvalidData without blocking.
        let (_guard, job, pending) = make_job("fifo");
        let fifo = pending.join(RECEIPT);
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
        let job_thread = job.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(recover(&job_thread, 1));
        });
        let res = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => res,
            Err(_) => {
                let _unblock = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                panic!("scene_publication::recover blocked on FIFO receipt");
            }
        };
        assert_eq!(
            res.expect_err("FIFO receipt must fail").kind(),
            io::ErrorKind::InvalidData
        );

        // Oversize receipt (MAX_XML_BYTES + 1) -> InvalidData.
        let (_guard, job, pending) = make_job("oversize");
        let limit = crate::slides::pptx_qa::MAX_XML_BYTES as usize;
        let mut oversize = valid_bytes.clone();
        oversize.resize(limit + 1, b' ');
        fs::write(pending.join(RECEIPT), &oversize).unwrap();
        assert_eq!(
            recover(&job, 1)
                .expect_err("oversize receipt must fail")
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(pending.exists());

        // Exact limit receipt (MAX_XML_BYTES) -> Ok.
        let (_guard, job, pending) = make_job("exact");
        let mut exact = valid_bytes;
        exact.resize(limit, b' ');
        fs::write(pending.join(RECEIPT), &exact).unwrap();
        recover(&job, 1).expect("exact limit receipt must succeed");
        assert!(!pending.exists());
    }
}
