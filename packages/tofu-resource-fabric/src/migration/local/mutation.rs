//! Confined atomic writes on a registered POSIX filesystem.

use super::{
    invalid, open_regular_file, open_relative_directory, permissions, reject_special_modes,
    FileAccess, ScopedFilesystem,
};
use crate::{
    path::normalize_relative,
    workspace_mutation::{looks_binary, FileMutation, FileUpload},
};
use rustix::fs::{
    flock, fstat, linkat, openat, renameat, statat, unlinkat, AtFlags, FileType, FlockOperation,
    Mode, OFlags, Stat,
};
use rustix::io::Errno;
use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::OwnedFd,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub struct FileDurabilityError(io::Error);

impl std::fmt::Display for FileDurabilityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "The file was published but its directory could not be synced: {}",
            self.0
        )
    }
}

impl std::error::Error for FileDurabilityError {}

/// The atomic no-replace link did not publish a staged creation.
#[derive(Debug)]
pub struct FileCreationConflict;

impl std::fmt::Display for FileCreationConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The file was created by another writer")
    }
}

impl std::error::Error for FileCreationConflict {}

pub(super) fn same_entry(before: &Stat, after: &Stat) -> bool {
    before.st_dev == after.st_dev
        && before.st_ino == after.st_ino
        && before.st_mode == after.st_mode
        && before.st_nlink == after.st_nlink
        && before.st_size == after.st_size
        && before.st_ctime == after.st_ctime
        && before.st_ctime_nsec == after.st_ctime_nsec
        && before.st_mtime == after.st_mtime
        && before.st_mtime_nsec == after.st_mtime_nsec
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The file changed during the edit. Read it again before retrying.",
    )
}

struct StagedFile<'a> {
    directory: &'a OwnedFd,
    name: String,
    published: bool,
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = unlinkat(self.directory, &self.name, AtFlags::empty());
        }
    }
}

fn stage_file<'a>(
    directory: &'a OwnedFd,
    filename: &str,
    initial: Option<&Stat>,
    requested: Option<&str>,
) -> io::Result<(File, StagedFile<'a>)> {
    loop {
        let name = requested.map_or_else(
            || {
                format!(
                    ".tofu-workspace-file.{}.{}",
                    std::process::id(),
                    TEMP_NONCE.fetch_add(1, Ordering::Relaxed),
                )
            },
            str::to_owned,
        );
        if name == filename {
            if requested.is_some() {
                return Err(invalid("The file name is reserved for its write stage"));
            }
            continue;
        }
        let mode = initial.map_or(Mode::from_bits_truncate(0o644), |stat| {
            permissions(stat.st_mode)
        });
        let created = openat(
            directory,
            &name,
            OFlags::WRONLY | OFlags::EXCL | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode,
        );
        match created {
            Ok(file) => {
                let staged = StagedFile {
                    directory,
                    name,
                    published: false,
                };
                let file = File::from(file);
                if initial.is_some() {
                    rustix::fs::fchmod(&file, mode)?;
                }
                return Ok((file, staged));
            }
            Err(Errno::EXIST) if requested.is_none() => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

/// Apply one file intent while holding the physical parent directory lock.
/// Different registered aliases for the same directory serialize here.
pub fn mutate_file(root: &Path, relative: &str, operation: FileMutation) -> io::Result<String> {
    publish_file(root, relative, FileSource::Mutation(operation))
}

pub fn upload_file(
    root: &Path,
    relative: &str,
    file: FileUpload,
    mut input: impl Read,
) -> io::Result<String> {
    publish_file(root, relative, FileSource::Upload(file, &mut input))
}

pub(super) fn mutate_scoped_file(
    scope: &ScopedFilesystem<'_>,
    relative: &str,
    mutation: FileMutation,
) -> io::Result<String> {
    scope.require(FileAccess::Write(relative))?;
    let create = matches!(mutation, FileMutation::Write { .. });
    let (directory, name) = scope.parent(relative, create)?;
    publish_at(
        directory,
        name,
        FileSource::Mutation(mutation),
        Some((scope, relative)),
        None,
    )
}

pub(super) fn replace_scoped_edit(
    scope: &ScopedFilesystem<'_>,
    relative: &str,
    previous: &[u8],
    content: &[u8],
) -> io::Result<String> {
    scope.require(FileAccess::Write(relative))?;
    let (directory, name) = scope.parent(relative, false)?;
    publish_at(
        directory,
        name,
        FileSource::ScopedEdit { previous, content },
        Some((scope, relative)),
        None,
    )
}

pub(super) fn replace_journaled_file(
    scope: &ScopedFilesystem<'_>,
    relative: &str,
    previous: Option<&[u8]>,
    content: &[u8],
    stage_name: &str,
    before_publish: &mut dyn FnMut([u64; 2]) -> io::Result<()>,
) -> io::Result<String> {
    require_stage_name(stage_name)?;
    scope.require(FileAccess::Write(relative))?;
    let (directory, name) = scope.parent(relative, false)?;
    publish_at(
        directory,
        name,
        previous.map_or(FileSource::ScopedCreate { content }, |previous| {
            FileSource::ScopedEdit { previous, content }
        }),
        Some((scope, relative)),
        Some((stage_name, before_publish)),
    )
}

fn require_stage_name(stage: &str) -> io::Result<()> {
    if !stage.strip_prefix(".tofu_atomic_").is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }) {
        return Err(invalid("Invalid project write stage name"));
    }
    Ok(())
}

pub(super) fn resume_journaled_file(
    scope: &ScopedFilesystem<'_>,
    relative: &str,
    previous: &[u8],
    content: &[u8],
    stage: &str,
    staged_identity: [u64; 2],
) -> io::Result<()> {
    require_stage_name(stage)?;
    scope.require(FileAccess::Write(relative))?;
    let (directory, name) = scope.parent(relative, false)?;
    if stage == name {
        return Err(invalid("The file name is reserved for its write stage"));
    }
    flock(&directory, FlockOperation::LockExclusive)?;
    let current = open_regular_file(&directory, name)?;
    let before = fstat(&current)?;
    let staged = open_regular_file(&directory, stage)?;
    let staged_before = fstat(&staged)?;
    reject_special_modes(before.st_mode)?;
    reject_special_modes(staged_before.st_mode)?;
    if before.st_nlink != 1
        || staged_before.st_nlink != 1
        || permissions(before.st_mode) != permissions(staged_before.st_mode)
        || [staged_before.st_dev as u64, staged_before.st_ino as u64] != staged_identity
        || !matches_image(&current, previous)?
        || !matches_image(&staged, content)?
    {
        return Err(changed());
    }
    scope.require(FileAccess::Write(relative))?;
    scope.check_parent(relative, &directory)?;
    if !same_entry(
        &before,
        &statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)?,
    ) || !same_entry(
        &staged_before,
        &statat(&directory, stage, AtFlags::SYMLINK_NOFOLLOW)?,
    ) {
        return Err(changed());
    }
    renameat(&directory, stage, &directory, name)?;
    rustix::fs::fsync(directory)?;
    Ok(())
}

fn matches_image(file: &File, expected: &[u8]) -> io::Result<bool> {
    use sha2::{Digest, Sha256};

    let digest: [u8; 32] = Sha256::digest(expected).into();
    Ok(file.metadata()?.len() == expected.len() as u64
        && file_digest(file.take(expected.len() as u64 + 1))? == digest)
}

enum FileSource<'a> {
    Mutation(FileMutation),
    Upload(FileUpload, &'a mut dyn Read),
    ScopedCreate {
        content: &'a [u8],
    },
    ScopedEdit {
        previous: &'a [u8],
        content: &'a [u8],
    },
}

fn publish_file(root: &Path, relative: &str, source: FileSource<'_>) -> io::Result<String> {
    let relative = normalize_relative(relative).map_err(io::Error::other)?;
    if relative.is_empty() {
        return Err(invalid("A workspace file path is required."));
    }
    let (parent, filename) = relative.rsplit_once('/').unwrap_or(("", &relative));
    let directory = open_relative_directory(root, parent)?;
    publish_at(directory, filename, source, None, None)
}

fn publish_at(
    directory: OwnedFd,
    filename: &str,
    source: FileSource<'_>,
    scope: Option<(&ScopedFilesystem<'_>, &str)>,
    tracked_stage: Option<(&str, &mut dyn FnMut([u64; 2]) -> io::Result<()>)>,
) -> io::Result<String> {
    flock(&directory, FlockOperation::LockExclusive)?;
    let entry = match statat(&directory, filename, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {
            if scope.is_some() && stat.st_nlink != 1 {
                return Err(invalid("A scoped write requires a file with one link"));
            }
            reject_special_modes(stat.st_mode)?;
            Some(stat)
        }
        Ok(_) => return Err(invalid("The workspace path must name a regular file.")),
        Err(Errno::NOENT) => None,
        Err(error) => return Err(error.into()),
    };
    let journaled_creation = matches!(source, FileSource::ScopedCreate { .. });
    if journaled_creation && entry.is_some() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let open_current = || -> io::Result<File> {
        let initial = entry.as_ref().ok_or(io::ErrorKind::NotFound)?;
        let file = File::from(openat(
            &directory,
            filename,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )?);
        if !same_entry(initial, &fstat(&file)?) {
            return Err(changed());
        }
        Ok(file)
    };
    let preimage = if scope.is_some() && entry.is_some() {
        Some(file_digest(open_current()?)?)
    } else {
        None
    };

    let (mut output, mut staged) = stage_file(
        &directory,
        filename,
        entry.as_ref(),
        tracked_stage.as_ref().map(|stage| stage.0),
    )?;
    let receipt = match source {
        FileSource::Mutation(FileMutation::Write {
            content,
            append,
            overwrite,
        }) => {
            if append && entry.is_some() {
                io::copy(&mut open_current()?, &mut output)?;
            } else if !overwrite && entry.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "file already exists and overwrite is false",
                ));
            }
            output.write_all(content.as_bytes())?;
            format!("wrote {} bytes", content.len())
        }
        FileSource::Mutation(FileMutation::Edit { edits }) => {
            if edits.is_empty() {
                return Err(invalid("edit_file edits array must not be empty"));
            }
            let mut bytes = Vec::new();
            open_current()?.read_to_end(&mut bytes)?;
            if looks_binary(&bytes) {
                return Err(invalid("refusing to edit binary file"));
            }
            let mut text =
                String::from_utf8(bytes).map_err(|_| invalid("file is not valid UTF-8"))?;
            let mut count = 0;
            for edit in edits {
                count += edit.apply(&mut text)?;
            }
            output.write_all(text.as_bytes())?;
            format!("applied {count} replacement(s)")
        }
        FileSource::Upload(file, input) => {
            if !file.overwrite && entry.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "file already exists and overwrite is false",
                ));
            }
            let bytes = io::copy(&mut (&mut *input).take(file.bytes), &mut output)?;
            if bytes != file.bytes || input.read(&mut [0])? != 0 {
                return Err(invalid(
                    "The uploaded file length does not match the completed download.",
                ));
            }
            format!("wrote {bytes} bytes")
        }
        FileSource::ScopedCreate { content } => {
            output.write_all(content)?;
            format!("wrote {} bytes", content.len())
        }
        FileSource::ScopedEdit { previous, content } => {
            use sha2::{Digest, Sha256};
            let expected: [u8; 32] = Sha256::digest(previous).into();
            if preimage != Some(expected) {
                return Err(changed());
            }
            output.write_all(content)?;
            format!("wrote {} bytes", content.len())
        }
    };
    output.sync_all()?;
    if let Some((_, before_publish)) = tracked_stage {
        let identity = fstat(&output)?;
        rustix::fs::fsync(&directory)?;
        before_publish([identity.st_dev as u64, identity.st_ino as u64])?;
    }
    if let Some((scope, relative)) = scope {
        scope.require(FileAccess::Write(relative))?;
        scope.check_parent(relative, &directory)?;
        let current_stage = statat(&directory, &staged.name, AtFlags::SYMLINK_NOFOLLOW)?;
        if !same_entry(&fstat(&output)?, &current_stage) {
            return Err(changed());
        }
        if let Some(preimage) = preimage {
            if file_digest(open_current()?)? != preimage {
                return Err(changed());
            }
        }
    }
    drop(output);

    if let Some(initial) = entry {
        let current = statat(&directory, filename, AtFlags::SYMLINK_NOFOLLOW)?;
        if !same_entry(&initial, &current) {
            return Err(changed());
        }
        renameat(&directory, &staged.name, &directory, filename)?;
        staged.published = true;
    } else {
        // Link creation is atomic and cannot replace a file created by another writer.
        linkat(
            &directory,
            &staged.name,
            &directory,
            filename,
            AtFlags::empty(),
        )
        .map_err(|error| {
            if journaled_creation && error == Errno::EXIST {
                io::Error::new(io::ErrorKind::AlreadyExists, FileCreationConflict)
            } else {
                error.into()
            }
        })?;
    }
    drop(staged);
    let synced = File::from(directory).sync_all();
    if scope.is_some() {
        synced.map_err(|error| io::Error::other(FileDurabilityError(error)))?;
    }
    Ok(receipt)
}

fn file_digest(mut file: impl Read) -> io::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        match file.read(&mut buffer)? {
            0 => break,
            bytes => digest.update(&buffer[..bytes]),
        }
    }
    Ok(digest.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_mutation::TextEdit;
    use std::{fs, os::unix::fs::symlink};

    fn edit(target: &str, replacement: &str) -> TextEdit {
        TextEdit {
            target: target.into(),
            replacement: replacement.into(),
            replace_all: false,
        }
    }

    #[test]
    fn validates_all_anchors_before_replacing_and_never_follows_links() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("notes.txt");
        fs::write(&path, "alpha beta").unwrap();
        let call = |name, edits| mutate_file(root.path(), name, FileMutation::Edit { edits });
        assert!(call(
            "notes.txt",
            vec![edit("alpha", "first"), edit("missing", "second")]
        )
        .is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "alpha beta");
        assert_eq!(
            call(
                "notes.txt",
                vec![edit("alpha", "first"), edit("beta", "second")]
            )
            .unwrap(),
            "applied 2 replacement(s)"
        );
        symlink(&path, root.path().join("link.txt")).unwrap();
        assert!(call("link.txt", vec![edit("first", "bad")]).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "first second");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[test]
    fn concurrent_appends_observe_the_latest_committed_file() {
        let root = tempfile::tempdir().unwrap();
        let write = |content: &str, append| {
            mutate_file(
                root.path(),
                "notes.txt",
                FileMutation::Write {
                    content: content.into(),
                    append,
                    overwrite: false,
                },
            )
        };
        write("start", false).unwrap();
        assert_eq!(
            write("duplicate", false).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        std::thread::scope(|threads| {
            for _ in 0..8 {
                threads.spawn(|| write("+", true).unwrap());
            }
        });
        assert_eq!(
            fs::read_to_string(root.path().join("notes.txt")).unwrap(),
            "start++++++++"
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
