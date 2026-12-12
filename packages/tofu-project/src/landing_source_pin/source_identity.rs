//! Source identity of the landing tool's own crate, shared by its build script
//! and its runtime source-pin check.
//!
//! `build.rs` includes this file with `#[path]` and embeds
//! `TOFU_PROJECT_SOURCE_FINGERPRINT`; the library computes the same digest for
//! the checkout a landing targets. Both sides must walk the same inputs in the
//! same order with the same framing, so the enumeration lives here only once.

use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};

/// Crate directory relative to the checkout root this binary lands into.
pub const CRATE: &str = "packages/tofu-project";

/// Files outside the crate directory that still change compiled landing
/// behavior: the workspace manifest and the lockfile that pins every crate the
/// binary links.
const INPUTS: &[&str] = &["Cargo.toml", "Cargo.lock"];

fn modules(root: &Path, dir: &Path, inputs: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(root.join(dir))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = dir.join(entry.file_name());
        if kind.is_dir() {
            modules(root, &path, inputs)?;
        } else {
            inputs.push(path);
        }
    }
    Ok(())
}

/// Every source input of the landing tool present in `root`, sorted, relative
/// to `root`. A checkout that vendors the crate without the workspace manifest
/// or lockfile still fingerprints its own bytes.
pub fn inputs(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut candidates: Vec<PathBuf> = INPUTS.iter().map(PathBuf::from).collect();
    for name in ["Cargo.toml", "build.rs"] {
        candidates.push(Path::new(CRATE).join(name));
    }
    for candidate in candidates {
        if root.join(&candidate).is_file() {
            paths.push(candidate);
        }
    }
    modules(root, &Path::new(CRATE).join("src"), &mut paths)?;
    paths.sort_unstable();
    Ok(paths)
}

/// Does `root` carry the landing tool's crate source at all?
pub fn has_source(root: &Path) -> bool {
    root.join(CRATE).join("src").is_dir() && root.join(CRATE).join("Cargo.toml").is_file()
}

/// Digest of the landing tool's source generation: path framing plus bytes.
pub fn fingerprint(root: &Path, paths: &[PathBuf]) -> io::Result<String> {
    let mut digest = Sha256::new();
    digest.update(b"tofu-project-landing-source/v1\0");
    for path in paths {
        let path_bytes = path.as_os_str().as_encoded_bytes();
        let bytes = std::fs::read(root.join(path))?;
        digest.update((path_bytes.len() as u64).to_le_bytes());
        digest.update(path_bytes);
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    Ok(format!("{:x}", digest.finalize()))
}
