//! Native Rust landing, Green Spine verification state machine, O(log N)
//! first-parent bisect, object-only auto-revert, and worktree audit authority.
//!
//! Backed by vendored libgit2 (`git2`); zero external `git` subprocesses.
//! Durable state lives at `<git-common-dir>/tofu-green-spine.json` and is
//! published atomically via temp-file write + fsync + rename + parent-dir fsync
//! under an exclusive `flock` on `<git-common-dir>/tofu-green-spine.lock`.
//! Verified history is anchored at `refs/tofu/verified` via compare-and-swap.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use git2::{
    Commit, DiffOptions, MergeOptions, Oid, Repository, Signature, StatusOptions, StatusShow,
};
use rustix::fs::{flock, fsync, FlockOperation};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

pub const VERIFIED_REF: &str = "refs/tofu/verified";
pub const REPAIR_BRANCH_PREFIX: &str = "repair/";
pub const STATE_FILE_NAME: &str = "tofu-green-spine.json";
pub const LOCK_FILE_NAME: &str = "tofu-green-spine.lock";
pub const STATE_VERSION: u32 = 1;
const RECENT_EVENT_LIMIT: usize = 50;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpineCommit {
    pub sha: String,
    pub short_sha: String,
    pub is_merge: bool,
    pub parent1: Option<String>,
    pub parent2: Option<String>,
    pub subject: String,
    pub branch: Option<String>,
    pub owner_conversation: Option<String>,
    pub owner_user_id: Option<i64>,
    pub revert_of: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchPlan {
    pub target_ref: String,
    pub verified_ref: String,
    pub base_sha: String,
    pub head_sha: String,
    pub up_to_date: bool,
    pub bootstrapped: bool,
    pub diverged: bool,
    pub commits: Vec<SpineCommit>,
    pub changed_paths: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectProbe {
    pub index: usize,
    pub sha: String,
    pub verdict: String,
    pub phase: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectSession {
    pub base_sha: String,
    pub head_sha: String,
    pub failing_nodeids: Vec<String>,
    pub spine: Vec<SpineCommit>,
    pub low_idx: usize,
    pub high_idx: usize,
    pub phase: String,
    pub current_probe_idx: Option<usize>,
    pub skipped: Vec<usize>,
    pub probes: Vec<BisectProbe>,
    pub outcome: String,
    pub culprit: Option<SpineCommit>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectStepResult {
    pub outcome: String,
    pub phase: String,
    pub probe_sha: Option<String>,
    pub probe_index: Option<usize>,
    pub remaining_steps_estimate: usize,
    pub culprit: Option<SpineCommit>,
    pub session: BisectSession,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpineEvent {
    pub timestamp_epoch_s: u64,
    pub kind: String,
    pub sha: String,
    pub detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GreenSpineState {
    pub version: u32,
    pub verified_ref: String,
    pub target_ref: String,
    pub verified_sha: String,
    pub status: String,
    pub active_batch: Option<BatchPlan>,
    pub bisect: Option<BisectSession>,
    pub last_updated_epoch_s: u64,
    pub recent_events: Vec<SpineEvent>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpineStatus {
    pub repo_root: String,
    pub common_dir: String,
    pub target_ref: String,
    pub head_sha: String,
    pub verified_ref: String,
    pub verified_sha: Option<String>,
    pub unverified_count: usize,
    pub diverged: bool,
    pub state: GreenSpineState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvanceResult {
    pub ok: bool,
    pub verified_ref: String,
    pub previous_sha: Option<String>,
    pub verified_sha: String,
    pub state: GreenSpineState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictEntry {
    pub path: String,
    pub ancestor: Option<String>,
    pub ours: Option<String>,
    pub theirs: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeTreeResult {
    pub clean: bool,
    pub ours: String,
    pub theirs: String,
    pub tree: Option<String>,
    pub conflicts: Vec<ConflictEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrepareRevertResult {
    pub ok: bool,
    pub status: String,
    pub onto: String,
    pub culprit: SpineCommit,
    pub revert_commit: Option<String>,
    pub revert_tree: Option<String>,
    pub repair_branch: Option<String>,
    pub conflicts: Vec<ConflictEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeAuditItem {
    pub name: String,
    pub admin_dir: String,
    pub checkout_path: Option<String>,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    pub classification: String,
    pub pruned: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeAuditReport {
    pub repo_root: String,
    pub common_dir: String,
    pub trunk_ref: String,
    pub trunk_sha: String,
    pub prune: bool,
    pub total: usize,
    pub pruned_count: usize,
    pub kept_count: usize,
    pub by_class: BTreeMap<String, usize>,
    pub tofu_refs: BTreeMap<String, usize>,
    pub items: Vec<WorktreeAuditItem>,
}

fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn io_err(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn git_err(err: git2::Error) -> io::Error {
    io::Error::new(io::ErrorKind::Other, err.to_string())
}

struct SpineLock {
    _file: File,
}

impl SpineLock {
    fn acquire(common_dir: &Path) -> io::Result<Self> {
        let lock_path = common_dir.join(LOCK_FILE_NAME);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&lock_path)?;
        flock(&file, FlockOperation::LockExclusive)
            .map_err(|err| io::Error::from_raw_os_error(err.raw_os_error()))?;
        Ok(Self { _file: file })
    }
}

fn open_repo(path: &Path) -> io::Result<Repository> {
    Repository::discover(path).map_err(git_err)
}

fn repo_root_string(repo: &Repository) -> String {
    repo.workdir()
        .unwrap_or_else(|| repo.path())
        .to_string_lossy()
        .into_owned()
}

fn resolve_target_ref(repo: &Repository, target_ref: Option<&str>) -> io::Result<(String, Oid)> {
    if let Some(name) = target_ref {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            let full = if trimmed.starts_with("refs/") || trimmed == "HEAD" {
                trimmed.to_string()
            } else {
                format!("refs/heads/{trimmed}")
            };
            let obj = repo.revparse_single(&full).map_err(git_err)?;
            let commit = obj.peel_to_commit().map_err(git_err)?;
            return Ok((full, commit.id()));
        }
    }
    let head = repo.head().map_err(git_err)?;
    let ref_name = head
        .name()
        .map(str::to_owned)
        .unwrap_or_else(|| "HEAD".to_string());
    let commit = head.peel_to_commit().map_err(git_err)?;
    Ok((ref_name, commit.id()))
}

fn is_ancestor(repo: &Repository, ancestor: Oid, descendant: Oid) -> io::Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    repo.graph_descendant_of(descendant, ancestor).map_err(git_err)
}

pub fn parse_commit_provenance(commit: &Commit<'_>) -> SpineCommit {
    let sha = commit.id().to_string();
    let short_sha = sha.chars().take(12).collect();
    let parent_count = commit.parent_count();
    let parent1 = commit.parent_id(0).ok().map(|id| id.to_string());
    let parent2 = commit.parent_id(1).ok().map(|id| id.to_string());
    let subject = commit.summary().unwrap_or("").trim().to_string();
    let message = commit.message().unwrap_or("");

    let mut branch: Option<String> = None;
    let mut owner_conversation: Option<String> = None;
    let mut owner_user_id: Option<i64> = None;
    let mut revert_of: Option<String> = None;

    for raw_line in message.lines() {
        let line = raw_line.trim();
        if let Some((raw_key, raw_val)) = line.split_once(':') {
            let key = raw_key.trim().to_ascii_lowercase();
            let val = raw_val.trim();
            if val.is_empty() {
                continue;
            }
            match key.as_str() {
                "tofu-lane-branch" => branch = Some(val.to_string()),
                "tofu-lane-owner" => owner_conversation = Some(val.to_string()),
                "tofu-lane-user-id" => {
                    if let Ok(parsed) = val.parse::<i64>() {
                        owner_user_id = Some(parsed);
                    }
                }
                "tofu-revert-of" => revert_of = Some(val.to_string()),
                _ => {}
            }
        }
    }

    if branch.is_none() {
        if let Some(rest) = subject.strip_prefix("Merge branch '") {
            if let Some(end) = rest.find('\'') {
                let candidate = rest[..end].trim();
                if !candidate.is_empty() {
                    branch = Some(candidate.to_string());
                }
            }
        }
    }

    SpineCommit {
        sha,
        short_sha,
        is_merge: parent_count > 1,
        parent1,
        parent2,
        subject,
        branch,
        owner_conversation,
        owner_user_id,
        revert_of,
    }
}

fn first_parent_spine(
    repo: &Repository,
    base_oid: Oid,
    head_oid: Oid,
) -> io::Result<Vec<SpineCommit>> {
    let mut commits = Vec::new();
    let mut cur_oid = head_oid;
    let mut guard = 0usize;
    while cur_oid != base_oid {
        guard += 1;
        if guard > 100_000 {
            return Err(io_err(format!(
                "first-parent walk exceeded safety bound between {base_oid} and {head_oid}"
            )));
        }
        let commit = repo.find_commit(cur_oid).map_err(git_err)?;
        commits.push(parse_commit_provenance(&commit));
        match commit.parent_id(0) {
            Ok(parent_oid) => cur_oid = parent_oid,
            Err(_) => {
                return Err(io_err(format!(
                    "commit {base_oid} is not on the first-parent lineage of {head_oid}"
                )));
            }
        }
    }
    commits.reverse();
    Ok(commits)
}

fn changed_paths_between(repo: &Repository, base_oid: Oid, head_oid: Oid) -> io::Result<Vec<String>> {
    if base_oid == head_oid {
        return Ok(Vec::new());
    }
    let base_tree = repo.find_commit(base_oid).map_err(git_err)?.tree().map_err(git_err)?;
    let head_tree = repo.find_commit(head_oid).map_err(git_err)?.tree().map_err(git_err)?;
    let mut opts = DiffOptions::new();
    opts.include_typechange(true);
    let diff = repo
        .diff_tree_to_tree(Some(&base_tree), Some(&head_tree), Some(&mut opts))
        .map_err(git_err)?;
    let mut paths = BTreeSet::new();
    for delta in diff.deltas() {
        if let Some(p) = delta.old_file().path().and_then(|p| p.to_str()) {
            paths.insert(p.to_string());
        }
        if let Some(p) = delta.new_file().path().and_then(|p| p.to_str()) {
            paths.insert(p.to_string());
        }
    }
    Ok(paths.into_iter().collect())
}

fn default_state(target_ref: &str, verified_sha: &str) -> GreenSpineState {
    GreenSpineState {
        version: STATE_VERSION,
        verified_ref: VERIFIED_REF.to_string(),
        target_ref: target_ref.to_string(),
        verified_sha: verified_sha.to_string(),
        status: "idle".to_string(),
        active_batch: None,
        bisect: None,
        last_updated_epoch_s: now_epoch_s(),
        recent_events: Vec::new(),
    }
}

fn load_state(common_dir: &Path, target_ref: &str, verified_sha: &str) -> GreenSpineState {
    let path = common_dir.join(STATE_FILE_NAME);
    match fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str::<GreenSpineState>(&raw)
            .unwrap_or_else(|_| default_state(target_ref, verified_sha)),
        Err(_) => default_state(target_ref, verified_sha),
    }
}

fn save_state_atomic(common_dir: &Path, state: &mut GreenSpineState) -> io::Result<()> {
    state.version = STATE_VERSION;
    state.last_updated_epoch_s = now_epoch_s();
    if state.recent_events.len() > RECENT_EVENT_LIMIT {
        let excess = state.recent_events.len() - RECENT_EVENT_LIMIT;
        state.recent_events.drain(0..excess);
    }
    let payload = serde_json::to_vec_pretty(state).map_err(|e| io_err(e.to_string()))?;
    let mut tmp = NamedTempFile::new_in(common_dir)?;
    tmp.write_all(&payload)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    let target = common_dir.join(STATE_FILE_NAME);
    tmp.persist(&target).map_err(|e| e.error)?;
    if let Ok(dir) = File::open(common_dir) {
        let _ = fsync(&dir);
    }
    Ok(())
}

fn push_event(state: &mut GreenSpineState, kind: &str, sha: &str, detail: &str) {
    state.recent_events.push(SpineEvent {
        timestamp_epoch_s: now_epoch_s(),
        kind: kind.to_string(),
        sha: sha.to_string(),
        detail: detail.to_string(),
    });
}

pub fn status(repo_path: &Path, target_ref: Option<&str>) -> io::Result<SpineStatus> {
    let repo = open_repo(repo_path)?;
    let common_dir = repo.commondir().to_path_buf();
    let (resolved_target, head_oid) = resolve_target_ref(&repo, target_ref)?;
    let verified_oid = repo
        .find_reference(VERIFIED_REF)
        .ok()
        .and_then(|r| r.peel_to_commit().ok())
        .map(|c| c.id());
    let mut diverged = false;
    let unverified_count = match verified_oid {
        None => 0,
        Some(v_oid) if v_oid == head_oid => 0,
        Some(v_oid) => {
            if is_ancestor(&repo, v_oid, head_oid)? {
                first_parent_spine(&repo, v_oid, head_oid)
                    .map(|v| v.len())
                    .unwrap_or_else(|_| {
                        diverged = true;
                        0
                    })
            } else {
                diverged = true;
                0
            }
        }
    };
    let verified_sha_str = verified_oid.map(|o| o.to_string());
    let mut state = load_state(
        &common_dir,
        &resolved_target,
        verified_sha_str.as_deref().unwrap_or(""),
    );
    if let Some(ref v) = verified_sha_str {
        if state.verified_sha.is_empty() {
            state.verified_sha = v.clone();
        }
    }
    Ok(SpineStatus {
        repo_root: repo_root_string(&repo),
        common_dir: common_dir.to_string_lossy().into_owned(),
        target_ref: resolved_target,
        head_sha: head_oid.to_string(),
        verified_ref: VERIFIED_REF.to_string(),
        verified_sha: verified_sha_str,
        unverified_count,
        diverged,
        state,
    })
}

pub fn plan_batch(
    repo_path: &Path,
    target_ref: Option<&str>,
    mark_active: bool,
) -> io::Result<BatchPlan> {
    let repo = open_repo(repo_path)?;
    let common_dir = repo.commondir().to_path_buf();
    let _lock = SpineLock::acquire(&common_dir)?;
    let (resolved_target, head_oid) = resolve_target_ref(&repo, target_ref)?;

    let verified_ref_obj = repo.find_reference(VERIFIED_REF).ok();
    let verified_oid = verified_ref_obj
        .as_ref()
        .and_then(|r| r.peel_to_commit().ok())
        .map(|c| c.id());

    let mut state = load_state(&common_dir, &resolved_target, &head_oid.to_string());
    state.target_ref = resolved_target.clone();

    if verified_oid.is_none() {
        repo.reference(
            VERIFIED_REF,
            head_oid,
            false,
            "tofu-green-spine: bootstrap verified ref",
        )
        .map_err(git_err)?;
        state.verified_sha = head_oid.to_string();
        state.status = "idle".to_string();
        state.active_batch = None;
        state.bisect = None;
        push_event(
            &mut state,
            "bootstrap",
            &head_oid.to_string(),
            &format!("bootstrapped {VERIFIED_REF} at {resolved_target}"),
        );
        save_state_atomic(&common_dir, &mut state)?;
        return Ok(BatchPlan {
            target_ref: resolved_target,
            verified_ref: VERIFIED_REF.to_string(),
            base_sha: head_oid.to_string(),
            head_sha: head_oid.to_string(),
            up_to_date: true,
            bootstrapped: true,
            diverged: false,
            commits: Vec::new(),
            changed_paths: Vec::new(),
        });
    }

    let v_oid = verified_oid.unwrap();
    if v_oid == head_oid {
        return Ok(BatchPlan {
            target_ref: resolved_target,
            verified_ref: VERIFIED_REF.to_string(),
            base_sha: v_oid.to_string(),
            head_sha: head_oid.to_string(),
            up_to_date: true,
            bootstrapped: false,
            diverged: false,
            commits: Vec::new(),
            changed_paths: Vec::new(),
        });
    }

    let mut diverged = false;
    let base_oid = if is_ancestor(&repo, v_oid, head_oid)? {
        // Verify v_oid is on first-parent lineage of head_oid; if not, anchor at merge-base.
        match first_parent_spine(&repo, v_oid, head_oid) {
            Ok(_) => v_oid,
            Err(_) => {
                diverged = true;
                repo.merge_base(v_oid, head_oid).unwrap_or(v_oid)
            }
        }
    } else {
        diverged = true;
        repo.merge_base(v_oid, head_oid).unwrap_or(head_oid)
    };

    let commits = if base_oid == head_oid {
        Vec::new()
    } else {
        match first_parent_spine(&repo, base_oid, head_oid) {
            Ok(c) => c,
            Err(_) => {
                diverged = true;
                vec![parse_commit_provenance(
                    &repo.find_commit(head_oid).map_err(git_err)?,
                )]
            }
        }
    };
    let changed_paths = changed_paths_between(&repo, base_oid, head_oid)?;
    let plan = BatchPlan {
        target_ref: resolved_target,
        verified_ref: VERIFIED_REF.to_string(),
        base_sha: base_oid.to_string(),
        head_sha: head_oid.to_string(),
        up_to_date: commits.is_empty() && !diverged,
        bootstrapped: false,
        diverged,
        commits,
        changed_paths,
    };

    if mark_active && !plan.up_to_date {
        state.verified_sha = v_oid.to_string();
        state.status = "verifying".to_string();
        state.active_batch = Some(plan.clone());
        push_event(
            &mut state,
            "batch-started",
            &plan.head_sha,
            &format!(
                "verifying {} commit(s), {} changed path(s) from {}",
                plan.commits.len(),
                plan.changed_paths.len(),
                &plan.base_sha[..plan.base_sha.len().min(12)]
            ),
        );
        save_state_atomic(&common_dir, &mut state)?;
    }

    Ok(plan)
}

pub fn advance_verified(
    repo_path: &Path,
    expected_base: Option<&str>,
    target_rev: &str,
    target_ref: Option<&str>,
    detail: Option<&str>,
) -> io::Result<AdvanceResult> {
    let repo = open_repo(repo_path)?;
    let common_dir = repo.commondir().to_path_buf();
    let _lock = SpineLock::acquire(&common_dir)?;
    let (resolved_target, _) = resolve_target_ref(&repo, target_ref)?;

    let target_oid = repo
        .revparse_single(target_rev)
        .map_err(git_err)?
        .peel_to_commit()
        .map_err(git_err)?
        .id();

    let previous_oid = repo
        .find_reference(VERIFIED_REF)
        .ok()
        .and_then(|r| r.target());

    let log_msg = detail
        .filter(|s| !s.trim().is_empty())
        .map(|s| format!("tofu-green-spine: {s}"))
        .unwrap_or_else(|| "tofu-green-spine: verified green batch".to_string());

    if let Some(expected_str) = expected_base.filter(|s| !s.trim().is_empty()) {
        let expected_oid = Oid::from_str(expected_str.trim()).map_err(git_err)?;
        repo.reference_matching(VERIFIED_REF, target_oid, true, expected_oid, &log_msg)
            .map_err(git_err)?;
    } else {
        repo.reference(VERIFIED_REF, target_oid, true, &log_msg)
            .map_err(git_err)?;
    }

    let mut state = load_state(&common_dir, &resolved_target, &target_oid.to_string());
    state.target_ref = resolved_target;
    state.verified_sha = target_oid.to_string();
    state.status = "idle".to_string();
    state.active_batch = None;
    state.bisect = None;
    push_event(
        &mut state,
        "verified",
        &target_oid.to_string(),
        detail.unwrap_or("batch passed verification"),
    );
    save_state_atomic(&common_dir, &mut state)?;

    Ok(AdvanceResult {
        ok: true,
        verified_ref: VERIFIED_REF.to_string(),
        previous_sha: previous_oid.map(|o| o.to_string()),
        verified_sha: target_oid.to_string(),
        state,
    })
}

pub fn record_status(
    repo_path: &Path,
    status_name: &str,
    kind: &str,
    sha: &str,
    detail: &str,
    target_ref: Option<&str>,
) -> io::Result<GreenSpineState> {
    let repo = open_repo(repo_path)?;
    let common_dir = repo.commondir().to_path_buf();
    let _lock = SpineLock::acquire(&common_dir)?;
    let (resolved_target, _) = resolve_target_ref(&repo, target_ref)?;
    let verified_sha = repo
        .find_reference(VERIFIED_REF)
        .ok()
        .and_then(|r| r.peel_to_commit().ok())
        .map(|c| c.id().to_string())
        .unwrap_or_default();
    let mut state = load_state(&common_dir, &resolved_target, &verified_sha);
    state.target_ref = resolved_target;
    if !verified_sha.is_empty() {
        state.verified_sha = verified_sha;
    }
    state.status = status_name.to_string();
    if status_name == "idle" {
        state.active_batch = None;
        state.bisect = None;
    }
    push_event(&mut state, kind, sha, detail);
    save_state_atomic(&common_dir, &mut state)?;
    Ok(state)
}

fn remaining_bisect_steps(low: usize, high: usize, skipped: &[usize]) -> usize {
    let candidates = ((low + 1)..high).filter(|i| !skipped.contains(i)).count();
    if candidates == 0 {
        return 0;
    }
    (usize::BITS - candidates.leading_zeros()) as usize
}

fn pick_next_probe(low: usize, high: usize, skipped: &[usize]) -> Option<usize> {
    if high <= low + 1 {
        return None;
    }
    let ideal = low + (high - low) / 2;
    let mut best: Option<(usize, usize)> = None;
    for idx in (low + 1)..high {
        if skipped.contains(&idx) {
            continue;
        }
        let dist = idx.abs_diff(ideal);
        match best {
            None => best = Some((dist, idx)),
            Some((best_dist, _)) if dist < best_dist => best = Some((dist, idx)),
            _ => {}
        }
    }
    best.map(|(_, idx)| idx)
}

pub fn bisect_start(
    repo_path: &Path,
    base_rev: &str,
    head_rev: &str,
    failing_nodeids: Vec<String>,
    target_ref: Option<&str>,
) -> io::Result<BisectStepResult> {
    if failing_nodeids.is_empty() {
        return Err(io_err("bisect requires at least one failing test nodeid"));
    }
    let repo = open_repo(repo_path)?;
    let common_dir = repo.commondir().to_path_buf();
    let _lock = SpineLock::acquire(&common_dir)?;
    let (resolved_target, _) = resolve_target_ref(&repo, target_ref)?;

    let base_commit = repo
        .revparse_single(base_rev)
        .map_err(git_err)?
        .peel_to_commit()
        .map_err(git_err)?;
    let head_commit = repo
        .revparse_single(head_rev)
        .map_err(git_err)?
        .peel_to_commit()
        .map_err(git_err)?;

    let tail = first_parent_spine(&repo, base_commit.id(), head_commit.id())?;
    if tail.is_empty() {
        return Err(io_err("cannot bisect empty commit range (base == head)"));
    }

    let mut spine = Vec::with_capacity(tail.len() + 1);
    spine.push(parse_commit_provenance(&base_commit));
    spine.extend(tail);
    let high_idx = spine.len() - 1;

    let session = BisectSession {
        base_sha: base_commit.id().to_string(),
        head_sha: head_commit.id().to_string(),
        failing_nodeids,
        spine,
        low_idx: 0,
        high_idx,
        phase: "verify-base".to_string(),
        current_probe_idx: Some(0),
        skipped: Vec::new(),
        probes: Vec::new(),
        outcome: "probing".to_string(),
        culprit: None,
    };

    let probe_sha = Some(session.spine[0].sha.clone());
    let est = 1 + remaining_bisect_steps(0, high_idx, &[]);

    let mut state = load_state(&common_dir, &resolved_target, &base_commit.id().to_string());
    state.status = "bisecting".to_string();
    state.bisect = Some(session.clone());
    push_event(
        &mut state,
        "bisect-started",
        &head_commit.id().to_string(),
        &format!(
            "bisecting {} commit(s) for {} failing nodeid(s)",
            high_idx,
            session.failing_nodeids.len()
        ),
    );
    save_state_atomic(&common_dir, &mut state)?;

    Ok(BisectStepResult {
        outcome: "probing".to_string(),
        phase: "verify-base".to_string(),
        probe_sha,
        probe_index: Some(0),
        remaining_steps_estimate: est,
        culprit: None,
        session,
    })
}

pub fn bisect_record(
    repo_path: &Path,
    probe_sha: &str,
    verdict: &str,
    target_ref: Option<&str>,
) -> io::Result<BisectStepResult> {
    let verdict_norm = verdict.trim().to_ascii_lowercase();
    if !matches!(verdict_norm.as_str(), "pass" | "fail" | "skip" | "error") {
        return Err(io_err(format!(
            "invalid bisect verdict {verdict:?}; expected pass|fail|skip|error"
        )));
    }
    let repo = open_repo(repo_path)?;
    let common_dir = repo.commondir().to_path_buf();
    let _lock = SpineLock::acquire(&common_dir)?;
    let (resolved_target, _) = resolve_target_ref(&repo, target_ref)?;
    let mut state = load_state(&common_dir, &resolved_target, "");

    let mut session = state
        .bisect
        .clone()
        .ok_or_else(|| io_err("no active bisect session in green spine state"))?;

    let probe_idx = session
        .current_probe_idx
        .ok_or_else(|| io_err(format!("bisect session already concluded ({})", session.outcome)))?;
    let expected_sha = session
        .spine
        .get(probe_idx)
        .map(|c| c.sha.as_str())
        .ok_or_else(|| io_err("corrupt bisect probe index"))?;
    if !expected_sha.starts_with(probe_sha.trim()) && probe_sha.trim() != expected_sha {
        return Err(io_err(format!(
            "bisect probe mismatch: expected {expected_sha}, got {probe_sha}"
        )));
    }

    session.probes.push(BisectProbe {
        index: probe_idx,
        sha: expected_sha.to_string(),
        verdict: verdict_norm.clone(),
        phase: session.phase.clone(),
    });

    if session.phase == "verify-base" {
        match verdict_norm.as_str() {
            "fail" => {
                session.outcome = "preexisting-failure".to_string();
                session.current_probe_idx = None;
                state.status = "blocked".to_string();
                push_event(
                    &mut state,
                    "bisect-preexisting",
                    &session.base_sha,
                    "base verified commit also failed; refusing to revert innocent batch",
                );
            }
            "skip" | "error" => {
                session.outcome = "inconclusive".to_string();
                session.current_probe_idx = None;
                state.status = "blocked".to_string();
                push_event(
                    &mut state,
                    "bisect-inconclusive",
                    &session.base_sha,
                    "base probe could not be evaluated cleanly",
                );
            }
            "pass" => {
                session.phase = "search".to_string();
                if session.high_idx == session.low_idx + 1 {
                    let culprit = session.spine[session.high_idx].clone();
                    session.outcome = "culprit-found".to_string();
                    session.current_probe_idx = None;
                    session.culprit = Some(culprit.clone());
                    state.status = "reverting".to_string();
                    push_event(
                        &mut state,
                        "bisect-culprit",
                        &culprit.sha,
                        &format!(
                            "isolated culprit {} ({})",
                            culprit.short_sha,
                            culprit.branch.as_deref().unwrap_or(&culprit.subject)
                        ),
                    );
                } else {
                    let next = pick_next_probe(session.low_idx, session.high_idx, &session.skipped);
                    session.current_probe_idx = next;
                    session.outcome = if next.is_some() {
                        "probing".to_string()
                    } else {
                        "inconclusive".to_string()
                    };
                }
            }
            _ => unreachable!(),
        }
    } else {
        match verdict_norm.as_str() {
            "pass" => session.low_idx = probe_idx,
            "fail" => session.high_idx = probe_idx,
            "skip" | "error" => {
                if !session.skipped.contains(&probe_idx) {
                    session.skipped.push(probe_idx);
                }
            }
            _ => unreachable!(),
        }
        if session.high_idx <= session.low_idx + 1 {
            let culprit = session.spine[session.high_idx].clone();
            session.outcome = "culprit-found".to_string();
            session.current_probe_idx = None;
            session.culprit = Some(culprit.clone());
            state.status = "reverting".to_string();
            push_event(
                &mut state,
                "bisect-culprit",
                &culprit.sha,
                &format!(
                    "isolated culprit {} ({}) in {} probe(s)",
                    culprit.short_sha,
                    culprit.branch.as_deref().unwrap_or(&culprit.subject),
                    session.probes.len()
                ),
            );
        } else if let Some(next) = pick_next_probe(session.low_idx, session.high_idx, &session.skipped) {
            session.current_probe_idx = Some(next);
            session.outcome = "probing".to_string();
        } else {
            session.current_probe_idx = None;
            session.outcome = "inconclusive".to_string();
            state.status = "blocked".to_string();
            push_event(
                &mut state,
                "bisect-inconclusive",
                &session.head_sha,
                "all remaining bisect candidates were skipped or errored",
            );
        }
    }

    state.bisect = Some(session.clone());
    save_state_atomic(&common_dir, &mut state)?;

    let probe_sha_next = session
        .current_probe_idx
        .and_then(|idx| session.spine.get(idx))
        .map(|c| c.sha.clone());
    let est = if session.outcome == "probing" {
        remaining_bisect_steps(session.low_idx, session.high_idx, &session.skipped)
    } else {
        0
    };

    Ok(BisectStepResult {
        outcome: session.outcome.clone(),
        phase: session.phase.clone(),
        probe_sha: probe_sha_next,
        probe_index: session.current_probe_idx,
        remaining_steps_estimate: est,
        culprit: session.culprit.clone(),
        session,
    })
}

fn collect_conflicts(index: &git2::Index) -> io::Result<Vec<ConflictEntry>> {
    let mut by_path: BTreeMap<String, ConflictEntry> = BTreeMap::new();
    let conflicts = index.conflicts().map_err(git_err)?;
    for item in conflicts {
        let conflict = item.map_err(git_err)?;
        let path_bytes = conflict
            .our
            .as_ref()
            .or(conflict.their.as_ref())
            .or(conflict.ancestor.as_ref())
            .map(|e| e.path.clone())
            .unwrap_or_default();
        let path = String::from_utf8_lossy(&path_bytes).into_owned();
        by_path.insert(
            path.clone(),
            ConflictEntry {
                path,
                ancestor: conflict.ancestor.map(|e| e.id.to_string()),
                ours: conflict.our.map(|e| e.id.to_string()),
                theirs: conflict.their.map(|e| e.id.to_string()),
            },
        );
    }
    Ok(by_path.into_values().collect())
}

pub fn in_memory_merge(
    repo_path: &Path,
    ours_rev: &str,
    theirs_rev: &str,
) -> io::Result<MergeTreeResult> {
    let repo = open_repo(repo_path)?;
    let ours = repo
        .revparse_single(ours_rev)
        .map_err(git_err)?
        .peel_to_commit()
        .map_err(git_err)?;
    let theirs = repo
        .revparse_single(theirs_rev)
        .map_err(git_err)?
        .peel_to_commit()
        .map_err(git_err)?;
    let mut opts = MergeOptions::new();
    let mut index = repo
        .merge_commits(&ours, &theirs, Some(&mut opts))
        .map_err(git_err)?;
    if index.has_conflicts() {
        let conflicts = collect_conflicts(&index)?;
        return Ok(MergeTreeResult {
            clean: false,
            ours: ours.id().to_string(),
            theirs: theirs.id().to_string(),
            tree: None,
            conflicts,
        });
    }
    let tree_oid = index.write_tree_to(&repo).map_err(git_err)?;
    Ok(MergeTreeResult {
        clean: true,
        ours: ours.id().to_string(),
        theirs: theirs.id().to_string(),
        tree: Some(tree_oid.to_string()),
        conflicts: Vec::new(),
    })
}

fn green_spine_signature() -> io::Result<Signature<'static>> {
    let name =
        std::env::var("GIT_COMMITTER_NAME").unwrap_or_else(|_| "Tofu Green Spine".to_string());
    let email = std::env::var("GIT_COMMITTER_EMAIL")
        .unwrap_or_else(|_| "green-spine@tofu.local".to_string());
    Signature::now(&name, &email).map_err(git_err)
}

fn slugify_branch(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        "culprit".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

pub fn prepare_revert_commit(
    repo_path: &Path,
    culprit_rev: &str,
    onto_rev: Option<&str>,
    reason: &str,
    create_repair_branch: bool,
) -> io::Result<PrepareRevertResult> {
    let repo = open_repo(repo_path)?;
    let culprit = repo
        .revparse_single(culprit_rev)
        .map_err(git_err)?
        .peel_to_commit()
        .map_err(git_err)?;
    let onto = match onto_rev.filter(|s| !s.trim().is_empty()) {
        Some(rev) => repo
            .revparse_single(rev)
            .map_err(git_err)?
            .peel_to_commit()
            .map_err(git_err)?,
        None => repo.head().map_err(git_err)?.peel_to_commit().map_err(git_err)?,
    };

    let provenance = parse_commit_provenance(&culprit);
    let mainline: u32 = if culprit.parent_count() > 1 { 1 } else { 0 };
    let mut opts = MergeOptions::new();
    let mut index = repo
        .revert_commit(&culprit, &onto, mainline, Some(&mut opts))
        .map_err(git_err)?;

    if index.has_conflicts() {
        let conflicts = collect_conflicts(&index)?;
        return Ok(PrepareRevertResult {
            ok: false,
            status: "conflict".to_string(),
            onto: onto.id().to_string(),
            culprit: provenance,
            revert_commit: None,
            revert_tree: None,
            repair_branch: None,
            conflicts,
        });
    }

    let tree_oid = index.write_tree_to(&repo).map_err(git_err)?;
    let tree = repo.find_tree(tree_oid).map_err(git_err)?;
    let sig = green_spine_signature()?;

    let clean_reason = reason.replace('\r', " ").trim().to_string();
    let single_line_reason = clean_reason
        .lines()
        .next()
        .unwrap_or("reproduced regression")
        .trim()
        .to_string();

    let mut message = format!(
        "Revert \"{}\"\n\nAutomated Green Spine revert after O(log N) bisect isolated a reproduced test regression.\n\nReason: {}\n\nTofu-Revert-Of: {}\nTofu-Revert-Reason: {}\n",
        provenance.subject, clean_reason, provenance.sha, single_line_reason
    );
    if let Some(ref b) = provenance.branch {
        message.push_str(&format!("Tofu-Lane-Branch: {b}\n"));
    }
    if let Some(ref owner) = provenance.owner_conversation {
        message.push_str(&format!("Tofu-Lane-Owner: {owner}\n"));
    }
    if let Some(uid) = provenance.owner_user_id {
        message.push_str(&format!("Tofu-Lane-User-Id: {uid}\n"));
    }

    let commit_oid = repo
        .commit(None, &sig, &sig, &message, &tree, &[&onto])
        .map_err(git_err)?;

    let repair_branch = if create_repair_branch {
        let base_label = provenance
            .branch
            .as_deref()
            .unwrap_or("commit");
        let short8: String = provenance.sha.chars().take(8).collect();
        let branch_name = format!("{REPAIR_BRANCH_PREFIX}{}-{short8}", slugify_branch(base_label));
        let repair_tip = if culprit.parent_count() > 1 {
            culprit.parent(1).map_err(git_err)?
        } else {
            culprit.clone()
        };
        repo.branch(&branch_name, &repair_tip, true)
            .map_err(git_err)?;
        Some(branch_name)
    } else {
        None
    };

    Ok(PrepareRevertResult {
        ok: true,
        status: "prepared".to_string(),
        onto: onto.id().to_string(),
        culprit: provenance,
        revert_commit: Some(commit_oid.to_string()),
        revert_tree: Some(tree_oid.to_string()),
        repair_branch,
        conflicts: Vec::new(),
    })
}

fn read_active_bindings(common_dir: &Path) -> BTreeSet<PathBuf> {
    let mut roots = BTreeSet::new();
    let dir = common_dir.join("tofu-workspaces");
    let Ok(entries) = fs::read_dir(&dir) else {
        return roots;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        if let Some(root_str) = val.get("root").and_then(|v| v.as_str()) {
            let p = PathBuf::from(root_str);
            roots.insert(fs::canonicalize(&p).unwrap_or(p));
        }
    }
    roots
}

fn parse_worktree_checkout(admin_dir: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string(admin_dir.join("gitdir")).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let gitfile = PathBuf::from(trimmed);
    let resolved = if gitfile.is_absolute() {
        gitfile
    } else {
        admin_dir.join(gitfile)
    };
    if resolved.file_name().and_then(|s| s.to_str()) == Some(".git") {
        resolved.parent().map(Path::to_path_buf)
    } else {
        Some(resolved)
    }
}

fn worktree_is_dirty(checkout: &Path) -> io::Result<bool> {
    let wt_repo = Repository::open(checkout).map_err(git_err)?;
    let mut opts = StatusOptions::new();
    opts.show(StatusShow::IndexAndWorkdir)
        .include_untracked(true)
        .recurse_untracked_dirs(false)
        .include_ignored(false);
    let statuses = wt_repo.statuses(Some(&mut opts)).map_err(git_err)?;
    Ok(!statuses.is_empty())
}

fn count_tofu_refs(repo: &Repository) -> BTreeMap<String, usize> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let Ok(refs) = repo.references_glob("refs/tofu/*") else {
        return counts;
    };
    for r in refs.flatten() {
        let Some(name) = r.name() else { continue };
        let rest = name.strip_prefix("refs/tofu/").unwrap_or(name);
        let bucket = rest.split('/').next().unwrap_or("other").to_string();
        *counts.entry(bucket).or_insert(0) += 1;
    }
    counts
}

pub fn worktree_audit(repo_path: &Path, prune: bool) -> io::Result<WorktreeAuditReport> {
    let repo = open_repo(repo_path)?;
    let common_dir = repo.commondir().to_path_buf();
    let (trunk_ref, trunk_oid) = resolve_target_ref(&repo, None)?;
    let active_bindings = read_active_bindings(&common_dir);
    let tofu_refs = count_tofu_refs(&repo);

    let wt_admin_root = common_dir.join("worktrees");
    let mut items = Vec::new();
    let mut by_class: BTreeMap<String, usize> = BTreeMap::new();
    let mut pruned_count = 0usize;

    let mut admin_entries: Vec<PathBuf> = fs::read_dir(&wt_admin_root)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    admin_entries.sort();

    for admin_dir in admin_entries {
        let name = admin_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let locked = admin_dir.join("locked").exists();
        let checkout = parse_worktree_checkout(&admin_dir);
        let checkout_str = checkout.as_ref().map(|p| p.to_string_lossy().into_owned());

        let (branch, head_sha, head_oid) = match fs::read_to_string(admin_dir.join("HEAD")) {
            Ok(raw) => {
                let line = raw.trim();
                if let Some(sym) = line.strip_prefix("ref:") {
                    let refname = sym.trim();
                    let short = refname
                        .strip_prefix("refs/heads/")
                        .unwrap_or(refname)
                        .to_string();
                    let oid = repo
                        .find_reference(refname)
                        .ok()
                        .and_then(|r| r.peel_to_commit().ok())
                        .map(|c| c.id());
                    (Some(short), oid.map(|o| o.to_string()), oid)
                } else {
                    let oid = Oid::from_str(line).ok();
                    (None, oid.map(|o| o.to_string()), oid)
                }
            }
            Err(_) => (None, None, None),
        };

        let mut pruned = false;
        let (classification, detail) = if locked {
            ("locked".to_string(), "worktree has admin locked marker".to_string())
        } else if checkout.as_ref().map(|p| !p.exists()).unwrap_or(true) {
            if prune && fs::remove_dir_all(&admin_dir).is_ok() {
                pruned = true;
                pruned_count += 1;
            }
            (
                "missing-directory".to_string(),
                "checkout directory no longer exists on disk".to_string(),
            )
        } else {
            let wt_path = checkout.as_ref().unwrap();
            let canon = fs::canonicalize(wt_path).unwrap_or_else(|_| wt_path.clone());
            let dir_name = wt_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let path_display = wt_path.to_string_lossy();
            let is_lane_dir = path_display.contains("/.tofu/worktrees/");
            let is_task_dir = path_display.contains("/data/integration/worktrees/");

            if dir_name.starts_with(".spare-") || dir_name.starts_with(".preparing-") {
                ("spare".to_string(), "warm spare checkout managed by lanes".to_string())
            } else if active_bindings.contains(&canon) {
                (
                    "active-bound".to_string(),
                    "bound to an active conversation workspace".to_string(),
                )
            } else {
                let merged = match head_oid {
                    Some(oid) => is_ancestor(&repo, oid, trunk_oid).unwrap_or(false),
                    None => false,
                };
                if !merged {
                    (
                        "unmerged".to_string(),
                        "HEAD is not contained in trunk".to_string(),
                    )
                } else {
                    match worktree_is_dirty(wt_path) {
                        Ok(true) => (
                            "dirty".to_string(),
                            "checkout has uncommitted changes".to_string(),
                        ),
                        Err(err) => (
                            "status-error".to_string(),
                            format!("could not inspect worktree status: {err}"),
                        ),
                        Ok(false) => {
                            if is_lane_dir && branch.is_some() {
                                (
                                    "merged-clean-lane".to_string(),
                                    "clean merged lane (recyclable via lane.py cleanup)".to_string(),
                                )
                            } else if is_task_dir {
                                // Task checkouts belong to Platform Worker lifecycle/delivery
                                // reclamation; never delete them without DB lease verification.
                                (
                                    "task-worktree-clean".to_string(),
                                    "clean task checkout (managed by integration delivery reclamation)".to_string(),
                                )
                            } else if branch.is_none()
                                && (path_display.starts_with("/tmp/")
                                    || path_display.starts_with(&std::env::temp_dir().to_string_lossy().into_owned()))
                            {
                                if prune {
                                    if fs::remove_dir_all(wt_path).is_ok()
                                        && fs::remove_dir_all(&admin_dir).is_ok()
                                    {
                                        pruned = true;
                                        pruned_count += 1;
                                    }
                                }
                                (
                                    "merged-clean-temp-orphan".to_string(),
                                    "clean merged detached temporary worktree".to_string(),
                                )
                            } else {
                                (
                                    "merged-clean-other".to_string(),
                                    "clean merged worktree (kept by default)".to_string(),
                                )
                            }
                        }
                    }
                }
            }
        };

        *by_class.entry(classification.clone()).or_insert(0) += 1;
        items.push(WorktreeAuditItem {
            name,
            admin_dir: admin_dir.to_string_lossy().into_owned(),
            checkout_path: checkout_str,
            branch,
            head_sha,
            classification,
            pruned,
            detail,
        });
    }

    let total = items.len();
    Ok(WorktreeAuditReport {
        repo_root: repo_root_string(&repo),
        common_dir: common_dir.to_string_lossy().into_owned(),
        trunk_ref,
        trunk_sha: trunk_oid.to_string(),
        prune,
        total,
        pruned_count,
        kept_count: total.saturating_sub(pruned_count),
        by_class,
        tofu_refs,
        items,
    })
}
