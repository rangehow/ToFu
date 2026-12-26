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
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;

use fs2::FileExt;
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
use crate::landing_core::cl_check_staged;

/// Landing-fix marker guaranteeing this binary includes the fast-by-default
/// atomic merge overhaul (opt-in `--verify`, serialized verify flock, pre-verify
/// index check, unbounded recovery journal reads, and marker-only source pin).
// landing-fix: land-overhaul tofu-land-fast-default-v2
pub(crate) const LAND_FAST_DEFAULT_MARKER: &str = "tofu-land-fast-default-v2";

/// Verification controls for checkout landings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LandOptions {
    /// Run `tofu.delivery.json`'s `verifyCmd` against the materialized merged
    /// candidate tree before acquiring `IndexLock`. Defaults to `false` so
    /// `land` and `review_project_work(land=true)` operate as a fast, atomic
    /// Git merge primitive without running heavy build/test suites inline.
    pub verify: bool,
    /// Explicit verification command to run against the materialized merged
    /// candidate tree before acquiring `IndexLock`. Runs unless `skip_verify`
    /// is `true`.
    pub verify_cmd: Option<String>,
    /// Emergency ops bypass: skips candidate verification (and generated-family
    /// verification) even when `verify` is `true` or `verify_cmd` is supplied.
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

struct VerifyLock(File);

impl VerifyLock {
    fn acquire(index: &Path) -> ProjectResult<Self> {
        let mut opts = OpenOptions::new();
        opts.create(true).truncate(false).write(true);
        crate::fs_compat::set_open_mode(&mut opts, 0o600);
        let file = opts.open(index.with_file_name("tofu-landing-verify.lock"))?;
        FileExt::lock_exclusive(&file)?;
        Ok(Self(file))
    }
}

impl Drop for VerifyLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

fn resolve_verify(
    top: &Path,
    options: &LandOptions,
    env: &HashMap<String, String>,
) -> ProjectResult<Option<ResolvedVerify>> {
    // Keep the overhaul marker reachable in release builds.
    let _ = std::hint::black_box(LAND_FAST_DEFAULT_MARKER);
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
    if !options.verify {
        return Ok(None);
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

/// Fast pre-verify index guard: catches unresolved merge conflicts and staged
/// changes on touched paths in milliseconds BEFORE creating a candidate
/// worktree and running a potentially expensive `verifyCmd`.
fn precheck_index_before_verify(
    top: &Path,
    steps: &[Value],
    env: &HashMap<String, String>,
) -> ProjectResult<Option<Value>> {
    let step_paths: Vec<&str> = steps
        .iter()
        .filter_map(|step| step.get("path").and_then(Value::as_str))
        .filter(|path| !path.is_empty())
        .collect();
    let (unmerged_res, listed_res) = std::thread::scope(|scope| {
        let h_unmerged =
            scope.spawn(|| cl_git(top, &["ls-files", "-u", "-z"], env, &[], None, true));
        let h_listed = (!step_paths.is_empty()).then(|| {
            let step_paths = &step_paths;
            scope.spawn(move || {
                let mut args = vec!["ls-files", "-s", "-v", "-z", "--"];
                args.extend(step_paths.iter().copied());
                cl_git(top, &args, env, &[], None, true)
            })
        });
        let unmerged = h_unmerged
            .join()
            .unwrap_or_else(|_| Err(landing_err("pre-verify ls-files -u worker panicked")));
        let listed = h_listed.map(|h| {
            h.join()
                .unwrap_or_else(|_| Err(landing_err("pre-verify ls-files -s worker panicked")))
        });
        (unmerged, listed)
    });
    if !unmerged_res?.stdout_str().is_empty() {
        return Ok(Some(refused_json(
            "the checkout has unresolved merge conflicts",
            Vec::new(),
            "",
        )));
    }
    if let Some(listed_out) = listed_res {
        let staged = cl_check_staged(&listed_out?.stdout_str(), steps);
        if !staged.is_empty() {
            return Ok(Some(refused_json(
                "the checkout has staged changes on paths this landing changes",
                staged,
                "Rerun after that change is committed or unstaged by its owner.",
            )));
        }
    }
    Ok(None)
}

/// Materialize `commit` into an isolated candidate worktree and run the
/// resolved verification command before acquiring `IndexLock`.
///
/// Serializes competing opt-in `--verify` runs via `tofu-landing-verify.lock`
/// (avoiding O(N²) concurrent `CARGO_TARGET_DIR` storms) unless already invoked
/// from inside a candidate verification subprocess.
///
/// Returns `Ok(None)` when verification is not enabled, skipped, or passes;
/// returns `Ok(Some(refusal_receipt))` when pre-verify checks or `verifyCmd`
/// fail.
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_before_lock(
    top: &Path,
    index: &Path,
    target_ref: &str,
    head: &str,
    source: &str,
    label: &str,
    commit: &str,
    steps: &[Value],
    options: &LandOptions,
    env: &HashMap<String, String>,
) -> ProjectResult<Option<Value>> {
    let Some(resolved) = resolve_verify(top, options, env)? else {
        return Ok(None);
    };
    if let Some(refusal) = precheck_index_before_verify(top, steps, env)? {
        return Ok(Some(refusal));
    }
    let _verify_lock = if env.contains_key("TOFU_DELIVERY_CANDIDATE") {
        None
    } else {
        Some(VerifyLock::acquire(index)?)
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
