//! Private-index checkpoint capture and cross-process Git publication pin.

use super::{integration_writer, lane_err, lanes_git, project_identity};
use crate::error::{ProjectError, ProjectResult};
use crate::git_lanes_engine::lanes_capture_working_tree;
use fs2::FileExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

pub(super) struct AdmissionLease(File);

impl AdmissionLease {
    pub(super) fn from_locked(file: File) -> Self {
        Self(file)
    }
}

impl Drop for AdmissionLease {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

pub struct CheckpointPin {
    project: PathBuf,
    reference: String,
    _admission: AdmissionLease,
    pub checkpoint: String,
    pub base: String,
}

pub(super) fn git(
    project: &Path,
    args: &[&str],
    check: bool,
) -> ProjectResult<crate::git_lanes_engine::GitOutput> {
    lanes_git(project, args, &HashMap::new(), &[], "", None, check)
}

pub(super) fn revision(project: &Path, reference: &str) -> ProjectResult<Option<String>> {
    let result = git(
        project,
        &["rev-parse", "--verify", "--quiet", reference],
        false,
    )?;
    match result.code {
        0 => Ok(Some(result.stdout_str().trim().to_owned())),
        1 if result.stderr.is_empty() => Ok(None),
        _ => Err(lane_err("Cannot read integration checkpoint ref")),
    }
}

pub(super) fn checked_oid(value: &str) -> ProjectResult<&str> {
    if matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(value)
    } else {
        Err(lane_err("Invalid integration commit identity"))
    }
}

pub(super) fn direct_revision(project: &Path, reference: &str) -> ProjectResult<Option<String>> {
    if reference.starts_with("refs/") && !reference.starts_with('-') {
        let out = git(
            project,
            &[
                "rev-parse",
                "--quiet",
                reference,
                "--symbolic-full-name",
                reference,
            ],
            false,
        )?;
        if out.code == 0 {
            let stdout = out.stdout_str();
            let mut lines = stdout.lines();
            if let (Some(oid), Some(sym), None) = (lines.next(), lines.next(), lines.next()) {
                if sym.trim() != reference {
                    return Err(lane_err("An integration reference is symbolic"));
                }
                let oid = oid.trim();
                if checked_oid(oid).is_ok() {
                    return Ok(Some(oid.to_owned()));
                }
            }
        } else {
            let stderr = out.stderr_str();
            if stderr.contains("dangling symref") {
                return Err(lane_err("An integration reference is symbolic"));
            }
            if stderr.contains("unknown revision") {
                return Ok(None);
            }
        }
    }
    if git(project, &["symbolic-ref", "--quiet", reference], false)?.code == 0 {
        return Err(lane_err("An integration reference is symbolic"));
    }
    revision(project, reference)
}

/// Capture a workspace without moving its HEAD or staging its live index.
/// The Git ref retains the object until the authority accepts the exact
/// workspace witness. An uncertain ACK leaves the object pinned for recovery.
pub fn prepare_integration_checkpoint(
    project: &Path,
    row: &Value,
    safe_work: &str,
    verify_paths: impl FnOnce(&[String]) -> ProjectResult<()>,
) -> ProjectResult<CheckpointPin> {
    let owner = row["user_id"]
        .as_u64()
        .filter(|id| *id > 0)
        .ok_or_else(|| lane_err("Missing workspace owner"))?;
    let checkout = row["workspace_path"]
        .as_str()
        .ok_or_else(|| lane_err("Missing writer checkout"))?;
    let previous_base = checked_oid(row["base_sha"].as_str().unwrap_or_default())?;
    let previous_checkpoint = row["checkpoint_sha"].as_str().unwrap_or_default();
    if !previous_checkpoint.is_empty() {
        checked_oid(previous_checkpoint)?;
    }
    if safe_work.is_empty()
        || !safe_work
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(lane_err("Invalid integration checkpoint reference"));
    }
    let recovering = match row["state"].as_str() {
        Some("running" | "checkpointed") => false,
        Some("failed" | "quarantined") => true,
        _ => {
            return Err(ProjectError::workspace_busy(
                "Workspace cannot be checkpointed in its current state",
            ))
        }
    };
    let writer = integration_writer(project, Path::new(checkout))?;
    if row["project_root"] != writer.project.to_string_lossy().as_ref()
        || checkout != writer.checkout.to_string_lossy()
    {
        return Err(lane_err("The registered writer path changed"));
    }
    let (_, common) = project_identity(&writer.project)?;
    let locks = common.join("tofu-integration");
    fs::create_dir_all(&locks)
        .map_err(|error| lane_err(format!("Cannot open integration lease directory: {error}")))?;
    let key = format!("{:x}", Sha256::digest(checkout.as_bytes()));
    let admission = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks.join(format!("{key}.lock")))
        .map_err(|error| lane_err(format!("Cannot open writer checkpoint lease: {error}")))?;
    admission.try_lock_exclusive().map_err(|error| {
        ProjectError::workspace_busy(format!("Writer checkpoint lease unavailable: {error}"))
    })?;
    let admission = AdmissionLease::from_locked(admission);

    let snapshot = lanes_capture_working_tree(checkout, &HashMap::new())?;
    let head = checked_oid(snapshot["head"].as_str().unwrap_or_default())?;
    let tree = checked_oid(snapshot["tree"].as_str().unwrap_or_default())?;
    let reanchored = head != previous_base && head != previous_checkpoint;
    if reanchored && recovering {
        let candidate = revision(&writer.project, "refs/tofu/candidate")?
            .or(revision(&writer.project, "HEAD")?)
            .ok_or_else(|| lane_err("Project has no candidate commit"))?;
        if git(
            &writer.project,
            &["merge-base", "--is-ancestor", &candidate, head],
            false,
        )?
        .code
            != 0
        {
            return Err(ProjectError::workspace_busy(
                "Repair writer does not contain the current candidate",
            ));
        }
    }
    let base = if reanchored { head } else { previous_base };
    let parent = if reanchored || previous_checkpoint.is_empty() {
        head
    } else {
        previous_checkpoint
    };
    let changed = git(
        &writer.project,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            base,
            tree,
            "--",
        ],
        true,
    )?;
    let names = std::str::from_utf8(&changed.stdout)
        .map_err(|_| lane_err("Checkpoint contains a non-UTF-8 changed path"))?;
    let paths: Vec<String> = names
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect();
    verify_paths(&paths)?;
    let prior_tree = git(
        &writer.project,
        &["rev-parse", "--verify", &format!("{parent}^{{tree}}")],
        true,
    )?
    .stdout_str();
    let commit = if prior_tree.trim() == tree {
        parent.to_owned()
    } else {
        let identity = [
            ("GIT_AUTHOR_NAME", "Tofu Integration"),
            ("GIT_AUTHOR_EMAIL", "integration@tofu.local"),
            ("GIT_COMMITTER_NAME", "Tofu Integration"),
            ("GIT_COMMITTER_EMAIL", "integration@tofu.local"),
        ];
        lanes_git(
            &writer.project,
            &[
                "commit-tree",
                tree,
                "-p",
                parent,
                "-m",
                "Checkpoint integration writer",
            ],
            &HashMap::new(),
            &identity,
            "",
            None,
            true,
        )?
        .stdout_str()
        .trim()
        .to_owned()
    };
    checked_oid(&commit)?;
    let reference = format!("refs/tofu/checkpoints/u{owner}/{safe_work}");
    let current = direct_revision(&writer.project, &reference)?;
    let empty = "0".repeat(commit.len());
    // The reflog retains the previously accepted checkpoint across a crash
    // between the ref update and the authority transaction.
    git(
        &writer.project,
        &[
            "update-ref",
            "--no-deref",
            "--create-reflog",
            &reference,
            &commit,
            current.as_deref().unwrap_or(&empty),
        ],
        true,
    )?;
    Ok(CheckpointPin {
        project: writer.project,
        reference,
        _admission: admission,
        checkpoint: commit,
        base: base.to_owned(),
    })
}

impl CheckpointPin {
    pub fn reconcile(self, confirmed_checkpoint: &str) -> ProjectResult<()> {
        if confirmed_checkpoint == self.checkpoint {
            return Ok(());
        }
        direct_revision(&self.project, &self.reference)?;
        if confirmed_checkpoint.is_empty() {
            git(
                &self.project,
                &[
                    "update-ref",
                    "--no-deref",
                    "-d",
                    &self.reference,
                    &self.checkpoint,
                ],
                true,
            )?;
        } else {
            checked_oid(confirmed_checkpoint)?;
            git(
                &self.project,
                &[
                    "update-ref",
                    "--no-deref",
                    "--create-reflog",
                    &self.reference,
                    confirmed_checkpoint,
                    &self.checkpoint,
                ],
                true,
            )?;
        }
        Ok(())
    }
}
