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

/// Every source input of the landing tool crate present in `root`, sorted,
/// relative to `root`. Workspace-wide `Cargo.toml`/`Cargo.lock` are deliberately
/// excluded so unrelated crate or dependency edits never falsely invalidate
/// compiled landing binaries.
pub fn inputs(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for name in ["Cargo.toml", "build.rs"] {
        let candidate = Path::new(CRATE).join(name);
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

/// Extract every declared `// landing-fix: <commit> <literal>` literal from
/// `.rs` files under `packages/tofu-project/src/` so `build.rs` can embed them
/// verbatim in `.rodata` (preventing LLVM `--release` short-string immediate
/// splitting from hiding a compiled-in literal like `recordsKnown`).
pub fn declared_literals(root: &Path, paths: &[PathBuf]) -> io::Result<Vec<String>> {
    let src_prefix = Path::new(CRATE).join("src");
    let mut literals = Vec::new();
    for path in paths {
        if !path.starts_with(&src_prefix) || path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(root.join(path))?;
        for line in text.lines() {
            if let Some(rest) = line.trim_start().strip_prefix("// landing-fix:") {
                let mut fields = rest.split_whitespace();
                if let (Some(_fix), Some(lit), None) = (fields.next(), fields.next(), fields.next())
                {
                    if lit.len() >= 8 && !literals.iter().any(|existing| existing == lit) {
                        literals.push(lit.to_owned());
                    }
                }
            }
        }
    }
    Ok(literals)
}
