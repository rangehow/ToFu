//! Descriptor access for a task's isolated workspace and explicit file grant.

use super::*;
use crate::workspace_mutation::FileMutation;
use rustix::fs::Stat;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileAccess<'a> {
    Read(&'a str),
    Write(&'a str),
    CreateDirectory(&'a str),
}

pub struct ScopedFilesystem<'a> {
    root: &'a Path,
    directory: OwnedFd,
    authorize: &'a dyn Fn(FileAccess<'_>) -> io::Result<()>,
}

pub struct FileTextSnapshot {
    pub prefix: FilePrefix,
    pub sha256: String,
    pub root_identity: [u64; 2],
}

#[derive(Debug, PartialEq, Eq)]
pub enum FileQuoteMatch {
    Exact,
    VersionChanged,
    QuoteMissing,
}

impl<'a> ScopedFilesystem<'a> {
    pub fn open(
        root: &'a Path,
        authorize: &'a dyn Fn(FileAccess<'_>) -> io::Result<()>,
    ) -> io::Result<Self> {
        let directory = open_absolute(root)?;
        Ok(Self {
            root,
            directory,
            authorize,
        })
    }

    pub fn read_file(&self, request: &FileRead) -> io::Result<FilePrefix> {
        validate_limit(request.max_bytes)?;
        self.with_read_file(&request.relative, |file| {
            read_open_file_prefix(file, request.max_bytes)
        })
    }

    /// Read one complete binary snapshot under the caller's file-format limit.
    pub fn capture_binary_file(
        &self,
        relative: &str,
        max_bytes: usize,
    ) -> io::Result<(Vec<u8>, String)> {
        self.with_read_file(relative, |file| {
            let length = usize::try_from(file.metadata()?.len())
                .map_err(|_| invalid("The scoped file is too large"))?;
            if !(1..=max_bytes).contains(&length) {
                return Err(invalid("The scoped file is empty or too large"));
            }
            let mut content = Vec::with_capacity(length);
            let (sha256, bytes) = stream_digest(
                file,
                || Ok(()),
                |chunk| {
                    if chunk.len() > length.saturating_sub(content.len()) {
                        return Err(invalid("The scoped file changed during its read"));
                    }
                    content.extend_from_slice(chunk);
                    Ok(())
                },
            )?;
            if bytes != length as u64 {
                return Err(invalid("The scoped file changed during its read"));
            }
            Ok((content, sha256))
        })
    }

    /// Verify a sealed file version against the original physical workspace.
    pub fn digest_file(
        &self,
        relative: &str,
        root_identity: [u64; 2],
        check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<String> {
        self.require_root(root_identity)?;
        self.with_read_file(relative, |file| {
            stream_digest(file, check, |_| Ok(())).map(|(digest, _)| digest)
        })
    }

    /// Capture one rendered prefix and the whole-file digest from the same
    /// authorized physical file. A source witness requires complete UTF-8 text.
    pub fn capture_text_file(
        &self,
        request: &FileRead,
        check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<FileTextSnapshot> {
        validate_limit(request.max_bytes)?;
        let root_identity = self.root_identity()?;
        self.with_read_file(&request.relative, |file| {
            let mut text = TextWindow::new(None);
            let mut bytes = Vec::new();
            let (sha256, total_bytes) = stream_digest(file, check, |chunk| {
                text.accept(chunk)?;
                let count = request
                    .max_bytes
                    .saturating_sub(bytes.len())
                    .min(chunk.len());
                bytes.extend_from_slice(&chunk[..count]);
                Ok(())
            })?;
            text.finish()?;
            if let Err(tail) = std::str::from_utf8(&bytes) {
                bytes.truncate(tail.valid_up_to());
            }
            Ok(FileTextSnapshot {
                prefix: FilePrefix { total_bytes, bytes },
                sha256,
                root_identity,
            })
        })
    }

    /// Check a new quote and complete version against the original workspace.
    pub fn verify_text_quote(
        &self,
        relative: &str,
        root_identity: [u64; 2],
        expected_sha256: &str,
        quote: &str,
        check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<FileQuoteMatch> {
        self.require_root(root_identity)?;
        self.with_read_file(relative, |file| {
            let mut text = TextWindow::new(Some(quote));
            let (sha256, _) = stream_digest(file, check, |chunk| text.accept(chunk))?;
            let has_quote = text.finish()?;
            Ok(if expected_sha256 != sha256 {
                FileQuoteMatch::VersionChanged
            } else if has_quote {
                FileQuoteMatch::Exact
            } else {
                FileQuoteMatch::QuoteMissing
            })
        })
    }

    pub fn root_identity(&self) -> io::Result<[u64; 2]> {
        let root = fstat(&self.directory)?;
        Ok([root.st_dev as u64, root.st_ino as u64])
    }

    fn require_root(&self, expected: [u64; 2]) -> io::Result<()> {
        if self.root_identity()? != expected {
            return Err(io::Error::other("The file witness workspace changed"));
        }
        Ok(())
    }

    fn with_read_file<T>(
        &self,
        relative: &str,
        read: impl FnOnce(&File) -> io::Result<T>,
    ) -> io::Result<T> {
        self.require(FileAccess::Read(relative))?;
        let (parent, name) = self.parent(relative, false)?;
        let file = open_regular_file(&parent, name)?;
        let before = fstat(&file)?;
        let value = read(&file)?;
        self.require(FileAccess::Read(relative))?;
        self.check_parent(relative, &parent)?;
        let current = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if !super::mutation::same_entry(&before, &current) {
            return Err(io::Error::other("The scoped file changed during its read"));
        }
        Ok(value)
    }

    pub fn mutate_file(&self, relative: &str, mutation: FileMutation) -> io::Result<String> {
        super::mutation::mutate_scoped_file(self, relative, mutation)
    }

    pub fn read_edit_preimage(&self, relative: &str) -> io::Result<Vec<u8>> {
        self.read_edit_preimage_with_limit(relative, None)
            .map(|(bytes, _)| bytes)
    }

    pub fn read_edit_preimage_bounded(&self, relative: &str, bound: usize) -> io::Result<Vec<u8>> {
        self.read_edit_preimage_with_limit(relative, Some(bound))
            .map(|(bytes, _)| bytes)
    }

    /// Return absence only for the target of an existing, verified parent.
    pub fn read_write_preimage_bounded(
        &self,
        relative: &str,
        bound: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        match self.read_edit_preimage_bounded(relative, bound) {
            Ok(previous) => Ok(Some(previous)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.require(FileAccess::Write(relative))?;
                let (directory, name) = self.parent(relative, false)?;
                self.check_parent(relative, &directory)?;
                match statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW) {
                    Err(Errno::NOENT) => Ok(None),
                    Err(error) => Err(error.into()),
                    Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Read an edit's complete bytes and inode through the same verified parent.
    pub fn read_edit_preimage_and_identity(
        &self,
        relative: &str,
        bound: usize,
    ) -> io::Result<(Vec<u8>, [u64; 2])> {
        self.read_edit_preimage_with_limit(relative, Some(bound))
    }

    fn read_edit_preimage_with_limit(
        &self,
        relative: &str,
        bound: Option<usize>,
    ) -> io::Result<(Vec<u8>, [u64; 2])> {
        self.require(FileAccess::Write(relative))?;
        let (parent, name) = self.parent(relative, false)?;
        let mut file = open_regular_file(&parent, name)?;
        let before = fstat(&file)?;
        if before.st_nlink != 1 {
            return Err(invalid("A scoped edit requires a file with one link"));
        }
        let mut bytes = Vec::new();
        if let Some(bound) = bound {
            file.take((bound as u64).saturating_add(1))
                .read_to_end(&mut bytes)?;
            if bytes.len() > bound {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
        } else {
            file.read_to_end(&mut bytes)?;
        }
        self.require(FileAccess::Write(relative))?;
        self.check_parent(relative, &parent)?;
        let current = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if !super::mutation::same_entry(&before, &current) {
            return Err(io::Error::other("The scoped edit preimage changed"));
        }
        Ok((bytes, [before.st_dev as u64, before.st_ino as u64]))
    }

    pub fn replace_edit(
        &self,
        relative: &str,
        previous: &[u8],
        content: &[u8],
    ) -> io::Result<String> {
        super::mutation::replace_scoped_edit(self, relative, previous, content)
    }

    /// The project journal persists the exact staged inode before replacement.
    pub fn replace_journaled_file(
        &self,
        relative: &str,
        previous: &[u8],
        content: &[u8],
        root_identity: [u64; 2],
        stage_name: &str,
        before_publish: &mut dyn FnMut([u64; 2]) -> io::Result<()>,
    ) -> io::Result<String> {
        self.require_root(root_identity)?;
        super::mutation::replace_journaled_file(
            self,
            relative,
            Some(previous),
            content,
            stage_name,
            before_publish,
        )
    }

    /// Publish a prepared creation only while the target still has no entry.
    pub fn create_journaled_file(
        &self,
        relative: &str,
        content: &[u8],
        root_identity: [u64; 2],
        stage_name: &str,
        before_publish: &mut dyn FnMut([u64; 2]) -> io::Result<()>,
    ) -> io::Result<String> {
        self.require_root(root_identity)?;
        super::mutation::replace_journaled_file(
            self,
            relative,
            None,
            content,
            stage_name,
            before_publish,
        )
    }

    /// Finish the same staged replacement after a process interrupted it.
    pub fn resume_journaled_file(
        &self,
        relative: &str,
        previous: &[u8],
        content: &[u8],
        root_identity: [u64; 2],
        stage: &str,
        staged_identity: [u64; 2],
    ) -> io::Result<()> {
        self.require_root(root_identity)?;
        super::mutation::resume_journaled_file(
            self,
            relative,
            previous,
            content,
            stage,
            staged_identity,
        )
    }

    /// Persist a rename verified from the evidence of an interrupted process.
    pub fn sync_file_parent(&self, relative: &str, root_identity: [u64; 2]) -> io::Result<()> {
        self.require_root(root_identity)?;
        self.require(FileAccess::Write(relative))?;
        let (directory, _) = self.parent(relative, false)?;
        self.check_parent(relative, &directory)?;
        rustix::fs::fsync(directory)?;
        Ok(())
    }

    pub(super) fn require(&self, access: FileAccess<'_>) -> io::Result<()> {
        (self.authorize)(access)
    }

    pub(super) fn check_parent(&self, path: &str, descriptor: &OwnedFd) -> io::Result<()> {
        let (reopened, _) = self.parent(path, false)?;
        if !same_directory(&fstat(descriptor)?, &fstat(&reopened)?) {
            return Err(io::Error::other("The scoped file directory changed"));
        }
        Ok(())
    }

    pub(super) fn parent<'p>(&self, path: &'p str, create: bool) -> io::Result<(OwnedFd, &'p str)> {
        let normalized = normalize_relative(path).map_err(io::Error::other)?;
        if normalized != path || path.is_empty() {
            return Err(invalid(
                "A canonical workspace-relative file path is required",
            ));
        }
        let mut descriptor = open_absolute(self.root)?;
        if !same_directory(&fstat(&self.directory)?, &fstat(&descriptor)?) {
            return Err(io::Error::other("The granted workspace changed"));
        }
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let mut ancestor_end = 0;
        for component in parent.split('/').filter(|name| !name.is_empty()) {
            ancestor_end += component.len();
            descriptor = match openat(&descriptor, component, DIRECTORY, Mode::empty()) {
                Err(Errno::NOENT) if create => {
                    self.require(FileAccess::CreateDirectory(&path[..ancestor_end]))?;
                    match mkdirat(&descriptor, component, Mode::from_bits_truncate(0o700)) {
                        Ok(()) => rustix::fs::fsync(&descriptor)?,
                        Err(Errno::EXIST) => {}
                        Err(error) => return Err(error.into()),
                    }
                    openat(&descriptor, component, DIRECTORY, Mode::empty())?
                }
                result => result?,
            };
            ancestor_end += 1;
        }
        Ok((descriptor, name))
    }
}

fn stream_digest(
    mut file: &File,
    mut check: impl FnMut() -> io::Result<()>,
    mut consume: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<(String, u64)> {
    let mut digest = Sha256::new();
    let mut bytes = 0;
    let mut buffer = [0; 8192];
    loop {
        check()?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok((format!("{:x}", digest.finalize()), bytes));
        }
        let chunk = &buffer[..count];
        consume(chunk)?;
        digest.update(chunk);
        bytes += count as u64;
    }
}

struct TextWindow<'a> {
    quote: Option<&'a str>,
    retained: Vec<u8>,
    has_quote: bool,
}

impl<'a> TextWindow<'a> {
    fn new(quote: Option<&'a str>) -> Self {
        Self {
            quote,
            retained: Vec::new(),
            has_quote: false,
        }
    }

    fn accept(&mut self, chunk: &[u8]) -> io::Result<()> {
        if chunk.contains(&0) {
            return Err(invalid("A file witness requires text without NUL bytes"));
        }
        self.retained.extend_from_slice(chunk);
        let text = match std::str::from_utf8(&self.retained) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() => {
                std::str::from_utf8(&self.retained[..error.valid_up_to()])
                    .expect("UTF-8 validator returned a valid prefix")
            }
            Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
        };
        if let Some(quote) = self.quote {
            if !quote.is_empty() && text.contains(quote) {
                self.has_quote = true;
                self.quote = None;
            }
        }
        let overlap = self.quote.map_or(0, |quote| quote.len().saturating_sub(1));
        let mut pending = text.len().saturating_sub(overlap);
        while !text.is_char_boundary(pending) {
            pending -= 1;
        }
        self.retained.drain(..pending);
        Ok(())
    }

    fn finish(self) -> io::Result<bool> {
        // Retained data contains the quote overlap and any incomplete UTF-8 tail.
        std::str::from_utf8(&self.retained)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(self.has_quote)
    }
}

fn same_directory(before: &Stat, current: &Stat) -> bool {
    before.st_dev == current.st_dev && before.st_ino == current.st_ino
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;

    fn write(value: &str) -> FileMutation {
        FileMutation::Write {
            content: value.into(),
            append: false,
            overwrite: true,
        }
    }

    #[test]
    fn journaled_creation_never_replaces_a_concurrent_entry() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let file = root.join("created.txt");
        let temporary = ".tofu_atomic_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let authorize = |access: FileAccess<'_>| match access {
            FileAccess::Write("created.txt" | "missing-parent/created.txt") => Ok(()),
            _ => Err(io::ErrorKind::PermissionDenied.into()),
        };
        let scoped = ScopedFilesystem::open(&root, &authorize).unwrap();
        let identity = scoped.root_identity().unwrap();
        assert_eq!(
            scoped
                .read_write_preimage_bounded("created.txt", 30)
                .unwrap(),
            None
        );
        assert!(
            matches!(scoped.read_write_preimage_bounded("missing-parent/created.txt", 30),
            Err(error) if error.kind() == io::ErrorKind::NotFound)
        );

        let result = scoped.create_journaled_file(
            "created.txt",
            b"candidate",
            identity,
            temporary,
            &mut |_| fs::write(&file, b"concurrent user file"),
        );
        assert!(matches!(result, Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && error.get_ref().is_some_and(|cause| cause.is::<super::super::FileCreationConflict>())));
        assert_eq!(fs::read(&file).unwrap(), b"concurrent user file");
        assert!(!root.join(temporary).exists());

        fs::remove_file(&file).unwrap();
        scoped
            .create_journaled_file(
                "created.txt",
                b"candidate",
                identity,
                temporary,
                &mut |_| Ok(()),
            )
            .unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"candidate");
    }

    #[test]
    fn journaled_resume_requires_the_prepared_inode_and_current_image() {
        use std::os::unix::fs::MetadataExt;

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let file = root.join("note.txt");
        let temporary = ".tofu_atomic_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let stage = root.join(temporary);
        fs::write(&file, b"new").unwrap();
        fs::write(&stage, b"old").unwrap();
        let meta = fs::metadata(&stage).unwrap();
        let staged = [meta.dev(), meta.ino()];
        let authorize = |access: FileAccess<'_>| match access {
            FileAccess::Write("note.txt") => Ok(()),
            _ => Err(io::ErrorKind::PermissionDenied.into()),
        };
        let scoped = ScopedFilesystem::open(&root, &authorize).unwrap();
        let root_identity = scoped.root_identity().unwrap();
        let resume = |expected, identity| {
            scoped.resume_journaled_file(
                "note.txt",
                expected,
                b"old",
                root_identity,
                temporary,
                identity,
            )
        };
        assert!(resume(b"new", [staged[0], staged[1] + 1]).is_err());
        assert!(resume(b"elsewhere", staged).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"new");
        assert_eq!(fs::read(&stage).unwrap(), b"old");
        resume(b"new", staged).unwrap();
        assert!(
            matches!(fs::metadata(&stage), Err(error) if error.kind() == io::ErrorKind::NotFound)
        );
        assert_eq!(
            scoped
                .read_edit_preimage_and_identity("note.txt", 3)
                .unwrap(),
            (b"old".to_vec(), staged)
        );
    }

    #[test]
    fn sealed_digest_rejects_root_replacement_and_changes_during_read() {
        use std::os::unix::fs::MetadataExt;

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap().join("project");
        fs::create_dir(&root).unwrap();
        let file = root.join("result.txt");
        fs::write(&file, "before").unwrap();
        let meta = fs::metadata(&root).unwrap();
        let identity = [meta.dev(), meta.ino()];
        let authorization = |access: FileAccess<'_>| match access {
            FileAccess::Read("result.txt") => Ok(()),
            _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        };
        let scope = ScopedFilesystem::open(&root, &authorization).unwrap();
        assert_eq!(
            scope
                .digest_file("result.txt", identity, || Ok(()))
                .unwrap(),
            format!("{:x}", Sha256::digest(b"before")),
        );
        assert!(scope.digest_file("other.txt", identity, || Ok(())).is_err());
        let mut mutated = false;
        assert!(scope
            .digest_file("result.txt", identity, || {
                if !mutated {
                    mutated = true;
                    fs::write(&file, "after")?;
                }
                Ok(())
            })
            .is_err());
        assert_eq!(
            scope
                .digest_file("result.txt", identity, || Ok(()))
                .unwrap(),
            format!("{:x}", Sha256::digest(b"after")),
        );

        fs::rename(&root, root.with_file_name("old-project")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(&file, "after").unwrap();
        assert!(scope
            .digest_file("result.txt", identity, || Ok(()))
            .is_err());
        let replacement = ScopedFilesystem::open(&root, &authorization).unwrap();
        assert!(replacement
            .digest_file("result.txt", identity, || Ok(()))
            .is_err());
    }

    #[test]
    fn binary_snapshot_captures_all_bytes_within_the_callers_limit() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let name = "result.bin";
        let content = b"\x00\xff\x01";
        fs::write(root.join(name), content).unwrap();
        let authorize = |access: FileAccess<'_>| match access {
            FileAccess::Read("result.bin") => Ok(()),
            _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        };
        let scope = ScopedFilesystem::open(&root, &authorize).unwrap();
        let (bytes, digest) = scope.capture_binary_file(name, content.len()).unwrap();
        assert_eq!(&bytes, content);
        assert_eq!(digest, format!("{:x}", Sha256::digest(content)));
        assert!(scope.capture_binary_file(name, content.len() - 1).is_err());
        fs::write(root.join(name), []).unwrap();
        assert!(scope.capture_binary_file(name, content.len()).is_err());
    }

    #[test]
    fn a_text_snapshot_binds_the_prefix_and_cross_chunk_quotes_to_the_full_file() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let file = root.join("result.txt");
        let quote = "资料\n🦀";
        let text = format!("{}{}", "x".repeat(8191), quote);
        fs::write(&file, &text).unwrap();
        let authorize = |access: FileAccess<'_>| match access {
            FileAccess::Read("result.txt") => Ok(()),
            _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        };
        let scope = ScopedFilesystem::open(&root, &authorize).unwrap();
        let request = FileRead {
            relative: "result.txt".into(),
            max_bytes: 8192,
        };
        let snapshot = scope.capture_text_file(&request, || Ok(())).unwrap();
        assert_eq!(snapshot.prefix.bytes, vec![b'x'; 8191]);
        assert_eq!(snapshot.prefix.total_bytes, text.len() as u64);
        assert_eq!(
            snapshot.sha256,
            format!("{:x}", Sha256::digest(text.as_bytes()))
        );
        let verify = |quote| {
            scope
                .verify_text_quote(
                    &request.relative,
                    snapshot.root_identity,
                    &snapshot.sha256,
                    quote,
                    || Ok(()),
                )
                .unwrap()
        };
        assert_eq!(verify(quote), FileQuoteMatch::Exact);
        assert_eq!(verify("fabricated text"), FileQuoteMatch::QuoteMissing);
        fs::write(&file, format!("{text} updated")).unwrap();
        assert_eq!(verify(quote), FileQuoteMatch::VersionChanged);
        fs::write(&file, [b'a', 0xf0, 0x9f]).unwrap();
        assert!(scope.capture_text_file(&request, || Ok(())).is_err());
    }

    #[test]
    fn scoped_file_checks_live_authorization_and_confines_the_descriptor() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        fs::write(root.join("private"), "private contents").unwrap();
        let entered = Cell::new(0);
        let authorized = |access: FileAccess<'_>| match access {
            FileAccess::Read("out/result") | FileAccess::CreateDirectory("out") => Ok(()),
            FileAccess::Write("out/result") if entered.get() < 3 => {
                entered.set(entered.get() + 1);
                Ok(())
            }
            _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        };
        let scope = ScopedFilesystem::open(&root, &authorized).unwrap();
        assert!(scope
            .mutate_file("out/new-parent/file", write("refused"))
            .is_err());
        assert!(!root.join("out").exists());
        scope
            .mutate_file("out/result", write("reviewed contents"))
            .unwrap();
        let read = FileRead {
            relative: "out/result".into(),
            max_bytes: 64,
        };
        assert_eq!(scope.read_file(&read).unwrap().bytes, b"reviewed contents");
        assert_eq!(
            scope
                .mutate_file("out/result", write("revoked"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(scope.read_file(&read).unwrap().bytes, b"reviewed contents");
        fs::remove_file(root.join("out/result")).unwrap();
        std::os::unix::fs::symlink("../private", root.join("out/result")).unwrap();
        assert!(scope.read_file(&read).is_err());
        assert_eq!(
            fs::read_to_string(root.join("private")).unwrap(),
            "private contents"
        );
    }
}
