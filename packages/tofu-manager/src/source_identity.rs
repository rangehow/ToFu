//! Build and reload share the native manager's source input identity.

use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};

const SOURCE: &str = "packages/tofu-manager/src";
const INPUTS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "packages/tofu-manager/Cargo.toml",
    "packages/tofu-manager/build.rs",
    "packages/tofu-storage-client/Cargo.toml",
    "packages/tofu-storage-client/src/connection_file.rs",
    "packages/tofu-storage-client/src/client.rs",
    "packages/tofu-storage-client/src/semantics.rs",
    "packages/tofu-storage-client/src/sql_session/connector.rs",
    "packages/tofu-storage-client/src/sql_session/mod.rs",
    "contracts/resource_policy_v1.json",
    "contracts/storage_v1_rpc.json",
    "contracts/storage_v2.json",
];

fn modules(root: &Path, dir: &Path, inputs: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(root.join(dir))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = dir.join(entry.file_name());
        if kind.is_dir() {
            modules(root, &path, inputs)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            inputs.push(path);
        }
    }
    Ok(())
}

pub fn inputs(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths: Vec<_> = INPUTS.iter().map(PathBuf::from).collect();
    modules(root, Path::new(SOURCE), &mut paths)?;
    paths.sort_unstable();
    Ok(paths)
}

pub fn has_checkout(root: &Path) -> bool {
    root.join(SOURCE).exists()
        || std::fs::read_to_string(root.join("packages/tofu-manager/Cargo.toml"))
            .is_ok_and(|manifest| manifest.contains("name = \"tofu-manager\""))
}

pub fn fingerprint(root: &Path, paths: &[PathBuf]) -> io::Result<String> {
    let mut digest = Sha256::new();
    digest.update(b"tofu.manager.source/v1\0");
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
