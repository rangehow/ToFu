//! Cross-platform filesystem compatibility helpers for `tofu-project`.
//!
//! On Unix targets (`#[cfg(unix)]`), every helper preserves exact POSIX
//! metadata, mode, symlink, and `O_NOFOLLOW | O_NONBLOCK` semantics.
//! On non-Unix targets (`#[cfg(not(unix))]`), safe portable fallbacks are
//! provided with zero `unsafe` code.

#[cfg(not(unix))]
use rustix as _;
use std::fs;
use std::io;
use std::path::Path;
#[cfg(not(unix))]
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn set_open_mode(opts: &mut fs::OpenOptions, mode: u32) -> &mut fs::OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode)
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        opts
    }
}

pub(crate) fn create_dir_private(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        fs::DirBuilder::new().create(path)
    }
}

pub(crate) fn set_permissions_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(windows)]
    {
        match path.extension().and_then(|e| e.to_str()) {
            Some(ext) => matches!(
                ext.to_ascii_lowercase().as_str(),
                "exe" | "cmd" | "bat" | "com" | "ps1"
            ),
            None => true,
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        true
    }
}

pub(crate) fn meta_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.mode()
    }
    #[cfg(not(unix))]
    {
        let ft = meta.file_type();
        let kind = if ft.is_symlink() {
            0o120_000
        } else if ft.is_dir() {
            0o040_000
        } else if ft.is_file() {
            0o100_000
        } else {
            0
        };
        let perm = if ft.is_symlink() {
            0o777
        } else if ft.is_dir() {
            if meta.permissions().readonly() {
                0o555
            } else {
                0o755
            }
        } else if meta.permissions().readonly() {
            0o444
        } else {
            0o644
        };
        kind | perm
    }
}

pub(crate) fn permissions_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        meta_mode(meta) & 0o777
    }
}

#[cfg(not(unix))]
fn system_time_parts(time: io::Result<SystemTime>) -> (i64, i64) {
    match time {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, i64::from(d.subsec_nanos())),
            Err(err) => {
                let d = err.duration();
                let secs = d.as_secs() as i64;
                let nanos = i64::from(d.subsec_nanos());
                if nanos == 0 {
                    (-secs, 0)
                } else {
                    (-secs - 1, 1_000_000_000 - nanos)
                }
            }
        },
        Err(_) => (0, 0),
    }
}

pub(crate) fn meta_mtime_parts(meta: &fs::Metadata) -> (i64, i64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.mtime(), meta.mtime_nsec())
    }
    #[cfg(not(unix))]
    {
        system_time_parts(meta.modified())
    }
}

pub(crate) fn meta_ctime_parts(meta: &fs::Metadata) -> (i64, i64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.ctime(), meta.ctime_nsec())
    }
    #[cfg(not(unix))]
    {
        system_time_parts(meta.modified())
    }
}

pub(crate) fn meta_mtime_ns(meta: &fs::Metadata) -> i64 {
    let (secs, nsec) = meta_mtime_parts(meta);
    secs.saturating_mul(1_000_000_000).saturating_add(nsec)
}

pub(crate) fn meta_ctime_ns(meta: &fs::Metadata) -> i64 {
    let (secs, nsec) = meta_ctime_parts(meta);
    secs.saturating_mul(1_000_000_000).saturating_add(nsec)
}

pub(crate) fn meta_mtime_secs_f64(meta: &fs::Metadata) -> f64 {
    let (secs, nsec) = meta_mtime_parts(meta);
    secs as f64 + (nsec as f64 / 1_000_000_000.0)
}

pub(crate) fn meta_ino(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

pub(crate) fn meta_dev(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.dev()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

pub(crate) fn symlink_auto(original: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(original, link)
    }
    #[cfg(windows)]
    {
        let is_dir = if original.is_absolute() {
            fs::metadata(original).is_ok_and(|m| m.is_dir())
        } else {
            link.parent()
                .map(|parent| parent.join(original))
                .and_then(|resolved| fs::metadata(resolved).ok())
                .is_some_and(|m| m.is_dir())
        };
        if is_dir {
            std::os::windows::fs::symlink_dir(original, link)
        } else {
            std::os::windows::fs::symlink_file(original, link)
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (original, link);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "symlinks are unsupported on this platform",
        ))
    }
}

fn ensure_regular_file(file: fs::File) -> io::Result<(fs::File, fs::Metadata)> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    Ok((file, meta))
}

#[cfg(not(unix))]
fn reject_existing_non_regular(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to follow symbolic link",
        )),
        Ok(meta) if !meta.is_file() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn open_regular_nofollow_with_meta(path: &Path) -> io::Result<(fs::File, fs::Metadata)> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        reject_existing_non_regular(path)?;
        fs::File::open(path)?
    };
    ensure_regular_file(file)
}

pub(crate) fn open_regular_nofollow(path: &Path) -> io::Result<fs::File> {
    open_regular_nofollow_with_meta(path).map(|(file, _)| file)
}

pub(crate) fn read_regular_nofollow_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    use std::io::Read as _;

    let (file, meta) = open_regular_nofollow_with_meta(path)?;
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if (buf.len() as u64) > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(buf)
}

pub(crate) fn open_lockfile_nofollow(path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        let fd = open(
            path,
            OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(io::Error::from)?;
        fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        reject_existing_non_regular(path)?;
        fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(path)?
    };
    ensure_regular_file(file).map(|(file, _)| file)
}

pub(crate) fn open_append_nofollow(path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        let fd = open(
            path,
            OFlags::CREATE
                | OFlags::WRONLY
                | OFlags::APPEND
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH,
        )
        .map_err(io::Error::from)?;
        fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        reject_existing_non_regular(path)?;
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
    };
    ensure_regular_file(file).map(|(file, _)| file)
}

#[cfg(all(test, unix))]
pub(crate) fn make_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempdir_guard::TempDirGuard;

    #[test]
    fn open_regular_nofollow_accepts_regular_file() {
        let dir = TempDirGuard::new("tofu-fsc-reg-").expect("tempdir");
        let file_path = dir.path().join("plain.txt");
        fs::write(&file_path, b"hello").expect("write file");
        let file = open_regular_nofollow(&file_path).expect("open regular file");
        assert!(file.metadata().expect("metadata").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_nofollow_rejects_dir_symlink_and_fifo() {
        let dir = TempDirGuard::new("tofu-fsc-rej-").expect("tempdir");
        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).expect("mkdir");
        assert!(
            open_regular_nofollow(&sub).is_err(),
            "directory must be rejected"
        );

        let target = dir.path().join("target.txt");
        fs::write(&target, b"secret").expect("write target");
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert!(
            open_regular_nofollow(&link).is_err(),
            "symlink must be rejected"
        );

        let dangling = dir.path().join("dangling.txt");
        std::os::unix::fs::symlink(dir.path().join("missing.txt"), &dangling)
            .expect("dangling symlink");
        let dangling_err =
            open_regular_nofollow(&dangling).expect_err("dangling symlink must be rejected");
        assert_ne!(dangling_err.kind(), io::ErrorKind::NotFound);

        let fifo = dir.path().join("pipe.fifo");
        make_fifo(&fifo);
        assert!(
            open_regular_nofollow(&fifo).is_err(),
            "FIFO must be rejected without blocking"
        );
    }

    #[test]
    fn read_regular_nofollow_bounded_enforces_exact_limit() {
        let dir = TempDirGuard::new("tofu-fsc-bnd-").expect("tempdir");
        let empty = dir.path().join("empty.bin");
        fs::write(&empty, b"").expect("write empty");
        assert_eq!(
            read_regular_nofollow_bounded(&empty, 0).expect("empty at 0"),
            b""
        );

        let data = b"abcdef";
        let file = dir.path().join("data.bin");
        fs::write(&file, data).expect("write data");
        assert_eq!(
            read_regular_nofollow_bounded(&file, data.len() as u64).expect("exact limit"),
            data
        );

        let err = read_regular_nofollow_bounded(&file, (data.len() - 1) as u64)
            .expect_err("max_bytes + 1 must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[test]
    fn open_append_and_lockfile_nofollow_reject_symlink_and_fifo() {
        use rustix::fs::{open, Mode, OFlags};

        let dir = TempDirGuard::new("tofu-fsc-wr-").expect("tempdir");
        let target = dir.path().join("target.txt");
        fs::write(&target, b"orig").expect("write target");
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert!(open_lockfile_nofollow(&link).is_err());
        assert!(open_append_nofollow(&link).is_err());

        let fifo = dir.path().join("wr.fifo");
        make_fifo(&fifo);
        assert!(open_lockfile_nofollow(&fifo).is_err());
        // No reader: O_WRONLY | O_NONBLOCK returns ENXIO without blocking.
        assert!(open_append_nofollow(&fifo).is_err());
        // With an open reader: open succeeds, post-open is_file() rejects it.
        let _reader = open(
            &fifo,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .expect("open nonblocking fifo reader");
        assert_eq!(
            open_append_nofollow(&fifo)
                .expect_err("fifo with reader must still be rejected")
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
