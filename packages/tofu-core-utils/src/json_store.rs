//! Private atomic JSON replacement for owners that serialize their mutations.

use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// Replace a JSON document after flushing a private file in the same directory.
/// The caller holds any lock needed for a read-modify-write transaction.
pub fn replace_json_atomically(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "JSON store path has no parent")
    })?;
    // Create missing parents with owner-only access (existing directories
    // are left untouched); the store file itself is 0o600 below. A bare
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
    let encoded = serde_json::to_vec_pretty(value)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("store.json");
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let result = file
        .write_all(&encoded)
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| fs::rename(&temporary, path));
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
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch() -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-json-store-{}-{id}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        dir
    }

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
        let dir = scratch();
        let path = dir.join("nested").join("store.json");
        replace_json_atomically(&path, &json!({"a": 1})).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            json!({"a": 1})
        );
        assert!(temp_leftovers(&dir).is_empty());
        // Replacement overwrites in place with the new document.
        replace_json_atomically(&path, &json!({"a": 2, "b": [true]})).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            json!({"a": 2, "b": [true]})
        );
        assert!(temp_leftovers(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn created_file_and_parents_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch();
        let path = dir.join("private").join("store.json");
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
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serialization_failure_cleans_up_and_keeps_previous_document() {
        struct Unserializable;
        impl Serialize for Unserializable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("cannot encode"))
            }
        }
        let dir = scratch();
        let path = dir.join("store.json");
        replace_json_atomically(&path, &json!({"a": 1})).unwrap();
        assert!(replace_json_atomically(&path, &Unserializable).is_err());
        // The previous document is byte-for-byte intact and no temp remains.
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            json!({"a": 1})
        );
        assert!(temp_leftovers(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_replacements_never_tear_or_strand_temporaries() {
        let dir = scratch();
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("store.json");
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
            temp_leftovers(&dir).is_empty(),
            "stranded: {:?}",
            temp_leftovers(&dir)
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
