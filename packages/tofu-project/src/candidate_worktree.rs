#![forbid(unsafe_code)]
//! Shared temporary detached candidate worktree materializer and shell command
//! runner reused by both [`crate::delivery_harness::DeliveryHarness`] and
//! [`crate::git_landing_engine::publication`] candidate verification.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::error::{ProjectError, ProjectResult};
use crate::git_landing_engine::{cl_git, TempDirGuard};
use crate::git_lanes_engine::{
    git_output_with_input_bounded_opts, BoundedSubprocessOptions,
    METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
};

/// RAII temporary detached candidate worktree removed cleanly on drop.
pub(crate) struct CandidateWorktree<'a> {
    checkout: &'a Path,
    env: &'a HashMap<String, String>,
    _guard: TempDirGuard,
    repo_dir: PathBuf,
}

impl<'a> CandidateWorktree<'a> {
    /// Materialize `rev` (a branch tip or merged commit OID) into an isolated
    /// detached worktree under a private temporary directory with a unique
    /// leaf basename so concurrent publishers never collide on `.git/worktrees/`.
    pub(crate) fn create(
        checkout: &'a Path,
        rev: &str,
        env: &'a HashMap<String, String>,
    ) -> ProjectResult<Self> {
        let guard = TempDirGuard::new("tofu-delivery-cand-")?;
        let leaf = guard
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("cand");
        let repo_dir = guard.path().join(leaf);
        let repo_str = repo_dir.to_string_lossy().into_owned();
        cl_git(
            checkout,
            &[
                "worktree", "add", "--quiet", "--detach", "--", &repo_str, rev,
            ],
            env,
            &[],
            None,
            true,
        )?;
        Ok(Self {
            checkout,
            env,
            _guard: guard,
            repo_dir,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.repo_dir
    }
}

impl Drop for CandidateWorktree<'_> {
    fn drop(&mut self) {
        let repo_str = self.repo_dir.to_string_lossy().into_owned();
        let removed_ok = cl_git(
            self.checkout,
            &["worktree", "remove", "--force", "--", &repo_str],
            self.env,
            &[],
            None,
            false,
        )
        .is_ok_and(|out| out.code == 0);
        if !removed_ok {
            let _ = cl_git(
                self.checkout,
                &["worktree", "prune"],
                self.env,
                &[],
                None,
                false,
            );
        }
    }
}

/// Captured stdout, stderr, and exit code from a candidate shell command.
pub(crate) struct ShellOutput {
    pub(crate) exit_code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Inputs defining the standardized `TOFU_DELIVERY_*` environment exported to
/// candidate generators and `verifyCmd` invocations.
pub(crate) struct CandidateCommandEnv<'a> {
    pub(crate) checkout: &'a Path,
    pub(crate) land_branch: &'a str,
    pub(crate) target_head: &'a str,
    pub(crate) candidate_dir: &'a Path,
    pub(crate) branch: &'a str,
    pub(crate) source_tip: &'a str,
    pub(crate) candidate_head: Option<&'a str>,
    pub(crate) manifest_path: Option<&'a Path>,
    pub(crate) probes: Option<&'a [String]>,
}

/// Build the `TOFU_DELIVERY_*` command environment for candidate verification.
/// Always exports `TOFU_DELIVERY_BASE_SHA` alongside `TOFU_DELIVERY_TARGET_HEAD`
/// so verification commands can scope diffs strictly to the candidate merge.
pub(crate) fn build_candidate_command_env(
    base_env: &HashMap<String, String>,
    spec: &CandidateCommandEnv<'_>,
) -> HashMap<String, String> {
    let mut env = base_env.clone();
    env.insert(
        "TOFU_DELIVERY_CHECKOUT".into(),
        spec.checkout.to_string_lossy().into_owned(),
    );
    env.insert("TOFU_DELIVERY_LAND_BRANCH".into(), spec.land_branch.into());
    env.insert("TOFU_DELIVERY_TARGET_HEAD".into(), spec.target_head.into());
    // landing-fix: w1-verify-gate TOFU_DELIVERY_BASE_SHA
    env.insert("TOFU_DELIVERY_BASE_SHA".into(), spec.target_head.into());
    env.insert(
        "TOFU_DELIVERY_CANDIDATE".into(),
        spec.candidate_dir.to_string_lossy().into_owned(),
    );
    env.insert("TOFU_DELIVERY_BRANCH".into(), spec.branch.into());
    env.insert("TOFU_DELIVERY_SOURCE_TIP".into(), spec.source_tip.into());
    if let Some(cand_head) = spec.candidate_head {
        env.insert("TOFU_DELIVERY_CANDIDATE_HEAD".into(), cand_head.into());
    }
    if let Some(manifest) = spec.manifest_path {
        env.insert(
            "TOFU_DELIVERY_MANIFEST".into(),
            manifest.to_string_lossy().into_owned(),
        );
    }
    if let Some(probes) = spec.probes {
        env.insert("TOFU_DELIVERY_PROBES".into(), probes.join(","));
    }
    env
}

/// Execute `command` via `sh -c` inside `cwd` while stripping inherited `GIT_*`
/// directory/index variables so nested Git operations target `cwd`.
pub(crate) fn run_shell_command(
    cwd: &Path,
    command: &str,
    env: &HashMap<String, String>,
    stdin_bytes: Option<&[u8]>,
) -> ProjectResult<ShellOutput> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command);
    cmd.current_dir(cwd);
    cmd.env_clear();
    for (k, v) in env {
        let up = k.to_ascii_uppercase();
        if matches!(
            up.as_str(),
            "GIT_DIR" | "GIT_WORK_TREE" | "GIT_INDEX_FILE" | "GIT_COMMON_DIR"
        ) {
            continue;
        }
        cmd.env(k, v);
    }
    let output = git_output_with_input_bounded_opts(
        &mut cmd,
        stdin_bytes,
        BoundedSubprocessOptions {
            timeout: Duration::MAX,
            max_output_bytes: METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
            fail_on_stdout_truncate: false,
            discard_stdout: false,
        },
    )
    .map_err(|err| ProjectError::os(format!("failed to run command {command:?}: {err}")))?;
    Ok(ShellOutput {
        exit_code: output.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}
