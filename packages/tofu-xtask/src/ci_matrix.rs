//! Generate the standalone-crate CI matrix from first-party manifests.
//!
//! The root workspace is covered by its own CI job. Every other first-party
//! crate that owns integration tests under `tests/` is a separate Cargo
//! workspace and used to be invisible to CI. This command makes the manifest
//! tree the single source of truth, so adding a crate or its first test adds
//! the corresponding job without a second hand-maintained list.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::json;

use crate::package_map;

pub fn run(root: &Path) -> Result<ExitCode, String> {
    let mut manifests = package_map::first_party_manifests(root)?;
    manifests.sort_by(|left, right| left.name.cmp(&right.name));
    let mut include = Vec::new();
    for manifest in manifests.iter().filter(|manifest| manifest.standalone) {
        let directory = root.join(&manifest.path);
        if has_rust_tests(&directory.join("tests")) {
            include.push(json!({
                "crate": manifest.name,
                "manifest": format!("{}/Cargo.toml", manifest.path),
            }));
        }
    }
    let matrix = json!({ "include": include });
    println!(
        "{}",
        serde_json::to_string(&matrix)
            .map_err(|error| format!("CI matrix serialization failed: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

fn has_rust_tests(directory: &Path) -> bool {
    if !directory.is_dir() {
        return false;
    }
    let mut pending: Vec<PathBuf> = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if entry.file_name() != "target" {
                    pending.push(path);
                }
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tests_are_found_below_a_nested_directory() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("tests").join("wave7");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("case.rs"), "fn case() {}").unwrap();
        assert!(has_rust_tests(&root.path().join("tests")));
    }

    #[test]
    fn manifests_without_rust_tests_are_not_listed() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("tests")).unwrap();
        fs::write(root.path().join("tests/fixture.json"), "{}").unwrap();
        assert!(!has_rust_tests(&root.path().join("tests")));
    }
}
