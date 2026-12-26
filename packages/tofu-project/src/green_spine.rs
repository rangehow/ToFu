#![forbid(unsafe_code)]
//! Live Rust **Green Spine** post-merge regression verifier, **`O(log N)` binary-search
//! bisect auto-revert**, and **Integration Radar** concurrent `path_overlap` detector.
//!
//! # Architecture
//!
//! - **Green Spine (`GreenSpineVerifier`)**: Runs a repository's post-merge
//!   verification suite (`.tofu/green-spine.json` or explicit check command) on a
//!   detached verification worktree. If regression is detected across a batch of `N`
//!   landed commits `[c_1, ..., c_N]`, [`bisect_first_bad_commit`] pinpoints the exact
//!   first failing commit in `<= ceil(log2(N))` runs and can automatically emit and
//!   apply a clean `git revert --no-edit <culprit>` so `main` stays permanently green.
//! - **Integration Radar (`IntegrationRadar`)**: Cross-process, lock-free live
//!   file-touch registry keyed by canonical project root and backed by an
//!   atomic per-actor journal under `<git-common-dir>/tofu-radar/`. Whenever
//!   two parallel workers/lanes (in-process or across separate OS processes and
//!   linked worktrees) modify the same relative path inside a rolling window,
//!   it emits a structured [`PathOverlapAlert`] immediately — before merge-time
//!   conflicts occur.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{ProjectError, ProjectResult};
use crate::git_lanes_engine::SUBPROCESS_POLL_INTERVAL;

const DEFAULT_RADAR_TTL_MS: u64 = 30 * 60 * 1000;
const RADAR_JOURNAL_DIRNAME: &str = "tofu-radar";
/// Reuses `git_lanes_engine::METADATA_SUBPROCESS_TIMEOUT`
/// (`topology_tracker::DEFAULT_WORKER_LEASE_TTL_MS`, 180 s) as the liveness
/// deadline for local green-spine `git` subprocesses.
const GREEN_SPINE_GIT_TIMEOUT: Duration = crate::git_lanes_engine::METADATA_SUBPROCESS_TIMEOUT;
/// Matches the `AlreadyExists` retry bound in `git_landing_engine::TempDirGuard`.
const PROBE_DIR_CREATE_ATTEMPTS: usize = 64;

static PROBE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn radar_key_hash(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RadarTouchRecord {
    actor: String,
    path: String,
    ts_ms: u64,
    pid: u32,
}

fn read_regular_utf8_nofollow_bounded(path: &Path, max_bytes: u64) -> Option<String> {
    let bytes = crate::fs_compat::read_regular_nofollow_bounded(path, max_bytes).ok()?;
    String::from_utf8(bytes).ok()
}

/// Resolve the repository's Git common directory in pure Rust without spawning
/// `git`. Works for a canonical git common dir (`canonical_repo_key`), a normal
/// repo checkout (`.git/` directory), or a linked git worktree (`.git` file
/// with `gitdir:` + `commondir`). Returns `None` for non-git synthetic keys so
/// pure in-memory callers and benchmarks incur zero filesystem I/O.
fn resolve_git_common_dir(project_root: &str) -> Option<PathBuf> {
    let p = Path::new(project_root);
    if p.join("HEAD").is_file() && p.join("objects").is_dir() {
        return Some(p.to_path_buf());
    }
    let dot_git = p.join(".git");
    if dot_git.is_dir() && dot_git.join("HEAD").is_file() {
        let canon = std::fs::canonicalize(&dot_git).unwrap_or(dot_git);
        return Some(canon);
    }
    if let Some(raw) =
        read_regular_utf8_nofollow_bounded(&dot_git, crate::worktree_prune::MAX_GIT_POINTER_BYTES)
    {
        if let Some(rest) = raw.trim().strip_prefix("gitdir:") {
            let raw_dir = rest.trim();
            let gitdir = if Path::new(raw_dir).is_absolute() {
                PathBuf::from(raw_dir)
            } else {
                p.join(raw_dir)
            };
            if let Some(common_rel) = read_regular_utf8_nofollow_bounded(
                &gitdir.join("commondir"),
                crate::worktree_prune::MAX_GIT_POINTER_BYTES,
            ) {
                let common_rel = common_rel.trim();
                if !common_rel.is_empty() {
                    let common = if Path::new(common_rel).is_absolute() {
                        PathBuf::from(common_rel)
                    } else {
                        gitdir.join(common_rel)
                    };
                    let canon = std::fs::canonicalize(&common).unwrap_or(common);
                    return Some(canon);
                }
            }
            if gitdir.join("HEAD").is_file() {
                let canon = std::fs::canonicalize(&gitdir).unwrap_or(gitdir);
                return Some(canon);
            }
        }
    }
    None
}

/// Resolve `<git-common-dir>/tofu-radar` in pure Rust without spawning `git`.
fn resolve_radar_journal_dir(project_root: &str) -> Option<PathBuf> {
    resolve_git_common_dir(project_root).map(|dir| dir.join(RADAR_JOURNAL_DIRNAME))
}

fn write_radar_journal_touch(
    radar_dir: &Path,
    actor: &str,
    rel_path: &str,
    now_ms: u64,
) -> std::io::Result<()> {
    let path_dir = radar_dir.join(radar_key_hash(rel_path));
    std::fs::create_dir_all(&path_dir)?;
    let record = RadarTouchRecord {
        actor: actor.to_owned(),
        path: rel_path.to_owned(),
        ts_ms: now_ms,
        pid: std::process::id(),
    };
    let payload = serde_json::to_vec(&record)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let final_path = path_dir.join(format!("{}.json", radar_key_hash(actor)));
    match std::fs::symlink_metadata(&final_path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to replace non-regular radar journal target",
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    crate::state_file::write_atomic(&final_path, &payload)
}

fn scan_radar_journal_path_overlaps(
    radar_dir: &Path,
    actor: &str,
    rel_path: &str,
    cutoff_ms: u64,
) -> Vec<String> {
    let path_dir = radar_dir.join(radar_key_hash(rel_path));
    let Ok(entries) = std::fs::read_dir(&path_dir) else {
        return Vec::new();
    };
    let mut actors = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        let Ok(raw) = crate::fs_compat::read_regular_nofollow_bounded(
            &path,
            crate::context_core::MAX_GUIDANCE_BYTES as u64,
        ) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<RadarTouchRecord>(&raw) else {
            continue;
        };
        if record.ts_ms < cutoff_ms {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if record.path == rel_path && record.actor != actor {
            actors.push(record.actor);
        }
    }
    actors
}

fn clear_actor_in_radar_journal(radar_dir: &Path, actor: &str) {
    let Ok(subdirs) = std::fs::read_dir(radar_dir) else {
        return;
    };
    let target_name = format!("{}.json", radar_key_hash(actor));
    for subdir in subdirs.flatten() {
        let candidate = subdir.path().join(&target_name);
        if candidate.is_file() {
            let _ = std::fs::remove_file(&candidate);
        }
    }
}

fn scan_all_radar_journal_live(
    radar_dir: &Path,
    cutoff_ms: u64,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let Ok(subdirs) = std::fs::read_dir(radar_dir) else {
        return out;
    };
    for subdir in subdirs.flatten() {
        let Ok(files) = std::fs::read_dir(subdir.path()) else {
            continue;
        };
        for file in files.flatten() {
            let file_name = file.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            let path = file.path();
            let Ok(raw) = crate::fs_compat::read_regular_nofollow_bounded(
                &path,
                crate::context_core::MAX_GUIDANCE_BYTES as u64,
            ) else {
                continue;
            };
            let Ok(record) = serde_json::from_slice::<RadarTouchRecord>(&raw) else {
                continue;
            };
            if record.ts_ms < cutoff_ms {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            if !record.path.is_empty() && !record.actor.is_empty() {
                out.entry(record.path).or_default().insert(record.actor);
            }
        }
    }
    out
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ── Integration Radar (`path_overlap` live cross-lane detector) ──────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathOverlapAlert {
    pub project_root: String,
    pub relative_path: String,
    pub actor_id: String,
    pub overlapping_actors: Vec<String>,
    pub detected_at_ms: u64,
}

impl PathOverlapAlert {
    pub fn format_advisory(&self) -> String {
        format!(
            "[integration-radar: path_overlap] `{}` was also modified recently by sibling lane(s): {}. Coordinate or checkpoint early to avoid 3-way merge conflicts.",
            self.relative_path,
            self.overlapping_actors.join(", ")
        )
    }
}

#[derive(Default)]
struct RadarState {
    /// `project_root -> (relative_path -> (actor_id -> last_touch_ms))`
    /// Nested maps allow borrowed `&str` lookups with zero `String` allocations
    /// on repeated touches of existing project/path/actor keys.
    touches: HashMap<String, HashMap<String, BTreeMap<String, u64>>>,
    /// Cached `<git-common-dir>/tofu-radar` directory per `project_root` key
    /// (`None` for non-git synthetic keys so benchmarks/tests incur zero disk I/O).
    radar_dirs: HashMap<String, Option<PathBuf>>,
}

/// Process-wide and cross-process Integration Radar tracking concurrent file
/// edits across sibling worktree lanes in the same project.
#[derive(Default)]
pub struct IntegrationRadar {
    state: Mutex<RadarState>,
}

impl IntegrationRadar {
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<IntegrationRadar> = OnceLock::new();
        GLOBAL.get_or_init(IntegrationRadar::default)
    }

    fn cached_radar_dir(&self, proj: &str) -> Option<PathBuf> {
        {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = guard.radar_dirs.get(proj) {
                return cached.clone();
            }
        }
        let resolved = resolve_radar_journal_dir(proj);
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .radar_dirs
            .entry(proj.to_owned())
            .or_insert_with(|| resolved.clone())
            .clone()
    }

    /// Resolve a worktree or project directory to its common Git repository root
    /// (falling back to the canonicalized path when not inside a git worktree).
    pub fn canonical_repo_key(workspace: &Path) -> String {
        if let Ok(out) = run_green_spine_git(workspace, &["rev-parse", "--git-common-dir"]) {
            if out.status.success() {
                let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if !raw.is_empty() {
                    let common = if Path::new(&raw).is_absolute() {
                        PathBuf::from(raw)
                    } else {
                        workspace.join(raw)
                    };
                    if let Ok(canon) = std::fs::canonicalize(&common) {
                        return canon.to_string_lossy().into_owned();
                    }
                    return common.to_string_lossy().into_owned();
                }
            }
        }
        std::fs::canonicalize(workspace)
            .unwrap_or_else(|_| workspace.to_path_buf())
            .to_string_lossy()
            .into_owned()
    }

    /// Record a write/edit to `relative_path` by `actor_id` inside `project_root`.
    /// Returns `Some(PathOverlapAlert)` if at least one *different* active actor
    /// touched the same path within the rolling radar TTL window.
    pub fn record_touch(
        &self,
        project_root: &str,
        actor_id: &str,
        relative_path: &str,
    ) -> Option<PathOverlapAlert> {
        self.record_touch_at(
            project_root,
            actor_id,
            relative_path,
            now_unix_ms(),
            DEFAULT_RADAR_TTL_MS,
        )
    }

    pub fn record_touch_at(
        &self,
        project_root: &str,
        actor_id: &str,
        relative_path: &str,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Option<PathOverlapAlert> {
        let proj = project_root.trim();
        let actor = actor_id.trim();
        let rel = relative_path.trim().trim_start_matches("./");
        if proj.is_empty() || actor.is_empty() || rel.is_empty() {
            return None;
        }
        let cutoff = now_ms.saturating_sub(ttl_ms);

        // Cross-process lock-free journal: write our own atomic per-actor touch
        // FIRST, then scan sibling actors for the same relative path under
        // `<git-common-dir>/tofu-radar/<path_hash>/`.
        let journal_overlaps = if let Some(radar_dir) = self.cached_radar_dir(proj) {
            let _ = write_radar_journal_touch(&radar_dir, actor, rel, now_ms);
            scan_radar_journal_path_overlaps(&radar_dir, actor, rel, cutoff)
        } else {
            Vec::new()
        };

        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let proj_map = match guard.touches.get_mut(proj) {
            Some(map) => map,
            None => guard.touches.entry(proj.to_owned()).or_default(),
        };
        let entry = match proj_map.get_mut(rel) {
            Some(map) => map,
            None => proj_map.entry(rel.to_owned()).or_default(),
        };
        entry.retain(|_, ts| *ts >= cutoff);

        // Fast path: when no external journal overlap exists and zero or one
        // live in-memory actor exists (and any single live actor is the caller),
        // there is no overlap (zero Vec / String allocs).
        if journal_overlaps.is_empty() {
            if entry.is_empty() {
                entry.insert(actor.to_owned(), now_ms);
                return None;
            }
            if entry.len() == 1 {
                if let Some(ts) = entry.get_mut(actor) {
                    *ts = now_ms;
                    return None;
                }
            }
        }

        let mut overlapping_set: BTreeSet<String> = journal_overlaps.into_iter().collect();
        let mut actor_present = false;
        for other in entry.keys() {
            if other.as_str() == actor {
                actor_present = true;
            } else {
                overlapping_set.insert(other.clone());
            }
        }
        if actor_present {
            if let Some(ts) = entry.get_mut(actor) {
                *ts = now_ms;
            }
        } else {
            entry.insert(actor.to_owned(), now_ms);
        }
        if overlapping_set.is_empty() {
            None
        } else {
            Some(PathOverlapAlert {
                project_root: proj.to_owned(),
                relative_path: rel.to_owned(),
                actor_id: actor.to_owned(),
                overlapping_actors: overlapping_set.into_iter().collect(),
                detected_at_ms: now_ms,
            })
        }
    }

    /// Remove all tracked touches owned by a finished/landed `actor_id` both
    /// in-memory and in every known cross-process `<git-common-dir>/tofu-radar/`
    /// journal.
    pub fn clear_actor(&self, actor_id: &str) {
        let radar_dirs: Vec<PathBuf> = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.touches.retain(|_, paths| {
                paths.retain(|_, actors| {
                    actors.remove(actor_id);
                    !actors.is_empty()
                });
                !paths.is_empty()
            });
            guard
                .radar_dirs
                .values()
                .filter_map(|opt| opt.clone())
                .collect()
        };
        for radar_dir in radar_dirs {
            clear_actor_in_radar_journal(&radar_dir, actor_id);
        }
    }

    /// Remove all tracked touches owned by `actor_id` inside `project_root`
    /// (both in-memory and in `<git-common-dir>/tofu-radar/` even if this
    /// process has not previously recorded a touch for `project_root`).
    pub fn clear_actor_in(&self, project_root: &str, actor_id: &str) {
        let proj = project_root.trim();
        let actor = actor_id.trim();
        if proj.is_empty() || actor.is_empty() {
            return;
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(paths) = guard.touches.get_mut(proj) {
                paths.retain(|_, actors| {
                    actors.remove(actor);
                    !actors.is_empty()
                });
            }
        }
        if let Some(radar_dir) = self.cached_radar_dir(proj) {
            clear_actor_in_radar_journal(&radar_dir, actor);
        }
    }

    /// Snapshot all currently overlapping paths inside `project_root`, merging
    /// in-memory touches with the cross-process `<git-common-dir>/tofu-radar/`
    /// journal.
    pub fn active_overlaps(&self, project_root: &str) -> Vec<(String, Vec<String>)> {
        let cutoff = now_unix_ms().saturating_sub(DEFAULT_RADAR_TTL_MS);
        let mut merged: BTreeMap<String, BTreeSet<String>> =
            if let Some(radar_dir) = self.cached_radar_dir(project_root) {
                scan_all_radar_journal_live(&radar_dir, cutoff)
            } else {
                BTreeMap::new()
            };
        {
            let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(paths) = guard.touches.get(project_root) {
                for (rel, actors) in paths {
                    for (actor, ts) in actors {
                        if *ts >= cutoff {
                            merged.entry(rel.clone()).or_default().insert(actor.clone());
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        for (rel, actors) in merged {
            if actors.len() > 1 {
                out.push((rel, actors.into_iter().collect()));
            }
        }
        out
    }
}

// ── O(log N) Binary-Search Bisect Engine ─────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectOutcome {
    pub culprit_commit: Option<String>,
    pub culprit_index: Option<usize>,
    pub probes_executed: usize,
    pub total_candidates: usize,
    pub head_passed: bool,
}

/// Deterministic **`O(log N)` binary-search bisect** over an ordered batch of
/// landed commits `[c_0, c_1, ..., c_{N-1}]` (oldest to newest after a known-good
/// base). Calls `is_green(commit_sha)` at most `1 + ceil(log2(N))` times!
///
/// Assumes monotonicity: once a commit breaks the green spine, subsequent commits
/// in the batch also fail until reverted.
pub fn bisect_first_bad_commit<F>(landed_commits: &[String], mut is_green: F) -> BisectOutcome
where
    F: FnMut(&str) -> bool,
{
    let n = landed_commits.len();
    if n == 0 {
        return BisectOutcome {
            culprit_commit: None,
            culprit_index: None,
            probes_executed: 0,
            total_candidates: 0,
            head_passed: true,
        };
    }

    let mut probes = 0usize;
    // Fast-path: check tip first. If green, zero bisect work needed.
    probes += 1;
    if is_green(&landed_commits[n - 1]) {
        return BisectOutcome {
            culprit_commit: None,
            culprit_index: None,
            probes_executed: probes,
            total_candidates: n,
            head_passed: true,
        };
    }

    if n == 1 {
        return BisectOutcome {
            culprit_commit: Some(landed_commits[0].clone()),
            culprit_index: Some(0),
            probes_executed: probes,
            total_candidates: n,
            head_passed: false,
        };
    }

    // Invariant: answer lies in `[lo, hi]` where `landed_commits[hi]` is known bad.
    let mut lo = 0usize;
    let mut hi = n - 1;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        probes += 1;
        if is_green(&landed_commits[mid]) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }

    BisectOutcome {
        culprit_commit: Some(landed_commits[lo].clone()),
        culprit_index: Some(lo),
        probes_executed: probes,
        total_candidates: n,
        head_passed: false,
    }
}

// ── Live Green Spine Verifier & Auto-Revert ──────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GreenSpineConfig {
    pub check_command: String,
    #[serde(default)]
    pub auto_revert: bool,
    #[serde(default = "default_max_bisect_window")]
    pub max_bisect_window: usize,
}

fn default_max_bisect_window() -> usize {
    16
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GreenSpineReport {
    pub repo_root: String,
    pub check_command: String,
    pub passed: bool,
    pub bisect: BisectOutcome,
    pub reverted_commit: Option<String>,
    pub revert_commit_sha: Option<String>,
    pub error: Option<String>,
}

/// Loads optional `.tofu/green-spine.json` or `TOFU_GREEN_SPINE_CHECK_CMD` for a repo.
pub fn load_green_spine_config(repo_root: &Path) -> Option<GreenSpineConfig> {
    let cfg_path = repo_root.join(".tofu").join("green-spine.json");
    if let Some(raw) = read_regular_utf8_nofollow_bounded(
        &cfg_path,
        crate::context_core::MAX_GUIDANCE_BYTES as u64,
    ) {
        if let Ok(cfg) = serde_json::from_str::<GreenSpineConfig>(&raw) {
            if !cfg.check_command.trim().is_empty() {
                return Some(cfg);
            }
        }
    }
    std::env::var("TOFU_GREEN_SPINE_CHECK_CMD")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(|check_command| GreenSpineConfig {
            check_command,
            auto_revert: std::env::var("TOFU_GREEN_SPINE_AUTO_REVERT")
                .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false),
            max_bisect_window: default_max_bisect_window(),
        })
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
) -> std::io::Result<mpsc::Receiver<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    let Some(pipe) = pipe else {
        let _ = tx.send(Vec::new());
        return Ok(rx);
    };
    std::thread::Builder::new()
        .name("tofu-gs-pipe".into())
        .spawn(move || {
            let (buf, _truncated) = crate::git_lanes_engine::read_pipe_bounded_and_drain(
                pipe,
                crate::git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
            );
            let _ = tx.send(buf);
        })?;
    Ok(rx)
}

fn run_green_spine_git(cwd: &Path, args: &[&str]) -> std::io::Result<Output> {
    run_green_spine_git_with("git", cwd, args, GREEN_SPINE_GIT_TIMEOUT)
}

fn run_green_spine_git_with(
    git_bin: &str,
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
) -> std::io::Result<Output> {
    let mut cmd = Command::new(git_bin);
    cmd.current_dir(cwd);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("LC_ALL", "C");
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
    ]);
    cmd.args(args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    let stdout_rx = match spawn_pipe_reader(child.stdout.take()) {
        Ok(rx) => rx,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    };
    let stderr_rx = match spawn_pipe_reader(child.stderr.take()) {
        Ok(rx) => rx,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    };

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = stdout_rx.recv().unwrap_or_default();
                let stderr = stderr_rx.recv().unwrap_or_default();
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) => {
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("git command timed out after {}ms", timeout.as_millis()),
                    ));
                }
                std::thread::sleep(remaining.min(SUBPROCESS_POLL_INTERVAL));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        }
    }
}

fn random_probe_suffix() -> String {
    let mut bytes = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if filled {
        return hex::encode(bytes);
    }
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut hasher = Sha256::new();
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = PROBE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(now_ns.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    for _ in 0..2 {
        let mut s = RandomState::new().build_hasher();
        s.write_u64(seq);
        hasher.update(s.finish().to_le_bytes());
    }
    let digest = hasher.finalize();
    hex::encode(&digest[..16])
}

fn create_probe_parent_dir_in<F>(base: &Path, mut next_suffix: F) -> std::io::Result<PathBuf>
where
    F: FnMut() -> String,
{
    for _ in 0..PROBE_DIR_CREATE_ATTEMPTS {
        let candidate = base.join(format!("tofu-green-spine-{}", next_suffix()));
        match crate::fs_compat::create_dir_private(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate unique green-spine probe directory",
    ))
}

/// RAII detached probe worktree hosted inside a newly created private (`0o700`
/// on Unix) temporary parent directory. Cleans up on normal return, error, and
/// panic.
struct ProbeWorktreeGuard {
    repo_root: PathBuf,
    parent_dir: PathBuf,
    probe_dir: PathBuf,
    git_bin: String,
    git_timeout: Duration,
    worktree_attempted: bool,
}

impl ProbeWorktreeGuard {
    fn create_in_with(
        repo_root: &Path,
        temp_base: &Path,
        tip: &str,
        git_bin: &str,
        git_timeout: Duration,
    ) -> Result<Self, String> {
        let parent_dir = create_probe_parent_dir_in(temp_base, random_probe_suffix)
            .map_err(|err| format!("failed to allocate probe temp dir: {err}"))?;
        let parent_dir = if parent_dir.is_relative() {
            std::fs::canonicalize(&parent_dir).unwrap_or(parent_dir)
        } else {
            parent_dir
        };
        let probe_dir = parent_dir.join("probe");
        let mut guard = Self {
            repo_root: repo_root.to_path_buf(),
            parent_dir,
            probe_dir,
            git_bin: git_bin.to_owned(),
            git_timeout,
            worktree_attempted: false,
        };
        if tip.is_empty() || tip.starts_with('-') {
            return Err(format!("invalid tip revision: {tip:?}"));
        }
        let probe_str = guard.probe_dir.to_string_lossy().into_owned();
        guard.worktree_attempted = true;
        let added = run_green_spine_git_with(
            git_bin,
            repo_root,
            &["worktree", "add", "--detach", "--", &probe_str, tip],
            git_timeout,
        );
        match added {
            Ok(out) if out.status.success() => Ok(guard),
            Ok(out) => Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
            Err(err) => Err(err.to_string()),
        }
    }

    fn path(&self) -> &Path {
        &self.probe_dir
    }
}

impl Drop for ProbeWorktreeGuard {
    fn drop(&mut self) {
        if self.worktree_attempted {
            self.worktree_attempted = false;
            let probe_str = self.probe_dir.to_string_lossy().into_owned();
            let _ = run_green_spine_git_with(
                &self.git_bin,
                &self.repo_root,
                &["worktree", "remove", "--force", "--", &probe_str],
                self.git_timeout,
            );
        }
        let _ = std::fs::remove_dir_all(&self.parent_dir);
    }
}

fn run_shell_check(dir: &Path, check_command: &str) -> bool {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", check_command]).current_dir(dir);
    for (key, _) in std::env::vars() {
        let upper = key.to_ascii_uppercase();
        if upper.starts_with("GIT_")
            && !upper.starts_with("GIT_AUTHOR_")
            && !upper.starts_with("GIT_COMMITTER_")
        {
            cmd.env_remove(&key);
        }
    }
    cmd.status().is_ok_and(|s| s.success())
}

/// Verifies `landed_commits` (oldest -> newest) inside a detached temporary git
/// worktree so the main checkout is never disrupted mid-bisect. If the tip fails,
/// isolates the exact culprit in `O(log N)` probes and optionally applies a clean
/// `git revert --no-edit <culprit>` onto `repo_root`.
pub fn verify_and_bisect_green_spine(
    repo_root: &Path,
    landed_commits: &[String],
    config: &GreenSpineConfig,
) -> GreenSpineReport {
    verify_and_bisect_green_spine_with(
        repo_root,
        landed_commits,
        config,
        &std::env::temp_dir(),
        "git",
        GREEN_SPINE_GIT_TIMEOUT,
    )
}

fn verify_and_bisect_green_spine_with(
    repo_root: &Path,
    landed_commits: &[String],
    config: &GreenSpineConfig,
    temp_base: &Path,
    git_bin: &str,
    git_timeout: Duration,
) -> GreenSpineReport {
    let repo_str = repo_root.to_string_lossy().into_owned();
    let window: Vec<String> = landed_commits
        .iter()
        .rev()
        .take(config.max_bisect_window.max(1))
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();

    let Some(tip) = window.last() else {
        return GreenSpineReport {
            repo_root: repo_str,
            check_command: config.check_command.clone(),
            passed: true,
            bisect: BisectOutcome {
                culprit_commit: None,
                culprit_index: None,
                probes_executed: 0,
                total_candidates: 0,
                head_passed: true,
            },
            reverted_commit: None,
            revert_commit_sha: None,
            error: None,
        };
    };

    let probe =
        match ProbeWorktreeGuard::create_in_with(repo_root, temp_base, tip, git_bin, git_timeout) {
            Ok(guard) => guard,
            Err(detail) => {
                return GreenSpineReport {
                    repo_root: repo_str,
                    check_command: config.check_command.clone(),
                    passed: false,
                    bisect: BisectOutcome {
                        culprit_commit: None,
                        culprit_index: None,
                        probes_executed: 0,
                        total_candidates: window.len(),
                        head_passed: false,
                    },
                    reverted_commit: None,
                    revert_commit_sha: None,
                    error: Some(format!("failed to create green-spine worktree: {detail}")),
                };
            }
        };

    let bisect = bisect_first_bad_commit(&window, |sha| {
        if sha.is_empty() || sha.starts_with('-') {
            return false;
        }
        let co = run_green_spine_git_with(
            git_bin,
            probe.path(),
            &["checkout", "--quiet", "--detach", "--force", sha, "--"],
            git_timeout,
        );
        if !co.is_ok_and(|o| o.status.success()) {
            return false;
        }
        let clean = run_green_spine_git_with(
            git_bin,
            probe.path(),
            &["clean", "-fdx", "--quiet"],
            git_timeout,
        );
        if !clean.is_ok_and(|o| o.status.success()) {
            return false;
        }
        run_shell_check(probe.path(), &config.check_command)
    });

    // Clean up detached verification worktree before any auto-revert (also runs on panic).
    drop(probe);

    let mut reverted_commit = None;
    let mut revert_commit_sha = None;
    let mut error = None;

    if !bisect.head_passed && config.auto_revert {
        if let Some(ref culprit) = bisect.culprit_commit {
            if culprit.is_empty() || culprit.starts_with('-') {
                error = Some(format!("invalid culprit commit revision: {culprit:?}"));
            } else {
                let is_merge_commit = run_green_spine_git_with(
                    git_bin,
                    repo_root,
                    &["rev-list", "--parents", "-n", "1", culprit, "--"],
                    git_timeout,
                )
                .ok()
                .filter(|o| o.status.success())
                .is_some_and(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .split_whitespace()
                        .count()
                        > 2
                });
                let revert_args: Vec<&str> = if is_merge_commit {
                    vec!["revert", "--no-edit", "-m", "1", "--", culprit]
                } else {
                    vec!["revert", "--no-edit", "--", culprit]
                };
                let rev = run_green_spine_git_with(git_bin, repo_root, &revert_args, git_timeout);
                match rev {
                    Ok(out) if out.status.success() => {
                        reverted_commit = Some(culprit.clone());
                        if let Ok(head) = run_green_spine_git_with(
                            git_bin,
                            repo_root,
                            &["rev-parse", "HEAD"],
                            git_timeout,
                        ) {
                            if head.status.success() {
                                revert_commit_sha =
                                    Some(String::from_utf8_lossy(&head.stdout).trim().to_owned());
                            }
                        }
                    }
                    Ok(out) => {
                        let _ = run_green_spine_git_with(
                            git_bin,
                            repo_root,
                            &["revert", "--abort"],
                            git_timeout,
                        );
                        error = Some(format!(
                            "auto-revert of {culprit} failed: {}",
                            String::from_utf8_lossy(&out.stderr).trim()
                        ));
                    }
                    Err(err) => {
                        if err.kind() == std::io::ErrorKind::TimedOut {
                            let _ = run_green_spine_git_with(
                                git_bin,
                                repo_root,
                                &["revert", "--abort"],
                                git_timeout,
                            );
                            error = Some(format!("auto-revert of {culprit} timed out: {err}"));
                        } else {
                            error = Some(format!("auto-revert spawn failed: {err}"));
                        }
                    }
                }
            }
        }
    }

    GreenSpineReport {
        repo_root: repo_str,
        check_command: config.check_command.clone(),
        passed: bisect.head_passed,
        bisect,
        reverted_commit,
        revert_commit_sha,
        error,
    }
}

// ── Automatic post-land / post-ship sweep ledger ─────────────────────────────

const GREEN_SPINE_SWEEP_DIRNAME: &str = "tofu-green-spine";
const GREEN_SPINE_SWEEP_LEDGER_FILE: &str = "sweeps.json";
const GREEN_SPINE_SWEEP_LOCK_FILE: &str = "sweeps.lock";
const GREEN_SPINE_SWEEP_REQUESTS_DIRNAME: &str = "requests";
const GREEN_SPINE_SWEEP_LEDGER_KIND: &str = "green-spine-sweeps";
const GREEN_SPINE_SWEEP_LEDGER_VERSION: u32 = 1;

/// Why an automatic Green Spine sweep was requested for a revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GreenSpineSweepTrigger {
    /// An accepted landing reached the target branch.
    Land,
    /// `tofu-xtask ship` post-restart verification passed.
    Ship,
}

impl GreenSpineSweepTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Land => "land",
            Self::Ship => "ship",
        }
    }
}

/// Durable lifecycle of one revision's automatic regression sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GreenSpineSweepStatus {
    Pending,
    Running,
    Passed,
    Failed,
}

impl GreenSpineSweepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Passed => "passed",
            Self::Failed => "failed",
        }
    }
}

/// Typed, durable receipt for one automatic Green Spine regression sweep.
///
/// The receipt is stored once per full commit revision in
/// `<git-common-dir>/tofu-green-spine/sweeps.json`; re-enqueueing the same
/// revision never schedules a second run.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GreenSpineSweepReceipt {
    pub revision: String,
    pub trigger: GreenSpineSweepTrigger,
    pub status: GreenSpineSweepStatus,
    pub requested_at_ms: u64,
    #[serde(default)]
    pub started_at_ms: Option<u64>,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
    #[serde(default)]
    pub report: Option<GreenSpineReport>,
    #[serde(default)]
    pub error: Option<String>,
}

/// What an enqueue attempt did for a revision.
#[derive(Debug, Clone)]
pub enum GreenSpineSweepEnqueue {
    /// A new pending sweep receipt was persisted.
    Enqueued(GreenSpineSweepReceipt),
    /// The revision already has a receipt (pending, running, passed, or failed).
    Duplicate(GreenSpineSweepReceipt),
    /// No `.tofu/green-spine.json` or `TOFU_GREEN_SPINE_CHECK_CMD` is configured.
    NotConfigured,
    /// The path is not a Git checkout, so the shared sweep ledger cannot be resolved.
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GreenSpineSweepLedger {
    version: u32,
    sweeps: BTreeMap<String, GreenSpineSweepReceipt>,
}

impl Default for GreenSpineSweepLedger {
    fn default() -> Self {
        Self {
            version: GREEN_SPINE_SWEEP_LEDGER_VERSION,
            sweeps: BTreeMap::new(),
        }
    }
}

struct GreenSpineSweepLease(File);

impl Drop for GreenSpineSweepLease {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

fn green_spine_sweep_dir(repo_root: &Path) -> Option<PathBuf> {
    let key = repo_root.to_string_lossy();
    resolve_git_common_dir(&key).map(|dir| dir.join(GREEN_SPINE_SWEEP_DIRNAME))
}

fn normalize_green_spine_sweep_revision(revision: &str) -> ProjectResult<String> {
    let revision = revision.trim();
    if !matches!(revision.len(), 40 | 64) || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ProjectError::value(format!(
            "invalid green-spine sweep revision: {revision:?}"
        )));
    }
    Ok(revision.to_ascii_lowercase())
}

fn open_green_spine_sweep_lock(dir: &Path) -> ProjectResult<GreenSpineSweepLease> {
    match crate::fs_compat::create_dir_private(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let file = crate::fs_compat::open_lockfile_nofollow(&dir.join(GREEN_SPINE_SWEEP_LOCK_FILE))?;
    FileExt::lock_exclusive(&file)?;
    Ok(GreenSpineSweepLease(file))
}

fn active_sweep_lock_path(dir: &Path, revision: &str) -> PathBuf {
    dir.join(format!("active-{revision}.lock"))
}

fn try_open_active_sweep_lock(
    dir: &Path,
    revision: &str,
) -> ProjectResult<Option<GreenSpineSweepLease>> {
    let path = active_sweep_lock_path(dir, revision);
    let file = crate::fs_compat::open_lockfile_nofollow(&path)?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(GreenSpineSweepLease(file))),
        Err(err)
            if err.kind() == std::io::ErrorKind::WouldBlock
                || err.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
        {
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

fn parse_green_spine_sweep_ledger(bytes: &[u8]) -> Result<GreenSpineSweepLedger, String> {
    let ledger: GreenSpineSweepLedger =
        serde_json::from_slice(bytes).map_err(|error| format!("invalid sweep ledger: {error}"))?;
    if ledger.version != GREEN_SPINE_SWEEP_LEDGER_VERSION {
        return Err(format!(
            "unsupported green-spine sweep ledger version {}",
            ledger.version
        ));
    }
    Ok(ledger)
}

fn load_green_spine_sweep_ledger(dir: &Path) -> ProjectResult<GreenSpineSweepLedger> {
    let path = dir.join(GREEN_SPINE_SWEEP_LEDGER_FILE);
    let loaded = crate::state_file::load_document(
        &path,
        GREEN_SPINE_SWEEP_LEDGER_KIND,
        parse_green_spine_sweep_ledger,
        GreenSpineSweepLedger::default,
    )?;
    Ok(loaded.value)
}

fn save_green_spine_sweep_ledger(dir: &Path, ledger: &GreenSpineSweepLedger) -> ProjectResult<()> {
    let path = dir.join(GREEN_SPINE_SWEEP_LEDGER_FILE);
    let bytes = serde_json::to_vec(ledger)
        .map_err(|error| ProjectError::runtime(format!("serialize sweep ledger: {error}")))?;
    crate::state_file::write_document(&path, GREEN_SPINE_SWEEP_LEDGER_KIND, &bytes)?;
    Ok(())
}

fn enqueue_green_spine_sweep_in_dir(
    dir: &Path,
    revision: &str,
    trigger: GreenSpineSweepTrigger,
) -> ProjectResult<GreenSpineSweepEnqueue> {
    let _lock = open_green_spine_sweep_lock(dir)?;
    let mut ledger = load_green_spine_sweep_ledger(dir)?;
    if let Some(existing) = ledger.sweeps.get(revision) {
        return Ok(GreenSpineSweepEnqueue::Duplicate(existing.clone()));
    }
    let receipt = GreenSpineSweepReceipt {
        revision: revision.to_owned(),
        trigger,
        status: GreenSpineSweepStatus::Pending,
        requested_at_ms: now_unix_ms(),
        started_at_ms: None,
        finished_at_ms: None,
        report: None,
        error: None,
    };
    ledger.sweeps.insert(revision.to_owned(), receipt.clone());
    save_green_spine_sweep_ledger(dir, &ledger)?;
    Ok(GreenSpineSweepEnqueue::Enqueued(receipt))
}

/// Enqueue one automatic Green Spine regression sweep for `revision`.
///
/// Idempotent per full commit revision: an existing receipt (pending, running,
/// passed, or failed) is returned as [`GreenSpineSweepEnqueue::Duplicate`] and
/// no second run is scheduled.
pub fn enqueue_green_spine_sweep(
    repo_root: &Path,
    revision: &str,
    trigger: GreenSpineSweepTrigger,
) -> ProjectResult<GreenSpineSweepEnqueue> {
    let revision = normalize_green_spine_sweep_revision(revision)?;
    if load_green_spine_config(repo_root).is_none() {
        return Ok(GreenSpineSweepEnqueue::NotConfigured);
    }
    let Some(dir) = green_spine_sweep_dir(repo_root) else {
        return Ok(GreenSpineSweepEnqueue::Unavailable);
    };
    enqueue_green_spine_sweep_in_dir(&dir, &revision, trigger)
}

/// Read the durable receipt for one revision, if a sweep was ever requested.
pub fn green_spine_sweep_receipt(
    repo_root: &Path,
    revision: &str,
) -> Option<GreenSpineSweepReceipt> {
    let revision = revision.trim().to_ascii_lowercase();
    let dir = green_spine_sweep_dir(repo_root)?;
    let ledger = load_green_spine_sweep_ledger(&dir).ok()?;
    ledger.sweeps.get(&revision).cloned()
}

/// Every durable automatic sweep receipt for this repository, oldest request first.
pub fn green_spine_sweep_receipts(repo_root: &Path) -> Vec<GreenSpineSweepReceipt> {
    let Some(dir) = green_spine_sweep_dir(repo_root) else {
        return Vec::new();
    };
    let Ok(ledger) = load_green_spine_sweep_ledger(&dir) else {
        return Vec::new();
    };
    let mut receipts: Vec<GreenSpineSweepReceipt> = ledger.sweeps.into_values().collect();
    receipts.sort_by(|left, right| {
        left.requested_at_ms
            .cmp(&right.requested_at_ms)
            .then_with(|| left.revision.cmp(&right.revision))
    });
    receipts
}

/// Consume revision request markers written by another workspace owner (for
/// example `tofu-xtask ship`, which cannot depend on this crate's layer).
///
/// Request files live under
/// `<git-common-dir>/tofu-green-spine/requests/<revision>` and carry no
/// payload; the file name is the revision. A request that already has a
/// receipt is removed without scheduling another run.
fn ingest_green_spine_sweep_requests(dir: &Path) -> ProjectResult<()> {
    let requests_dir = dir.join(GREEN_SPINE_SWEEP_REQUESTS_DIRNAME);
    let entries = match std::fs::read_dir(&requests_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut revisions = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if let Ok(revision) = normalize_green_spine_sweep_revision(&name) {
            revisions.push(revision);
        }
    }
    revisions.sort();
    revisions.dedup();
    for revision in revisions {
        match enqueue_green_spine_sweep_in_dir(dir, &revision, GreenSpineSweepTrigger::Ship) {
            Ok(GreenSpineSweepEnqueue::Enqueued(_) | GreenSpineSweepEnqueue::Duplicate(_)) => {
                let _ = std::fs::remove_file(requests_dir.join(&revision));
            }
            Ok(_) => {}
            Err(error) => {
                eprintln!("green-spine sweep request {revision}: {error}");
            }
        }
    }
    Ok(())
}

fn claim_pending_green_spine_sweep(
    dir: &Path,
) -> ProjectResult<Option<(GreenSpineSweepReceipt, GreenSpineSweepLease)>> {
    let _lock = open_green_spine_sweep_lock(dir)?;
    let mut ledger = load_green_spine_sweep_ledger(dir)?;

    // Recover any sweep left in `Running` by a crashed process: if its
    // per-revision active execution lock is uncontended, no live worker owns
    // it, so return it to `Pending` immediately without any timeout heuristic.
    let mut recovered_any = false;
    let running_revs: Vec<String> = ledger
        .sweeps
        .values()
        .filter(|receipt| receipt.status == GreenSpineSweepStatus::Running)
        .map(|receipt| receipt.revision.clone())
        .collect();
    for rev in running_revs {
        if let Ok(Some(probe_lease)) = try_open_active_sweep_lock(dir, &rev) {
            drop(probe_lease);
            if let Some(receipt) = ledger.sweeps.get_mut(&rev) {
                receipt.status = GreenSpineSweepStatus::Pending;
                receipt.started_at_ms = None;
                recovered_any = true;
            }
        }
    }

    let next = ledger
        .sweeps
        .values()
        .filter(|receipt| receipt.status == GreenSpineSweepStatus::Pending)
        .min_by(|left, right| {
            left.requested_at_ms
                .cmp(&right.requested_at_ms)
                .then_with(|| left.revision.cmp(&right.revision))
        })
        .map(|receipt| receipt.revision.clone());
    let Some(revision) = next else {
        if recovered_any {
            save_green_spine_sweep_ledger(dir, &ledger)?;
        }
        return Ok(None);
    };
    let Some(active_lease) = try_open_active_sweep_lock(dir, &revision)? else {
        if recovered_any {
            save_green_spine_sweep_ledger(dir, &ledger)?;
        }
        return Ok(None);
    };
    let Some(receipt) = ledger.sweeps.get_mut(&revision) else {
        return Ok(None);
    };
    receipt.status = GreenSpineSweepStatus::Running;
    receipt.started_at_ms = Some(now_unix_ms());
    let claimed = receipt.clone();
    save_green_spine_sweep_ledger(dir, &ledger)?;
    Ok(Some((claimed, active_lease)))
}

fn finish_green_spine_sweep(
    dir: &Path,
    receipt: GreenSpineSweepReceipt,
) -> ProjectResult<GreenSpineSweepReceipt> {
    let _lock = open_green_spine_sweep_lock(dir)?;
    let mut ledger = load_green_spine_sweep_ledger(dir)?;
    ledger
        .sweeps
        .insert(receipt.revision.clone(), receipt.clone());
    save_green_spine_sweep_ledger(dir, &ledger)?;
    Ok(receipt)
}

/// Run every pending automatic Green Spine sweep in request order, returning
/// the completed receipts.
///
/// A revision is claimed (`pending -> running`) under the ledger lock together
/// with a per-revision active-run flock before the check command runs, so
/// concurrent server and ship workers never execute the same revision twice,
/// while a sweep abandoned by a crashed process recovers automatically on the
/// next drain. A missing GreenSpine configuration leaves pending receipts
/// untouched until one exists.
pub fn drain_pending_green_spine_sweeps(repo_root: &Path) -> Vec<GreenSpineSweepReceipt> {
    let Some(dir) = green_spine_sweep_dir(repo_root) else {
        return Vec::new();
    };
    let Some(config) = load_green_spine_config(repo_root) else {
        return Vec::new();
    };
    if let Err(error) = ingest_green_spine_sweep_requests(&dir) {
        eprintln!("green-spine sweep requests: {error}");
    }
    let mut completed = Vec::new();
    loop {
        let (mut receipt, active_lease) = match claim_pending_green_spine_sweep(&dir) {
            Ok(Some(pair)) => pair,
            Ok(None) => break,
            Err(error) => {
                eprintln!("green-spine sweep claim: {error}");
                break;
            }
        };
        let revision = receipt.revision.clone();
        let report = verify_and_bisect_green_spine_with(
            repo_root,
            std::slice::from_ref(&receipt.revision),
            &config,
            &std::env::temp_dir(),
            "git",
            GREEN_SPINE_GIT_TIMEOUT,
        );
        receipt.status = if report.passed {
            GreenSpineSweepStatus::Passed
        } else {
            GreenSpineSweepStatus::Failed
        };
        receipt.report = Some(report);
        receipt.finished_at_ms = Some(now_unix_ms());
        let finished = finish_green_spine_sweep(&dir, receipt);
        drop(active_lease);
        let _ = std::fs::remove_file(active_sweep_lock_path(&dir, &revision));
        match finished {
            Ok(receipt) => completed.push(receipt),
            Err(error) => {
                eprintln!("green-spine sweep completion: {error}");
                break;
            }
        }
    }
    completed
}

/// Extract distinct relative file paths mentioned in a unified diff or tool args.
pub fn dedup_relative_paths<I, S>(paths: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut set = BTreeSet::new();
    for p in paths {
        let norm = p.as_ref().trim().trim_start_matches("./").to_owned();
        if !norm.is_empty() {
            set.insert(norm);
        }
    }
    set.into_iter().collect()
}

#[cfg(test)]
#[path = "green_spine_tests.rs"]
mod tests;
