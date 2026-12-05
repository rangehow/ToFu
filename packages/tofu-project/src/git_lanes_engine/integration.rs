//! Git evidence for the project integration dashboard. The lane engine owns
//! process settings and the reader never refreshes the index or changes refs.

use super::{lane_err, lanes_git, resolve_repository};
use crate::error::ProjectResult;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

/// Read the Git evidence for the integration dashboard without refreshing
/// the index, running a filesystem monitor, or changing integration refs.
pub fn integration_status_facts(path: &Path) -> ProjectResult<Value> {
    let env = HashMap::new();
    let canonical = fs::canonicalize(path)
        .map_err(|error| lane_err(format!("Cannot open project path: {error}")))?;
    let roots = lanes_git(
        &canonical,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ],
        &env,
        &[],
        "",
        None,
        true,
    )?
    .stdout_str();
    let mut roots = roots.lines();
    let (Some(root), Some(common), None) = (roots.next(), roots.next(), roots.next()) else {
        return Err(lane_err("Invalid project Git identity"));
    };
    let root = PathBuf::from(root);
    let common = PathBuf::from(common);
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
    let stable = stable_ref.as_ref().or(candidate);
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
