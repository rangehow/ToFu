//! Private, verified compiled-WASM cache used by the JavaScript reactor.
//!
//! Mirrors `lib/tools/javascript/compiled_module.py`. The artifact is derived
//! data: a missing, unreadable, foreign, corrupted or incompatible file is only
//! a cache miss. Deserializing loads native code, so only a regular file owned
//! by this user and not writable by group/other is accepted.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::{ToolsError, ToolsResult};

const DIGEST_SIZE: usize = 32;
const PREFIX: &str = "quickjs-";
const SUFFIX: &str = ".cwasm";

fn temp_candidate(directory: &Path) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    directory.join(format!(".{PREFIX}{}-{stamp}.tmp", std::process::id()))
}

/// Load a verified payload, or `null` for every unusable artifact.
pub fn load(path: &str, owner_uid: Option<u64>) -> Value {
    let path = Path::new(path);
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc_no_follow());
    }
    let Ok(mut file) = options.open(path) else {
        return Value::Null;
    };
    let Ok(metadata) = file.metadata() else {
        return Value::Null;
    };
    if !metadata.is_file() {
        return Value::Null;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if owner_uid.is_some_and(|uid| metadata.uid() as u64 != uid)
            || metadata.mode() & 0o022 != 0
        {
            return Value::Null;
        }
    }
    let mut blob = Vec::new();
    if file.read_to_end(&mut blob).is_err() || blob.len() <= DIGEST_SIZE {
        return Value::Null;
    }
    let (digest, payload) = blob.split_at(DIGEST_SIZE);
    let actual = Sha256::digest(payload);
    if actual.as_slice() != digest {
        return Value::Null;
    }
    json!({
        "payload_b64": base64::engine::general_purpose::STANDARD.encode(payload),
    })
}

/// Atomically publish one digest-framed payload and drop stale reactor builds.
pub fn store(path: &str, payload_b64: &str) -> ToolsResult<Value> {
    let path = PathBuf::from(path);
    let Some(directory) = path.parent() else {
        return Err(ToolsError::runtime_error("compiled module path has no parent"));
    };
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(directory)
        .map_err(|e| ToolsError::runtime_error(format!("create cache directory: {e}")))?;
    let payload = base64::engine::general_purpose::STANDARD
        .decode(payload_b64)
        .map_err(|e| ToolsError::runtime_error(format!("decode compiled payload: {e}")))?;
    let temporary = temp_candidate(directory);
    let write = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        use std::io::Write;
        file.write_all(&Sha256::digest(&payload))?;
        file.write_all(&payload)?;
        file.sync_all()?;
        fs::rename(&temporary, &path)?;
        Ok(())
    })();
    if let Err(error) = write {
        let _ = fs::remove_file(&temporary);
        return Err(ToolsError::runtime_error(format!(
            "write compiled module: {error}"
        )));
    }
    let current = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if let Ok(entries) = fs::read_dir(directory) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name != current && name.starts_with(PREFIX) && name.ends_with(SUFFIX) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    Ok(Value::Bool(true))
}

#[cfg(unix)]
fn libc_no_follow() -> i32 {
    // O_NOFOLLOW is 0o400000 on Linux; keep the module portable by using the
    // platform constant that `std` does not expose.
    #[cfg(target_os = "linux")]
    {
        return 0o400000;
    }
    #[cfg(target_os = "macos")]
    {
        return 0x0100;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "tofu-js-cache-{label}-{}-{stamp}",
            std::process::id()
        ))
    }

    #[test]
    fn round_trips_and_rejects_corruption() {
        let directory = temp_dir("roundtrip");
        let path = directory.join("quickjs-test.cwasm");
        let payload = b"compiled-reactor";
        store(
            path.to_str().unwrap(),
            &base64::engine::general_purpose::STANDARD.encode(payload),
        )
        .unwrap();
        let loaded = load(path.to_str().unwrap(), None);
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(loaded["payload_b64"].as_str().unwrap())
                .unwrap(),
            payload
        );
        let mut blob = fs::read(&path).unwrap();
        *blob.last_mut().unwrap() ^= 0xFF;
        fs::write(&path, blob).unwrap();
        assert!(load(path.to_str().unwrap(), None).is_null());
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn store_removes_stale_reactor_builds_but_keeps_others() {
        let directory = temp_dir("stale");
        fs::create_dir_all(&directory).unwrap();
        let stale = directory.join("quickjs-0000000000000000.cwasm");
        fs::write(&stale, b"stale").unwrap();
        let keep = directory.join("notes.txt");
        fs::write(&keep, b"keep").unwrap();
        let path = directory.join("quickjs-current.cwasm");
        store(path.to_str().unwrap(), "cGF5bG9hZA==").unwrap();
        assert!(!stale.exists());
        assert!(keep.exists());
        let _ = fs::remove_dir_all(directory);
    }
}
