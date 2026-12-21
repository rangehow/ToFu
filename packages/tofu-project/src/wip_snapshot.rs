//! `tofu-project-cli wip-snapshot`: capture the working tree as a commit without touching it.
//!
//! Problem: an agent that must preserve uncommitted work (tracked edits, deletions and
//! untracked files) before a risky operation has only `git stash` / `git commit -a`, and both
//! mutate the working tree or index.
//! Decision: build the snapshot in a private scratch index (`GIT_INDEX_FILE`): seed it from
//! `HEAD`, `git add -A` the working tree into it, `write-tree`, `commit-tree` with `HEAD` as the
//! parent, then move only the caller-named ref. The checkout's own index, files, branches,
//! stash and `HEAD` are never written; every Git call runs with `GIT_OPTIONAL_LOCKS=0` so even
//! opportunistic index refreshes are suppressed. Ignored files are not captured.
//! Alternatives considered: `git stash create` (needs the real index, no untracked files);
//! `git stash push -u` / `git commit -a` (mutate the working tree or branch).

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Namespaces whose refs have other owners; a snapshot must never move them, neither the bare
/// namespace ref (`refs/heads`) nor any ref under it (`refs/heads/main`).
const PROTECTED_REF_NAMESPACES: [&str; 4] =
    ["refs/heads", "refs/tags", "refs/remotes", "refs/stash"];

pub(crate) const COMMIT_IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "tofu-wip-snapshot"),
    ("GIT_AUTHOR_EMAIL", "wip-snapshot@tofu.invalid"),
    ("GIT_COMMITTER_NAME", "tofu-wip-snapshot"),
    ("GIT_COMMITTER_EMAIL", "wip-snapshot@tofu.invalid"),
];

#[derive(Debug, Default)]
pub struct WipSnapshotOptions {
    pub checkout: Option<PathBuf>,
    pub reference: Option<String>,
    pub message: Option<String>,
}

/// Parse `[--into <CHECKOUT>] [--ref <refs/...>] [--message <TEXT>]`.
pub fn parse_args(args: &[String]) -> Result<WipSnapshotOptions, String> {
    let mut options = WipSnapshotOptions::default();
    let mut pairs = args.chunks_exact(2);
    for pair in &mut pairs {
        let duplicate = match pair[0].as_str() {
            "--into" => options.checkout.replace(PathBuf::from(&pair[1])).is_some(),
            "--ref" => options.reference.replace(pair[1].clone()).is_some(),
            "--message" => options.message.replace(pair[1].clone()).is_some(),
            option => return Err(format!("unexpected wip-snapshot option: {option}")),
        };
        if duplicate {
            return Err(format!("duplicate wip-snapshot option: {}", pair[0]));
        }
    }
    if !pairs.remainder().is_empty() {
        return Err("wip-snapshot option requires a value".into());
    }
    Ok(options)
}

pub(crate) struct ScratchIndex(PathBuf);

impl ScratchIndex {
    pub(crate) fn create() -> Result<Self, String> {
        let base = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        for attempt in 0..64u32 {
            let candidate = base.join(format!(
                "tofu-wip-snapshot-{}-{nanos}-{attempt}",
                std::process::id()
            ));
            match std::fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self(candidate)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("creating scratch index directory: {error}")),
            }
        }
        Err("scratch index directory names exhausted".into())
    }

    pub(crate) fn index_file(&self) -> PathBuf {
        self.0.join("index")
    }
}

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct Git<'a> {
    pub(crate) top: &'a Path,
    pub(crate) index: Option<PathBuf>,
}

impl Git<'_> {
    /// Run git and return `(exit_code, stdout, stderr)` without judging the exit status.
    pub(crate) fn run_raw(
        &self,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Result<(Option<i32>, Vec<u8>, String), String> {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(self.top)
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        match &self.index {
            Some(index) => command.env("GIT_INDEX_FILE", index),
            None => command.env_remove("GIT_INDEX_FILE"),
        };
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let output = command
            .output()
            .map_err(|error| format!("running git {}: {error}", args.join(" ")))?;
        Ok((
            output.status.code(),
            output.stdout,
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }

    pub(crate) fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Result<Vec<u8>, String> {
        let (code, stdout, stderr) = self.run_raw(args, extra_env)?;
        if code != Some(0) {
            return Err(format!("git {} failed: {stderr}", args.join(" ")));
        }
        Ok(stdout)
    }

    pub(crate) fn text(&self, args: &[&str]) -> Result<String, String> {
        let bytes = self.run(args, &[])?;
        Ok(String::from_utf8_lossy(&bytes).trim_end().to_string())
    }
}

pub(crate) fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

fn validate_ref(git: &Git<'_>, reference: &str) -> Result<(), String> {
    if !reference.starts_with("refs/") {
        return Err(format!("--ref must start with refs/: {reference}"));
    }
    let protected = PROTECTED_REF_NAMESPACES.iter().any(|namespace| {
        reference == *namespace
            || reference
                .strip_prefix(namespace)
                .is_some_and(|rest| rest.starts_with('/'))
    });
    if protected {
        return Err(format!(
            "--ref {reference} is in a protected namespace (refs/heads, refs/tags, refs/remotes, refs/stash); use refs/wip/..."
        ));
    }
    git.run(&["check-ref-format", reference], &[])
        .map(|_| ())
        .map_err(|_| format!("--ref is not a valid ref name: {reference}"))
}

/// Capture the working tree of `options.checkout` as a commit on `--ref` and return the report.
pub fn snapshot(options: &WipSnapshotOptions) -> Result<Value, String> {
    let checkout = match &options.checkout {
        Some(path) => path.clone(),
        None => std::env::current_dir().map_err(|error| error.to_string())?,
    };
    let probe = Git {
        top: &checkout,
        index: None,
    };
    let top = PathBuf::from(probe.text(&["rev-parse", "--show-toplevel"])?);
    let git = Git {
        top: &top,
        index: None,
    };
    let base_head = git.text(&["rev-parse", "--verify", "HEAD^{commit}"])?;
    let head_tree = git.text(&["rev-parse", "--verify", "HEAD^{tree}"])?;
    let reference = match &options.reference {
        Some(reference) => reference.clone(),
        None => format!("refs/wip/{}", &base_head[..base_head.len().min(12)]),
    };
    validate_ref(&git, &reference)?;

    let status = git.run(
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        &[],
    )?;
    let status_fingerprint = hex::encode(Sha256::digest(&status));
    let untracked: std::collections::BTreeSet<String> =
        split_nul(&git.run(&["ls-files", "--others", "--exclude-standard", "-z"], &[])?)
            .into_iter()
            .collect();

    let scratch = ScratchIndex::create()?;
    let scratch_git = Git {
        top: &top,
        index: Some(scratch.index_file()),
    };
    scratch_git.run(&["read-tree", &base_head], &[])?;
    scratch_git.run(&["add", "-A"], &[])?;
    let tree = scratch_git.text(&["write-tree"])?;

    let message = options
        .message
        .clone()
        .unwrap_or_else(|| format!("wip-snapshot of {base_head}"));
    let identity: Vec<(&str, String)> = COMMIT_IDENTITY
        .iter()
        .map(|(key, fallback)| {
            (
                *key,
                std::env::var(key).unwrap_or_else(|_| (*fallback).to_string()),
            )
        })
        .collect();
    let identity_refs: Vec<(&str, &str)> = identity
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let commit_bytes = git.run(
        &["commit-tree", &tree, "-p", &base_head, "-m", &message],
        &identity_refs,
    )?;
    let commit = String::from_utf8_lossy(&commit_bytes).trim().to_string();

    let previous = git
        .run(&["rev-parse", "--verify", "--quiet", &reference], &[])
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string());
    // The all-zero old value makes update-ref create-only when the ref did not exist.
    let old_value = previous
        .clone()
        .unwrap_or_else(|| "0".repeat(base_head.len()));
    git.run(
        &[
            "update-ref",
            "-m",
            "wip-snapshot",
            &reference,
            &commit,
            &old_value,
        ],
        &[],
    )?;

    let diff = git.run(
        &[
            "diff-tree",
            "-r",
            "--no-renames",
            "--name-status",
            "-z",
            &head_tree,
            &tree,
        ],
        &[],
    )?;
    let fields = split_nul(&diff);
    let paths: Vec<Value> = fields
        .chunks_exact(2)
        .map(|pair| {
            json!({
                "status": pair[0],
                "path": pair[1],
                "untracked": untracked.contains(&pair[1]),
            })
        })
        .collect();

    Ok(json!({
        "status": "snapshotted",
        "checkout": top.to_string_lossy(),
        "ref": reference,
        "base_head": base_head,
        "head_tree": head_tree,
        "commit": commit,
        "tree": tree,
        "previous_ref_value": previous,
        "clean": tree == head_tree,
        "paths": paths,
        "status_fingerprint": status_fingerprint,
    }))
}
