//! Pure-Rust landing revision preflight and merge-queue repair command identity.
//!
//! Zero `unsafe`, zero new Cargo crates.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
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
    let out = crate::git_lanes_engine::git_output_with_input_bounded(
        &mut cmd,
        None,
        crate::git_lanes_engine::METADATA_SUBPROCESS_TIMEOUT,
        crate::git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
    )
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
    fn from_index_path(index_path: &Path) -> ProjectResult<Self> {
        if index_path.is_file() {
            let tmp = TempDirGuard::new("tofu-git-idx-")?;
            let dst = tmp.path().join("index");
            if fs::copy(index_path, &dst).is_ok() {
                if let Ok(meta) = fs::metadata(index_path) {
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
        Ok(Self {
            _guard: None,
            path: None,
        })
    }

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
            return Self::from_index_path(&src);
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

fn is_hex_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Deterministic command ID for merge-queue conflict repair dispatches.
pub fn mq_repair_command_id(top: &str, branch: &str, fingerprint: &str) -> String {
    let body = json!([top, branch, fingerprint]).to_string();
    let mut h = Sha256::new();
    h.update(body.as_bytes());
    format!("merge-queue-repair:{:x}", h.finalize())
}

/// Validate a clean committed candidate revision and resolve its merge base and tree.
pub fn lv_check_revision_prep_rust(
    top: &str,
    base: &str,
    expected_revision: Option<&str>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let base_spec = format!("{base}^{{commit}}");

    // Wave 1: resolve index path, HEAD, HEAD^{tree}, and base^{commit} in ONE
    // `git rev-parse` invocation (falls back cleanly when `base` starts with `-`
    // or any ref fails so exact error messages are preserved).
    let (head, tree, ref_sha, index_path) = if !base.is_empty() && !base.starts_with('-') {
        let combined = run_git_clean(
            top_p,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "index",
                "HEAD",
                "HEAD^{tree}",
                &base_spec,
            ],
            env,
            &[],
            false,
            true,
        )?;
        let lines: Vec<&str> = combined.stdout.lines().collect();
        if combined.code == 0
            && lines.len() == 4
            && is_hex_oid(lines[1].trim())
            && is_hex_oid(lines[2].trim())
            && is_hex_oid(lines[3].trim())
        {
            let head = lines[1].trim().to_owned();
            if expected_revision.is_some_and(|exp| head != exp) {
                return Err(ProjectError::value(
                    "the candidate revision differs from the CI scope receipt",
                ));
            }
            (
                head,
                lines[2].trim().to_owned(),
                lines[3].trim().to_owned(),
                Some(PathBuf::from(lines[0].trim())),
            )
        } else {
            resolve_prep_revisions_fallback(top_p, base, &base_spec, expected_revision, env)?
        }
    } else {
        resolve_prep_revisions_fallback(top_p, base, &base_spec, expected_revision, env)?
    };

    // Wave 2: share one private index copy across read-only snapshot checks and
    // run `merge-base`, `diff --quiet`, and `ls-files --others` concurrently.
    let private_index = match index_path {
        Some(path) => PrivateIndex::from_index_path(&path)?,
        None => PrivateIndex::create(top_p, env)?,
    };
    let (anc_res, diff_res, untracked_res) = std::thread::scope(|scope| {
        let h_anc = scope.spawn(|| {
            run_git_clean(
                top_p,
                &["merge-base", &ref_sha, &head],
                env,
                &[],
                false,
                true,
            )
        });
        let h_diff = scope.spawn(|| {
            private_index.run_git(
                top_p,
                &[
                    "diff",
                    "--quiet",
                    "--no-ext-diff",
                    "--no-textconv",
                    &tree,
                    "--",
                ],
                env,
                false,
            )
        });
        let h_untracked = scope.spawn(|| {
            private_index.run_git(
                top_p,
                &[
                    "ls-files",
                    "--others",
                    "--exclude-standard",
                    "--exclude=__pycache__/",
                    "-z",
                ],
                env,
                false,
            )
        });
        (
            h_anc
                .join()
                .unwrap_or_else(|_| Err(ProjectError::os("merge-base worker panicked"))),
            h_diff
                .join()
                .unwrap_or_else(|_| Err(ProjectError::os("diff worker panicked"))),
            h_untracked
                .join()
                .unwrap_or_else(|_| Err(ProjectError::os("ls-files worker panicked"))),
        )
    });

    let ancestor = anc_res?;
    let anc_sha = ancestor.stdout.trim();
    if ancestor.code != 0 || anc_sha.is_empty() {
        return Err(ProjectError::value(format!(
            "comparison base has no common history: {base}"
        )));
    }
    let diff = diff_res?;
    let untracked = untracked_res?;
    if diff.code != 0 || untracked.code != 0 || !untracked.stdout.is_empty() {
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

fn resolve_prep_revisions_fallback(
    top_p: &Path,
    base: &str,
    base_spec: &str,
    expected_revision: Option<&str>,
    env: &HashMap<String, String>,
) -> ProjectResult<(String, String, String, Option<PathBuf>)> {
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
    let reference = run_git_clean(
        top_p,
        &["rev-parse", "--verify", "--end-of-options", base_spec],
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
    Ok((head, tree, ref_sha.to_owned(), None))
}
