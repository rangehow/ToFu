//! Read, verify and copy a registered workspace mounted on this host.
//! The source is preserved and the target is published as one directory rename.

use super::TreeVersion;
use crate::path::normalize_relative;
use crate::workspace_directory::{
    ignored_directory, DirectoryEntry, DirectoryListing, DirectoryOptions, DirectoryRead,
};
use crate::workspace_file::{validate_limit, FilePrefix, FileRead, HARD_READ_MAX_BYTES};

mod mutation;
mod scoped;
mod stream;
pub use mutation::{mutate_file, upload_file, FileCreationConflict, FileDurabilityError};
use rustix::fs::{
    fchmod, fstat, mkdirat, open, openat, readlinkat, renameat, statat, symlinkat, AtFlags, Dir,
    FileType, Mode, OFlags,
};
use rustix::io::Errno;
pub use scoped::{FileAccess, FileQuoteMatch, FileTextSnapshot, ScopedFilesystem};
use sha2::{Digest, Sha256};
use std::{
    ffi::{CStr, CString, OsStr},
    fs::{File, Permissions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStrExt, fs::PermissionsExt},
    },
    path::{Component, Path},
};
pub use stream::{export_tree, import_tree, transport_tree_version};

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Pin an ancestor directory without opening it for reading.
///
/// `O_PATH` binds the inode so a concurrent rename cannot redirect the walk,
/// but needs only search (`x`) permission on the ancestors, never read (`r`).
/// A host that lets the process traverse a directory while withholding its
/// listing — a hardened container root, or an outer sandbox that grants `x`
/// on `/` but not `r` — can therefore still confine a workspace instead of
/// failing every file operation.
const PIN: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub fn tree_version(root: &Path) -> io::Result<TreeVersion> {
    let root = open_absolute(&root.canonicalize()?)?;
    measure(&root, None)
}

/// Copy the exact reviewed source. Existing matching content is a recoverable
/// publication. Different content at the target is never replaced.
pub fn copy_verified(
    source: &Path,
    target: &Path,
    expected: &TreeVersion,
) -> io::Result<TreeVersion> {
    let source_path = source.canonicalize()?;
    let target_parent = target
        .parent()
        .ok_or_else(|| invalid("The target workspace must have a parent."))?
        .canonicalize()?;
    let target_name = target
        .file_name()
        .ok_or_else(|| invalid("The target workspace must name a directory."))?;
    let target_path = target_parent.join(target_name);
    if source_path.starts_with(&target_path) || target_path.starts_with(&source_path) {
        return Err(invalid("The source and target workspace paths overlap."));
    }
    let source = open_absolute(&source_path)?;
    install(
        &target_parent,
        target_name,
        expected,
        || {
            if measure(&source, None)? != *expected {
                return Err(drift());
            }
            Ok(())
        },
        |stage| {
            if measure(&source, Some(stage))? != *expected || measure(&source, None)? != *expected {
                return Err(drift());
            }
            Ok(())
        },
    )
}

fn install(
    target_parent: &Path,
    target_name: &OsStr,
    expected: &TreeVersion,
    verify_replay: impl FnOnce() -> io::Result<()>,
    populate: impl FnOnce(&OwnedFd) -> io::Result<()>,
) -> io::Result<TreeVersion> {
    let parent = open_absolute(target_parent)?;
    let target_mode = match openat(&parent, target_name, DIRECTORY, Mode::empty()) {
        Ok(target) if names(&target)?.is_empty() => permissions(fstat(&target)?.st_mode),
        Ok(target) => {
            let installed = measure(&target, None)?;
            if &installed == expected {
                verify_replay()?;
                return Ok(installed);
            }
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "The target workspace contains different files.",
            ));
        }
        Err(Errno::NOENT) => Mode::RUSR | Mode::WUSR | Mode::XUSR,
        Err(error) => return Err(error.into()),
    };

    // The staging directory is beside the final path, so publication is one
    // filesystem operation. Its descriptor keeps all descendant I/O confined.
    let staging = tempfile::Builder::new()
        .prefix(".tofu-migration-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(target_parent)?;
    let staging_name = staging.path().file_name().expect("staging basename");
    let stage = openat(&parent, staging_name, DIRECTORY, Mode::empty())?;
    populate(&stage)?;
    if measure(&stage, None)? != *expected {
        return Err(drift());
    }

    // Refuse replacement of nonempty directories or links at publication,
    // including a destination that changed while the copy was in flight.
    fchmod(&stage, target_mode)?;
    File::from(stage).sync_all()?;
    renameat(&parent, staging_name, &parent, target_name)?;
    let _ = staging.keep();
    File::from(parent).sync_all()?;
    Ok(expected.clone())
}

fn open_absolute(path: &Path) -> io::Result<OwnedFd> {
    let tail = path
        .strip_prefix("/")
        .map_err(|_| invalid("The workspace path must be absolute."))?;
    let mut names = Vec::new();
    for component in tail.components() {
        let Component::Normal(name) = component else {
            return Err(invalid("The workspace path contains an invalid component."));
        };
        names.push(name);
    }
    // The ancestors are pinned rather than read: only the final component has to
    // be openable for reading, because that is the descriptor callers descend
    // through, `fchmod`, and `fsync`. Requiring read permission on `/` itself
    // used to make every workspace operation fail on hosts whose root cannot be
    // listed (see `PIN`).
    let Some((last, ancestors)) = names.split_last() else {
        return Ok(open("/", DIRECTORY, Mode::empty())?);
    };
    let mut directory = open("/", PIN, Mode::empty())?;
    for name in ancestors {
        directory = openat(&directory, *name, PIN, Mode::empty())?;
    }
    Ok(openat(&directory, *last, DIRECTORY, Mode::empty())?)
}

/// Open from the registered root descriptor. Every component is confined even
/// if another process replaces a directory or file during the walk.
pub fn read_file_prefix(root: &Path, request: &FileRead) -> io::Result<FilePrefix> {
    validate_limit(request.max_bytes)?;
    let path = normalize_relative(&request.relative).map_err(io::Error::other)?;
    if path.is_empty() {
        return Err(invalid("A workspace file path is required."));
    }
    let (parent, filename) = path.rsplit_once('/').unwrap_or(("", &path));
    let directory = open_relative_directory(root, parent)?;
    let file = open_regular_file(&directory, filename)?;
    read_open_file_prefix(&file, request.max_bytes)
}

fn open_regular_file(directory: &OwnedFd, filename: &str) -> io::Result<File> {
    let file = File::from(openat(
        directory,
        filename,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    if !file.metadata()?.is_file() {
        return Err(invalid("The workspace path must name a regular file."));
    }
    Ok(file)
}

fn read_open_file_prefix(mut file: &File, max_bytes: usize) -> io::Result<FilePrefix> {
    let total_bytes = file.metadata()?.len();
    let size = total_bytes.min(max_bytes as u64) as usize;
    let mut bytes = vec![0; size];
    file.read_exact(&mut bytes)?;
    Ok(FilePrefix { total_bytes, bytes })
}

fn open_relative_directory(root: &Path, relative: &str) -> io::Result<OwnedFd> {
    descend_relative_directory(open_absolute(root)?, relative)
}

pub fn open_workspace_directory(root: &Path, relative: &str) -> io::Result<OwnedFd> {
    let relative = normalize_relative(relative).map_err(io::Error::other)?;
    open_relative_directory(root, &relative)
}

fn descend_relative_directory(mut directory: OwnedFd, relative: &str) -> io::Result<OwnedFd> {
    for name in relative.split('/').filter(|name| !name.is_empty()) {
        directory = openat(&directory, name, DIRECTORY, Mode::empty())?;
    }
    Ok(directory)
}

/// Inspect a regular file below the authorized root using the same descriptor
/// walk as reads. Missing entries can wait. Links refuse the observation.
pub fn workspace_regular_file(root: &Path, relative: &str) -> io::Result<bool> {
    let path = normalize_relative(relative).map_err(io::Error::other)?;
    if path.is_empty() {
        return Err(invalid("A workspace file path is required."));
    }
    let root = open_absolute(root)?;
    let (parent, filename) = path.rsplit_once('/').unwrap_or(("", &path));
    let directory = match descend_relative_directory(root, parent) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match statat(&directory, filename, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
        Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
            FileType::Symlink => Err(io::ErrorKind::PermissionDenied.into()),
            kind => Ok(kind == FileType::RegularFile),
        },
    }
}

pub fn list_directory(root: &Path, request: &DirectoryRead) -> io::Result<FilePrefix> {
    request.options.validate()?;
    let relative = normalize_relative(&request.relative).map_err(io::Error::other)?;
    let directory = open_relative_directory(root, &relative)?;
    let listing = DirectoryListing::default();
    let encoded_bytes = serde_json::to_vec(&listing)
        .map_err(io::Error::other)?
        .len();
    let mut walk = DirectoryWalk {
        options: request.options,
        relative,
        listing,
        encoded_bytes,
    };
    walk.listing.truncated = walk.visit(&directory, "")?;
    walk.listing.into_prefix()
}

struct DirectoryWalk {
    options: DirectoryOptions,
    relative: String,
    listing: DirectoryListing,
    encoded_bytes: usize,
}

impl DirectoryWalk {
    /// Returns true only after encountering an eligible entry beyond a bound.
    fn visit(&mut self, directory: &OwnedFd, parent: &str) -> io::Result<bool> {
        for name in names(directory)? {
            let Ok(component) = name.to_str() else {
                continue;
            };
            let path = if parent.is_empty() {
                component.to_owned()
            } else {
                format!("{parent}/{component}")
            };
            let full_path = if self.relative.is_empty() {
                path.clone()
            } else {
                format!("{}/{path}", self.relative)
            };
            if normalize_relative(&full_path).as_ref() != Ok(&full_path) {
                continue;
            }
            let stat = match statat(directory, &name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => continue,
                Err(error) => return Err(error.into()),
            };
            let size = match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile => Some(stat.st_size.try_into().unwrap_or(0)),
                FileType::Directory
                    if self.options.include_ignored || !ignored_directory(component) =>
                {
                    None
                }
                _ => continue,
            };
            if self.listing.entries.len() == self.options.max_entries {
                return Ok(true);
            }
            let entry = DirectoryEntry { path, size };
            // Account for the exact JSON representation and separator before
            // accepting an entry. The existing workspace reply frame bounds
            // the transport even when every name is long or escaped.
            let entry_bytes = serde_json::to_vec(&entry).map_err(io::Error::other)?.len()
                + usize::from(!self.listing.entries.is_empty());
            if self.encoded_bytes + entry_bytes > HARD_READ_MAX_BYTES {
                return Ok(true);
            }
            self.encoded_bytes += entry_bytes;
            let child = (size.is_none() && self.options.recursive).then(|| entry.path.clone());
            self.listing.entries.push(entry);
            if let Some(child) = child {
                let opened = match openat(directory, &name, DIRECTORY, Mode::empty()) {
                    Ok(opened) => opened,
                    Err(Errno::NOENT) => continue,
                    Err(error) => return Err(error.into()),
                };
                if self.visit(&opened, &child)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

fn names(directory: &OwnedFd) -> io::Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if !matches!(name.to_bytes(), b"." | b"..") {
            names.push(name.to_owned());
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn invalid(detail: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, detail)
}

fn drift() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The workspace changed during copying. Refresh the reviewed version.",
    )
}

#[derive(Default)]
struct Measure {
    files: u64,
    directories: u64,
    symlinks: u64,
    bytes: u64,
}

fn measure(source: &OwnedFd, target: Option<&OwnedFd>) -> io::Result<TreeVersion> {
    let mut counts = Measure::default();
    let digest = directory_digest(source, target, &mut counts, &mut None)?;
    Ok(TreeVersion {
        sha256: format!("{:x}", digest),
        files: counts.files,
        directories: counts.directories,
        symlinks: counts.symlinks,
        bytes: counts.bytes,
    })
}

fn digest_bytes(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
}

fn permissions(mode: rustix::fs::RawMode) -> Mode {
    // These are ordinary workspace files. Preserve read/write/execute bits;
    // reject privileged mode bits before any copy.
    Mode::from_bits_truncate(mode & 0o777)
}

fn directory_digest(
    source: &OwnedFd,
    target: Option<&OwnedFd>,
    counts: &mut Measure,
    wire: &mut Option<&mut dyn Write>,
) -> io::Result<sha2::digest::Output<Sha256>> {
    let mut digest = Sha256::new();
    digest.update(b"tofu-workspace-tree-v1");
    for name in names(source)? {
        let stat = statat(source, &name, AtFlags::SYMLINK_NOFOLLOW)?;
        let file_type = FileType::from_raw_mode(stat.st_mode);
        digest_bytes(&mut digest, name.to_bytes());
        if let Some(wire) = wire.as_deref_mut() {
            stream::write_name(wire, name.to_bytes())?;
        }
        match file_type {
            FileType::Directory => {
                reject_special_modes(stat.st_mode)?;
                digest.update(b"d");
                if let Some(wire) = wire.as_deref_mut() {
                    stream::write_mode(wire, b'd', stat.st_mode)?;
                }
                let source_node = openat(source, &name, DIRECTORY, Mode::empty())?;
                let target_node = target
                    .map(|target| -> io::Result<_> {
                        mkdirat(target, &name, Mode::RUSR | Mode::WUSR | Mode::XUSR)?;
                        Ok(openat(target, &name, DIRECTORY, Mode::empty())?)
                    })
                    .transpose()?;
                let subtree = directory_digest(&source_node, target_node.as_ref(), counts, wire)?;
                if let Some(target_node) = target_node {
                    fchmod(&target_node, permissions(stat.st_mode))?;
                    File::from(target_node).sync_all()?;
                }
                digest.update(permissions(stat.st_mode).bits().to_be_bytes());
                digest.update(subtree);
                counts.directories += 1;
            }
            FileType::RegularFile => {
                reject_special_modes(stat.st_mode)?;
                digest.update(b"f");
                let bytes = file_digest(source, target, &name, &mut digest, wire)?;
                counts.files += 1;
                counts.bytes = counts.bytes.checked_add(bytes).ok_or_else(drift)?;
            }
            FileType::Symlink => {
                digest.update(b"l");
                let link = readlinkat(source, &name, Vec::new())?;
                verify_relative_link(&link)?;
                digest_bytes(&mut digest, link.to_bytes());
                if let Some(wire) = wire.as_deref_mut() {
                    stream::write_link(wire, link.to_bytes())?;
                }
                if let Some(target) = target {
                    symlinkat(&link, target, &name)?;
                }
                counts.symlinks += 1;
            }
            _ => return Err(invalid("The workspace contains a socket, pipe, or device.")),
        }
    }
    if let Some(wire) = wire.as_deref_mut() {
        stream::write_name(wire, &[])?;
    }
    Ok(digest.finalize())
}

fn verify_relative_link(link: &CStr) -> io::Result<()> {
    let target = Path::new(OsStr::from_bytes(link.to_bytes()));
    if target.as_os_str().is_empty()
        || target
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(invalid(
            "The workspace contains a link that could leave the copied tree.",
        ));
    }
    Ok(())
}

fn reject_special_modes(mode: rustix::fs::RawMode) -> io::Result<()> {
    if mode & 0o7000 != 0 {
        return Err(invalid(
            "The workspace contains privileged or special permission bits.",
        ));
    }
    Ok(())
}

fn file_digest(
    source: &OwnedFd,
    target: Option<&OwnedFd>,
    name: &CStr,
    tree: &mut Sha256,
    wire: &mut Option<&mut dyn Write>,
) -> io::Result<u64> {
    let source = openat(
        source,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    let initial = fstat(&source)?;
    if FileType::from_raw_mode(initial.st_mode) != FileType::RegularFile {
        return Err(drift());
    }
    reject_special_modes(initial.st_mode)?;
    if let Some(wire) = wire.as_deref_mut() {
        stream::write_mode(wire, b'f', initial.st_mode)?;
        wire.write_all(&(initial.st_size as u64).to_be_bytes())?;
    }
    if FileType::from_raw_mode(initial.st_mode) != FileType::RegularFile {
        return Err(drift());
    }
    reject_special_modes(initial.st_mode)?;
    let mut target = target
        .map(|target| {
            openat(
                target,
                name,
                OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::CREATE | OFlags::EXCL,
                Mode::RUSR | Mode::WUSR,
            )
            .map(File::from)
        })
        .transpose()?;
    let mut source = BufReader::new(File::from(source));
    let mut digest = Sha256::new();
    let mut size = 0u64;
    loop {
        let bytes = source.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        digest.update(bytes);
        if let Some(target) = target.as_mut() {
            target.write_all(bytes)?;
        }
        let length = bytes.len();
        size += length as u64;
        if size > initial.st_size as u64 {
            return Err(drift());
        }
        if let Some(wire) = wire.as_deref_mut() {
            wire.write_all(bytes)?;
        }
        source.consume(length);
    }
    let finished = fstat(source.get_ref())?;
    if finished.st_size as u64 != size
        || finished.st_size != initial.st_size
        || finished.st_mtime != initial.st_mtime
        || finished.st_mtime_nsec != initial.st_mtime_nsec
        || finished.st_ctime != initial.st_ctime
        || finished.st_ctime_nsec != initial.st_ctime_nsec
    {
        return Err(drift());
    }
    if let Some(target) = target {
        fchmod(&target, permissions(initial.st_mode))?;
        target.sync_all()?;
    }
    tree.update(permissions(initial.st_mode).bits().to_be_bytes());
    tree.update(size.to_be_bytes());
    tree.update(digest.finalize());
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn directory_listing_is_recursive_bounded_and_confined() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("docs/target")).unwrap();
        fs::write(root.join("docs/Field notes 例.txt"), b"notes").unwrap();
        fs::write(root.join("docs/target/build"), b"ignored").unwrap();
        fs::write(root.join("outside"), b"outside").unwrap();
        symlink("..", root.join("docs/outside-link")).unwrap();
        fs::write(
            root.join("docs/slash\\looks-like-nesting"),
            b"not a logical path",
        )
        .unwrap();

        let mut options = DirectoryOptions {
            recursive: true,
            include_ignored: false,
            max_entries: 2,
        };
        let list = |options| {
            let request = DirectoryRead {
                relative: "docs".into(),
                options,
            };
            DirectoryListing::decode(list_directory(&root, &request).unwrap(), options).unwrap()
        };
        let default = list(options);
        assert!(!default.truncated);
        assert_eq!(default.entries.len(), 1);
        assert_eq!(default.entries[0].path, "Field notes 例.txt");
        assert_eq!(default.entries[0].size, Some(5));

        options.include_ignored = true;
        let limited = list(options);
        assert!(limited.truncated);
        assert_eq!(limited.entries[1].path, "target");
        assert_eq!(limited.entries[1].size, None);

        options.max_entries = 3;
        let complete = list(options);
        assert!(!complete.truncated);
        assert_eq!(complete.entries[2].path, "target/build");
        let outside = DirectoryRead {
            relative: "docs/outside-link".into(),
            options,
        };
        assert!(list_directory(&root, &outside).is_err());
    }

    #[test]
    fn bounded_read_refuses_symlink_components_and_special_files() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let subtree = root.join("docs");
        fs::create_dir(&subtree).unwrap();
        fs::write(subtree.join("text"), b"read this").unwrap();
        symlink(&subtree, root.join("shortcut")).unwrap();
        symlink(subtree.join("text"), root.join("link")).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            root.join("fifo"),
            FileType::Fifo,
            Mode::RUSR,
            0,
        )
        .unwrap();
        let read = |relative: &str| {
            read_file_prefix(
                &root,
                &FileRead {
                    relative: relative.into(),
                    max_bytes: 4,
                },
            )
        };
        let prefix = read("docs/text").unwrap();
        assert_eq!(prefix.total_bytes, 9);
        assert_eq!(prefix.bytes, b"read");
        assert_eq!(
            FilePrefix::read(prefix.into_reader(), 4).unwrap().bytes,
            b"read"
        );
        for invalid in ["shortcut/text", "link", "docs", "fifo", "../outside"] {
            assert!(read(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn verifies_the_copied_tree_and_keeps_both_sides_after_replay() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("source");
        let destination = scratch.path().join("destination");
        fs::create_dir_all(source.join("empty")).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(source.join("data.bin"), [0, 0xff, 0x1a]).unwrap();
        fs::set_permissions(source.join("data.bin"), fs::Permissions::from_mode(0o750)).unwrap();
        symlink("data.bin", source.join("latest")).unwrap();
        let version = tree_version(&source).unwrap();

        assert_eq!(
            copy_verified(&source, &destination, &version).unwrap(),
            version
        );
        assert_eq!(tree_version(&destination).unwrap(), version);
        assert_eq!(
            fs::read_link(destination.join("latest")).unwrap(),
            Path::new("data.bin")
        );
        assert_eq!(
            fs::read(destination.join("data.bin")).unwrap(),
            [0, 0xff, 0x1a]
        );
        assert_eq!(
            copy_verified(&source, &destination, &version).unwrap(),
            version
        );
        assert_eq!(tree_version(&source).unwrap(), version);
        assert!(destination.join("empty").is_dir());
        assert_eq!(
            fs::metadata(destination.join("data.bin"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
    }

    #[test]
    fn a_changed_source_or_preexisting_target_never_replaces_user_files() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("source");
        let destination = scratch.path().join("destination");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("data"), b"reviewed").unwrap();
        let version = tree_version(&source).unwrap();
        fs::write(source.join("data"), b"updated!").unwrap();

        assert_eq!(
            copy_verified(&source, &destination, &version)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(!destination.exists());
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("owned"), b"preserve").unwrap();
        assert_eq!(
            copy_verified(&source, &destination, &version)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(destination.join("owned")).unwrap(), b"preserve");

        symlink("../destination/owned", source.join("out-of-tree")).unwrap();
        assert_eq!(
            tree_version(&source).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(fs::read_dir(scratch.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tofu-migration-")
        }));
    }
}
