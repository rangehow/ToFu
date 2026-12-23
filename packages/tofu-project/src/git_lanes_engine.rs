//! Wave 14E pure-Rust Git & worktree integration engines for:
//! - `packages/tofu-project/src`
//! - `packages/tofu-project/src`
//! - `packages/tofu-project/src`
//!
//! Zero `unsafe` code, zero new Cargo dependencies, 100% `--locked --offline`.

use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod integration;
mod worker_cleanup;
pub(crate) use integration::linear_checkpoint;
pub(crate) use integration::refresh_managed_exclude;
pub use integration::{
    create_assignment_writer, create_integration_writer, integration_checkpoint_diff,
    integration_porcelain, integration_project_root, integration_status_facts, integration_writer,
    managed_references, prepare_integration_checkpoint, prepare_managed_folder,
    prune_integration_worktrees, update_integration_refs, CandidatePreparation,
    CandidateTransaction, CheckpointPin, IntegrationRefAction, ManagedFolderOptions,
    ManagedReferences,
};
pub use worker_cleanup::{reclaim_worker_lane, WorkerCleanup};

use crate::delivery_verify_core::{
    gom_format_counts, gom_format_report, gom_parse_object_counts, gom_remove_unused_commit_graph,
};
use crate::error::{ProjectError, ProjectResult};
use crate::landing_core::{
    lanes_branch_slug, lanes_is_checkpoint_body, lanes_parse_checkouts, lanes_parse_reflog_trees,
};
use crate::landing_ops_core::{
    ln_cleanup_dry_run_entry, ln_cleanup_finalize_entry, ln_cleanup_guard_entry,
    ln_cleanup_wip_ref_entry, ln_format_lane_row, ln_free_path, ln_move_checkout,
    ln_remove_precheck, ln_restore_status_message, ln_unreachable_spares, sr_match_discarded_batch,
    sr_replace_file,
};
use crate::managed_repo_core::{excludes_file_text, outermost, plan_content, validate_manifest};
use crate::workspace_meta::{sr_is_staged, sr_match_superseded, sr_parse_head_entry};

const WIP_REF_PREFIX: &str = "refs/tofu/lanes/";
const TASK_INPUT_REF_PREFIX: &str = "refs/tofu/inputs/";
const SPARE_PREFIX: &str = ".spare-";
const PREPARING_PREFIX: &str = ".preparing-";
const CHECKPOINT_TRAILER: &str = "Tofu-Lane-Checkpoint:";
pub const BRIDGED_DEPENDENCIES: &[&str] = &["node_modules", ".venv", ".pnpm-store"];
const IN_PROGRESS_MARKERS: &[&str] = &[
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
    "BISECT_LOG",
];
const PROJECT_MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "Gemfile",
    "Makefile",
    "Package.swift",
    "build.gradle",
    "build.gradle.kts",
    "composer.json",
    "go.mod",
    "package.json",
    "pom.xml",
    "pyproject.toml",
    "setup.cfg",
    "setup.py",
];
const LARGE_FILE_BYTES: u64 = 10 * 1024 * 1024;
const BULK_DIRECTORY_FILES: usize = 2000;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> ProjectResult<Self> {
        Self::new_in(&std::env::temp_dir(), prefix)
    }

    fn new_in(parent: &Path, prefix: &str) -> ProjectResult<Self> {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("{prefix}{}-{}-{}", std::process::id(), now_ns, seq));
        crate::fs_compat::create_dir_private(&dir)
            .map_err(|e| ProjectError::os(format!("cannot create temp dir: {e}")))?;
        Ok(Self(dir))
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

#[derive(Debug, Clone)]
pub struct GitOutput {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl GitOutput {
    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_str(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

fn lane_err(msg: impl Into<String>) -> ProjectError {
    ProjectError::runtime(msg)
}

fn stale_err(commit: &str, branch: &str) -> ProjectError {
    ProjectError::runtime(format!("STALE_CHECKOUT:{commit}:{branch}"))
}

use tofu_bytes_util::truncate_chars;

/// Read both Git output pipes while writing a batch. Git can produce more
/// than one pipe buffer of replies before it has consumed all the requests.
pub fn git_output_with_input(
    cmd: &mut Command,
    input: Option<&[u8]>,
) -> std::io::Result<std::process::Output> {
    let Some(data) = input.filter(|bytes| !bytes.is_empty()) else {
        return cmd.stdin(Stdio::null()).output();
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    std::thread::scope(|scope| {
        let writer = std::thread::Builder::new().spawn_scoped(scope, move || stdin.write_all(data));
        let output = child.wait_with_output()?;
        let sent = writer?
            .join()
            .map_err(|_| std::io::Error::other("Git input writer panicked"))?;
        // On early refusal preserve Git's diagnostic even if stdin broke.
        if output.status.success() {
            sent?;
        }
        Ok(output)
    })
}

/// Reuses `topology_tracker::DEFAULT_WORKER_LEASE_TTL_MS` (180 s) as the
/// liveness deadline for bounded local metadata subprocesses.
pub(crate) const METADATA_SUBPROCESS_TIMEOUT: Duration =
    Duration::from_millis(crate::topology_tracker::DEFAULT_WORKER_LEASE_TTL_MS.unsigned_abs());
/// Reuses `tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES` (8 MiB)
/// as the per-stream retained-byte cap for bounded local subprocesses.
pub(crate) const METADATA_SUBPROCESS_MAX_OUTPUT_BYTES: usize =
    tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
/// Matches `SUBPROCESS_POLL_INTERVAL` in `tofu-paper` and `tofu-front-rs/host`.
pub(crate) const SUBPROCESS_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Options controlling [`git_output_with_input_bounded_opts`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct BoundedSubprocessOptions {
    pub(crate) timeout: Duration,
    pub(crate) max_output_bytes: usize,
    /// When `true`, return [`io::ErrorKind::InvalidData`] if stdout exceeds
    /// `max_output_bytes` so machine-parsed output is never misparsed.
    /// Stderr truncation is always drained and never fails the call.
    pub(crate) fail_on_stdout_truncate: bool,
    /// When `true`, redirect stdout to [`Stdio::null`] instead of piping it.
    pub(crate) discard_stdout: bool,
}

/// Read `reader` to EOF while retaining at most `max_bytes` bytes. Excess bytes
/// are drained so a verbose child never deadlocks on a full pipe buffer or dies
/// from `SIGPIPE`. Returns `(retained, truncated)`.
pub(crate) fn read_pipe_bounded_and_drain<R: Read>(
    mut reader: R,
    max_bytes: usize,
) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    // Matches `std::io::DEFAULT_BUF_SIZE` and `tofu-paper`'s bounded pipe reader.
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(count) => {
                let remaining = max_bytes.saturating_sub(out.len());
                if remaining > 0 {
                    let take = count.min(remaining);
                    out.extend_from_slice(&buf[..take]);
                    if count > take {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (out, truncated)
}

fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    max_bytes: usize,
    name: &str,
) -> io::Result<Option<mpsc::Receiver<(Vec<u8>, bool)>>> {
    let Some(pipe) = pipe else {
        return Ok(None);
    };
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let _ = tx.send(read_pipe_bounded_and_drain(pipe, max_bytes));
        })?;
    Ok(Some(rx))
}

fn recv_pipe_worker<T>(
    rx: mpsc::Receiver<T>,
    deadline: Option<Instant>,
    timeout: Duration,
    stream: &str,
) -> io::Result<T> {
    match deadline {
        Some(deadline) => {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .max(SUBPROCESS_POLL_INTERVAL);
            rx.recv_timeout(remaining).map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "subprocess {stream} remained open after {}ms timeout",
                        timeout.as_millis()
                    ),
                ),
                mpsc::RecvTimeoutError::Disconnected => {
                    io::Error::other(format!("subprocess {stream} worker panicked"))
                }
            })
        }
        None => rx
            .recv()
            .map_err(|_| io::Error::other(format!("subprocess {stream} worker panicked"))),
    }
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Run `cmd` with a wall-clock timeout, bounded concurrent stdout/stderr
/// draining, and optional stdin streaming using detached I/O worker threads so
/// leaked grandchildren holding pipes open cannot block timeout return.
pub(crate) fn git_output_with_input_bounded_opts(
    cmd: &mut Command,
    input: Option<&[u8]>,
    opts: BoundedSubprocessOptions,
) -> io::Result<Output> {
    let input_data = input.filter(|bytes| !bytes.is_empty());
    if input_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    if opts.discard_stdout {
        cmd.stdout(Stdio::null());
    } else {
        cmd.stdout(Stdio::piped());
    }
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    let stdout_rx = match spawn_bounded_pipe_reader(
        child.stdout.take(),
        opts.max_output_bytes,
        "tofu-subproc-out",
    ) {
        Ok(rx) => rx,
        Err(err) => {
            kill_and_reap(&mut child);
            return Err(err);
        }
    };
    let stderr_rx = match spawn_bounded_pipe_reader(
        child.stderr.take(),
        opts.max_output_bytes,
        "tofu-subproc-err",
    ) {
        Ok(rx) => rx,
        Err(err) => {
            kill_and_reap(&mut child);
            return Err(err);
        }
    };
    let stdin_rx = if let Some(data) = input_data {
        let Some(mut stdin) = child.stdin.take() else {
            kill_and_reap(&mut child);
            return Err(io::Error::other("missing piped stdin"));
        };
        let owned = data.to_vec();
        let (tx, rx) = mpsc::sync_channel(1);
        if let Err(err) = std::thread::Builder::new()
            .name("tofu-subproc-in".to_owned())
            .spawn(move || {
                let _ = tx.send(stdin.write_all(&owned));
            })
        {
            kill_and_reap(&mut child);
            return Err(err);
        }
        Some(rx)
    } else {
        None
    };

    let deadline = Instant::now().checked_add(opts.timeout);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        // Drop channel receivers without joining so a leaked
                        // grandchild holding stdio open cannot stall return.
                        kill_and_reap(&mut child);
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("subprocess timed out after {}ms", opts.timeout.as_millis()),
                        ));
                    }
                    std::thread::sleep(remaining.min(SUBPROCESS_POLL_INTERVAL));
                }
                None => std::thread::sleep(SUBPROCESS_POLL_INTERVAL),
            },
            Err(err) => {
                kill_and_reap(&mut child);
                return Err(err);
            }
        }
    };

    let (stdout, stdout_truncated) = match stdout_rx {
        Some(rx) => recv_pipe_worker(rx, deadline, opts.timeout, "stdout")?,
        None => (Vec::new(), false),
    };
    let (stderr, _stderr_truncated) = match stderr_rx {
        Some(rx) => recv_pipe_worker(rx, deadline, opts.timeout, "stderr")?,
        None => (Vec::new(), false),
    };
    if let Some(rx) = stdin_rx {
        // On early refusal preserve the child's diagnostic even if stdin broke,
        // matching `git_output_with_input`.
        if status.success() {
            recv_pipe_worker(rx, deadline, opts.timeout, "stdin")??;
        }
    }
    if opts.fail_on_stdout_truncate && stdout_truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("subprocess stdout exceeded {} bytes", opts.max_output_bytes),
        ));
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Bounded variant of [`git_output_with_input`] that caps retained stdout and
/// stderr at `max_output_bytes` each (draining excess to EOF), kills and reaps
/// the child after `timeout`, and fails closed with [`io::ErrorKind::InvalidData`]
/// when stdout exceeds `max_output_bytes` (stderr truncation is drained only).
pub fn git_output_with_input_bounded(
    cmd: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
    max_output_bytes: usize,
) -> io::Result<Output> {
    git_output_with_input_bounded_opts(
        cmd,
        input,
        BoundedSubprocessOptions {
            timeout,
            max_output_bytes,
            fail_on_stdout_truncate: true,
            discard_stdout: false,
        },
    )
}

fn run_git_cmd(
    git_bin: &str,
    cwd: &Path,
    args: &[&str],
    base_env: &HashMap<String, String>,
    extra_env: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
) -> ProjectResult<GitOutput> {
    let mut cmd = Command::new(git_bin);
    cmd.current_dir(cwd);
    if !base_env.is_empty() {
        cmd.env_clear();
        for (k, v) in base_env {
            cmd.env(k, v);
        }
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.args(args);
    let out = git_output_with_input(&mut cmd, stdin_bytes)
        .map_err(|e| ProjectError::os(format!("failed to execute git: {e}")))?;
    Ok(GitOutput {
        code: out.status.code().unwrap_or(1),
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

fn lanes_env(caller_env: &HashMap<String, String>) -> HashMap<String, String> {
    let mut env = HashMap::with_capacity(caller_env.len() + 2);
    for (k, v) in caller_env {
        if !k.starts_with("GIT_") || k.starts_with("GIT_AUTHOR_") || k.starts_with("GIT_COMMITTER_")
        {
            env.insert(k.clone(), v.clone());
        }
    }
    env.insert("LC_ALL".to_owned(), "C".to_owned());
    env.insert("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned());
    env
}

fn lanes_git(
    cwd: &Path,
    args: &[&str],
    caller_env: &HashMap<String, String>,
    extra_env: &[(&str, &str)],
    excludes_file: &str,
    stdin_bytes: Option<&[u8]>,
    check: bool,
) -> ProjectResult<GitOutput> {
    let env = lanes_env(caller_env);
    let mut full: Vec<String> = vec!["-c".to_owned(), "core.hooksPath=/dev/null".to_owned()];
    if !excludes_file.is_empty() {
        full.push("-c".to_owned());
        full.push(format!("core.excludesFile={excludes_file}"));
    }
    for a in args {
        full.push((*a).to_owned());
    }
    let refs: Vec<&str> = full.iter().map(String::as_str).collect();
    let res = run_git_cmd("git", cwd, &refs, &env, extra_env, stdin_bytes)?;
    if check && res.code != 0 {
        let sub = args.first().copied().unwrap_or("");
        let detail = truncate_chars(res.stderr_str().trim(), 600);
        return Err(lane_err(format!("git {sub} failed: {detail}")));
    }
    Ok(res)
}

/// Pin the exact commit before admitting write-capable project work.
pub fn lanes_head_commit(checkout: &Path) -> ProjectResult<String> {
    let result = lanes_git(
        checkout,
        &["rev-parse", "--verify", "HEAD"],
        &HashMap::new(),
        &[],
        "",
        None,
        true,
    )?;
    Ok(result.stdout_str().trim().to_owned())
}

/// Capture the isolated worker checkout and refuse publication outside its
/// frozen path scope. Git's NUL-delimited output preserves spaces and newlines.
pub fn lanes_scoped_checkpoint(
    checkout: &str,
    base: &str,
    scopes: &[&str],
) -> ProjectResult<String> {
    if !matches!(base.len(), 40 | 64) || !base.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(lane_err("Invalid worker worktree base"));
    }
    let env = HashMap::new();
    let checkpoint =
        lanes_commit_checkpoint(checkout, None, "Checkpoint project DAG worker", &env)?;
    let checkpoint = checkpoint
        .as_str()
        .ok_or_else(|| lane_err("Worker checkpoint unavailable"))?;
    let changed = lanes_git(
        Path::new(checkout),
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            base,
            checkpoint,
            "--",
        ],
        &env,
        &[],
        "",
        None,
        true,
    )?;
    for raw in changed
        .stdout
        .split(|byte| *byte == 0)
        .filter(|bytes| !bytes.is_empty())
    {
        let path =
            std::str::from_utf8(raw).map_err(|_| lane_err("Non-UTF-8 worker publication path"))?;
        if !scopes.iter().any(|scope| {
            scope.is_empty()
                || path == *scope
                || path
                    .strip_prefix(scope)
                    .is_some_and(|tail| tail.starts_with('/'))
        }) {
            return Err(lane_err(format!(
                "Worker changed a path outside its write scope: {path}"
            )));
        }
    }
    Ok(checkpoint.to_owned())
}

fn canonical_path_str(p: &Path) -> String {
    fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn realpath_lossy(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn operations_in_progress_rust(
    checkout: &Path,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Vec<String>> {
    let mut args = vec!["rev-parse", "--path-format=absolute"];
    let mut git_path_args = Vec::with_capacity(IN_PROGRESS_MARKERS.len() * 2);
    for m in IN_PROGRESS_MARKERS {
        git_path_args.push("--git-path");
        git_path_args.push(*m);
    }
    args.extend(git_path_args);
    let out = lanes_git(checkout, &args, caller_env, &[], "", None, true)?;
    let mut busy = Vec::new();
    for (marker, line) in IN_PROGRESS_MARKERS.iter().zip(out.stdout_str().lines()) {
        let p = Path::new(line.trim());
        if p.exists() {
            busy.push((*marker).to_owned());
        }
    }
    Ok(busy)
}

fn unmerged_rust(checkout: &Path, caller_env: &HashMap<String, String>) -> ProjectResult<bool> {
    let out = lanes_git(
        checkout,
        &["ls-files", "-u", "-z"],
        caller_env,
        &[],
        "",
        None,
        false,
    )?;
    Ok(!out.stdout.is_empty())
}

fn resolve_repository(
    start: &Path,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<(PathBuf, PathBuf)> {
    let start_abs = realpath_lossy(start);
    let id = lanes_git(
        &start_abs,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
        ],
        caller_env,
        &[],
        "",
        None,
        false,
    )?;
    let stdout = id.stdout_str();
    let fields: Vec<&str> = stdout.lines().collect();
    if id.code == 0 && fields.len() == 3 {
        let top = PathBuf::from(fields[0]);
        let git_dir = PathBuf::from(fields[1]);
        let common = PathBuf::from(fields[2]);
        if git_dir == common {
            return Ok((top, common));
        }
    }
    let common_raw = lanes_git(
        &start_abs,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        caller_env,
        &[],
        "",
        None,
        true,
    )?
    .stdout_str();
    let common = realpath_lossy(Path::new(common_raw.trim()));
    let wt_out = lanes_git(
        &start_abs,
        &["worktree", "list", "--porcelain"],
        caller_env,
        &[],
        "",
        None,
        true,
    )?
    .stdout_str();
    let lines: Vec<&str> = wt_out.lines().collect();
    let first_ok = lines
        .first()
        .map(|l| l.starts_with("worktree "))
        .unwrap_or(false);
    let is_bare = lines
        .get(1..3)
        .map(|s| s.contains(&"bare"))
        .unwrap_or(false);
    if !first_ok || is_bare {
        return Err(lane_err(format!(
            "{} belongs to a repository without a main checkout",
            start_abs.display()
        )));
    }
    let top = PathBuf::from(&lines[0]["worktree ".len()..]);
    Ok((top, common))
}

fn checkout_identity(
    path: &Path,
    caller_env: &HashMap<String, String>,
) -> Option<(PathBuf, PathBuf)> {
    if !path.is_dir() {
        return None;
    }
    let out = lanes_git(
        path,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ],
        caller_env,
        &[],
        "",
        None,
        false,
    )
    .ok()?;
    if out.code != 0 {
        return None;
    }
    let s = out.stdout_str();
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() != 2 {
        return None;
    }
    Some((PathBuf::from(lines[0]), realpath_lossy(Path::new(lines[1]))))
}

fn trunk_ref(top: &Path, caller_env: &HashMap<String, String>) -> ProjectResult<String> {
    let out = lanes_git(
        top,
        &["symbolic-ref", "-q", "HEAD"],
        caller_env,
        &[],
        "",
        None,
        false,
    )?;
    let r = out.stdout_str().trim().to_owned();
    if !r.starts_with("refs/heads/") {
        return Err(lane_err(format!(
            "the main checkout {} has no branch checked out",
            top.display()
        )));
    }
    Ok(r)
}

pub fn branch_tip(top: &Path, branch: &str, caller_env: &HashMap<String, String>) -> String {
    let r = format!("refs/heads/{branch}");
    lanes_git(
        top,
        &["rev-parse", "--verify", "--quiet", &r],
        caller_env,
        &[],
        "",
        None,
        false,
    )
    .map(|o| o.stdout_str().trim().to_owned())
    .unwrap_or_default()
}

fn reflog_trees(
    cwd: &Path,
    git_ref: &str,
    caller_env: &HashMap<String, String>,
) -> Map<String, Value> {
    let Ok(out) = lanes_git(
        cwd,
        &["reflog", "show", "--format=%H %T", git_ref],
        caller_env,
        &[],
        "",
        None,
        false,
    ) else {
        return Map::new();
    };
    if out.code != 0 {
        return Map::new();
    }
    lanes_parse_reflog_trees(&out.stdout_str())
}

fn replayed_tree_inner(
    cwd: &Path,
    git_ref: &str,
    tree: &str,
    caller_env: &HashMap<String, String>,
) -> Option<String> {
    reflog_trees(cwd, git_ref, caller_env)
        .get(tree)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn replayed_checkpoint_inner(
    cwd: &Path,
    branch: &str,
    tree: &str,
    caller_env: &HashMap<String, String>,
) -> Option<String> {
    replayed_tree_inner(cwd, &format!("refs/heads/{branch}"), tree, caller_env)
        .or_else(|| replayed_tree_inner(cwd, "HEAD", tree, caller_env))
}

fn is_lane_path(path: &Path, lane_parents: &[String]) -> bool {
    let real = realpath_lossy(path);
    let Some(parent) = real.parent() else {
        return false;
    };
    let parent_str = parent.to_string_lossy();
    lane_parents.iter().any(|p| p == parent_str.as_ref())
}

/// Unified per-repository in-process mutex shared across every worktree admin
/// caller (`git_lanes_engine`, `coordination_runtime`, `swarm_native`,
/// `dispatch_effects`) so `.git/worktrees` and ref updates serialize cleanly
/// across concurrent Swarm and Coordinator fan-outs while working-tree
/// checkouts and dependency bridging run unlocked in parallel.
pub fn repo_admin_lock(project_path: &Path) -> std::sync::Arc<std::sync::Mutex<()>> {
    use std::sync::{Arc, Mutex, OnceLock};
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let canonical =
        std::fs::canonicalize(project_path).unwrap_or_else(|_| project_path.to_path_buf());
    let mut map = LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    Arc::clone(
        map.entry(canonical)
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

/// Unified worktree dependency bridging (`node_modules`, `.venv`, `.pnpm-store`)
/// shared across all worktree creation paths (`git_lanes_engine`,
/// `coordination_runtime`, and `dispatch_effects`).
pub fn bridge_worktree_dependencies(top: &Path, checkout: &Path) {
    let caller_env: HashMap<String, String> = std::env::vars().collect();
    bridge_deps(top, checkout, &caller_env);
}

/// Shared cross-worktree compiler & package cache environment variables.
///
/// Auto-detects `sccache` on `PATH` for `RUSTC_WRAPPER=sccache` and anchors
/// `CARGO_HOME`, `UV_CACHE_DIR`, `PNPM_STORE_DIR`, and `GOMODCACHE` to stable
/// host cache paths so parallel worktree workers share warm compilation &
/// dependency caches instead of cold-rebuilding per lane. Never overrides an
/// environment variable already explicitly set by the caller.
pub fn shared_build_cache_env() -> Vec<(String, String)> {
    let mut out = Vec::new();
    if std::env::var_os("RUSTC_WRAPPER").is_none() {
        if let Some(sccache) = find_executable_on_path("sccache") {
            out.push((
                "RUSTC_WRAPPER".to_owned(),
                sccache.to_string_lossy().into_owned(),
            ));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(&home);
        let cache_root = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_path.join(".cache"));
        let defaults = [
            ("CARGO_HOME", home_path.join(".cargo")),
            ("UV_CACHE_DIR", cache_root.join("uv")),
            ("PNPM_STORE_DIR", cache_root.join("pnpm-store")),
            ("GOMODCACHE", home_path.join("go").join("pkg").join("mod")),
        ];
        for (key, path) in defaults {
            if std::env::var_os(key).is_none() {
                out.push((key.to_owned(), path.to_string_lossy().into_owned()));
            }
        }
    }
    out
}

fn find_executable_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn bridge_deps(top: &Path, checkout: &Path, caller_env: &HashMap<String, String>) {
    let mut candidates: Vec<(&str, PathBuf, PathBuf)> = Vec::new();
    for name in BRIDGED_DEPENDENCIES {
        let source = top.join(name);
        let target = checkout.join(name);
        if source.exists() && fs::symlink_metadata(&target).is_err() {
            candidates.push((name, source, target));
        }
    }
    if candidates.is_empty() {
        return;
    }
    let mut stdin_buf = String::new();
    for (name, _, _) in &candidates {
        stdin_buf.push_str(name);
        stdin_buf.push('\0');
    }
    if let Ok(out) = lanes_git(
        checkout,
        &["check-ignore", "--no-index", "-z", "--stdin"],
        caller_env,
        &[],
        "",
        Some(stdin_buf.as_bytes()),
        false,
    ) {
        if out.code == 0 {
            let stdout = out.stdout_str();
            let ignored: HashSet<&str> = stdout.split('\0').filter(|s| !s.is_empty()).collect();
            for (name, source, target) in candidates {
                if ignored.contains(name) {
                    let _ = crate::fs_compat::symlink_auto(&source, &target);
                }
            }
        }
    }
}

fn move_checkout_rust(
    old: &Path,
    new_path: &Path,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<bool> {
    let res = ln_move_checkout(&old.to_string_lossy(), &new_path.to_string_lossy())?;
    let status = res.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "need_git_move" {
        let old_s = old.to_string_lossy().into_owned();
        let new_s = new_path.to_string_lossy().into_owned();
        lanes_git(
            old,
            &["worktree", "move", &old_s, &new_s],
            caller_env,
            &[],
            "",
            None,
            true,
        )?;
        return Ok(true);
    }
    Ok(status == "moved")
}

fn spare_paths(root: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut spares: Vec<PathBuf> = rd
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(SPARE_PREFIX))
        })
        .map(|entry| entry.path())
        .collect();
    spares.sort();
    spares
}

fn take_spare_rust(
    spares: Vec<PathBuf>,
    target: &Path,
    caller_env: &HashMap<String, String>,
) -> bool {
    for spare in spares {
        let moved = match move_checkout_rust(&spare, target, caller_env) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if moved {
            if let Ok(chk) = lanes_git(
                target,
                &["rev-parse", "--git-dir"],
                caller_env,
                &[],
                "",
                None,
                false,
            ) {
                if chk.code == 0 {
                    return true;
                }
            }
        }
        let _ = fs::remove_dir_all(target);
    }
    false
}

/// Read the managed-folder manifest.
///
/// The manifest records which paths ToFu owns in a repository whose contents it
/// manages, so a damaged copy must never be read as "no paths are managed". A
/// damaged manifest is quarantined as `tofu-managed.json.corrupt-<ts>` with one
/// structured diagnostic and served from the last known good copy; only when
/// that copy is missing too does the folder fall back to "unmanaged", which is
/// exactly its state before the first adoption.
fn read_managed_manifest(common_dir: &Path) -> Option<Value> {
    let path = common_dir.join("tofu-managed.json");
    let loaded = crate::state_file::load_document(
        &path,
        "managed-folder-manifest",
        |bytes| {
            let val: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
            if validate_manifest(&val) {
                Ok(val)
            } else {
                Err("the managed-folder manifest has an unknown shape".into())
            }
        },
        || Value::Null,
    )
    .ok()?;
    if let Some(recovery) = loaded.recovery {
        eprintln!(
            "tofu: recovered the managed-folder manifest from {} at {} ({})",
            recovery.restored.as_str(),
            recovery.store.display(),
            recovery.detail
        );
    }
    if loaded.value.is_null() {
        None
    } else {
        Some(loaded.value)
    }
}

fn unversioned_paths_rust(
    checkout: &Path,
    caller_env: &HashMap<String, String>,
    extra_env: &[(&str, &str)],
) -> ProjectResult<Vec<String>> {
    let common_raw = lanes_git(
        checkout,
        &["rev-parse", "--git-common-dir"],
        caller_env,
        extra_env,
        "",
        None,
        true,
    )?
    .stdout_str();
    let common_p = PathBuf::from(common_raw.trim());
    let common = if common_p.is_absolute() {
        common_p
    } else {
        checkout.join(common_p)
    };
    let Some(manifest) = read_managed_manifest(&common) else {
        let mut names = Vec::new();
        if let Ok(rd) = fs::read_dir(checkout) {
            for ent in rd.flatten() {
                if let Some(n) = ent.file_name().to_str() {
                    if n.starts_with(".tofu") {
                        names.push(n.to_owned());
                    }
                }
            }
        }
        names.sort();
        return Ok(names);
    };
    let untracked_raw = lanes_git(
        checkout,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        caller_env,
        extra_env,
        "",
        None,
        true,
    )?
    .stdout_str();
    let untracked: Vec<String> = untracked_raw
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let tracked_raw = lanes_git(
        checkout,
        &["ls-files", "-z"],
        caller_env,
        extra_env,
        "",
        None,
        true,
    )?
    .stdout_str();
    let tracked: Vec<String> = tracked_raw
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let (large_bytes, bulk_files) = match manifest.get("policy").and_then(Value::as_object) {
        Some(p) => (
            p.get("largeFileBytes")
                .and_then(Value::as_u64)
                .unwrap_or(LARGE_FILE_BYTES),
            p.get("bulkDirectoryFiles")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(BULK_DIRECTORY_FILES),
        ),
        None => (LARGE_FILE_BYTES, BULK_DIRECTORY_FILES),
    };
    let manifests: HashSet<String> = PROJECT_MANIFESTS.iter().map(|s| (*s).to_owned()).collect();
    let plan = plan_content(
        &checkout.to_string_lossy(),
        &untracked,
        &tracked,
        large_bytes,
        bulk_files,
        None,
        &manifests,
    );
    let mut combined = Vec::new();
    if let Some(shared) = plan.get("shared").and_then(Value::as_object) {
        combined.extend(shared.keys().cloned());
    }
    if let Some(skipped) = plan.get("skipped").and_then(Value::as_array) {
        for v in skipped {
            if let Some(s) = v.as_str() {
                combined.push(s.to_owned());
            }
        }
    }
    Ok(outermost(&combined))
}

pub fn lanes_capture_working_tree(
    checkout: &str,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    capture_working_tree(checkout, caller_env, None)
}

pub(crate) fn capture_managed_input(
    checkout: &str,
    caller_env: &HashMap<String, String>,
    manifest: &mut Value,
) -> ProjectResult<Value> {
    capture_working_tree(checkout, caller_env, Some(manifest))
}

fn capture_working_tree(
    checkout: &str,
    caller_env: &HashMap<String, String>,
    manifest: Option<&mut Value>,
) -> ProjectResult<Value> {
    let checkout_p = Path::new(checkout);
    let (head, index_p) = if manifest.is_some() {
        let head = lanes_git(
            checkout_p,
            &["rev-parse", "HEAD"],
            caller_env,
            &[],
            "",
            None,
            true,
        )?
        .stdout_str()
        .trim()
        .to_owned();
        (head, None)
    } else {
        let out = lanes_git(
            checkout_p,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "index",
                "HEAD",
            ],
            caller_env,
            &[],
            "",
            None,
            true,
        )?
        .stdout_str();
        let mut lines = out.lines();
        if let (Some(idx_line), Some(head_line), None) = (lines.next(), lines.next(), lines.next())
        {
            (
                head_line.trim().to_owned(),
                Some(PathBuf::from(idx_line.trim())),
            )
        } else {
            let head = lanes_git(
                checkout_p,
                &["rev-parse", "HEAD"],
                caller_env,
                &[],
                "",
                None,
                true,
            )?
            .stdout_str()
            .trim()
            .to_owned();
            let index_s = lanes_git(
                checkout_p,
                &["rev-parse", "--path-format=absolute", "--git-path", "index"],
                caller_env,
                &[],
                "",
                None,
                true,
            )?
            .stdout_str()
            .trim()
            .to_owned();
            (head, Some(PathBuf::from(index_s)))
        }
    };

    let tmp = TempDirGuard::new("lane-wip-")?;
    let private = tmp.path().join("index");
    let priv_str = private.to_string_lossy().into_owned();
    let extra = [("GIT_INDEX_FILE", priv_str.as_str())];
    let mut needs_flag_clear = false;
    if manifest.is_some() {
        lanes_git(
            checkout_p,
            &["read-tree", &head],
            caller_env,
            &extra,
            "",
            None,
            true,
        )?;
    } else if let Some(index_p) = index_p.as_ref().filter(|p| p.exists()) {
        fs::copy(index_p, &private)
            .map_err(|e| ProjectError::os(format!("cannot copy git index: {e}")))?;
        if let Ok(meta) = fs::metadata(index_p) {
            if let Ok(mtime) = meta.modified() {
                if let Ok(f) = fs::OpenOptions::new().write(true).open(&private) {
                    let _ = f.set_modified(mtime);
                }
            }
        }
        needs_flag_clear = true;
    }
    if needs_flag_clear {
        let entries_raw = lanes_git(
            checkout_p,
            &["ls-files", "-v", "-z"],
            caller_env,
            &extra,
            "",
            None,
            true,
        )?
        .stdout_str();
        let mut flagged = Vec::new();
        for entry in entries_raw.split('\0') {
            if entry.len() >= 2 {
                let first = entry.as_bytes()[0] as char;
                if first.is_ascii_lowercase() || first == 'S' {
                    flagged.push(&entry[2..]);
                }
            }
        }
        if !flagged.is_empty() {
            let mut stdin_buf = flagged.join("\0");
            stdin_buf.push('\0');
            for flag in ["--no-assume-unchanged", "--no-skip-worktree"] {
                lanes_git(
                    checkout_p,
                    &["update-index", flag, "-z", "--stdin"],
                    caller_env,
                    &extra,
                    "",
                    Some(stdin_buf.as_bytes()),
                    true,
                )?;
            }
        }
    }
    if let Some(manifest) = manifest {
        integration::stage_managed_input(checkout_p, caller_env, &extra, manifest)?;
    } else {
        let unversioned = unversioned_paths_rust(checkout_p, caller_env, &extra)?;
        let excludes_txt = excludes_file_text(&unversioned, &[]);
        let excludes_path_str = if let Some(txt) = excludes_txt {
            let ep = tmp.path().join("exclude");
            fs::write(&ep, txt.as_bytes())
                .map_err(|e| ProjectError::os(format!("cannot write excludes file: {e}")))?;
            ep.to_string_lossy().into_owned()
        } else {
            String::new()
        };
        lanes_git(
            checkout_p,
            &["add", "-A"],
            caller_env,
            &extra,
            &excludes_path_str,
            None,
            true,
        )?;
    }
    let tree = lanes_git(
        checkout_p,
        &["write-tree"],
        caller_env,
        &extra,
        "",
        None,
        true,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    Ok(json!({"head": head, "tree": tree}))
}

pub fn lanes_repository(path: &str, caller_env: &HashMap<String, String>) -> ProjectResult<Value> {
    let (top, common) = resolve_repository(Path::new(path), caller_env)?;
    Ok(json!({
        "top": top.to_string_lossy(),
        "common": common.to_string_lossy(),
    }))
}

pub fn lanes_bound_task_checkout(
    cwd: &str,
    virtual_env: Option<&str>,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let Some(here) = checkout_identity(Path::new(cwd), caller_env) else {
        return Ok(Value::Null);
    };
    let mut candidates = vec![here.clone()];
    if let Some(venv) = virtual_env.filter(|s| !s.is_empty()) {
        if let Some(parent) = Path::new(venv).parent() {
            if let Some(act) = checkout_identity(parent, caller_env) {
                if act.1 == here.1 {
                    candidates.push(act);
                }
            }
        }
    }
    for (top, _) in candidates {
        let owner = top
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let owner_ok = owner.len() >= 2
            && owner.starts_with('u')
            && owner[1..].bytes().all(|b| b.is_ascii_digit());
        if !owner_ok {
            continue;
        }
        let Some(name) = top.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let ref_name = format!("{TASK_INPUT_REF_PREFIX}{owner}/{name}");
        if let Ok(out) = lanes_git(
            &top,
            &["rev-parse", "--verify", "--quiet", &ref_name],
            caller_env,
            &[],
            "",
            None,
            false,
        ) {
            if out.code == 0 {
                return Ok(Value::String(top.to_string_lossy().into_owned()));
            }
        }
    }
    Ok(Value::Null)
}

pub fn lanes_checkouts(top: &str, caller_env: &HashMap<String, String>) -> ProjectResult<Value> {
    let out = lanes_git(
        Path::new(top),
        &["worktree", "list", "--porcelain"],
        caller_env,
        &[],
        "",
        None,
        true,
    )?;
    Ok(Value::Array(lanes_parse_checkouts(&out.stdout_str())))
}

pub fn lanes_is_checkpoint_commit(
    cwd: &str,
    revision: &str,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<bool> {
    let out = lanes_git(
        Path::new(cwd),
        &["log", "-1", "--format=%B", revision],
        caller_env,
        &[],
        "",
        None,
        false,
    )?;
    if out.code != 0 {
        return Ok(false);
    }
    Ok(lanes_is_checkpoint_body(
        &out.stdout_str(),
        CHECKPOINT_TRAILER,
    ))
}

pub fn lanes_replayed_tree(
    cwd: &str,
    git_ref: &str,
    tree: &str,
    caller_env: &HashMap<String, String>,
) -> Option<String> {
    replayed_tree_inner(Path::new(cwd), git_ref, tree, caller_env)
}

pub fn lanes_create(
    top: &str,
    branch: &str,
    base: Option<&str>,
    lane_root_str: &str,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    lanes_create_with_admin_lock(top, branch, base, lane_root_str, caller_env, || ())
}

/// Resolve the default start and prove HEAD is attached in one read. Fall
/// back to the separate Git queries for ambiguous, unborn or detached HEADs
/// so they retain the same branch requirement and diagnostics.
fn lane_start_commit(
    top: &Path,
    base: Option<&str>,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<String> {
    let base_ref = match base.filter(|s| !s.is_empty()) {
        Some(b) => b.to_owned(),
        None => {
            let result = lanes_git(
                top,
                &[
                    "rev-parse",
                    "--revs-only",
                    "HEAD^{commit}",
                    "--symbolic-full-name",
                    "HEAD",
                    "--",
                ],
                caller_env,
                &[],
                "",
                None,
                false,
            )?;
            if result.code == 0 && result.stderr.is_empty() {
                let stdout = result.stdout_str();
                let mut lines = stdout.lines();
                if let (Some(oid), Some(reference), None) =
                    (lines.next(), lines.next(), lines.next())
                {
                    if reference.starts_with("refs/heads/")
                        && !oid.is_empty()
                        && oid.bytes().all(|c| c.is_ascii_hexdigit())
                    {
                        return Ok(oid.to_owned());
                    }
                }
            }
            trunk_ref(top, caller_env)?
        }
    };
    let start_spec = format!("{base_ref}^{{commit}}");
    Ok(lanes_git(
        top,
        &["rev-parse", "--verify", &start_spec],
        caller_env,
        &[],
        "",
        None,
        true,
    )?
    .stdout_str()
    .trim()
    .to_owned())
}

/// Create a linked worktree while holding the caller-supplied repository admin
/// lock ONLY around shared `.git/worktrees` and ref registration. Working-tree
/// checkout (`git reset --hard`) and dependency symlinking execute outside the
/// lock so parallel DAG wave workers populate their checkouts concurrently.
pub fn lanes_create_with_admin_lock<F, G>(
    top: &str,
    branch: &str,
    base: Option<&str>,
    lane_root_str: &str,
    caller_env: &HashMap<String, String>,
    lock_admin: F,
) -> ProjectResult<Value>
where
    F: FnMut() -> G,
{
    create_lane(
        top,
        branch,
        base,
        LaneRoot::RepositoryPool(lane_root_str),
        caller_env,
        lock_admin,
    )
}

/// Workers share an owner directory across repositories. Only a repository's
/// dedicated lane pool has authority to move or repurpose existing checkouts.
pub fn create_worker_lane(
    top: &str,
    branch: &str,
    base: Option<&str>,
    owner_root: &str,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let lock = repo_admin_lock(Path::new(top));
    create_lane(
        top,
        branch,
        base,
        LaneRoot::Workers(owner_root),
        caller_env,
        || lock.lock().unwrap_or_else(|poison| poison.into_inner()),
    )
}

enum LaneRoot<'a> {
    RepositoryPool(&'a str),
    Workers(&'a str),
}

fn require_worker_root(root: &Path) -> ProjectResult<()> {
    if !fs::symlink_metadata(root).is_ok_and(|meta| meta.is_dir()) {
        return Err(lane_err("Worker root is missing or linked"));
    }
    Ok(())
}

// Repository locks are independent across projects. Reserve the name
// atomically, treating every occupied path (even a dangling link) as taken.
fn reserve_worker_path(root: &Path, slug: &str) -> ProjectResult<PathBuf> {
    require_worker_root(root)?;
    let mut target = root.join(slug);
    let mut suffix = 1usize;
    loop {
        match fs::create_dir(&target) {
            Ok(()) => return Ok(target),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                suffix += 1;
                target = root.join(format!("{slug}-{suffix}"));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Git can create a ref before noticing that another worktree's unborn
/// HEAD already claims it. Check names before reserving a worker path.
/// Git still enforces exclusive creation under the repository lock.
fn check_worker_branch(
    top: &Path,
    branch: &str,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<()> {
    let reference = format!("refs/heads/{branch}");
    let claimed = match crate::workspace_meta::wt_branch_claimed(top, &reference) {
        Some(claimed) => claimed,
        None => {
            let snapshot = lanes_git(
                top,
                &["worktree", "list", "--porcelain", "-z"],
                caller_env,
                &[],
                "",
                None,
                true,
            )?;
            snapshot
                .stdout_str()
                .split('\0')
                .any(|record| record.strip_prefix("branch ") == Some(reference.as_str()))
        }
    };
    if claimed {
        return Err(ProjectError::workspace_busy(format!(
            "branch {branch} already exists or is reserved by a worktree"
        )));
    }
    Ok(())
}

fn create_lane<F, G>(
    top: &str,
    branch: &str,
    base: Option<&str>,
    root: LaneRoot<'_>,
    caller_env: &HashMap<String, String>,
    mut lock_admin: F,
) -> ProjectResult<Value>
where
    F: FnMut() -> G,
{
    let top_p = Path::new(top);
    // Git validates every branch again at registration. Only skip the
    // separate preflight for the restricted names generated by workers.
    let simple_worker = matches!(branch.split_once('/'), Some(("swarm" | "dag", rest))
        if rest.split('/').all(|part| !part.is_empty()
            && part.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))));
    if !simple_worker {
        lanes_git(
            top_p,
            &["check-ref-format", "--branch", branch],
            caller_env,
            &[],
            "",
            None,
            true,
        )?;
    }
    let start = lane_start_commit(top_p, base, caller_env)?;
    if matches!(root, LaneRoot::Workers(_)) {
        check_worker_branch(top_p, branch, caller_env)?;
    }
    let root_p = match root {
        LaneRoot::RepositoryPool(path) | LaneRoot::Workers(path) => Path::new(path),
    };
    fs::create_dir_all(root_p)
        .map_err(|e| ProjectError::os(format!("cannot create lane root: {e}")))?;
    // Git derives the registration ID from the basename. A branch-based
    // path can still be registered after a move, and Git can create the
    // branch before refusing that path. Keep branch identity independent
    // of the worker directory, including across distinct owner roots.
    let slug = match root {
        LaneRoot::Workers(_) => format!("worker-{}", unique_hex_12()),
        LaneRoot::RepositoryPool(_) => lanes_branch_slug(branch),
    };

    let duplicate = || {
        lane_err(format!(
            "branch {branch} already exists; continue it with `tofu-project-cli lanes-restore {branch}` or choose another name"
        ))
    };
    // A fresh worktree's -b checks the ref atomically. Only the spare path
    // needs an advance check before moving an existing checkout.
    let (target, recycled) = {
        let _admin = lock_admin();
        let (target, recycled) = match root {
            LaneRoot::Workers(_) => (reserve_worker_path(root_p, &slug)?, false),
            LaneRoot::RepositoryPool(path) => {
                let spares = spare_paths(root_p);
                if !spares.is_empty() && !branch_tip(top_p, branch, caller_env).is_empty() {
                    return Err(duplicate());
                }
                let target = PathBuf::from(ln_free_path(path, &slug));
                let recycled = take_spare_rust(spares, &target, caller_env);
                (target, recycled)
            }
        };
        if recycled {
            lanes_git(
                top_p,
                &["branch", branch, &start],
                caller_env,
                &[],
                "",
                None,
                true,
            )?;
            let full_ref = format!("refs/heads/{branch}");
            lanes_git(
                &target,
                &["symbolic-ref", "HEAD", &full_ref],
                caller_env,
                &[],
                "",
                None,
                true,
            )?;
        } else {
            let target_s = target.to_string_lossy().into_owned();
            if let Err(error) = lanes_git(
                top_p,
                &[
                    "worktree",
                    "add",
                    "--no-checkout",
                    "-q",
                    "-b",
                    branch,
                    &target_s,
                    &start,
                ],
                caller_env,
                &[],
                "",
                None,
                true,
            ) {
                if matches!(root, LaneRoot::Workers(_)) {
                    // Release only our empty reservation. Never recurse into a
                    // checkout or delete a ref after a failed registration.
                    let _ = fs::remove_dir(&target);
                }
                drop(_admin);
                return Err(if branch_tip(top_p, branch, caller_env).is_empty() {
                    error
                } else {
                    duplicate()
                });
            }
        }
        (target, recycled)
    };

    // Private checkout population and dependency bridging run unlocked.
    lanes_git(
        &target,
        &["reset", "--hard", "-q", &start],
        caller_env,
        &[],
        "",
        None,
        true,
    )?;
    bridge_deps(top_p, &target, caller_env);
    Ok(json!({
        "path": target.to_string_lossy(),
        "recycled": recycled,
        "head": start,
    }))
}

pub fn lanes_restore(
    top: &str,
    branch: &str,
    lane_root_str: &str,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let wt_out = lanes_git(
        top_p,
        &["worktree", "list", "--porcelain"],
        caller_env,
        &[],
        "",
        None,
        true,
    )?
    .stdout_str();
    for item in lanes_parse_checkouts(&wt_out) {
        if item.get("branch").and_then(Value::as_str) == Some(branch) {
            return Ok(json!({
                "path": item.get("path").and_then(Value::as_str).unwrap_or(""),
                "outcome": "its checkout already exists",
            }));
        }
    }
    let wip_ref = format!("{WIP_REF_PREFIX}{branch}");
    let wip = lanes_git(
        top_p,
        &["rev-parse", "--verify", "--quiet", &wip_ref],
        caller_env,
        &[],
        "",
        None,
        false,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    let mut tip = branch_tip(top_p, branch, caller_env);
    let mut recovered = false;
    if tip.is_empty() {
        if wip.is_empty() {
            return Err(lane_err(format!("branch {branch} does not exist")));
        }
        let parent_spec = format!("{wip}^");
        let parent = lanes_git(
            top_p,
            &["rev-parse", "-q", "--verify", &parent_spec],
            caller_env,
            &[],
            "",
            None,
            false,
        )?
        .stdout_str()
        .trim()
        .to_owned();
        if parent.is_empty() {
            let short = truncate_chars(&wip, 12);
            return Err(lane_err(format!(
                "saved work {short} for {branch} has no parent commit"
            )));
        }
        lanes_git(
            top_p,
            &["branch", "--quiet", branch, &parent],
            caller_env,
            &[],
            "",
            None,
            true,
        )?;
        tip = parent;
        recovered = true;
    }
    let root_p = Path::new(lane_root_str);
    fs::create_dir_all(root_p)
        .map_err(|e| ProjectError::os(format!("cannot create lane root: {e}")))?;
    let slug = lanes_branch_slug(branch);
    let target = PathBuf::from(ln_free_path(lane_root_str, &slug));
    if take_spare_rust(spare_paths(root_p), &target, caller_env) {
        lanes_git(
            &target,
            &["checkout", "-q", branch],
            caller_env,
            &[],
            "",
            None,
            true,
        )?;
    } else {
        let target_s = target.to_string_lossy().into_owned();
        lanes_git(
            top_p,
            &["worktree", "add", "-q", &target_s, branch],
            caller_env,
            &[],
            "",
            None,
            true,
        )?;
    }
    bridge_deps(top_p, &target, caller_env);
    if wip.is_empty() {
        let res = ln_restore_status_message("", recovered, false, None);
        return Ok(json!({
            "path": target.to_string_lossy(),
            "outcome": res.get("message").and_then(Value::as_str).unwrap_or(""),
        }));
    }
    let wip_parent = lanes_git(
        top_p,
        &["rev-parse", &format!("{wip}^")],
        caller_env,
        &[],
        "",
        None,
        true,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    let matches_tip = wip_parent == tip;
    let replayed = if matches_tip {
        let wip_tree = lanes_git(
            top_p,
            &["rev-parse", &format!("{wip}^{{tree}}")],
            caller_env,
            &[],
            "",
            None,
            true,
        )?
        .stdout_str()
        .trim()
        .to_owned();
        replayed_checkpoint_inner(&target, branch, &wip_tree, caller_env)
    } else {
        None
    };
    let res = ln_restore_status_message(&wip, recovered, matches_tip, replayed.as_deref());
    if res.get("apply").and_then(Value::as_bool).unwrap_or(false) {
        lanes_git(
            &target,
            &["read-tree", "-m", "-u", "HEAD", &wip],
            caller_env,
            &[],
            "",
            None,
            true,
        )?;
        lanes_git(&target, &["reset", "-q"], caller_env, &[], "", None, true)?;
    }
    Ok(json!({
        "path": target.to_string_lossy(),
        "outcome": res.get("message").and_then(Value::as_str).unwrap_or(""),
    }))
}

pub fn lanes_save_wip(
    checkout: &str,
    captured: Option<(&str, &str)>,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let cp = Path::new(checkout);
    let branch = lanes_git(
        cp,
        &["symbolic-ref", "-q", "--short", "HEAD"],
        caller_env,
        &[],
        "",
        None,
        false,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    if branch.is_empty() {
        return Ok(Value::Null);
    }
    let (head, tree) = match captured {
        Some((h, t)) => (h.to_owned(), t.to_owned()),
        None => {
            let cap = lanes_capture_working_tree(checkout, caller_env)?;
            (
                cap["head"].as_str().unwrap_or("").to_owned(),
                cap["tree"].as_str().unwrap_or("").to_owned(),
            )
        }
    };
    let ref_name = format!("{WIP_REF_PREFIX}{branch}");
    let head_tree = lanes_git(
        cp,
        &["rev-parse", "HEAD^{tree}"],
        caller_env,
        &[],
        "",
        None,
        true,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    if tree == head_tree {
        let _ = lanes_git(
            cp,
            &["update-ref", "-d", &ref_name],
            caller_env,
            &[],
            "",
            None,
            false,
        );
        return Ok(Value::Null);
    }
    if let Some(replayed) = replayed_checkpoint_inner(cp, &branch, &tree, caller_env) {
        return Err(stale_err(&replayed, &branch));
    }
    let parent_spec = format!("{ref_name}^");
    let tree_spec = format!("{ref_name}^{{tree}}");
    let existing_check = lanes_git(
        cp,
        &["rev-parse", "--quiet", &ref_name, &parent_spec, &tree_spec],
        caller_env,
        &[],
        "",
        None,
        false,
    )?;
    if existing_check.code == 0 {
        let stdout = existing_check.stdout_str();
        let mut lines = stdout.lines();
        if let (Some(existing), Some(ep), Some(et), None) =
            (lines.next(), lines.next(), lines.next(), lines.next())
        {
            if ep.trim() == head && et.trim() == tree {
                return Ok(Value::String(existing.trim().to_owned()));
            }
        }
    }
    let msg = format!("Uncommitted work of lane {branch}");
    let commit = lanes_git(
        cp,
        &["commit-tree", &tree, "-p", &head, "-m", &msg],
        caller_env,
        &[],
        "",
        None,
        true,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    lanes_git(
        cp,
        &["update-ref", &ref_name, &commit],
        caller_env,
        &[],
        "",
        None,
        true,
    )?;
    Ok(Value::String(commit))
}

pub fn lanes_commit_checkpoint(
    checkout: &str,
    captured: Option<(&str, &str)>,
    message: &str,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let cp = Path::new(checkout);
    let branch = lanes_git(
        cp,
        &["symbolic-ref", "-q", "--short", "HEAD"],
        caller_env,
        &[],
        "",
        None,
        false,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    if branch.is_empty() {
        return Ok(Value::Null);
    }
    let (busy_res, unmerged_res) = std::thread::scope(|s| {
        let h_busy = s.spawn(|| operations_in_progress_rust(cp, caller_env));
        let unmerged = unmerged_rust(cp, caller_env);
        let busy = h_busy
            .join()
            .unwrap_or_else(|_| Err(lane_err("operations_in_progress worker panicked")));
        (busy, unmerged)
    });
    let busy = busy_res?;
    if !busy.is_empty() {
        return Err(lane_err(format!(
            "the lane has an operation in progress ({})",
            busy.join(", ")
        )));
    }
    if unmerged_res? {
        return Err(lane_err("the lane has unresolved merge conflicts"));
    }
    let (head, tree) = match captured {
        Some((h, t)) => (h.to_owned(), t.to_owned()),
        None => {
            let cap = lanes_capture_working_tree(checkout, caller_env)?;
            (
                cap["head"].as_str().unwrap_or("").to_owned(),
                cap["tree"].as_str().unwrap_or("").to_owned(),
            )
        }
    };
    let ref_name = format!("{WIP_REF_PREFIX}{branch}");
    let head_tree = lanes_git(
        cp,
        &["rev-parse", "HEAD^{tree}"],
        caller_env,
        &[],
        "",
        None,
        true,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    if tree == head_tree {
        let _ = lanes_git(
            cp,
            &["update-ref", "-d", &ref_name],
            caller_env,
            &[],
            "",
            None,
            false,
        );
        return Ok(Value::String(head));
    }
    if let Some(replayed) = replayed_checkpoint_inner(cp, &branch, &tree, caller_env) {
        return Err(stale_err(&replayed, &branch));
    }
    let subject = if message.is_empty() {
        format!("Lane checkpoint: {branch}")
    } else {
        message.to_owned()
    };
    let full_msg = format!("{subject}\n\n{CHECKPOINT_TRAILER} {branch}");
    let commit = lanes_git(
        cp,
        &["commit-tree", &tree, "-p", &head, "-m", &full_msg],
        caller_env,
        &[],
        "",
        None,
        true,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    let head_ref = format!("refs/heads/{branch}");
    lanes_git(
        cp,
        &["update-ref", &head_ref, &commit, &head],
        caller_env,
        &[],
        "",
        None,
        true,
    )?;
    lanes_git(cp, &["read-tree", "HEAD"], caller_env, &[], "", None, true)?;
    let _ = lanes_git(
        cp,
        &["update-ref", "-d", &ref_name],
        caller_env,
        &[],
        "",
        None,
        false,
    );
    Ok(Value::String(commit))
}

pub fn lanes_sync_with_trunk(
    checkout: &str,
    top: &str,
    lane_parents: &[String],
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let cp = Path::new(checkout);
    if !is_lane_path(cp, lane_parents) {
        return Ok(json!({"status": "not-a-lane"}));
    }
    let branch = lanes_git(
        cp,
        &["symbolic-ref", "-q", "--short", "HEAD"],
        caller_env,
        &[],
        "",
        None,
        false,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    if branch.is_empty() {
        return Ok(json!({"status": "detached"}));
    }
    let busy = operations_in_progress_rust(cp, caller_env)?;
    if !busy.is_empty() {
        return Ok(json!({
            "status": "busy",
            "detail": format!("operation in progress: {}", busy.join(", ")),
        }));
    }
    if unmerged_rust(cp, caller_env)? {
        return Ok(json!({
            "status": "busy",
            "detail": "unresolved merge conflicts",
        }));
    }
    let head = lanes_git(cp, &["rev-parse", "HEAD"], caller_env, &[], "", None, true)?
        .stdout_str()
        .trim()
        .to_owned();
    let top_p = Path::new(top);
    let tr = trunk_ref(top_p, caller_env)?;
    let trunk_tip = lanes_git(top_p, &["rev-parse", &tr], caller_env, &[], "", None, true)?
        .stdout_str()
        .trim()
        .to_owned();
    let anc = lanes_git(
        cp,
        &["merge-base", "--is-ancestor", &trunk_tip, &head],
        caller_env,
        &[],
        "",
        None,
        false,
    )?;
    if anc.code == 0 {
        return Ok(json!({"status": "up-to-date", "tip": head}));
    }
    let merged = lanes_git(
        cp,
        &["merge", "-q", "--no-edit", &trunk_tip],
        caller_env,
        &[],
        "",
        None,
        false,
    )?;
    if merged.code == 0 {
        let new_tip = lanes_git(cp, &["rev-parse", "HEAD"], caller_env, &[], "", None, true)?
            .stdout_str()
            .trim()
            .to_owned();
        return Ok(json!({"status": "merged", "tip": new_tip}));
    }
    let unm = lanes_git(
        cp,
        &["ls-files", "-u", "-z"],
        caller_env,
        &[],
        "",
        None,
        false,
    )?
    .stdout_str();
    let mut path_set: HashSet<String> = HashSet::new();
    for entry in unm.split('\0') {
        if let Some((_, p)) = entry.split_once('\t') {
            path_set.insert(p.to_owned());
        }
    }
    let mut paths: Vec<String> = path_set.into_iter().collect();
    paths.sort();
    let detail_raw = if !merged.stderr.is_empty() {
        merged.stderr_str()
    } else {
        merged.stdout_str()
    };
    let detail = truncate_chars(detail_raw.trim(), 400);
    let _ = lanes_git(cp, &["merge", "--abort"], caller_env, &[], "", None, false);
    Ok(json!({
        "status": "conflict",
        "tip": head,
        "paths": paths,
        "detail": detail,
    }))
}

fn has_any_spare(root: &Path) -> bool {
    let Ok(rd) = fs::read_dir(root) else {
        return false;
    };
    rd.flatten().any(|e| {
        e.file_name()
            .to_str()
            .map(|s| s.starts_with(SPARE_PREFIX))
            .unwrap_or(false)
    })
}

fn unique_hex_12() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(now.to_le_bytes());
    h.update(seq.to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    hex::encode(h.finalize())[..12].to_owned()
}

pub fn lanes_retire(
    top: &str,
    checkout: &str,
    tip: &str,
    lane_root_str: &str,
    has_free_space: bool,
    blocked_by_binding: bool,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<String> {
    let cp = Path::new(checkout);
    let status = lanes_git(
        cp,
        &["status", "--porcelain", "--untracked-files=normal"],
        caller_env,
        &[],
        "",
        None,
        false,
    )?;
    if status.code != 0 || !status.stdout_str().trim().is_empty() {
        return Ok("kept".to_owned());
    }
    if blocked_by_binding {
        return Ok("kept".to_owned());
    }
    let root_real = realpath_lossy(Path::new(lane_root_str));
    let checkout_real = realpath_lossy(cp);
    if checkout_real.parent() == Some(root_real.as_path())
        && has_free_space
        && !has_any_spare(&root_real)
    {
        lanes_git(
            cp,
            &["checkout", "-q", "--detach", tip],
            caller_env,
            &[],
            "",
            None,
            true,
        )?;
        let spare_path = root_real.join(format!("{SPARE_PREFIX}{}", unique_hex_12()));
        move_checkout_rust(cp, &spare_path, caller_env)?;
        return Ok("spare".to_owned());
    }
    let cp_s = cp.to_string_lossy().into_owned();
    lanes_git(
        Path::new(top),
        &["worktree", "remove", &cp_s],
        caller_env,
        &[],
        "",
        None,
        true,
    )?;
    Ok("removed".to_owned())
}

pub fn lanes_remove(
    top: &str,
    branch: &str,
    lane_root_str: &str,
    lane_parents: &[String],
    has_free_space: bool,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    lanes_remove_with_admin_lock(
        top,
        branch,
        lane_root_str,
        lane_parents,
        has_free_space,
        caller_env,
        || (),
    )
}

/// Remove a merged linked worktree while holding the caller-supplied repository
/// admin lock ONLY around worktree metadata pruning and branch deletion.
/// Slow status inspection and recursive directory deletion execute unlocked.
pub fn lanes_remove_with_admin_lock<F, G>(
    top: &str,
    branch: &str,
    lane_root_str: &str,
    lane_parents: &[String],
    has_free_space: bool,
    caller_env: &HashMap<String, String>,
    mut lock_admin: F,
) -> ProjectResult<Value>
where
    F: FnMut() -> G,
{
    let top_p = Path::new(top);
    let trunk = trunk_ref(top_p, caller_env)?;
    let tip = branch_tip(top_p, branch, caller_env);
    let checkout: Option<String> = if !tip.is_empty() {
        let wt_out = lanes_git(
            top_p,
            &["worktree", "list", "--porcelain"],
            caller_env,
            &[],
            "",
            None,
            true,
        )?
        .stdout_str();
        lanes_parse_checkouts(&wt_out).into_iter().find_map(|item| {
            if item.get("branch").and_then(Value::as_str) == Some(branch) {
                item.get("path").and_then(Value::as_str).map(str::to_owned)
            } else {
                None
            }
        })
    } else {
        None
    };
    let lane_ok = checkout
        .as_deref()
        .map(|p| is_lane_path(Path::new(p), lane_parents))
        .unwrap_or(false);
    let ahead: i64 = if lane_ok {
        let range = format!("{trunk}..{tip}");
        lanes_git(
            top_p,
            &["rev-list", "--count", &range],
            caller_env,
            &[],
            "",
            None,
            true,
        )?
        .stdout_str()
        .trim()
        .parse()
        .unwrap_or(0)
    } else {
        0
    };
    let saved = if lane_ok && ahead == 0 {
        let r = format!("{WIP_REF_PREFIX}{branch}");
        lanes_git(
            top_p,
            &["rev-parse", "--verify", "--quiet", &r],
            caller_env,
            &[],
            "",
            None,
            false,
        )?
        .stdout_str()
        .trim()
        .to_owned()
    } else {
        String::new()
    };
    ln_remove_precheck(
        branch,
        &trunk,
        &tip,
        checkout.as_deref(),
        lane_ok,
        ahead,
        &saved,
    )?;
    let checkout_str = checkout.as_deref().unwrap_or("");
    let cp = Path::new(checkout_str);
    // Check working-tree cleanliness outside the repository admin lock.
    let status = lanes_git(
        cp,
        &["status", "--porcelain", "--untracked-files=normal"],
        caller_env,
        &[],
        "",
        None,
        false,
    )?;
    if status.code != 0 || !status.stdout_str().trim().is_empty() {
        return Err(lane_err(format!(
            "lane {branch} has uncommitted or untracked files in {checkout_str}"
        )));
    }
    let root_real = realpath_lossy(Path::new(lane_root_str));
    let checkout_real = realpath_lossy(cp);

    // Short critical section: claim spare slot or rename directory aside,
    // prune `.git/worktrees` metadata, and delete the branch ref.
    let mut deferred_delete: Option<PathBuf> = None;
    let outcome = {
        let _admin = lock_admin();
        if checkout_real.parent() == Some(root_real.as_path())
            && has_free_space
            && !has_any_spare(&root_real)
        {
            lanes_git(
                cp,
                &["checkout", "-q", "--detach", &tip],
                caller_env,
                &[],
                "",
                None,
                true,
            )?;
            let spare_path = root_real.join(format!("{SPARE_PREFIX}{}", unique_hex_12()));
            move_checkout_rust(cp, &spare_path, caller_env)?;
            lanes_git(
                top_p,
                &["branch", "-q", "-d", branch],
                caller_env,
                &[],
                "",
                None,
                true,
            )?;
            "spare".to_owned()
        } else {
            let staged = cp
                .parent()
                .map(|parent| parent.join(format!(".tofu-removing-{}", unique_hex_12())))
                .filter(|staging| fs::rename(cp, staging).is_ok());
            if let Some(staging) = staged {
                deferred_delete = Some(staging);
                lanes_git(
                    top_p,
                    &["worktree", "prune"],
                    caller_env,
                    &[],
                    "",
                    None,
                    true,
                )?;
            } else {
                let cp_s = cp.to_string_lossy().into_owned();
                lanes_git(
                    top_p,
                    &["worktree", "remove", &cp_s],
                    caller_env,
                    &[],
                    "",
                    None,
                    true,
                )?;
            }
            lanes_git(
                top_p,
                &["branch", "-q", "-d", branch],
                caller_env,
                &[],
                "",
                None,
                true,
            )?;
            "removed".to_owned()
        }
    };

    // Delete the staged worktree directory tree outside the repository lock.
    if let Some(staging) = deferred_delete {
        let _ = fs::remove_dir_all(&staging);
    }
    Ok(json!({
        "checkout": checkout_str,
        "outcome": outcome,
    }))
}

fn content_contained(
    top: &Path,
    trunk: &str,
    branch: &str,
    caller_env: &HashMap<String, String>,
) -> bool {
    let Ok(merged) = lanes_git(
        top,
        &["merge-tree", "--write-tree", trunk, branch],
        caller_env,
        &[],
        "",
        None,
        false,
    ) else {
        return false;
    };
    if merged.code != 0 {
        return false;
    }
    let out = merged.stdout_str();
    let tree = out.lines().next().map(str::trim).unwrap_or("");
    if tree.is_empty() {
        return false;
    }
    let trunk_tree = lanes_git(
        top,
        &["rev-parse", &format!("{trunk}^{{tree}}")],
        caller_env,
        &[],
        "",
        None,
        false,
    )
    .map(|o| o.stdout_str().trim().to_owned())
    .unwrap_or_default();
    !trunk_tree.is_empty() && tree == trunk_tree
}

pub fn lanes_branch_integrated(
    top: &str,
    trunk: &str,
    branch: &str,
    caller_env: &HashMap<String, String>,
) -> bool {
    content_contained(Path::new(top), trunk, branch, caller_env)
}

fn branch_contained_with_tip(
    top: &Path,
    trunk: &str,
    branch: &str,
    tip: &str,
    caller_env: &HashMap<String, String>,
) -> (bool, i64, bool) {
    if tip.is_empty() {
        return (false, 0, false);
    }
    if let Ok(anc) = lanes_git(
        top,
        &["merge-base", "--is-ancestor", tip, trunk],
        caller_env,
        &[],
        "",
        None,
        false,
    ) {
        if anc.code == 0 {
            return (true, 0, true);
        }
    }
    let range = format!("{trunk}..{branch}");
    let ahead_total: i64 = lanes_git(
        top,
        &["rev-list", "--count", &range],
        caller_env,
        &[],
        "",
        None,
        false,
    )
    .ok()
    .and_then(|o| o.stdout_str().trim().parse().ok())
    .unwrap_or(0);
    let merges: i64 = lanes_git(
        top,
        &["rev-list", "--count", "--merges", &range],
        caller_env,
        &[],
        "",
        None,
        false,
    )
    .ok()
    .and_then(|o| o.stdout_str().trim().parse().ok())
    .unwrap_or(0);
    if merges > 0 {
        let c = content_contained(top, trunk, branch, caller_env);
        return (c, if c { 0 } else { ahead_total }, false);
    }
    let Ok(cherry) = lanes_git(
        top,
        &["cherry", trunk, branch],
        caller_env,
        &[],
        "",
        None,
        false,
    ) else {
        return (false, 1, false);
    };
    if cherry.code != 0 {
        return (false, 1, false);
    }
    let ahead = cherry
        .stdout_str()
        .lines()
        .filter(|l| l.starts_with('+'))
        .count() as i64;
    (ahead == 0, ahead, false)
}

pub fn branch_contained(
    top: &Path,
    trunk: &str,
    branch: &str,
    caller_env: &HashMap<String, String>,
) -> (bool, i64) {
    let tip = branch_tip(top, branch, caller_env);
    let (merged, ahead, _) = branch_contained_with_tip(top, trunk, branch, &tip, caller_env);
    (merged, ahead)
}

fn wip_contained(top: &Path, trunk: &str, wip: &str, caller_env: &HashMap<String, String>) -> bool {
    if wip.is_empty() {
        return true;
    }
    if let Ok(d) = lanes_git(
        top,
        &["diff", "--quiet", &format!("{wip}^"), wip],
        caller_env,
        &[],
        "",
        None,
        false,
    ) {
        if d.code == 0 {
            return true;
        }
    }
    let Ok(cherry) = lanes_git(
        top,
        &["cherry", trunk, wip],
        caller_env,
        &[],
        "",
        None,
        false,
    ) else {
        return false;
    };
    if cherry.code != 0 {
        return false;
    }
    !cherry.stdout_str().lines().any(|l| l.starts_with('+'))
}

pub fn lanes_cleanup_merged(
    top: &str,
    lane_root_str: &str,
    lane_parents: &[String],
    active_roots: &HashSet<String>,
    skip_branches: &HashSet<String>,
    cwd_real: &str,
    dry_run: bool,
    force: bool,
    save_dirty: bool,
    has_free_space: bool,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let trunk = trunk_ref(top_p, caller_env)?;
    let mut cleaned: Vec<Value> = Vec::new();
    let mut saved_list: Vec<Value> = Vec::new();
    let mut kept: Vec<Value> = Vec::new();
    let mut clear_bindings: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let (wt_res, refs_res) = std::thread::scope(|s| {
        let h_wt = s.spawn(|| {
            lanes_git(
                top_p,
                &["worktree", "list", "--porcelain"],
                caller_env,
                &[],
                "",
                None,
                true,
            )
        });
        let refs = lanes_git(
            top_p,
            &[
                "for-each-ref",
                "--format=%(refname)%09%(objectname)",
                "refs/heads/",
                WIP_REF_PREFIX,
            ],
            caller_env,
            &[],
            "",
            None,
            false,
        );
        let wt = h_wt
            .join()
            .unwrap_or_else(|_| Err(lane_err("worktree list worker panicked")));
        (wt, refs)
    });
    let wt_out = wt_res?.stdout_str();
    let mut branch_tips: HashMap<String, String> = HashMap::new();
    let mut wip_refs: Vec<(String, String)> = Vec::new();
    let mut wip_by_branch: HashMap<String, String> = HashMap::new();
    if let Ok(refs_out) = refs_res {
        for line in refs_out.stdout_str().lines() {
            let Some((full_ref, oid)) = line.split_once('\t') else {
                continue;
            };
            let oid = oid.trim();
            if oid.is_empty() {
                continue;
            }
            if let Some(branch) = full_ref.strip_prefix("refs/heads/") {
                branch_tips.insert(branch.to_owned(), oid.to_owned());
            } else if let Some(branch) = full_ref.strip_prefix(WIP_REF_PREFIX) {
                wip_refs.push((full_ref.to_owned(), oid.to_owned()));
                wip_by_branch.insert(branch.to_owned(), oid.to_owned());
            }
        }
    }

    struct CleanupInspectItem {
        path_str: String,
        branch: String,
        in_active: bool,
        tip: String,
        wip: String,
    }

    enum CleanupItem {
        Guarded(Value),
        Inspect(CleanupInspectItem),
    }

    struct InspectedWorktree {
        merged: bool,
        ahead: i64,
        ancestor: bool,
        status: Option<ProjectResult<GitOutput>>,
        dry_run_wip_contained: bool,
        clean_wip_unmerged: bool,
    }

    let mut plan: Vec<CleanupItem> = Vec::new();
    for item in lanes_parse_checkouts(&wt_out) {
        let path_str = item.get("path").and_then(Value::as_str).unwrap_or("");
        let branch = item.get("branch").and_then(Value::as_str).unwrap_or("");
        if branch.is_empty() || !is_lane_path(Path::new(path_str), lane_parents) {
            continue;
        }
        seen.insert(branch.to_owned());
        let checkout_real = canonical_path_str(Path::new(path_str));
        let in_active = active_roots.contains(&checkout_real);
        let guard = ln_cleanup_guard_entry(
            branch,
            path_str,
            &checkout_real,
            cwd_real,
            skip_branches.contains(branch),
            in_active,
        );
        if !guard.is_null() {
            plan.push(CleanupItem::Guarded(guard));
            continue;
        }
        let tip = branch_tips.get(branch).cloned().unwrap_or_default();
        let wip = wip_by_branch.get(branch).cloned().unwrap_or_default();
        plan.push(CleanupItem::Inspect(CleanupInspectItem {
            path_str: path_str.to_owned(),
            branch: branch.to_owned(),
            in_active,
            tip,
            wip,
        }));
    }

    let inspect_targets: Vec<(usize, &CleanupInspectItem)> = plan
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| match item {
            CleanupItem::Inspect(target) => Some((idx, target)),
            CleanupItem::Guarded(_) => None,
        })
        .collect();

    let inspect_one = |item: &CleanupInspectItem| -> InspectedWorktree {
        let CleanupInspectItem {
            path_str,
            branch,
            tip,
            wip,
            ..
        } = item;
        let (merged, ahead, ancestor) =
            branch_contained_with_tip(top_p, &trunk, branch, tip, caller_env);
        if !merged {
            return InspectedWorktree {
                merged: false,
                ahead,
                ancestor,
                status: None,
                dry_run_wip_contained: false,
                clean_wip_unmerged: false,
            };
        }
        let status = lanes_git(
            Path::new(path_str),
            &["status", "--porcelain", "--untracked-files=normal"],
            caller_env,
            &[],
            "",
            None,
            false,
        );
        let (dry_run_wip_contained, clean_wip_unmerged) = match &status {
            Ok(st) if st.code == 0 => {
                let dirty = !st.stdout_str().trim().is_empty();
                if dry_run {
                    let wc =
                        !dirty && !wip.is_empty() && wip_contained(top_p, &trunk, wip, caller_env);
                    (wc, false)
                } else if !dirty {
                    let wu = !wip.is_empty() && !wip_contained(top_p, &trunk, wip, caller_env);
                    (false, wu)
                } else {
                    (false, false)
                }
            }
            _ => (false, false),
        };
        InspectedWorktree {
            merged: true,
            ahead,
            ancestor,
            status: Some(status),
            dry_run_wip_contained,
            clean_wip_unmerged,
        }
    };

    let mut inspected_by_plan_idx: HashMap<usize, InspectedWorktree> =
        HashMap::with_capacity(inspect_targets.len());
    if inspect_targets.len() <= 1 {
        for &(idx, target) in &inspect_targets {
            inspected_by_plan_idx.insert(idx, inspect_one(target));
        }
    } else {
        let results: Vec<(usize, InspectedWorktree)> = std::thread::scope(|s| {
            let handles: Vec<_> = inspect_targets
                .iter()
                .map(|&(idx, target)| s.spawn(move || (idx, inspect_one(target))))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .map_err(|_| lane_err("cleanup inspect worker panicked"))
                })
                .collect::<ProjectResult<Vec<_>>>()
        })?;
        for (idx, res) in results {
            inspected_by_plan_idx.insert(idx, res);
        }
    }

    for (plan_idx, item) in plan.into_iter().enumerate() {
        let CleanupInspectItem {
            path_str,
            branch,
            in_active,
            tip,
            wip,
        } = match item {
            CleanupItem::Guarded(guard) => {
                kept.push(guard);
                continue;
            }
            CleanupItem::Inspect(target) => target,
        };
        let Some(inspected) = inspected_by_plan_idx.remove(&plan_idx) else {
            return Err(lane_err("cleanup inspect entry missing"));
        };
        if !inspected.merged {
            kept.push(json!({
                "branch": branch,
                "checkout": path_str,
                "reason": "unmerged-commits",
                "ahead": inspected.ahead,
            }));
            continue;
        }
        let wip_ref = format!("{WIP_REF_PREFIX}{branch}");
        let Some(status) = inspected.status else {
            return Err(lane_err("cleanup status missing for merged branch"));
        };
        let status = status?;
        if status.code != 0 {
            kept.push(json!({
                "branch": branch,
                "checkout": path_str,
                "reason": "status-failed",
                "detail": truncate_chars(status.stderr_str().trim(), 300),
            }));
            continue;
        }
        let dirty = !status.stdout_str().trim().is_empty();
        if dry_run {
            let entry = ln_cleanup_dry_run_entry(
                &branch,
                &path_str,
                dirty,
                &wip,
                inspected.dry_run_wip_contained,
            );
            let bucket = entry["bucket"].as_str().unwrap_or("kept");
            let ev = entry["entry"].clone();
            match bucket {
                "cleaned" => cleaned.push(ev),
                "saved" => saved_list.push(ev),
                _ => kept.push(ev),
            }
            continue;
        }
        let mut saved_wip = String::new();
        let wip_unmerged: bool;
        if dirty {
            if !force && !save_dirty {
                kept.push(json!({
                    "branch": branch,
                    "checkout": path_str,
                    "reason": "unmerged-working-tree",
                }));
                continue;
            }
            match lanes_save_wip(&path_str, None, caller_env) {
                Ok(v) => {
                    saved_wip = v.as_str().unwrap_or("").to_owned();
                }
                Err(err) => {
                    kept.push(json!({
                        "branch": branch,
                        "checkout": path_str,
                        "reason": "save-failed",
                        "detail": truncate_chars(&err.to_string(), 300),
                    }));
                    continue;
                }
            }
            if !force {
                saved_list.push(json!({
                    "branch": branch,
                    "checkout": path_str,
                    "wip": truncate_chars(&saved_wip, 12),
                    "kept": true,
                    "reason": "unmerged-working-tree",
                    "outcome": "saved",
                }));
                continue;
            }
            wip_unmerged =
                !saved_wip.is_empty() && !wip_contained(top_p, &trunk, &saved_wip, caller_env);
            lanes_git(
                Path::new(&path_str),
                &["reset", "--hard", &tip],
                caller_env,
                &[],
                "",
                None,
                true,
            )?;
            lanes_git(
                Path::new(&path_str),
                &["clean", "-fd"],
                caller_env,
                &[],
                "",
                None,
                true,
            )?;
        } else {
            wip_unmerged = inspected.clean_wip_unmerged;
        }
        let ancestor = inspected.ancestor;
        let blocked = !force && in_active;
        let outcome = lanes_retire(
            top,
            &path_str,
            &tip,
            lane_root_str,
            has_free_space,
            blocked,
            caller_env,
        )?;
        if outcome != "kept" {
            clear_bindings.push(path_str.clone());
        }
        let (delete_rc, delete_stderr) = if outcome != "kept" && !wip_unmerged {
            let del_flag = if ancestor { "-d" } else { "-D" };
            let d = lanes_git(
                top_p,
                &["branch", "-q", del_flag, &branch],
                caller_env,
                &[],
                "",
                None,
                false,
            )?;
            (d.code, d.stderr_str())
        } else {
            (0, String::new())
        };
        let fin = ln_cleanup_finalize_entry(
            &branch,
            &path_str,
            &outcome,
            wip_unmerged,
            &saved_wip,
            &wip,
            i64::from(delete_rc),
            &delete_stderr,
        );
        if fin
            .get("drop_wip")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let _ = lanes_git(
                top_p,
                &["update-ref", "-d", &wip_ref],
                caller_env,
                &[],
                "",
                None,
                false,
            );
        }
        let bucket = fin["bucket"].as_str().unwrap_or("kept");
        let ev = fin["entry"].clone();
        match bucket {
            "cleaned" => cleaned.push(ev),
            "saved" => saved_list.push(ev),
            _ => kept.push(ev),
        }
    }

    let orphan_candidates: Vec<(&str, &str, &str, Option<&str>)> = wip_refs
        .iter()
        .filter_map(|(full_ref, wip)| {
            let branch = full_ref.strip_prefix(WIP_REF_PREFIX)?;
            if branch.is_empty()
                || wip.is_empty()
                || seen.contains(branch)
                || skip_branches.contains(branch)
            {
                return None;
            }
            let tip = branch_tips.get(branch).map(String::as_str);
            Some((full_ref.as_str(), branch, wip.as_str(), tip))
        })
        .collect();

    enum OrphanCheck {
        UnmergedCommits(i64),
        Ready { contained: bool },
    }

    let check_orphan = |(_, branch, wip, tip): &(&str, &str, &str, Option<&str>)| -> OrphanCheck {
        if let Some(tip) = tip {
            let (merged, ahead, _) =
                branch_contained_with_tip(top_p, &trunk, branch, tip, caller_env);
            if !merged {
                return OrphanCheck::UnmergedCommits(ahead);
            }
        }
        OrphanCheck::Ready {
            contained: wip_contained(top_p, &trunk, wip, caller_env),
        }
    };

    let orphan_results: Vec<OrphanCheck> = if orphan_candidates.len() <= 1 {
        orphan_candidates.iter().map(check_orphan).collect()
    } else {
        std::thread::scope(|s| {
            let handles: Vec<_> = orphan_candidates
                .iter()
                .map(|cand| s.spawn(move || check_orphan(cand)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .map_err(|_| lane_err("cleanup orphan wip worker panicked"))
                })
                .collect::<ProjectResult<Vec<_>>>()
        })?
    };

    for ((full_ref, branch, wip, _), check) in orphan_candidates.into_iter().zip(orphan_results) {
        let contained = match check {
            OrphanCheck::UnmergedCommits(ahead) => {
                kept.push(json!({
                    "branch": branch,
                    "checkout": "",
                    "reason": "unmerged-commits",
                    "ahead": ahead,
                    "wip": truncate_chars(wip, 12),
                }));
                continue;
            }
            OrphanCheck::Ready { contained } => contained,
        };
        let entry = ln_cleanup_wip_ref_entry(branch, wip, contained, dry_run);
        if entry
            .get("drop_wip")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let _ = lanes_git(
                top_p,
                &["update-ref", "-d", full_ref],
                caller_env,
                &[],
                "",
                None,
                false,
            );
        }
        let bucket = entry["bucket"].as_str().unwrap_or("kept");
        let ev = entry["entry"].clone();
        match bucket {
            "cleaned" => cleaned.push(ev),
            "saved" => saved_list.push(ev),
            _ => kept.push(ev),
        }
    }

    Ok(json!({
        "result": {
            "dryRun": dry_run,
            "busy": false,
            "force": force,
            "cleaned": cleaned,
            "saved": saved_list,
            "kept": kept,
        },
        "clear_bindings": clear_bindings,
    }))
}

pub fn lanes_list(
    top: &str,
    lane_parents: &[String],
    queued_states: &HashMap<String, String>,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Vec<Value>> {
    let top_p = Path::new(top);
    let trunk = trunk_ref(top_p, caller_env)?;
    let wt_out = lanes_git(
        top_p,
        &["worktree", "list", "--porcelain"],
        caller_env,
        &[],
        "",
        None,
        true,
    )?
    .stdout_str();
    let mut lanes = Vec::new();
    let mut seen = HashSet::new();
    for item in lanes_parse_checkouts(&wt_out) {
        let path_str = item.get("path").and_then(Value::as_str).unwrap_or("");
        let branch = item.get("branch").and_then(Value::as_str).unwrap_or("");
        if branch.is_empty() || !is_lane_path(Path::new(path_str), lane_parents) {
            continue;
        }
        seen.insert(branch.to_owned());
        let range = format!("{trunk}...refs/heads/{branch}");
        let counts = lanes_git(
            top_p,
            &["rev-list", "--left-right", "--count", &range],
            caller_env,
            &[],
            "",
            None,
            false,
        )?
        .stdout_str();
        let dirty_count = lanes_git(
            Path::new(path_str),
            &["status", "--porcelain", "--untracked-files=normal"],
            caller_env,
            &[],
            "",
            None,
            false,
        )?
        .stdout_str()
        .lines()
        .count();
        let wip_ref = format!("{WIP_REF_PREFIX}{branch}");
        let saved = lanes_git(
            top_p,
            &["rev-parse", "--verify", "--quiet", &wip_ref],
            caller_env,
            &[],
            "",
            None,
            false,
        )?
        .stdout_str()
        .trim()
        .to_owned();
        let landing = queued_states.get(branch).map(String::as_str).unwrap_or("");
        lanes.push(ln_format_lane_row(
            branch,
            path_str,
            &counts,
            dirty_count,
            &saved,
            Some(landing),
        ));
    }
    let refs_out = lanes_git(
        top_p,
        &["for-each-ref", "--format=%(refname)", WIP_REF_PREFIX],
        caller_env,
        &[],
        "",
        None,
        false,
    )?
    .stdout_str();
    for full_ref in refs_out.lines() {
        let Some(branch) = full_ref.strip_prefix(WIP_REF_PREFIX) else {
            continue;
        };
        if branch.is_empty() || seen.contains(branch) {
            continue;
        }
        let wip = lanes_git(
            top_p,
            &["rev-parse", "--verify", "--quiet", full_ref],
            caller_env,
            &[],
            "",
            None,
            false,
        )?
        .stdout_str()
        .trim()
        .to_owned();
        if wip.is_empty() {
            continue;
        }
        let counts = if !branch_tip(top_p, branch, caller_env).is_empty() {
            let range = format!("{trunk}...refs/heads/{branch}");
            lanes_git(
                top_p,
                &["rev-list", "--left-right", "--count", &range],
                caller_env,
                &[],
                "",
                None,
                false,
            )?
            .stdout_str()
        } else {
            String::new()
        };
        lanes.push(ln_format_lane_row(branch, "", &counts, 0, &wip, None));
    }
    Ok(lanes)
}

pub fn lanes_prepare_spare_step(
    top: &str,
    root_str: &str,
    lane_parents: &[String],
    abandoned_entries: &[String],
    create_name: Option<&str>,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let root_p = Path::new(root_str);
    for entry_s in abandoned_entries {
        let _ = lanes_git(
            top_p,
            &["worktree", "remove", "--force", entry_s],
            caller_env,
            &[],
            "",
            None,
            false,
        );
        let _ = fs::remove_dir_all(entry_s);
        let _ = fs::remove_file(format!("{entry_s}.lock"));
    }
    let current_real = canonical_path_str(root_p);
    let unreachable = ln_unreachable_spares(lane_parents, &current_real, SPARE_PREFIX);
    for sp in unreachable {
        let _ = lanes_git(
            top_p,
            &["worktree", "remove", &sp],
            caller_env,
            &[],
            "",
            None,
            false,
        );
    }
    if let Some(name) = create_name {
        let preparing = root_p.join(format!("{PREPARING_PREFIX}{name}"));
        let spare = root_p.join(format!("{SPARE_PREFIX}{name}"));
        let tr = trunk_ref(top_p, caller_env)?;
        let prep_s = preparing.to_string_lossy().into_owned();
        let res = lanes_git(
            top_p,
            &["worktree", "add", "-q", "--detach", &prep_s, &tr],
            caller_env,
            &[],
            "",
            None,
            true,
        )
        .and_then(|_| move_checkout_rust(&preparing, &spare, caller_env));
        if let Err(err) = res {
            let _ = lanes_git(
                top_p,
                &["worktree", "remove", "--force", &prep_s],
                caller_env,
                &[],
                "",
                None,
                false,
            );
            let _ = fs::remove_dir_all(&preparing);
            return Err(err);
        }
        return Ok(json!({"status": "ready"}));
    }
    Ok(json!({"has_spare": has_any_spare(root_p)}))
}

// ═══════════════════════════════════════════════════════════════════════
//  stale_residue pure-Rust Git + FS engine
// ═══════════════════════════════════════════════════════════════════════

fn cl_git(
    top: &Path,
    args: &[&str],
    caller_env: &HashMap<String, String>,
    stdin_bytes: Option<&[u8]>,
    check: bool,
) -> ProjectResult<GitOutput> {
    let mut env = HashMap::with_capacity(caller_env.len() + 2);
    for (k, v) in caller_env {
        if !k.starts_with("GIT_") {
            env.insert(k.clone(), v.clone());
        }
    }
    env.insert("LC_ALL".to_owned(), "C".to_owned());
    env.insert("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned());
    let mut full: Vec<&str> = vec!["-c", "core.hooksPath=/dev/null"];
    full.extend_from_slice(args);
    let res = run_git_cmd("git", top, &full, &env, &[], stdin_bytes)?;
    if check && res.code != 0 {
        let sub = args.first().copied().unwrap_or("");
        let detail = truncate_chars(res.stderr_str().trim(), 800);
        return Err(ProjectError::runtime(format!("git {sub} failed: {detail}")));
    }
    Ok(res)
}

pub fn sr_superseded_git(
    top: &Path,
    head: &str,
    path: &str,
    oid: &str,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Option<Value>> {
    if oid.is_empty() || head.is_empty() {
        return Ok(None);
    }
    let rev_out = cl_git(
        top,
        &["rev-list", head, "--", path],
        caller_env,
        None,
        false,
    )?;
    let revisions: Vec<String> = rev_out
        .stdout_str()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if revisions.is_empty() {
        return Ok(None);
    }
    let mut query = String::new();
    for rev in &revisions {
        query.push_str(rev);
        query.push(':');
        query.push_str(path);
        query.push('\n');
    }
    let ans = cl_git(
        top,
        &["cat-file", "--batch-check"],
        caller_env,
        Some(query.as_bytes()),
        true,
    )?;
    Ok(sr_match_superseded(&revisions, &ans.stdout_str(), oid))
}

fn sr_wrote_it_git(
    top: &Path,
    entry: &Value,
    path: &str,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<bool> {
    let changed = |base: &str, tip: &str| -> ProjectResult<bool> {
        if base.is_empty() || tip.is_empty() {
            return Ok(false);
        }
        let out = cl_git(
            top,
            &[
                "diff",
                "--no-renames",
                "--name-only",
                "-z",
                base,
                tip,
                "--",
                path,
            ],
            caller_env,
            None,
            true,
        )?;
        Ok(!out.stdout_str().trim_matches('\0').is_empty())
    };
    let snapshot = entry
        .get("source_snapshot")
        .and_then(Value::as_str)
        .unwrap_or("");
    let checkpoint = entry
        .get("checkpoint")
        .and_then(Value::as_str)
        .unwrap_or("");
    let source_head = entry
        .get("source_head")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(changed(snapshot, checkpoint)? && !changed(source_head, snapshot)?)
}

pub fn sr_prove_git(
    top: &str,
    head: &str,
    candidates: &BTreeMap<String, String>,
    discarded: &[Value],
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Map<String, Value>> {
    let top_p = Path::new(top);
    let mut proofs = Map::new();
    let mut rest_paths = Vec::new();
    let mut rest_oids: HashMap<String, String> = HashMap::new();
    for (path, oid) in candidates {
        if let Some(found) = sr_superseded_git(top_p, head, path, oid, caller_env)? {
            proofs.insert(path.clone(), found);
        } else {
            rest_paths.push(path.clone());
            rest_oids.insert(path.clone(), oid.clone());
        }
    }
    if !rest_paths.is_empty() && !discarded.is_empty() {
        let mut queries = String::new();
        for p in &rest_paths {
            for entry in discarded {
                let ck = entry
                    .get("checkpoint")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                queries.push_str(ck);
                queries.push(':');
                queries.push_str(p);
                queries.push('\n');
            }
        }
        let ans = cl_git(
            top_p,
            &["cat-file", "--batch-check"],
            caller_env,
            Some(queries.as_bytes()),
            true,
        )?;
        let matches =
            sr_match_discarded_batch(&rest_paths, &rest_oids, discarded, &ans.stdout_str());
        for m in matches {
            let path = m.get("path").and_then(Value::as_str).unwrap_or("");
            if path.is_empty() || proofs.contains_key(path) {
                continue;
            }
            let idx = m.get("entry_index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let Some(entry) = discarded.get(idx) else {
                continue;
            };
            if sr_wrote_it_git(top_p, entry, path, caller_env)? {
                let label = entry.get("label").and_then(Value::as_str).unwrap_or("");
                let ck = entry
                    .get("checkpoint")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let short = truncate_chars(ck, 12);
                proofs.insert(
                    path.to_owned(),
                    json!({
                        "kind": "discarded_delivery",
                        "evidence": format!("{label} recorded it at {short}"),
                    }),
                );
            }
        }
    }
    Ok(proofs)
}

fn stat_key(meta: &fs::Metadata) -> (u32, u64, i64, i64, i64, i64, u64, u64) {
    let (mtime, mtime_nsec) = crate::fs_compat::meta_mtime_parts(meta);
    let (ctime, ctime_nsec) = crate::fs_compat::meta_ctime_parts(meta);
    (
        crate::fs_compat::meta_mode(meta),
        meta.len(),
        mtime,
        mtime_nsec,
        ctime,
        ctime_nsec,
        crate::fs_compat::meta_ino(meta),
        crate::fs_compat::meta_dev(meta),
    )
}

pub fn sr_discard_git(
    top: &str,
    paths: &[String],
    discarded: &[Value],
    pid: u32,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Vec<Value>> {
    let top_p = Path::new(top);
    let head = cl_git(
        top_p,
        &["rev-parse", "--verify", "HEAD"],
        caller_env,
        None,
        false,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    if head.is_empty() {
        return Ok(paths
            .iter()
            .map(|p| {
                json!({
                    "path": p,
                    "status": "refused",
                    "reason": "the checkout has no committed branch to compare against",
                })
            })
            .collect());
    }
    let mut results = Vec::with_capacity(paths.len());
    for path in paths {
        let target = top_p.join(path);
        let head_out = cl_git(
            top_p,
            &["ls-tree", "-z", &head, "--", path],
            caller_env,
            None,
            true,
        )?
        .stdout_str();
        let entry = sr_parse_head_entry(&head_out, path);
        let info = match fs::symlink_metadata(&target) {
            Ok(m) => m,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(20) /* ENOTDIR */ =>
            {
                if entry.is_some() {
                    results.push(json!({
                        "path": path,
                        "status": "refused",
                        "reason": "the checkout deleted this path; restoring it is its owner's decision, not residue disposal",
                    }));
                } else {
                    results.push(json!({"path": path, "status": "clean"}));
                }
                continue;
            }
            Err(e) => return Err(ProjectError::os(e.to_string())),
        };
        if !info.file_type().is_file() {
            results.push(json!({
                "path": path,
                "status": "refused",
                "reason": "only a regular file can hold disposable residue",
            }));
            continue;
        }
        let staged_out = cl_git(
            top_p,
            &["ls-files", "-s", "-z", "--", path],
            caller_env,
            None,
            true,
        )?
        .stdout_str();
        if sr_is_staged(&staged_out, path, entry.as_ref()) {
            results.push(json!({
                "path": path,
                "status": "refused",
                "reason": "the index has this path staged; a staged change is its owner's deliberate intent and no proof covers it",
            }));
            continue;
        }
        let hash_stdin = format!("{path}\n");
        let oid = cl_git(
            top_p,
            &["hash-object", "--stdin-paths"],
            caller_env,
            Some(hash_stdin.as_bytes()),
            true,
        )?
        .stdout_str()
        .trim()
        .to_owned();
        let mut cands = BTreeMap::new();
        cands.insert(path.clone(), oid.clone());
        let proofs = sr_prove_git(top, &head, &cands, discarded, caller_env)?;
        let Some(proof) = proofs.get(path).cloned() else {
            results.push(json!({
                "path": path,
                "status": "refused",
                "reason": "no proof disposes these bytes: they are not committed anywhere the branch reaches and no unpublished delivery recorded them",
            }));
            continue;
        };
        let oid2 = cl_git(
            top_p,
            &["hash-object", "--stdin-paths"],
            caller_env,
            Some(hash_stdin.as_bytes()),
            true,
        )?
        .stdout_str()
        .trim()
        .to_owned();
        let info2 = fs::symlink_metadata(&target).map_err(|e| ProjectError::os(e.to_string()))?;
        if oid2 != oid || stat_key(&info2) != stat_key(&info) {
            results.push(json!({
                "path": path,
                "status": "refused",
                "reason": "the bytes changed while they were being proved; rerun",
            }));
            continue;
        }
        let status = if let Some(ent) = entry {
            let ent_oid = ent.get("oid").and_then(Value::as_str).unwrap_or("");
            let ent_mode = ent.get("mode").and_then(Value::as_str).unwrap_or("");
            let path_flag = format!("--path={path}");
            let data = cl_git(
                top_p,
                &["cat-file", "--filters", &path_flag, ent_oid],
                caller_env,
                None,
                true,
            )?
            .stdout;
            let data_b64 = base64::engine::general_purpose::STANDARD.encode(&data);
            sr_replace_file(
                &target.to_string_lossy(),
                &data_b64,
                ent_mode == "100755",
                pid,
            )?;
            "restored"
        } else {
            fs::remove_file(&target).map_err(|e| ProjectError::os(e.to_string()))?;
            "removed"
        };
        results.push(json!({
            "path": path,
            "status": status,
            "proof": proof,
        }));
    }
    Ok(results)
}

// ═══════════════════════════════════════════════════════════════════════
//  git_object_maintenance pure-Rust Git engine
// ═══════════════════════════════════════════════════════════════════════

fn gom_git(
    git_bin: &str,
    repo: &Path,
    args: &[&str],
    policy_env: &HashMap<String, String>,
) -> ProjectResult<GitOutput> {
    let repo_s = repo.to_string_lossy().into_owned();
    let mut full: Vec<&str> = vec!["-C", &repo_s];
    full.extend_from_slice(args);
    let res = run_git_cmd(git_bin, repo, &full, policy_env, &[], None)?;
    if res.code != 0 {
        let joined = args.join(" ");
        let raw = if !res.stderr.is_empty() {
            res.stderr_str()
        } else {
            res.stdout_str()
        };
        let trimmed = raw.trim();
        let tail: String = if trimmed.chars().count() > 2000 {
            let skip = trimmed.chars().count() - 2000;
            trimmed.chars().skip(skip).collect()
        } else {
            trimmed.to_owned()
        };
        return Err(ProjectError::runtime(format!(
            "git {joined} exited {}: {tail}",
            res.code
        )));
    }
    Ok(res)
}

pub fn gom_report_git(
    git_bin: &str,
    repo: &str,
    expiry: &str,
    policy_env: &HashMap<String, String>,
) -> ProjectResult<Vec<String>> {
    let repo_p = Path::new(repo);
    let counts = Value::Object(gom_parse_object_counts(
        &gom_git(git_bin, repo_p, &["count-objects", "-v"], policy_env)?.stdout_str(),
    ));
    let wt_out = gom_git(
        git_bin,
        repo_p,
        &["worktree", "list", "--porcelain"],
        policy_env,
    )?
    .stdout_str();
    let exp_arg = format!("--expire={expiry}");
    let prune_out = gom_git(
        git_bin,
        repo_p,
        &["prune", "--dry-run", &exp_arg],
        policy_env,
    )?
    .stdout_str();
    let graph_status = match gom_git(git_bin, repo_p, &["commit-graph", "verify"], policy_env) {
        Ok(_) => "valid".to_owned(),
        Err(err) => {
            let s = err.to_string();
            let first = s.lines().next().unwrap_or("");
            format!("invalid: {}", truncate_chars(first, 300))
        }
    };
    let shallow = gom_git(
        git_bin,
        repo_p,
        &["rev-parse", "--is-shallow-repository"],
        policy_env,
    )?
    .stdout_str()
    .trim()
        == "true";
    Ok(gom_format_report(
        &counts,
        &wt_out,
        &prune_out,
        expiry,
        &graph_status,
        shallow,
    ))
}

pub fn gom_apply_git(
    git_bin: &str,
    repo: &str,
    common: &str,
    expiry: &str,
    fsck: bool,
    policy_env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let repo_p = Path::new(repo);
    let mut lines: Vec<String> = Vec::new();
    let before = Value::Object(gom_parse_object_counts(
        &gom_git(git_bin, repo_p, &["count-objects", "-v"], policy_env)?.stdout_str(),
    ));
    lines.push(gom_format_counts("before", &before));

    let shallow = gom_git(
        git_bin,
        repo_p,
        &["rev-parse", "--is-shallow-repository"],
        policy_env,
    )?
    .stdout_str()
    .trim()
        == "true";
    let unpack_arg = format!("--unpack-unreachable={expiry}");
    let expire_arg = format!("--expire={expiry}");

    let mut steps: Vec<(&str, Option<Vec<&str>>)> = vec![
        ("pack-refs", Some(vec!["pack-refs", "--all", "--prune"])),
        (
            "repack",
            Some(vec!["repack", "-d", "-l", "-A", &unpack_arg]),
        ),
        ("prune", Some(vec!["prune", &expire_arg])),
        (
            "commit-graph",
            if shallow {
                None
            } else {
                Some(vec!["commit-graph", "write", "--reachable"])
            },
        ),
        ("verify", Some(vec!["commit-graph", "verify"])),
    ];
    if fsck {
        steps.push((
            "fsck",
            Some(vec![
                "fsck",
                "--connectivity-only",
                "--no-dangling",
                "--no-progress",
            ]),
        ));
    }
    for (name, maybe_args) in steps {
        let started = Instant::now();
        match maybe_args {
            None => {
                let removed = gom_remove_unused_commit_graph(common)?;
                if removed.is_empty() {
                    lines.push(format!(
                        "{name}: shallow repository, removed unused nothing"
                    ));
                } else {
                    let py_list = removed
                        .iter()
                        .map(|s| format!("'{s}'"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    lines.push(format!(
                        "{name}: shallow repository, removed unused [{py_list}]"
                    ));
                }
            }
            Some(args) => {
                gom_git(git_bin, repo_p, &args, policy_env)?;
                lines.push(format!(
                    "{name}: ok in {:.1}s",
                    started.elapsed().as_secs_f64()
                ));
            }
        }
    }
    let after = Value::Object(gom_parse_object_counts(
        &gom_git(git_bin, repo_p, &["count-objects", "-v"], policy_env)?.stdout_str(),
    ));
    lines.push(gom_format_counts("after", &after));
    Ok(json!({
        "lines": lines,
        "after": after,
    }))
}

pub fn gom_threshold_git(
    git_bin: &str,
    repo: &str,
    name: &str,
    default_val: i64,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<i64> {
    let mut env = HashMap::with_capacity(caller_env.len());
    for (k, v) in caller_env {
        if !k.starts_with("GIT_") {
            env.insert(k.clone(), v.clone());
        }
    }
    let repo_p = Path::new(repo);
    let out = run_git_cmd(
        git_bin,
        repo_p,
        &["-C", repo, "config", "--int", "--get", name],
        &env,
        &[],
        None,
    )?;
    if out.code == 0 {
        if let Ok(v) = out.stdout_str().trim().parse::<i64>() {
            return Ok(v);
        }
    }
    Ok(default_val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn batch_reads_drain_output_while_sending_input() {
        let dir = TempDirGuard::new("lanes-batch-pipes-").unwrap();
        let git = |args: &[&str], input: Option<&[u8]>| {
            lanes_git(dir.path(), args, &HashMap::new(), &[], "", input, true).unwrap()
        };
        git(&["init", "--bare"], None);
        let oid = git(&["hash-object", "-w", "--stdin"], Some(b"binary\x00\n")).stdout_str();
        // Both request and reply streams exceed a pipe buffer.
        let batch = oid.repeat(8192);
        let out = git(&["cat-file", "--batch"], Some(batch.as_bytes()));
        assert_eq!(
            out.stdout,
            format!("{} blob 8\nbinary\0\n\n", oid.trim())
                .repeat(8192)
                .as_bytes()
        );
    }

    #[test]
    fn a_damaged_managed_manifest_is_quarantined_instead_of_read_as_unmanaged() {
        let fixture = TempDirGuard::new("lanes-manifest-damage-").unwrap();
        let common = fixture.path().join("common");
        fs::create_dir_all(&common).unwrap();
        let manifest = common.join("tofu-managed.json");
        let damaged = b"{\"version\": 1, \"paths\": [\"src/lib.rs\"";
        fs::write(&manifest, damaged).unwrap();

        // No trusted copy: the folder reads as unmanaged, the read never fails,
        // and the damaged bytes and a diagnostic are preserved.
        assert!(read_managed_manifest(&common).is_none());
        let quarantined: Vec<_> = fs::read_dir(&common)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(
            quarantined.len(),
            1,
            "the only copy of the manifest is kept"
        );
        assert_eq!(fs::read(&quarantined[0]).unwrap(), damaged);
        let recorded = crate::state_file::recovery_records(&manifest);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0]["kind"], "managed-folder-manifest");
        assert_eq!(recorded[0]["restored"], "empty");
    }

    #[test]
    fn a_damaged_managed_manifest_recovered_from_its_last_known_good_copy_keeps_its_paths() {
        let fixture = TempDirGuard::new("lanes-manifest-recover-").unwrap();
        let common = fixture.path().join("common");
        fs::create_dir_all(&common).unwrap();
        let manifest = common.join("tofu-managed.json");
        let trusted = serde_json::to_vec(&crate::managed_repo_core::mr_build_manifest(
            &["src/lib.rs".to_owned()],
            &[],
            "baseline-commit",
            1024,
            512,
            None,
            &[],
        ))
        .unwrap();
        assert!(validate_manifest(
            &serde_json::from_slice(&trusted).unwrap()
        ));
        crate::state_file::write_document(&manifest, "managed-folder-manifest", &trusted).unwrap();
        // Truncate the primary the way an interrupted in-place writer would.
        crate::state_file::write_atomic(&manifest, &trusted[..trusted.len() / 2]).unwrap();

        let recovered = read_managed_manifest(&common).expect("the manifest is recoverable");
        assert!(validate_manifest(&recovered));
        assert_eq!(
            serde_json::to_vec(&recovered).unwrap(),
            trusted,
            "the served manifest is the last known good document"
        );
        assert_eq!(
            crate::state_file::recovery_records(&manifest)[0]["restored"],
            "last-known-good"
        );
    }

    #[test]
    fn writer_identity_requires_registration_and_preserves_unusual_paths() {
        let fixture = TempDirGuard::new("writer-id-").unwrap();
        let repo = fixture.path().join("repository");
        let lane = fixture.path().join(if cfg!(unix) {
            "linked\ncheckout"
        } else {
            "linked checkout"
        });
        let copy = fixture.path().join("copy");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&copy).unwrap();
        let run = |args: &[&str]| {
            lanes_git(&repo, args, &HashMap::new(), &[], "", None, true)
                .unwrap()
                .stdout_str()
        };
        run(&["init", "-b", "main"]);
        run(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ]);
        run(&[
            "worktree",
            "add",
            "--detach",
            "--",
            lane.to_str().unwrap(),
            "HEAD",
        ]);
        let writer = integration_writer(&repo, &lane).unwrap();
        assert_eq!(writer.checkout, fs::canonicalize(&lane).unwrap());
        assert_eq!(writer.head, run(&["rev-parse", "HEAD"]).trim());
        assert!(integration_writer(&repo, &repo).is_err());
        fs::copy(lane.join(".git"), copy.join(".git")).unwrap();
        assert!(integration_writer(&repo, &copy).is_err());
    }

    #[test]
    #[ignore = "read-only performance probe from a linked development worktree"]
    fn bench_integration_writer() {
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (project, _) = resolve_repository(checkout, &HashMap::new()).unwrap();
        let start = Instant::now();
        for _ in 0..20 {
            std::hint::black_box(integration_writer(&project, checkout).unwrap());
        }
        eprintln!("integration writer x20 {:?}", start.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn worker_reservation_skips_an_occupied_generated_name() {
        let root = TempDirGuard::new("worker-name-").unwrap();
        let name = "worker-collision";
        let link = root.path().join(name);
        std::os::unix::fs::symlink("parked", &link).unwrap();
        let actual = reserve_worker_path(root.path(), name).unwrap();
        assert_ne!(actual, link);
        assert!(actual.is_dir());
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("parked"));
    }

    #[cfg(unix)]
    #[test]
    fn worker_creation_pins_the_branch_in_one_read_before_registration() {
        let fixture = TempDirGuard::new("worker-preflight-").unwrap();
        let root = fixture.path();
        let repo = root.join("repo");
        let lanes = root.join("lanes");
        fs::create_dir(&repo).unwrap();
        let env = HashMap::from([
            ("HOME".to_owned(), root.to_string_lossy().into_owned()),
            ("PATH".to_owned(), std::env::var("PATH").unwrap()),
        ]);
        let run = |args: &[&str]| {
            lanes_git(&repo, args, &env, &[], "", None, true)
                .unwrap()
                .stdout_str()
        };
        run(&["init", "-b", "main"]);
        let top = repo.to_str().unwrap();
        let parent = lanes.to_str().unwrap();
        let branch = "swarm/abc/worker-1";
        assert!(lanes_create(top, branch, None, parent, &env).is_err());
        run(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ]);
        let head = run(&["rev-parse", "HEAD"]);
        let trace = root.join("trace");
        // Only this fixture's Git children see the trace configuration.
        run(&[
            "config",
            "--file",
            root.join(".gitconfig").to_str().unwrap(),
            "trace2.eventTarget",
            trace.to_str().unwrap(),
        ]);
        let commands = || {
            let events = fs::read_to_string(&trace).unwrap();
            events
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|event| event["event"] == "cmd_name")
                .map(|event| event["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let created = lanes_create_with_admin_lock(top, branch, None, parent, &env, || {
            assert_eq!(commands(), ["rev-parse"]);
        })
        .unwrap();
        assert_eq!(created["head"], head.trim());
        assert_eq!(branch_tip(&repo, branch, &env), head.trim());
        fs::write(&trace, "").unwrap();
        let error = create_worker_lane(top, branch, None, parent, &env).unwrap_err();
        assert!(error.to_string().contains("already exists"));
        assert_eq!(commands(), ["rev-parse"]);
        assert!(lanes_create(top, "swarm/abc/bad..name", None, parent, &env).is_err());
        assert_eq!(fs::read_dir(&lanes).unwrap().count(), 1);

        let detached = root.join("detached");
        let detached = detached.to_str().unwrap();
        run(&["worktree", "add", "--detach", detached, "HEAD"]);
        let second = "swarm/abc/worker-2";
        let err = lanes_create(detached, second, None, parent, &env).unwrap_err();
        assert!(err.to_string().contains("has no branch checked out"));
        assert_eq!(fs::read_dir(&lanes).unwrap().count(), 1);
        let pinned = lanes_create(detached, second, Some(head.trim()), parent, &env).unwrap();
        assert_eq!(pinned["head"], head.trim());
    }

    #[test]
    fn concurrent_lanes_create_and_remove_with_admin_lock_populate_and_clean_cleanly() {
        let fixture = TempDirGuard::new("lanes-concurrent-admin-lock-").unwrap();
        let repo = fixture.path().join("repo");
        let lane_root = fixture.path().join("lanes");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&lane_root).unwrap();
        let env = HashMap::new();
        let run = |dir: &Path, args: &[&str]| {
            lanes_git(dir, args, &env, &[], "", None, true)
                .unwrap()
                .stdout_str()
        };
        run(&repo, &["init", "-b", "main"]);
        fs::write(repo.join("seed.txt"), "seed\n").unwrap();
        run(&repo, &["add", "seed.txt"]);
        run(
            &repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );
        let top_s = repo.to_string_lossy().into_owned();
        let root_s = lane_root.to_string_lossy().into_owned();
        let admin_lock = Arc::new(Mutex::new(()));

        // Fan out 6 parallel worktree creations sharing only the short admin lock.
        let created: Vec<(String, PathBuf)> = std::thread::scope(|scope| {
            (0..6)
                .map(|idx| {
                    let branch = format!("dag/1/worker-{idx}");
                    let top_s = top_s.clone();
                    let root_s = root_s.clone();
                    let env = env.clone();
                    let lock = Arc::clone(&admin_lock);
                    scope.spawn(move || {
                        let out = lanes_create_with_admin_lock(
                            &top_s,
                            &branch,
                            None,
                            &root_s,
                            &env,
                            || lock.lock().unwrap(),
                        )
                        .unwrap();
                        let path = PathBuf::from(out["path"].as_str().unwrap());
                        assert_eq!(fs::read_to_string(path.join("seed.txt")).unwrap(), "seed\n");
                        (branch, path)
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        assert_eq!(created.len(), 6);
        let refuse_duplicate = |branch: &str| {
            let before = fs::read_dir(&lane_root).unwrap().count();
            let err = lanes_create(&top_s, branch, None, &root_s, &env).unwrap_err();
            assert!(err.to_string().contains("already exists"), "{err}");
            assert_eq!(fs::read_dir(&lane_root).unwrap().count(), before);
        };
        refuse_duplicate(&created[0].0);

        // Fan out 6 parallel worktree removals (all merged into main since ahead == 0).
        let parents = vec![root_s.clone()];
        let outcomes: Vec<String> = std::thread::scope(|scope| {
            created
                .into_iter()
                .map(|(branch, _)| {
                    let top_s = top_s.clone();
                    let root_s = root_s.clone();
                    let parents = parents.clone();
                    let env = env.clone();
                    let lock = Arc::clone(&admin_lock);
                    scope.spawn(move || {
                        let out = lanes_remove_with_admin_lock(
                            &top_s,
                            &branch,
                            &root_s,
                            &parents,
                            true,
                            &env,
                            || lock.lock().unwrap(),
                        )
                        .unwrap();
                        out["outcome"].as_str().unwrap().to_owned()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        assert!(outcomes.iter().any(|o| o == "spare"));
        assert!(outcomes.iter().any(|o| o == "removed"));
        // No staging `.tofu-removing-*` directories may remain after cleanup.
        let stray_removing = fs::read_dir(&lane_root).unwrap().flatten().any(|ent| {
            ent.file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".tofu-removing-"))
        });
        assert!(!stray_removing);
        // Refusing an existing branch must not claim the spare.
        refuse_duplicate("main");
        // A follow-up creation recycles the retained spare worktree cleanly.
        let recycled =
            lanes_create_with_admin_lock(&top_s, "dag/1/recycled", None, &root_s, &env, || {
                admin_lock.lock().unwrap()
            })
            .unwrap();
        assert_eq!(recycled["recycled"], true);
        let recycled_path = PathBuf::from(recycled["path"].as_str().unwrap());
        assert_eq!(
            fs::read_to_string(recycled_path.join("seed.txt")).unwrap(),
            "seed\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_output_with_input_bounded_rejects_oversized_stdout_and_drains_when_allowed() {
        let dir = TempDirGuard::new("lanes-bounded-out-").unwrap();
        let cap = 4096usize;

        let marker_fail = dir.path().join("marker-fail");
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"head -c 262144 /dev/zero && printf ok > "$1""#,
            "_",
            marker_fail.to_str().unwrap(),
        ]);
        let err = git_output_with_input_bounded(&mut cmd, None, Duration::from_secs(5), cap)
            .expect_err("oversized stdout must fail closed by default");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&marker_fail).unwrap(), "ok");

        let marker_allow = dir.path().join("marker-allow");
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"head -c 262144 /dev/zero && printf ok > "$1""#,
            "_",
            marker_allow.to_str().unwrap(),
        ]);
        let out = git_output_with_input_bounded_opts(
            &mut cmd,
            None,
            BoundedSubprocessOptions {
                timeout: Duration::from_secs(5),
                max_output_bytes: cap,
                fail_on_stdout_truncate: false,
                discard_stdout: false,
            },
        )
        .expect("oversized stdout must drain and succeed when allowed");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), cap);
        assert!(out.stdout.iter().all(|&b| b == 0));
        assert_eq!(fs::read_to_string(&marker_allow).unwrap(), "ok");

        let marker_discard = dir.path().join("marker-discard");
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"head -c 262144 /dev/zero && head -c 262144 /dev/zero >&2 && printf ok > "$1""#,
            "_",
            marker_discard.to_str().unwrap(),
        ]);
        let out = git_output_with_input_bounded_opts(
            &mut cmd,
            None,
            BoundedSubprocessOptions {
                timeout: Duration::from_secs(5),
                max_output_bytes: cap,
                fail_on_stdout_truncate: false,
                discard_stdout: true,
            },
        )
        .expect("discard_stdout must null stdout and cap drained stderr");
        assert!(out.status.success());
        assert!(out.stdout.is_empty());
        assert_eq!(out.stderr.len(), cap);
        assert_eq!(fs::read_to_string(&marker_discard).unwrap(), "ok");

        // Exact cap passes; oversized stderr does not trigger stdout truncation failure.
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "head -c 4096 /dev/zero && head -c 262144 /dev/zero >&2",
        ]);
        let out = git_output_with_input_bounded(&mut cmd, None, Duration::from_secs(5), cap)
            .expect("exact stdout cap and verbose stderr must succeed");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), cap);
        assert_eq!(out.stderr.len(), cap);
    }

    #[cfg(unix)]
    #[test]
    fn git_output_with_input_bounded_times_out_promptly_with_grandchild_holding_stdout() {
        let dir = TempDirGuard::new("lanes-bounded-timeout-").unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"sleep 3 & echo "$!" > "$1"; exec sleep 3"#,
            "_",
            pid_file.to_str().unwrap(),
        ]);
        let cleanup_pid = |path: &Path| {
            if let Ok(raw) = fs::read_to_string(path) {
                let pid = raw.trim();
                if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) {
                    let _ = Command::new("kill")
                        .args(["-9", pid])
                        .stderr(Stdio::null())
                        .status();
                }
            }
        };
        let started = Instant::now();
        let result =
            git_output_with_input_bounded(&mut cmd, None, Duration::from_millis(150), 4096);
        let elapsed = started.elapsed();
        cleanup_pid(&pid_file);
        let err = result.expect_err("hung child must time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout must not block on grandchild stdout, took {elapsed:?}"
        );

        // Even if the direct child exits 0 immediately, a grandchild holding
        // stdout open must still time out promptly instead of blocking.
        let pid_file_exit = dir.path().join("grandchild-exit.pid");
        let mut exit_cmd = Command::new("/bin/sh");
        exit_cmd.args([
            "-c",
            r#"sleep 3 & echo "$!" > "$1"; echo hi"#,
            "_",
            pid_file_exit.to_str().unwrap(),
        ]);
        let started_exit = Instant::now();
        let exit_res =
            git_output_with_input_bounded(&mut exit_cmd, None, Duration::from_millis(150), 4096);
        let elapsed_exit = started_exit.elapsed();
        cleanup_pid(&pid_file_exit);
        assert_eq!(
            exit_res
                .expect_err("leaked grandchild stdout must time out")
                .kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(
            elapsed_exit < Duration::from_secs(2),
            "post-exit grandchild pipe timeout took {elapsed_exit:?}"
        );

        let mut ok_cmd = Command::new("true");
        let out = git_output_with_input_bounded(&mut ok_cmd, None, Duration::MAX, 4096)
            .expect("Duration::MAX must not overflow deadline");
        assert!(out.status.success());
    }

    #[cfg(unix)]
    #[test]
    fn git_output_with_input_bounded_echoes_large_stdin_and_preserves_broken_pipe() {
        let payload = vec![b'k'; 300 * 1024];
        let mut cat_cmd = Command::new("cat");
        let out = git_output_with_input_bounded(
            &mut cat_cmd,
            Some(&payload),
            Duration::from_secs(5),
            512 * 1024,
        )
        .expect("large stdin echoed within cap must not deadlock");
        assert!(out.status.success());
        assert_eq!(out.stdout, payload);

        let big = vec![b'b'; 512 * 1024];
        let mut true_cmd = Command::new("true");
        let err =
            git_output_with_input_bounded(&mut true_cmd, Some(&big), Duration::from_secs(5), 4096)
                .expect_err("exit-zero broken pipe must surface BrokenPipe");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);

        let mut fail_cmd = Command::new("/bin/sh");
        fail_cmd.args(["-c", "echo refused >&2; exit 7"]);
        let out =
            git_output_with_input_bounded(&mut fail_cmd, Some(&big), Duration::from_secs(5), 4096)
                .expect("non-zero exit with broken pipe must preserve diagnostic");
        assert_eq!(out.status.code(), Some(7));
        assert!(String::from_utf8_lossy(&out.stderr).contains("refused"));
    }
}
