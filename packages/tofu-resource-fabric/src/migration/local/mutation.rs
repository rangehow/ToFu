//! Confined atomic writes on a registered POSIX filesystem.

use super::{invalid, open_relative_directory, permissions, reject_special_modes};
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

fn same_entry(before: &Stat, after: &Stat) -> bool {
    before.st_dev == after.st_dev
        && before.st_ino == after.st_ino
        && before.st_mode == after.st_mode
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
) -> io::Result<(File, StagedFile<'a>)> {
    loop {
        let name = format!(
            ".tofu-workspace-file.{}.{}",
            std::process::id(),
            TEMP_NONCE.fetch_add(1, Ordering::Relaxed),
        );
        if name == filename {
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
            Err(Errno::EXIST) => continue,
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
    root: &Path, relative: &str, file: FileUpload, mut input: impl Read,
) -> io::Result<String> {
    publish_file(root, relative, FileSource::Upload(file, &mut input))
}

enum FileSource<'a> {
    Mutation(FileMutation),
    Upload(FileUpload, &'a mut dyn Read),
}

fn publish_file(root: &Path, relative: &str, source: FileSource<'_>) -> io::Result<String> {
    let relative = normalize_relative(relative).map_err(io::Error::other)?;
    if relative.is_empty() {
        return Err(invalid("A workspace file path is required."));
    }
    let (parent, filename) = relative.rsplit_once('/').unwrap_or(("", &relative));
    let directory = open_relative_directory(root, parent)?;
    flock(&directory, FlockOperation::LockExclusive)?;
    let entry = match statat(&directory, filename, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {
            reject_special_modes(stat.st_mode)?;
            Some(stat)
        }
        Ok(_) => return Err(invalid("The workspace path must name a regular file.")),
        Err(Errno::NOENT) => None,
        Err(error) => return Err(error.into()),
    };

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

    let (mut output, mut staged) = stage_file(&directory, filename, entry.as_ref())?;
    let receipt = match source {
        FileSource::Mutation(FileMutation::Write { content, append, overwrite }) => {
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
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "file already exists and overwrite is false"));
            }
            let bytes = io::copy(&mut (&mut *input).take(file.bytes), &mut output)?;
            if bytes != file.bytes || input.read(&mut [0])? != 0 {
                return Err(invalid("The uploaded file length does not match the completed download."));
            }
            format!("wrote {bytes} bytes")
        }
    };
    output.sync_all()?;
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
        )?;
    }
    drop(staged);
    let _ = File::from(directory).sync_all();
    Ok(receipt)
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
