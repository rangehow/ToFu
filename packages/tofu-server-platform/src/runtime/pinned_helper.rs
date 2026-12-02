#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/runtime/pinned_helper_source.py`.

use crate::error::{RpcError, RpcResult};
use crate::runtime::util::{opt_str, req_str, write_file_atomic};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, DirBuilder};
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};

#[derive(Debug, Default)]
pub struct PinnedHelperState {
    sources: HashMap<String, Vec<u8>>,
}

fn create_dir_0700(path: &Path) -> std::io::Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

fn py_io_error_name(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        std::io::ErrorKind::IsADirectory => "IsADirectoryError",
        _ => "OSError",
    }
}

pub fn dispatch(state: &mut PinnedHelperState, op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "runtime.pinned_helper.load" => load(state, payload),
        "runtime.pinned_helper.materialize" => materialize(state, payload),
        _ => Err(RpcError::value_error(format!(
            "unknown runtime.pinned_helper op: {op}"
        ))),
    }
}

fn load(state: &mut PinnedHelperState, payload: &Value) -> RpcResult<Value> {
    let raw_path = req_str(payload, "path")?;
    let path = Path::new(raw_path);
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();

    match fs::read(path) {
        Ok(bytes) => {
            let full = hex::encode(Sha256::digest(&bytes));
            let digest = full[..24].to_string();
            let b64 = BASE64.encode(&bytes);
            state.sources.insert(digest.clone(), bytes);
            Ok(json!({
                "ok": true,
                "name": name,
                "digest": digest,
                "source_b64": b64,
            }))
        }
        Err(err) => {
            let err_name = py_io_error_name(err.kind());
            Ok(json!({
                "ok": false,
                "name": name,
                "error": format!("{err_name}: {err}"),
            }))
        }
    }
}

fn materialize(state: &mut PinnedHelperState, payload: &Value) -> RpcResult<Value> {
    let temp_dir = req_str(payload, "temp_dir")?;
    let uid = payload.get("uid").and_then(Value::as_u64);
    let name = req_str(payload, "name")?;
    let digest = req_str(payload, "digest")?;
    let source_b64 = opt_str(payload, "source_b64");

    let bytes: Vec<u8> = if let Some(b64) = source_b64 {
        let decoded = BASE64
            .decode(b64)
            .map_err(|e| RpcError::value_error(format!("invalid helper source_b64: {e}")))?;
        state.sources.insert(digest.to_string(), decoded.clone());
        decoded
    } else if let Some(cached) = state.sources.get(digest) {
        cached.clone()
    } else {
        return Ok(json!({ "missing_cache": true }));
    };

    let dir_name = match uid {
        Some(owner) => format!("tofu-pinned-helpers-{owner}"),
        None => "tofu-pinned-helpers".to_string(),
    };
    let private_dir = Path::new(temp_dir).join(&dir_name);
    create_dir_0700(&private_dir)
        .map_err(|e| RpcError::os_error(format!("mkdir {}: {e}", private_dir.display())))?;

    let status = fs::symlink_metadata(&private_dir)
        .map_err(|e| RpcError::os_error(format!("lstat {}: {e}", private_dir.display())))?;
    let mut private_ok = status.file_type().is_dir();
    #[cfg(unix)]
    if private_ok {
        if let Some(owner) = uid {
            if status.uid() as u64 != owner || (status.mode() & 0o077) != 0 {
                private_ok = false;
            }
        }
    }
    if !private_ok {
        return Err(RpcError::os_error(format!(
            "Pinned helper directory {} is not private to this user",
            private_dir.display()
        )));
    }

    let version_dir = private_dir.join(digest);
    let target = version_dir.join(name);
    if !target.is_file() {
        create_dir_0700(&version_dir)
            .map_err(|e| RpcError::os_error(format!("mkdir {}: {e}", version_dir.display())))?;
        write_file_atomic(&target, &bytes, Some(0o600), ".staging-")?;
    }

    Ok(json!({
        "missing_cache": false,
        "path": target.to_string_lossy(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::util::random_hex;

    #[test]
    fn load_and_materialize_roundtrip_with_cache_fallback() {
        let dir = std::env::temp_dir().join(format!("tofu-helper-test-{}", random_hex(6).unwrap()));
        let src = dir.join("helper.py");
        let tmp = dir.join("tmp");
        fs::create_dir_all(&tmp).unwrap();
        fs::write(&src, b"print('v1')\n").unwrap();

        let mut st = PinnedHelperState::default();
        let loaded = dispatch(
            &mut st,
            "runtime.pinned_helper.load",
            &json!({"path": src.to_string_lossy()}),
        )
        .unwrap();
        assert_eq!(loaded["ok"], true);
        let digest = loaded["digest"].as_str().unwrap().to_string();
        let b64 = loaded["source_b64"].as_str().unwrap().to_string();
        assert_eq!(digest.len(), 24);

        // Mutate original checkout file; materialized copy must keep v1.
        fs::write(&src, b"print('v2')\n").unwrap();
        let mat = dispatch(
            &mut st,
            "runtime.pinned_helper.materialize",
            &json!({"temp_dir": tmp.to_string_lossy(), "name": "helper.py", "digest": digest}),
        )
        .unwrap();
        let out_path = Path::new(mat["path"].as_str().unwrap());
        assert_eq!(fs::read_to_string(out_path).unwrap(), "print('v1')\n");

        // Fresh state (simulating daemon reset) reports missing_cache then succeeds with source_b64.
        let mut fresh = PinnedHelperState::default();
        let miss = dispatch(
            &mut fresh,
            "runtime.pinned_helper.materialize",
            &json!({"temp_dir": tmp.to_string_lossy(), "name": "helper.py", "digest": digest}),
        )
        .unwrap();
        assert_eq!(miss["missing_cache"], true);

        let hit = dispatch(
            &mut fresh,
            "runtime.pinned_helper.materialize",
            &json!({"temp_dir": tmp.to_string_lossy(), "name": "helper.py", "digest": digest, "source_b64": b64}),
        )
        .unwrap();
        assert_eq!(hit["missing_cache"], false);

        let _ = fs::remove_dir_all(&dir);
    }
}
