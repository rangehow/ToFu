//! Private atomic file and JSON replacement for owners that serialize their mutations.

use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

fn reject_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to replace symlink at target file path",
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn open_regular_nofollow_with_meta(path: &Path) -> io::Result<(File, fs::Metadata)> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        let fd = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        let link_meta = fs::symlink_metadata(path)?;
        if link_meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to follow symlink: {}", path.display()),
            ));
        }
        if link_meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("path is a directory: {}", path.display()),
            ));
        }
        if !link_meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path is not a regular file: {}", path.display()),
            ));
        }
        File::open(path)?
    };
    let meta = file.metadata()?;
    if meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            format!("path is a directory: {}", path.display()),
        ));
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path is not a regular file: {}", path.display()),
        ));
    }
    Ok((file, meta))
}

/// Open `path` read-only without following a final symlink or blocking on FIFOs,
/// verifying via `fstat` that the opened descriptor refers to a regular file.
pub fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    open_regular_nofollow_with_meta(path).map(|(file, _)| file)
}

/// Open `path` via [`open_regular_nofollow`] and read at most `max_bytes`.
/// Rejects files whose reported or observed length exceeds `max_bytes` with
/// [`io::ErrorKind::InvalidData`].
pub fn read_regular_nofollow_bounded(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let (file, meta) = open_regular_nofollow_with_meta(path)?;
    let limit = max_bytes as u64;
    if meta.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let mut buf = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(buf)
}

/// Open `path` via [`read_regular_nofollow_bounded`] and decode it as UTF-8.
pub fn read_regular_nofollow_to_string_bounded(
    path: &Path,
    max_bytes: usize,
) -> io::Result<String> {
    let bytes = read_regular_nofollow_bounded(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Write `bytes` verbatim to a newly created temporary file (`create_new` +
/// `O_NOFOLLOW | O_CLOEXEC` and explicit `mode` on Unix), flush it, refuse any
/// symlink at `path`, atomically rename it into place, and sync the parent
/// directory.
pub fn write_bytes_atomic_with_mode(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "JSON store path has no parent")
    })?;
    reject_symlink(path)?;
    // Create missing parents (owner-only when `mode` denies group/other;
    // existing directories are left untouched). A bare relative filename has
    // an empty parent that already exists (cwd).
    if !parent.as_os_str().is_empty() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let dir_mode = if mode & 0o077 == 0 { 0o700 } else { 0o755 };
            fs::DirBuilder::new()
                .recursive(true)
                .mode(dir_mode)
                .create(parent)?;
        }
        #[cfg(not(unix))]
        fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("store.json");
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(mode)
            .custom_flags((OFlags::NOFOLLOW | OFlags::CLOEXEC).bits() as i32);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = options.open(&temporary)?;
    let result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        file.sync_all()
    })();
    drop(file);
    let result = result
        .and_then(|()| reject_symlink(path))
        .and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
        return result;
    }
    // The file's own sync above does not persist the rename itself: after
    // a crash the directory entry could revert to the previous document.
    // Syncing the parent directory makes the replacement durable before
    // success is reported.
    sync_parent_dir(parent)
}

/// Write `bytes` verbatim to a newly created owner-only temporary file
/// (`0o600` + `O_NOFOLLOW | O_CLOEXEC` on Unix), flush it, refuse any symlink
/// at `path`, atomically rename it into place, and sync the parent directory.
pub fn write_private_bytes_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_bytes_atomic_with_mode(path, bytes, 0o600)
}

/// Replace a JSON document after flushing a private file in the same directory.
/// The caller holds any lock needed for a read-modify-write transaction.
pub fn replace_json_atomically(path: &Path, value: &impl Serialize) -> io::Result<()> {
    if path.parent().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "JSON store path has no parent",
        ));
    }
    let mut encoded = serde_json::to_vec_pretty(value)?;
    encoded.push(b'\n');
    write_private_bytes_atomic(path, &encoded)
}

#[cfg(unix)]
pub(crate) fn sync_parent_dir(parent: &Path) -> io::Result<()> {
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    fs::File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn sync_parent_dir(_parent: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
pub(crate) fn test_make_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("spawn mkfifo");
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

#[cfg(all(test, unix))]
pub(crate) fn test_run_nonblocking<T: Send + 'static>(
    fifo_path: &Path,
    label: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    use rustix::fs::OFlags;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::mpsc;
    use std::time::Duration;

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(value) => value,
        Err(_) => {
            // Unblock a reader stuck in blocking open(O_RDONLY) before failing.
            let _ = OpenOptions::new()
                .write(true)
                .custom_flags(OFlags::NONBLOCK.bits() as i32)
                .open(fifo_path);
            panic!("{label} blocked on FIFO");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn temp_leftovers(dir: &Path) -> Vec<String> {
        fn walk(dir: &Path, out: &mut Vec<String>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else if entry.file_name().to_string_lossy().ends_with(".tmp") {
                    out.push(path.display().to_string());
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, &mut out);
        out
    }

    #[test]
    fn writes_round_trip_and_leaves_no_temporary_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("store.json");
        replace_json_atomically(&path, &json!({"a": 1})).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            json!({"a": 1})
        );
        assert!(temp_leftovers(dir.path()).is_empty());
        // Replacement overwrites in place with the new document.
        replace_json_atomically(&path, &json!({"a": 2, "b": [true]})).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            json!({"a": 2, "b": [true]})
        );
        assert!(temp_leftovers(dir.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn created_file_and_parents_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("private").join("store.json");
        replace_json_atomically(&path, &json!({"secret": true})).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[test]
    fn serialization_failure_cleans_up_and_keeps_previous_document() {
        struct Unserializable;
        impl Serialize for Unserializable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("cannot encode"))
            }
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("store.json");
        replace_json_atomically(&path, &json!({"a": 1})).unwrap();
        let err = replace_json_atomically(&path, &Unserializable).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("cannot encode"));
        // The previous document is byte-for-byte intact and no temp remains.
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            json!({"a": 1})
        );
        assert!(temp_leftovers(dir.path()).is_empty());
    }

    #[test]
    fn concurrent_replacements_never_tear_or_strand_temporaries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("store.json");
        replace_json_atomically(&path, &json!({"v": 0})).unwrap();
        let mut handles = Vec::new();
        for v in 1..8 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..20 {
                    replace_json_atomically(&path, &json!({"v": v})).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        // Final content is one whole document from some writer (never a
        // torn interleaving), and every temp file was renamed or removed.
        let final_value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!((1..8).contains(&final_value["v"].as_i64().unwrap()));
        assert!(
            temp_leftovers(dir.path()).is_empty(),
            "stranded: {:?}",
            temp_leftovers(dir.path())
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_target_and_leaves_no_temporary_files() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().expect("tempdir");
        let victim = dir.path().join("victim.json");
        fs::write(&victim, b"original").unwrap();
        let link = dir.path().join("store.json");
        symlink(&victim, &link).unwrap();

        let err = replace_json_atomically(&link, &json!({"secret": true})).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&victim).unwrap(), b"original");
        assert!(temp_leftovers(dir.path()).is_empty());

        let dangling = dir.path().join("dangling.json");
        symlink(dir.path().join("missing.json"), &dangling).unwrap();
        let err = replace_json_atomically(&dangling, &json!({"secret": true})).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(temp_leftovers(dir.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn write_private_bytes_atomic_writes_verbatim_owner_only_and_refuses_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("token");
        write_private_bytes_atomic(&path, b"raw-bytes-without-newline").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"raw-bytes-without-newline");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(temp_leftovers(dir.path()).is_empty());

        let link = dir.path().join("token-link");
        symlink(&path, &link).unwrap();
        let err = write_private_bytes_atomic(&link, b"overwrite").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&path).unwrap(), b"raw-bytes-without-newline");
        assert!(temp_leftovers(dir.path()).is_empty());
    }

    #[test]
    fn open_and_read_regular_nofollow_enforce_bounds_utf8_and_file_kind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let empty = dir.path().join("empty");
        fs::write(&empty, b"").unwrap();
        assert_eq!(read_regular_nofollow_bounded(&empty, 0).unwrap(), b"");

        let path = dir.path().join("data.txt");
        fs::write(&path, b"hello").unwrap();
        assert!(open_regular_nofollow(&path)
            .unwrap()
            .metadata()
            .unwrap()
            .is_file());
        assert_eq!(read_regular_nofollow_bounded(&path, 5).unwrap(), b"hello");
        assert_eq!(
            read_regular_nofollow_bounded(&path, 4).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_regular_nofollow_to_string_bounded(&path, 5).unwrap(),
            "hello"
        );
        assert_eq!(
            read_regular_nofollow_to_string_bounded(&path, 4)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        let bad_utf8 = dir.path().join("bad.bin");
        fs::write(&bad_utf8, [0xff, 0xfe]).unwrap();
        assert_eq!(
            read_regular_nofollow_to_string_bounded(&bad_utf8, 8)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        let missing = dir.path().join("missing");
        assert_eq!(
            open_regular_nofollow(&missing).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            open_regular_nofollow(dir.path()).unwrap_err().kind(),
            io::ErrorKind::IsADirectory
        );
    }

    #[cfg(unix)]
    #[test]
    fn nofollow_helpers_reject_symlinks_fifo_nonblocking_and_sparse_oversize() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.txt");
        fs::write(&target, b"secret").unwrap();
        let link = dir.path().join("link.txt");
        symlink(&target, &link).unwrap();
        let link_err = open_regular_nofollow(&link).unwrap_err();
        assert_ne!(link_err.kind(), io::ErrorKind::NotFound);
        assert_ne!(link_err.kind(), io::ErrorKind::Unsupported);
        assert!(read_regular_nofollow_bounded(&link, 64).is_err());
        assert!(read_regular_nofollow_to_string_bounded(&link, 64).is_err());

        let dangling = dir.path().join("dangling.txt");
        symlink(dir.path().join("absent.txt"), &dangling).unwrap();
        let dangling_err = open_regular_nofollow(&dangling).unwrap_err();
        assert_ne!(dangling_err.kind(), io::ErrorKind::NotFound);
        assert_ne!(dangling_err.kind(), io::ErrorKind::Unsupported);

        let fifo = dir.path().join("pipe");
        test_make_fifo(&fifo);
        let fifo_clone = fifo.clone();
        let fifo_err = test_run_nonblocking(&fifo, "open_regular_nofollow", move || {
            open_regular_nofollow(&fifo_clone)
        })
        .unwrap_err();
        assert_eq!(fifo_err.kind(), io::ErrorKind::InvalidInput);

        let sparse = dir.path().join("sparse.bin");
        File::create(&sparse)
            .unwrap()
            .set_len(1024 * 1024 * 1024)
            .unwrap();
        assert_eq!(
            read_regular_nofollow_bounded(&sparse, 1024)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_bytes_atomic_with_mode_applies_mode_and_refuses_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let public_path = dir.path().join("pub").join("public.json");
        write_bytes_atomic_with_mode(&public_path, b"v1", 0o644).unwrap();
        assert_eq!(fs::read(&public_path).unwrap(), b"v1");
        assert_eq!(
            fs::metadata(&public_path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        write_bytes_atomic_with_mode(&public_path, b"v2", 0o644).unwrap();
        assert_eq!(fs::read(&public_path).unwrap(), b"v2");
        assert!(temp_leftovers(dir.path()).is_empty());

        let private_path = dir.path().join("priv").join("secret.json");
        write_bytes_atomic_with_mode(&private_path, b"s1", 0o600).unwrap();
        assert_eq!(
            fs::metadata(&private_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(private_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        let link = dir.path().join("link.json");
        symlink(&public_path, &link).unwrap();
        let err = write_bytes_atomic_with_mode(&link, b"clobber", 0o644).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&public_path).unwrap(), b"v2");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(temp_leftovers(dir.path()).is_empty());
    }
}
