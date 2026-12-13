//! Pure-Rust landing revision preflight and merge-queue repair command identity.
//!
//! Zero `unsafe`, zero new Cargo crates.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::{ProjectError, ProjectResult};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> ProjectResult<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("{prefix}{pid}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self(candidate)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(ProjectError::os(format!(
                        "failed to create temp dir {}: {e}",
                        candidate.display()
                    )));
                }
            }
        }
        Err(ProjectError::os("failed to allocate temp dir"))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct CmdOut {
    code: i32,
    stdout: String,
}

fn run_git_clean(
    cwd: &Path,
    args: &[&str],
    caller_env: &HashMap<String, String>,
    extra_env: &[(&str, &str)],
    literal_pathspecs: bool,
    no_hooks_fsmonitor: bool,
) -> ProjectResult<CmdOut> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd);
    cmd.env_clear();
    for (k, v) in caller_env {
        if !k.starts_with("GIT_") {
            cmd.env(k, v);
        }
    }
    cmd.env("LC_ALL", "C");
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    if literal_pathspecs {
        cmd.arg("--literal-pathspecs");
    }
    if no_hooks_fsmonitor {
        cmd.args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ]);
    }
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let out = cmd
        .output()
        .map_err(|e| ProjectError::os(format!("failed to run git: {e}")))?;
    Ok(CmdOut {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
    })
}

struct PrivateIndex {
    _guard: Option<TempDirGuard>,
    path: Option<String>,
}

impl PrivateIndex {
    fn create(cwd: &Path, caller_env: &HashMap<String, String>) -> ProjectResult<Self> {
        let idx_out = run_git_clean(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
            caller_env,
            &[],
            false,
            true,
        )?;
        if idx_out.code == 0 {
            let src = PathBuf::from(idx_out.stdout.trim());
            if src.is_file() {
                let tmp = TempDirGuard::new("tofu-git-idx-")?;
                let dst = tmp.path().join("index");
                if fs::copy(&src, &dst).is_ok() {
                    if let Ok(meta) = fs::metadata(&src) {
                        if let Ok(mt) = meta.modified() {
                            if let Ok(f) = fs::OpenOptions::new().write(true).open(&dst) {
                                let _ = f.set_modified(mt);
                            }
                        }
                    }
                    return Ok(Self {
                        path: Some(dst.to_string_lossy().into_owned()),
                        _guard: Some(tmp),
                    });
                }
            }
        }
        Ok(Self {
            _guard: None,
            path: None,
        })
    }

    fn run_git(
        &self,
        cwd: &Path,
        args: &[&str],
        caller_env: &HashMap<String, String>,
        literal_pathspecs: bool,
    ) -> ProjectResult<CmdOut> {
        let extra: Vec<(&str, &str)> = match self.path.as_deref() {
            Some(p) => vec![("GIT_INDEX_FILE", p)],
            None => Vec::new(),
        };
        run_git_clean(cwd, args, caller_env, &extra, literal_pathspecs, true)
    }
}

/// Deterministic command ID for merge-queue conflict repair dispatches.
pub fn mq_repair_command_id(top: &str, branch: &str, fingerprint: &str) -> String {
    let body = json!([top, branch, fingerprint]).to_string();
    let mut h = Sha256::new();
    h.update(body.as_bytes());
    format!("merge-queue-repair:{:x}", h.finalize())
}

fn lv_check_snapshot_rust(
    root: &str,
    tree: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<bool> {
    let root_p = Path::new(root);
    // Share one private index copy across both read-only snapshot queries so
    // `.git/index` is copied once instead of twice.
    let private_index = PrivateIndex::create(root_p, env)?;
    let diff = private_index.run_git(
        root_p,
        &[
            "diff",
            "--quiet",
            "--no-ext-diff",
            "--no-textconv",
            tree,
            "--",
        ],
        env,
        false,
    )?;
    if diff.code != 0 {
        return Ok(false);
    }
    let untracked = private_index.run_git(
        root_p,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "--exclude=__pycache__/",
            "-z",
        ],
        env,
        false,
    )?;
    Ok(untracked.code == 0 && untracked.stdout.is_empty())
}

/// Validate a clean committed candidate revision and resolve its merge base and tree.
pub fn lv_check_revision_prep_rust(
    top: &str,
    base: &str,
    expected_revision: Option<&str>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let head = run_git_clean(
        top_p,
        &["rev-parse", "--verify", "HEAD"],
        env,
        &[],
        false,
        true,
    )?
    .stdout
    .trim()
    .to_owned();
    if head.is_empty() || expected_revision.is_some_and(|exp| head != exp) {
        return Err(ProjectError::value(
            "the candidate revision differs from the CI scope receipt",
        ));
    }
    let base_spec = format!("{base}^{{commit}}");
    let reference = run_git_clean(
        top_p,
        &["rev-parse", "--verify", "--end-of-options", &base_spec],
        env,
        &[],
        false,
        true,
    )?;
    let ref_sha = reference.stdout.trim();
    if reference.code != 0 || ref_sha.is_empty() {
        return Err(ProjectError::value(format!(
            "invalid comparison base: {base}"
        )));
    }
    let ancestor = run_git_clean(
        top_p,
        &["merge-base", ref_sha, &head],
        env,
        &[],
        false,
        true,
    )?;
    let anc_sha = ancestor.stdout.trim();
    if ancestor.code != 0 || anc_sha.is_empty() {
        return Err(ProjectError::value(format!(
            "comparison base has no common history: {base}"
        )));
    }
    let tree = run_git_clean(
        top_p,
        &["rev-parse", &format!("{head}^{{tree}}")],
        env,
        &[],
        false,
        true,
    )?
    .stdout
    .trim()
    .to_owned();
    if !lv_check_snapshot_rust(top, &tree, env)? {
        return Err(ProjectError::value(
            "CI verification requires a clean committed checkout",
        ));
    }
    Ok(json!({
        "head": head,
        "ancestor": anc_sha,
        "tree": tree,
    }))
}
