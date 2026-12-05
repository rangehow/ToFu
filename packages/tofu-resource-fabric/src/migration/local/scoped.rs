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

    /// Verify a sealed file version against the original physical workspace.
    pub fn digest_file(
        &self,
        relative: &str,
        root_identity: [u64; 2],
        mut check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<String> {
        let root = fstat(&self.directory)?;
        if root_identity != [root.st_dev as u64, root.st_ino as u64] {
            return Err(io::Error::other("The file witness workspace changed"));
        }
        self.with_read_file(relative, |mut file| {
            let mut digest = Sha256::new();
            let mut buffer = [0; 8192];
            loop {
                check()?;
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                digest.update(&buffer[..count]);
            }
            Ok(format!("{:x}", digest.finalize()))
        })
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
        self.require(FileAccess::Write(relative))?;
        let (parent, name) = self.parent(relative, false)?;
        let mut file = open_regular_file(&parent, name)?;
        let before = fstat(&file)?;
        if before.st_nlink != 1 {
            return Err(invalid("A scoped edit requires a file with one link"));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        self.require(FileAccess::Write(relative))?;
        self.check_parent(relative, &parent)?;
        let current = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if !super::mutation::same_entry(&before, &current) {
            return Err(io::Error::other("The scoped edit preimage changed"));
        }
        Ok(bytes)
    }

    pub fn replace_edit(
        &self,
        relative: &str,
        previous: &[u8],
        content: &[u8],
    ) -> io::Result<String> {
        super::mutation::replace_scoped_edit(self, relative, previous, content)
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
