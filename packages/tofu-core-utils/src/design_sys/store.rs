//! Content-addressed asset store for design assets (pure Rust).

use base64::Engine as _;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{CoreUtilsError, CoreUtilsResult};

pub const ALLOWED_EXTENSIONS: &[&str] = &[
    ".jpeg", ".jpg", ".md", ".otf", ".png", ".svg", ".ttf", ".txt", ".webp", ".woff", ".woff2",
];

fn asset_store_error(msg: impl Into<String>) -> CoreUtilsError {
    CoreUtilsError::new("AssetStoreError", msg)
}

pub fn py_single_quote_repr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// Extract and validate the lowercase extension of an asset filename.
pub fn validate_ext(name: &str) -> CoreUtilsResult<String> {
    let trimmed = name.trim();
    if name.is_empty() || trimmed.is_empty() {
        return Err(asset_store_error(format!(
            "refusing an asset with no extension: {}",
            py_single_quote_repr(name)
        )));
    }
    let lowered = trimmed.to_lowercase();
    // Match os.path.splitext behavior: split on last '.' in basename, ignore leading dot.
    let base = lowered.rsplit(['/', '\\']).next().unwrap_or(&lowered);
    let ext = match base.rfind('.') {
        Some(pos) if pos > 0 => &base[pos..],
        _ => "",
    };
    if ext.is_empty() {
        return Err(asset_store_error(format!(
            "refusing an asset with no extension: {}",
            py_single_quote_repr(name)
        )));
    }
    if !ALLOWED_EXTENSIONS.contains(&ext) {
        return Err(asset_store_error(format!(
            "refusing asset extension {} — allowed: {}",
            py_single_quote_repr(ext),
            ALLOWED_EXTENSIONS.join(", ")
        )));
    }
    Ok(ext.to_string())
}

pub use tofu_bytes_util::sha256_hex;

pub fn write_bytes_atomic(dest: &Path, data: &[u8]) -> std::io::Result<()> {
    crate::json_store::write_bytes_atomic_with_mode(dest, data, 0o644)
}

pub struct StoreBytesOutcome {
    pub path: String,
    pub stored: bool,
    pub size: usize,
    pub digest: String,
}

pub fn store_bytes_inner(
    root: &str,
    data: &[u8],
    name: &str,
    subdir: &str,
    expected_sha256: &str,
) -> CoreUtilsResult<StoreBytesOutcome> {
    if data.is_empty() {
        return Err(asset_store_error("refusing to store an empty asset"));
    }
    let ext = validate_ext(name)?;
    let digest = sha256_hex(data);
    if !expected_sha256.is_empty() && digest != expected_sha256 {
        let got_prefix: String = digest.chars().take(16).collect();
        let want_prefix: String = expected_sha256.chars().take(16).collect();
        return Err(asset_store_error(format!(
            "sha256 mismatch for {name}: got {got_prefix}…, want {want_prefix}… — refusing to store bytes that were not audited"
        )));
    }
    let dest_dir = if subdir.is_empty() {
        PathBuf::from(root)
    } else {
        Path::new(root).join(subdir)
    };
    fs::create_dir_all(&dest_dir)
        .map_err(|e| CoreUtilsError::os_error(format!("failed to create store dir: {e}")))?;
    let dest = dest_dir.join(format!("{}{ext}", &digest[..20]));
    if dest.is_file() && fs::metadata(&dest).is_ok_and(|meta| meta.len() == data.len() as u64) {
        return Ok(StoreBytesOutcome {
            path: dest.to_string_lossy().into_owned(),
            stored: false,
            size: data.len(),
            digest,
        });
    }
    write_bytes_atomic(&dest, data)
        .map_err(|e| CoreUtilsError::os_error(format!("failed to write asset {name}: {e}")))?;
    Ok(StoreBytesOutcome {
        path: dest.to_string_lossy().into_owned(),
        stored: true,
        size: data.len(),
        digest,
    })
}

pub fn op_constants() -> CoreUtilsResult<Value> {
    Ok(json!({
        "allowed_extensions": ALLOWED_EXTENSIONS,
    }))
}

pub fn op_validate_ext(payload: &Value) -> CoreUtilsResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let ext = validate_ext(name)?;
    Ok(Value::String(ext))
}

pub fn op_store_bytes(payload: &Value) -> CoreUtilsResult<Value> {
    let root = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("missing store root"))?;
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let subdir = payload.get("subdir").and_then(Value::as_str).unwrap_or("");
    let sha256 = payload.get("sha256").and_then(Value::as_str).unwrap_or("");
    let data_b64 = payload
        .get("data_b64")
        .and_then(Value::as_str)
        .unwrap_or("");
    let data = base64::engine::general_purpose::STANDARD
        .decode(data_b64)
        .map_err(|e| asset_store_error(format!("invalid asset base64: {e}")))?;
    let outcome = store_bytes_inner(root, &data, name, subdir, sha256)?;
    Ok(json!({
        "path": outcome.path,
        "stored": outcome.stored,
        "size": outcome.size,
        "digest": outcome.digest,
    }))
}

#[cfg(unix)]
fn try_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(not(unix))]
fn try_symlink(_src: &Path, _dst: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "symlink unsupported on this platform",
    ))
}

pub fn op_materialise(payload: &Value) -> CoreUtilsResult<Value> {
    let library_path = payload
        .get("library_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let dest_dir = payload
        .get("dest_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");

    let lib = Path::new(library_path);
    if !lib.is_file() {
        return Err(asset_store_error(format!(
            "library asset missing: {library_path}"
        )));
    }
    let target_dir = Path::new(dest_dir).join("assets");
    fs::create_dir_all(&target_dir)
        .map_err(|e| CoreUtilsError::os_error(format!("failed to create assets dir: {e}")))?;
    let base = if !name.is_empty() {
        name.to_string()
    } else {
        lib.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    validate_ext(&base)?;
    let dest = target_dir.join(&base);
    let rel = Path::new("assets")
        .join(&base)
        .to_string_lossy()
        .into_owned();

    if fs::symlink_metadata(&dest).is_ok() {
        if dest.is_file() {
            return Ok(json!({
                "rel": rel,
                "tier": "existing",
                "fallbacks": [],
            }));
        }
        let _ = fs::remove_file(&dest);
    }

    let mut fallbacks: Vec<Value> = Vec::new();
    for tier in ["hardlink", "symlink", "copy"] {
        let res = match tier {
            "hardlink" => fs::hard_link(lib, &dest),
            "symlink" => try_symlink(lib, &dest),
            _ => fs::copy(lib, &dest).map(|_| ()),
        };
        if let Err(e) = res {
            fallbacks.push(json!({
                "tier": tier,
                "base": base,
                "error": format!("{:?}", e.kind()),
            }));
            continue;
        }
        if !dest.is_file() {
            let _ = fs::remove_file(&dest);
            continue;
        }
        return Ok(json!({
            "rel": rel,
            "tier": tier,
            "fallbacks": fallbacks,
        }));
    }

    Err(asset_store_error(format!(
        "could not materialise {library_path} into {dest_dir}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_ext_accepts_and_rejects() {
        assert_eq!(validate_ext("font.OTF").unwrap(), ".otf");
        assert_eq!(validate_ext("icon.svg").unwrap(), ".svg");
        assert_eq!(validate_ext("LICENSE.md").unwrap(), ".md");
        for missing_ext in ["", "noext", ".hidden"] {
            let err = validate_ext(missing_ext).unwrap_err();
            assert_eq!(err.error_type, "AssetStoreError", "input={missing_ext:?}");
            assert!(
                err.message.contains("no extension"),
                "unexpected message for {missing_ext:?}: {}",
                err.message
            );
        }
        let err = validate_ext("bad.exe").unwrap_err();
        assert_eq!(err.error_type, "AssetStoreError");
        assert!(err.message.contains("'.exe'"));
    }

    #[test]
    fn test_store_bytes_and_materialise_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("store");
        let scene = dir.path().join("scene");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&scene).unwrap();

        let data = b"hello design sys asset";
        let digest = sha256_hex(data);
        let out = store_bytes_inner(root.to_str().unwrap(), data, "sample.png", "media", &digest)
            .unwrap();
        assert!(out.stored);
        assert!(Path::new(&out.path).is_file());

        // Second call is idempotent
        let out2 = store_bytes_inner(root.to_str().unwrap(), data, "sample.png", "media", &digest)
            .unwrap();
        assert!(!out2.stored);
        assert_eq!(out2.path, out.path);

        // Wrong sha256 rejected
        let bad_err = store_bytes_inner(
            root.to_str().unwrap(),
            data,
            "sample.png",
            "media",
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .err()
        .expect("wrong sha256 must fail");
        assert_eq!(bad_err.error_type, "AssetStoreError");
        assert!(bad_err.message.contains("sha256 mismatch"));

        // Materialise
        let mat = op_materialise(&json!({
            "library_path": out.path,
            "dest_dir": scene.to_str().unwrap(),
            "name": "hero.png",
        }))
        .unwrap();
        assert_eq!(mat["rel"], "assets/hero.png");
        assert!(scene.join("assets/hero.png").is_file());

        // Existing materialisation
        let mat2 = op_materialise(&json!({
            "library_path": out.path,
            "dest_dir": scene.to_str().unwrap(),
            "name": "hero.png",
        }))
        .unwrap();
        assert_eq!(mat2["tier"], "existing");
    }

    #[cfg(unix)]
    #[test]
    fn w32_write_bytes_atomic_refuses_symlinks_and_sets_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, b"keep").unwrap();
        let link = dir.path().join("asset.txt");
        symlink(&victim, &link).unwrap();

        let err = write_bytes_atomic(&link, b"clobber").expect_err("symlink target must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&victim).unwrap(), b"keep");

        let dangling = dir.path().join("dangling.txt");
        let absent = dir.path().join("absent.txt");
        symlink(&absent, &dangling).unwrap();
        let err =
            write_bytes_atomic(&dangling, b"clobber").expect_err("dangling symlink must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!absent.exists());
        assert!(fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink());

        let regular = dir.path().join("nested").join("ok.txt");
        write_bytes_atomic(&regular, b"v1").unwrap();
        assert_eq!(fs::read(&regular).unwrap(), b"v1");
        assert_eq!(
            fs::metadata(&regular).unwrap().permissions().mode() & 0o777,
            0o644
        );
        write_bytes_atomic(&regular, b"v2").unwrap();
        assert_eq!(fs::read(&regular).unwrap(), b"v2");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.ends_with(".tmp") || n.ends_with(".part")
            })
            .collect();
        assert!(leftovers.is_empty(), "leftover temps: {leftovers:?}");
    }
}
