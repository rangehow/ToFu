#![forbid(unsafe_code)]
//! Pre-publication candidate verification gate for [`super`] (`publication::land`
//! and `LandingQueue::land_branch`).
//!
//! Covers both generated-family consistency (`i18n`, `runtime`, `styles`) and
//! repository-level `verifyCmd` execution inside an isolated [`CandidateWorktree`]
//! (without touching the target checkout or acquiring `IndexLock`). Runs on every
//! planning iteration — including after a concurrent `replan` builds a new
//! combined `merge(A, B)` tree.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

use super::{
    cl_git, gi_affected_families, gi_command, gi_family_roots, landing_err, refused_json,
    truncate_chars, TempDirGuard,
};
use crate::candidate_worktree::{
    build_candidate_command_env, run_shell_command, CandidateCommandEnv, CandidateWorktree,
};
use crate::delivery_manifest::load_manifest;
use crate::error::{ProjectError, ProjectResult};
use crate::git_lanes_engine;

/// Verification controls for checkout landings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LandOptions {
    /// Explicit verification command to run against the materialized merged
    /// candidate tree before acquiring `IndexLock`. When `None` and
    /// `skip_verify` is `false`, `tofu.delivery.json`'s `verifyCmd` is loaded
    /// from the target checkout when present.
    pub verify_cmd: Option<String>,
    /// Emergency ops bypass: skip candidate verification even when
    /// `tofu.delivery.json` defines `verifyCmd` or `verify_cmd` is supplied.
    pub skip_verify: bool,
}

fn verify_generated_tree(
    root: &Path,
    tree: &str,
    family: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<()> {
    let snapshot = TempDirGuard::new("tofu-landing-generated-")?;
    let archive = snapshot.path().join("candidate.tar");
    let archive_arg = format!("--output={}", archive.display());
    let generator = gi_command(family, true, "")?;
    let sources = match family {
        "i18n" | "runtime" | "styles" => {
            let mut roots = gi_family_roots(&[family.to_owned()])?;
            if family == "i18n" && !roots.iter().any(|p| p == "frontend/src/i18n") {
                roots.push("frontend/src/i18n".to_owned());
            }
            let mut ls_args = vec!["ls-tree", "--name-only", tree, "--"];
            ls_args.extend(roots.iter().map(String::as_str));
            let existing = cl_git(root, &ls_args, env, &[], None, true)?;
            let matched: Vec<String> = String::from_utf8_lossy(&existing.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            if matched.is_empty() {
                roots
            } else {
                matched
            }
        }
        _ => {
            return Err(landing_err(format!(
                "unsupported generated family: {family}"
            )))
        }
    };
    let mut archive_arguments = vec!["archive", &archive_arg, tree, "--"];
    archive_arguments.extend(sources.iter().map(String::as_str));
    cl_git(root, &archive_arguments, env, &[], None, true)?;
    let mut tar_cmd = Command::new("tar");
    tar_cmd
        .args(["-xf"])
        .arg(&archive)
        .current_dir(snapshot.path());
    let extracted = git_lanes_engine::git_output_with_input_bounded(
        &mut tar_cmd,
        None,
        git_lanes_engine::METADATA_SUBPROCESS_TIMEOUT,
        git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
    )
    .map_err(|error| landing_err(format!("extracting merged {family} sources: {error}")))?;
    if !extracted.status.success() {
        return Err(landing_err(format!(
            "could not extract merged {family} sources"
        )));
    }
    if matches!(family, "runtime" | "styles") && root.join("node_modules").is_dir() {
        crate::fs_compat::symlink_auto(
            &root.join("node_modules"),
            &snapshot.path().join("node_modules"),
        )?;
    }
    let mut gen_cmd = Command::new(&generator[0]);
    gen_cmd.args(&generator[1..]).current_dir(snapshot.path());
    let verified = git_lanes_engine::git_output_with_input_bounded_opts(
        &mut gen_cmd,
        None,
        git_lanes_engine::BoundedSubprocessOptions {
            timeout: git_lanes_engine::METADATA_SUBPROCESS_TIMEOUT,
            max_output_bytes: git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
            fail_on_stdout_truncate: false,
            discard_stdout: true,
        },
    )
    .map_err(|error| landing_err(format!("running the {family} generator: {error}")))?;
    if !verified.status.success() {
        return Err(landing_err(format!(
            "merged {family} artifacts failed verification: {}",
            truncate_chars(String::from_utf8_lossy(&verified.stderr).trim(), 800)
        )));
    }
    Ok(())
}

/// Verify every generated-artifact family touched by `changed_paths` against
/// the merged `tree`. Returns `Some(refusal_receipt)` on the first mismatch.
pub(super) fn verify_affected_generated_families(
    root: &Path,
    tree: &str,
    changed_paths: &[String],
    env: &HashMap<String, String>,
) -> Option<Value> {
    let families = gi_affected_families(changed_paths);
    let verify_family = |family: &str| -> (ProjectResult<()>, &'static str) {
        match family {
            "i18n" => (
                verify_generated_tree(root, tree, family, env),
                "npm run generate:i18n",
            ),
            "runtime" => (
                verify_generated_tree(root, tree, family, env),
                "npm run generate:runtime",
            ),
            "styles" => (
                verify_generated_tree(root, tree, family, env),
                "npm run generate:styles",
            ),
            _ => (
                Err(landing_err(
                    "landing requires generated-output reconciliation",
                )),
                "the owning generator",
            ),
        }
    };
    let family_results: Vec<(String, ProjectResult<()>, &'static str)> = if families.len() <= 1 {
        families
            .into_iter()
            .map(|family| {
                let (verification, command) = verify_family(&family);
                (family, verification, command)
            })
            .collect()
    } else {
        std::thread::scope(|scope| {
            let handles: Vec<_> = families
                .into_iter()
                .map(|family| {
                    scope.spawn(move || {
                        let (verification, command) = verify_family(&family);
                        (family, verification, command)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        (
                            String::new(),
                            Err(landing_err("generated verification worker panicked")),
                            "the owning generator",
                        )
                    })
                })
                .collect()
        })
    };
    for (family, verification, command) in family_results {
        if let Err(error) = verification {
            let mut outcome = refused_json(
                &error.to_string(),
                vec![family],
                &format!("Run {command} against the merged sources and retry."),
            );
            outcome["repair_kind"] = json!("generated_outputs");
            return Some(outcome);
        }
    }
    None
}

struct ResolvedVerify {
    command: String,
    manifest_path: Option<PathBuf>,
    probes: Option<Vec<String>>,
}

fn resolve_verify(
    top: &Path,
    options: &LandOptions,
    env: &HashMap<String, String>,
) -> ProjectResult<Option<ResolvedVerify>> {
    if options.skip_verify {
        return Ok(None);
    }
    if let Some(cmd) = options.verify_cmd.as_deref() {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return Err(ProjectError::value(
                "LandOptions::verify_cmd must not be blank",
            ));
        }
        return Ok(Some(ResolvedVerify {
            command: trimmed.to_owned(),
            manifest_path: None,
            probes: None,
        }));
    }
    match load_manifest(top, None, env) {
        Ok((manifest, path)) => Ok(manifest.verify_cmd.map(|command| ResolvedVerify {
            command,
            manifest_path: Some(path),
            probes: Some(manifest.probes),
        })),
        Err(ProjectError::FileNotFound(_)) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Materialize `commit` into an isolated candidate worktree and run the
/// resolved verification command before acquiring `IndexLock`.
///
/// Returns `Ok(None)` when verification is not configured, skipped, or passes;
/// returns `Ok(Some(refusal_receipt))` when `verifyCmd` exits non-zero.
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_before_lock(
    top: &Path,
    target_ref: &str,
    head: &str,
    source: &str,
    label: &str,
    commit: &str,
    options: &LandOptions,
    env: &HashMap<String, String>,
) -> ProjectResult<Option<Value>> {
    let Some(resolved) = resolve_verify(top, options, env)? else {
        return Ok(None);
    };
    let land_branch = target_ref.strip_prefix("refs/heads/").unwrap_or(target_ref);
    let candidate = CandidateWorktree::create(top, commit, env)?;
    let cmd_env = build_candidate_command_env(
        env,
        &CandidateCommandEnv {
            checkout: top,
            land_branch,
            target_head: head,
            candidate_dir: candidate.path(),
            branch: label,
            source_tip: source,
            candidate_head: Some(commit),
            manifest_path: resolved.manifest_path.as_deref(),
            probes: resolved.probes.as_deref(),
        },
    );
    let out = run_shell_command(candidate.path(), &resolved.command, &cmd_env, None)?;
    drop(candidate);
    if out.exit_code == 0 {
        return Ok(None);
    }
    Ok(Some(json!({
        "status": "refused",
        "reason": format!(
            "candidate verification failed (exit {}): {}",
            out.exit_code, resolved.command
        ),
        "paths": [],
        "advice": "Fix the failing verification checks on the merged branch and retry landing.",
        "repair_kind": "verify_failed",
        "previous_head": head,
        "source": source,
        "candidate_commit": commit,
        "command": resolved.command,
        "exit_code": out.exit_code,
        "stdout": out.stdout,
        "stderr": out.stderr,
    })))
}
