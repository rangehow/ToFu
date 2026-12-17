//! Private atomic file and JSON replacement for owners that serialize their mutations.

use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

fn reject_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to replace symlink at private file path",
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Write `bytes` verbatim to a newly created owner-only temporary file
/// (`0o600` + `O_NOFOLLOW` on Unix), flush it, refuse any symlink at `path`,
/// atomically rename it into place, and sync the parent directory.
pub fn write_private_bytes_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "JSON store path has no parent")
    })?;
    reject_symlink(path)?;
    // Create missing parents with owner-only access (existing directories
    // are left untouched); the target file itself is 0o600 below. A bare
    // relative filename has an empty parent that already exists (cwd).
    if !parent.as_os_str().is_empty() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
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
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32);
    }
    let mut file = options.open(&temporary)?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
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
fn sync_parent_dir(parent: &Path) -> io::Result<()> {
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    fs::File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) -> io::Result<()> {
    Ok(())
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
}
