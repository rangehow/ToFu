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

pub(crate) fn open_regular_nofollow(path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use rustix::fs::{open, Mode, OFlags};
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        Ok(fs::File::from(fd))
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symbolic link",
            ));
        }
        fs::File::open(path)
    }
}
