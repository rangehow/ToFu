//! The managed repository's declared shared inputs for an isolated writer.

use super::{lane_err, lanes_git, project_identity};
use crate::error::ProjectResult;
use crate::managed_repo_core::validate_manifest;
#[cfg(unix)]
use rustix::fs::{openat, Mode, OFlags, CWD};
use serde_json::Value;
use std::collections::HashMap;
#[cfg(not(unix))]
use std::fs;
use std::fs::File;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

pub struct ManagedReferences {
    root: PathBuf,
    // Keep the original directory alive so its inode cannot be reused.
    #[cfg(unix)]
    _directory: File,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    shared: Vec<PathBuf>,
}

impl ManagedReferences {
    pub fn contains(&self, path: &Path) -> bool {
        self.shared.iter().any(|entry| path.starts_with(entry))
    }

    pub fn overlaps_mutation(&self, path: &Path) -> bool {
        self.shared
            .iter()
            .any(|entry| path.starts_with(entry) || entry.starts_with(path))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn verify_root(&self) -> io::Result<()> {
        let metadata = self.root.symlink_metadata()?;
        #[cfg(unix)]
        if !metadata.is_dir() || (metadata.dev(), metadata.ino()) != (self.device, self.inode) {
            return Err(io::Error::other("The managed reference root changed"));
        }
        #[cfg(not(unix))]
        if !metadata.is_dir() || fs::canonicalize(&self.root)? != self.root {
            return Err(io::Error::other("The managed reference root changed"));
        }
        Ok(())
    }
}

fn read_bounded_file(file: File, max_bytes: u64) -> io::Result<Vec<u8>> {
    if file.metadata()?.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("managed reference manifest exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if (bytes.len() as u64) > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("managed reference manifest exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

pub fn managed_references(root: &Path) -> ProjectResult<Option<ManagedReferences>> {
    let (canonical, common) = project_identity(root)?;
    if canonical != root || common != root.join(".git") {
        return Ok(None);
    }
    let policy = lanes_git(
        root,
        &[
            "config",
            "--local",
            "--no-includes",
            "--bool",
            "--get-all",
            "tofu.managedRepository",
        ],
        &HashMap::new(),
        &[],
        "",
        None,
        false,
    )?;
    match (policy.code, policy.stdout_str().trim_end()) {
        (0, "true") => {}
        (0, "false") | (1, "") if policy.stderr.is_empty() => return Ok(None),
        _ => return Err(lane_err("Invalid managed reference policy")),
    }
    #[cfg(unix)]
    let (root_fd, file) = {
        let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root_fd = openat(CWD, root, directory, Mode::empty())
            .map(File::from)
            .map_err(|error| lane_err(format!("Cannot open managed reference root: {error}")))?;
        let admin = openat(&root_fd, ".git", directory, Mode::empty()).map_err(|error| {
            lane_err(format!(
                "Cannot open managed reference policy directory: {error}"
            ))
        })?;
        let file = openat(
            &admin,
            "tofu-managed.json",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(|error| lane_err(format!("Cannot open managed reference policy: {error}")))?;
        (root_fd, file)
    };
    #[cfg(not(unix))]
    let file = {
        let root_meta = root
            .symlink_metadata()
            .map_err(|error| lane_err(format!("Cannot open managed reference root: {error}")))?;
        if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
            return Err(lane_err(
                "Cannot open managed reference root: not a directory",
            ));
        }
        let git_dir = root.join(".git");
        let admin_meta = git_dir.symlink_metadata().map_err(|error| {
            lane_err(format!(
                "Cannot open managed reference policy directory: {error}"
            ))
        })?;
        if !admin_meta.is_dir() || admin_meta.file_type().is_symlink() {
            return Err(lane_err(
                "Cannot open managed reference policy directory: not a directory",
            ));
        }
        crate::fs_compat::open_regular_nofollow(&git_dir.join("tofu-managed.json"))
            .map_err(|error| lane_err(format!("Cannot open managed reference policy: {error}")))?
    };
    if !file.metadata()?.is_file() {
        return Err(lane_err("Managed reference policy must be a regular file"));
    }
    let bytes = read_bounded_file(file, MAX_FRAME_BODY_BYTES as u64)?;
    let manifest: Value = serde_json::from_slice(&bytes)
        .map_err(|_| lane_err("Invalid managed reference manifest"))?;
    if !validate_manifest(&manifest) {
        return Err(lane_err("Invalid managed reference manifest"));
    }
    let shared = manifest["shared"]
        .as_array()
        .expect("validated shared paths")
        .iter()
        .map(|path| PathBuf::from(path.as_str().expect("validated shared path")))
        .collect();
    #[cfg(unix)]
    let references = {
        let metadata = root_fd.metadata()?;
        ManagedReferences {
            root: canonical,
            _directory: root_fd,
            device: metadata.dev(),
            inode: metadata.ino(),
            shared,
        }
    };
    #[cfg(not(unix))]
    let references = ManagedReferences {
        root: canonical,
        shared,
    };
    references.verify_root()?;
    Ok(Some(references))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempdir_guard::TempDirGuard;
    use std::process::Command;

    #[test]
    fn managed_references_rejects_oversized_manifest() {
        let dir = TempDirGuard::new("tofu-managed-bound-").unwrap();
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .status()
            .unwrap();
        assert!(status.success());
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let cfg = Command::new("git")
            .args(["config", "--local", "tofu.managedRepository", "true"])
            .current_dir(&root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .status()
            .unwrap();
        assert!(cfg.success());

        let manifest_path = root.join(".git/tofu-managed.json");
        let mut payload = br#"{"version":1,"shared":[],"skipped":[]}"#.to_vec();
        payload.resize(MAX_FRAME_BODY_BYTES, b' ');
        std::fs::write(&manifest_path, &payload).unwrap();
        assert!(managed_references(&root).unwrap().is_some());

        payload.push(b' ');
        std::fs::write(&manifest_path, &payload).unwrap();
        let err = match managed_references(&root) {
            Ok(_) => panic!("oversized tofu-managed.json must be rejected"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("exceeds maximum size"),
            "unexpected error: {err}"
        );
        let io_err = read_bounded_file(
            File::open(&manifest_path).unwrap(),
            MAX_FRAME_BODY_BYTES as u64,
        )
        .unwrap_err();
        assert_eq!(io_err.kind(), io::ErrorKind::InvalidData);
    }
}
