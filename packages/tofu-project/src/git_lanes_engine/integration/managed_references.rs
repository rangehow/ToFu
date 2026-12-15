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
#[cfg(unix)]
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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
    let manifest: Value = serde_json::from_reader(file)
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
