//! Git evidence for the project integration dashboard. The lane engine owns
//! process settings and the reader never refreshes the index or changes refs.

use super::{lane_err, lanes_git, lanes_head_commit, resolve_repository};
use crate::error::ProjectResult;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

mod candidate;
mod checkpoint;
mod create;
mod managed_folder;
mod managed_references;
pub use candidate::{
    update_integration_refs, CandidatePreparation, CandidateTransaction, IntegrationRefAction,
};
pub use checkpoint::{prepare_integration_checkpoint, CheckpointPin};
pub use create::{create_assignment_writer, create_integration_writer};
pub(crate) use managed_folder::refresh_managed_exclude;
pub(super) use managed_folder::stage_managed_input;
pub use managed_folder::{prepare_managed_folder, ManagedFolderOptions};
pub use managed_references::{managed_references, ManagedReferences};

pub(crate) fn linear_checkpoint(root: &Path, env: &HashMap<String, String>) -> ProjectResult<bool> {
    let explicit = env
        .get("TOFU_LINEAR_GIT_CHECKPOINT")
        .cloned()
        .or_else(|| std::env::var("TOFU_LINEAR_GIT_CHECKPOINT").ok());
    if let Some(explicit) = explicit
        .as_deref()
        .map(str::trim)
        .filter(|mode| !mode.is_empty())
    {
        return Ok(matches!(
            explicit.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ));
    }
    let mode = lanes_git(
        root,
        &[
            "config",
            "--local",
            "--no-includes",
            "--type=bool",
            "--get-all",
            "tofu.linearCheckpoint",
        ],
        env,
        &[],
        "",
        None,
        false,
    )?;
    match (mode.code, mode.stdout_str().trim_end()) {
        (0, "true") => Ok(true),
        (0, "false") | (1, "") => Ok(false),
        _ => Err(lane_err("Invalid repository delivery policy")),
    }
}

fn project_identity(path: &Path) -> ProjectResult<(PathBuf, PathBuf)> {
    let (root, common, _) = checkout_paths(path)?;
    Ok((root, common))
}

pub(super) fn checkout_paths(path: &Path) -> ProjectResult<(PathBuf, PathBuf, PathBuf)> {
    let env = HashMap::new();
    let canonical = fs::canonicalize(path)
        .map_err(|error| lane_err(format!("Cannot open project path: {error}")))?;
    let query = |flags: &[&str]| -> ProjectResult<String> {
        let mut args = vec!["rev-parse", "--path-format=absolute"];
        args.extend_from_slice(flags);
        let output = lanes_git(&canonical, &args, &env, &[], "", None, true)?;
        let mut response = String::from_utf8(output.stdout)
            .map_err(|_| lane_err("Project checkout path is not UTF-8"))?;
        if response.ends_with('\n') {
            response.pop();
        }
        Ok(response)
    };
    let resolve = |path: &str| {
        fs::canonicalize(path)
            .map_err(|error| lane_err(format!("Cannot resolve project Git path: {error}")))
    };
    let flags = ["--show-toplevel", "--git-common-dir", "--absolute-git-dir"];
    let raw = query(&flags)?;
    let mut fields = raw.split('\n');
    if let (Some(root), Some(common), Some(admin), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    {
        return Ok((resolve(root)?, resolve(common)?, PathBuf::from(admin)));
    }
    // rev-parse has no NUL framing. Preserve literal newlines inside paths.
    let [root, common, admin] = flags.map(|flag| query(&[flag]));
    Ok((resolve(&root?)?, resolve(&common?)?, PathBuf::from(admin?)))
}

pub fn integration_project_root(path: &Path) -> ProjectResult<PathBuf> {
    project_identity(path).map(|(root, _)| root)
}

/// Let Git retire stale administrative entries without touching any checkout.
pub fn prune_integration_worktrees(path: &Path) -> ProjectResult<()> {
    let root = integration_project_root(path)?;
    lanes_git(
        &root,
        &["worktree", "prune", "--expire=now"],
        &HashMap::new(),
        &[],
        "",
        None,
        true,
    )?;
    Ok(())
}

pub struct IntegrationWriter {
    pub project: PathBuf,
    pub checkout: PathBuf,
    pub head: String,
}

pub fn integration_writer(project: &Path, checkout: &Path) -> ProjectResult<IntegrationWriter> {
    registered_writer(project, checkout).map(|(writer, _)| writer)
}

fn registered_writer(
    project: &Path,
    checkout: &Path,
) -> ProjectResult<(IntegrationWriter, PathBuf)> {
    let (project, common) = project_identity(project)?;
    let (checkout, writer_common, admin) = checkout_paths(checkout)?;
    if project == checkout || common != writer_common {
        return Err(lane_err(
            "A writer must be a separate checkout of the same Git repository",
        ));
    }
    // Git resolved the forward pointer. Require the registration in the
    // common worktrees directory to point back to this exact checkout too.
    // A copied .git file alone must never grant writer access.
    let registered = admin.parent() == Some(common.join("worktrees").as_path())
        && fs::canonicalize(&admin).is_ok_and(|path| path == admin)
        && fs::read_to_string(admin.join("gitdir")).is_ok_and(|raw| {
            let path = raw.strip_suffix('\n').unwrap_or(&raw);
            Path::new(path) == checkout.join(".git")
        });
    if !registered && !listed_checkout(&project, &checkout)? {
        return Err(lane_err("The writer checkout is not registered with Git"));
    }
    let head = lanes_head_commit(&checkout)?;
    Ok((
        IntegrationWriter {
            project,
            checkout,
            head,
        },
        common,
    ))
}

// Git is authoritative for other layouts, e.g. relative worktree links
// or the primary checkout when the project itself is a linked checkout.
fn listed_checkout(project: &Path, checkout: &Path) -> ProjectResult<bool> {
    let inventory = lanes_git(
        project,
        &["worktree", "list", "--porcelain", "-z"],
        &HashMap::new(),
        &[],
        "",
        None,
        true,
    )?
    .stdout_str();
    let path = checkout
        .to_str()
        .ok_or_else(|| lane_err("Writer path is not UTF-8"))?;
    Ok(inventory
        .split('\0')
        .any(|entry| entry.strip_prefix("worktree ") == Some(path)))
}

/// Read the Git evidence for the integration dashboard without refreshing
/// the index, running a filesystem monitor, or changing integration refs.
pub fn integration_status_facts(path: &Path) -> ProjectResult<Value> {
    let env = HashMap::new();
    let (root, common) = project_identity(path)?;
    let git = |args: &[&str], check| lanes_git(&root, args, &env, &[], "", None, check);
    let revision = |reference: &str| -> ProjectResult<Option<String>> {
        let result = git(&["rev-parse", "--verify", "--quiet", reference], false)?;
        match result.code {
            0 => Ok(Some(result.stdout_str().trim().to_owned())),
            1 if result.stderr.is_empty() => Ok(None),
            _ => Err(lane_err(format!("Cannot read integration ref {reference}"))),
        }
    };
    let head = revision("HEAD")?;
    let candidate_ref = revision("refs/tofu/candidate")?;
    let stable_ref = revision("refs/tofu/stable")?;
    let candidate = candidate_ref.as_ref().or(head.as_ref());
    let stable = stable_ref.as_ref().or(head.as_ref());
    let distance = |left: Option<&String>, right: Option<&String>| -> ProjectResult<(u64, u64)> {
        let Some((left, right)) = left.zip(right).filter(|(left, right)| left != right) else {
            return Ok((0, 0));
        };
        let range = format!("{left}...{right}");
        let reply = git(&["rev-list", "--left-right", "--count", &range, "--"], true)?.stdout_str();
        let mut counts = reply.split_whitespace().map(str::parse);
        match (counts.next(), counts.next(), counts.next()) {
            (Some(Ok(left)), Some(Ok(right)), None) => Ok((left, right)),
            _ => Err(lane_err("Invalid integration ref distance")),
        }
    };
    let (head_ahead_candidate, candidate_ahead_head) = distance(head.as_ref(), candidate)?;
    let (stable_ahead_candidate, candidate_ahead_stable) = distance(stable, candidate)?;
    let branch = git(&["branch", "--show-current"], true)?.stdout_str();
    let worktrees = git(&["worktree", "list", "--porcelain", "-z"], true)?.stdout_str();
    let porcelain = integration_porcelain(&root)?;
    let (gates, gate_error) = match integration_gates(&root, &common) {
        Ok(gates) => (gates, None),
        Err(error) => (HashMap::new(), Some(error.to_string())),
    };
    Ok(json!({
        "root":root,"head":head,"branch":branch.trim(),"porcelain":porcelain,"worktrees":worktrees,
        "integrationGate":gates.get("tofu.integrationtestcommand"),
        "stableGateConfigured":gates.contains_key("tofu.integrationstabletestcommand"),"gateError":gate_error,
        "refs":{
            "candidate":candidate,"stable":stable,
            "candidateInitialized":candidate_ref.is_some(),"stableInitialized":stable_ref.is_some(),
            "candidateAheadStable":candidate_ahead_stable,"stableAheadCandidate":stable_ahead_candidate,
            "headBehindCandidate":candidate_ahead_head,"candidateAheadHead":candidate_ahead_head,
            "headAheadCandidate":head_ahead_candidate,
            "headCandidateDiverged":candidate_ahead_head > 0 && head_ahead_candidate > 0,
        },
    }))
}

fn integration_gates(root: &Path, common: &Path) -> ProjectResult<HashMap<String, String>> {
    let env = HashMap::new();
    let validate = |command: &str| -> ProjectResult<String> {
        let command = command.trim();
        if command.is_empty()
            || command.len() > 16_384
            || command.chars().any(char::is_control)
            || !crate::shlex_compat::shlex_split(command)
                .ok()
                .and_then(|words| words.into_iter().next())
                .is_some_and(|program| !program.is_empty())
        {
            return Err(lane_err("Invalid integration gate command"));
        }
        Ok(command.to_owned())
    };
    let local_config = lanes_git(
        root,
        &[
            "config",
            "--local",
            "--no-includes",
            "--null",
            "--get-regexp",
            r"^tofu\.(integrationtestcommand|integrationstabletestcommand|linearcheckpointtestcommand)$",
        ],
        &env,
        &[],
        "",
        None,
        false,
    )?;
    if local_config.code != 0 && (local_config.code != 1 || !local_config.stderr.is_empty()) {
        return Err(lane_err("Cannot read local integration gate configuration"));
    }
    let mut gates = HashMap::new();
    for entry in local_config
        .stdout_str()
        .split('\0')
        .filter(|entry| !entry.is_empty())
    {
        let (key, value) = entry
            .split_once('\n')
            .ok_or_else(|| lane_err("Invalid integration gate configuration"))?;
        if gates.insert(key.to_owned(), validate(value)?).is_some() {
            return Err(lane_err(
                "Invalid or ambiguous integration gate configuration",
            ));
        }
    }
    if let Some(scope) = std::env::var_os("TOFU_INTEGRATION_TEST_ROOT") {
        let scope = Path::new(&scope);
        if resolve_repository(scope, &env)?.1 == common {
            for (key, name) in [
                ("tofu.integrationtestcommand", "TOFU_INTEGRATION_TEST_CMD"),
                (
                    "tofu.integrationstabletestcommand",
                    "TOFU_INTEGRATION_STABLE_TEST_CMD",
                ),
            ] {
                if let Ok(value) = std::env::var(name) {
                    if !value.trim().is_empty() && !gates.contains_key(key) {
                        gates.insert(key.to_owned(), validate(&value)?);
                    }
                }
            }
        }
    }
    Ok(gates)
}

pub fn integration_porcelain(checkout: &Path) -> ProjectResult<String> {
    lanes_git(
        checkout,
        &[
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
        ],
        &HashMap::new(),
        &[],
        "",
        None,
        true,
    )
    .map(|output| output.stdout_str())
}

pub fn integration_checkpoint_diff(
    root: &Path,
    base: &str,
    checkpoint: &str,
) -> ProjectResult<String> {
    if base.is_empty() || checkpoint.is_empty() || base == checkpoint {
        return Ok(String::new());
    }
    let valid = |oid: &str| {
        matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    if !valid(base) || !valid(checkpoint) {
        return Err(lane_err("Invalid integration checkpoint identity"));
    }
    lanes_git(
        root,
        &[
            "diff",
            "--numstat",
            "--no-ext-diff",
            "--no-textconv",
            base,
            checkpoint,
            "--",
        ],
        &HashMap::new(),
        &[],
        "",
        None,
        true,
    )
    .map(|output| output.stdout_str())
}
