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
//! - **Integration Radar (`IntegrationRadar`)**: Process-wide, thread-safe live
//!   file-touch registry keyed by canonical project root. Whenever two parallel
//!   workers/lanes modify the same relative path inside a rolling window, it emits
//!   a structured [`PathOverlapAlert`] immediately — before merge-time conflicts occur.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const DEFAULT_RADAR_TTL_MS: u64 = 30 * 60 * 1000;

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
}

/// Process-wide Integration Radar tracking concurrent file edits across sibling
/// worktree lanes in the same project.
#[derive(Default)]
pub struct IntegrationRadar {
    state: Mutex<RadarState>,
}

impl IntegrationRadar {
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<IntegrationRadar> = OnceLock::new();
        GLOBAL.get_or_init(IntegrationRadar::default)
    }

    /// Resolve a worktree or project directory to its common Git repository root
    /// (falling back to the canonicalized path when not inside a git worktree).
    pub fn canonical_repo_key(workspace: &Path) -> String {
        if let Ok(out) = Command::new("git")
            .args(["rev-parse", "--git-common-dir"])
            .current_dir(workspace)
            .output()
        {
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

        // Fast path: when zero or one live actor exists and any single live
        // actor is the caller, there is no overlap (zero Vec / String allocs).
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

        let mut overlapping: Vec<String> = Vec::with_capacity(entry.len());
        let mut actor_present = false;
        for other in entry.keys() {
            if other.as_str() == actor {
                actor_present = true;
            } else {
                overlapping.push(other.clone());
            }
        }
        if actor_present {
            if let Some(ts) = entry.get_mut(actor) {
                *ts = now_ms;
            }
        } else {
            entry.insert(actor.to_owned(), now_ms);
        }
        if overlapping.is_empty() {
            None
        } else {
            Some(PathOverlapAlert {
                project_root: proj.to_owned(),
                relative_path: rel.to_owned(),
                actor_id: actor.to_owned(),
                overlapping_actors: overlapping,
                detected_at_ms: now_ms,
            })
        }
    }

    /// Remove all tracked touches owned by a finished/landed `actor_id`.
    pub fn clear_actor(&self, actor_id: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.touches.retain(|_, paths| {
            paths.retain(|_, actors| {
                actors.remove(actor_id);
                !actors.is_empty()
            });
            !paths.is_empty()
        });
    }

    /// Snapshot all currently overlapping paths inside `project_root`.
    pub fn active_overlaps(&self, project_root: &str) -> Vec<(String, Vec<String>)> {
        let cutoff = now_unix_ms().saturating_sub(DEFAULT_RADAR_TTL_MS);
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(paths) = guard.touches.get(project_root) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (rel, actors) in paths {
            let live: Vec<String> = actors
                .iter()
                .filter(|(_, ts)| **ts >= cutoff)
                .map(|(a, _)| a.clone())
                .collect();
            if live.len() > 1 {
                out.push((rel.clone(), live));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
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
    if let Ok(raw) = std::fs::read_to_string(&cfg_path) {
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

fn run_shell_check(dir: &Path, check_command: &str) -> bool {
    Command::new("sh")
        .args(["-c", check_command])
        .current_dir(dir)
        .status()
        .is_ok_and(|s| s.success())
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

    if window.is_empty() {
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
    }

    let probe_dir = std::env::temp_dir().join(format!(
        "tofu-green-spine-{}-{}",
        std::process::id(),
        now_unix_ms()
    ));
    let probe_str = probe_dir.to_string_lossy().into_owned();
    let tip = window.last().unwrap();
    let added = Command::new("git")
        .args(["worktree", "add", "--detach", &probe_str, tip])
        .current_dir(repo_root)
        .output();
    if !added.as_ref().is_ok_and(|o| o.status.success()) {
        let detail = added
            .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_owned())
            .unwrap_or_else(|e| e.to_string());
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

    let bisect = bisect_first_bad_commit(&window, |sha| {
        let co = Command::new("git")
            .args(["checkout", "--quiet", "--detach", sha])
            .current_dir(&probe_dir)
            .status();
        if !co.is_ok_and(|s| s.success()) {
            return false;
        }
        run_shell_check(&probe_dir, &config.check_command)
    });

    // Always clean up detached verification worktree.
    let _ = Command::new("git")
        .args(["worktree", "remove", "--force", &probe_str])
        .current_dir(repo_root)
        .output();
    let _ = std::fs::remove_dir_all(&probe_dir);

    let mut reverted_commit = None;
    let mut revert_commit_sha = None;
    let mut error = None;

    if !bisect.head_passed && config.auto_revert {
        if let Some(ref culprit) = bisect.culprit_commit {
            let rev = Command::new("git")
                .args(["revert", "--no-edit", culprit])
                .current_dir(repo_root)
                .output();
            match rev {
                Ok(out) if out.status.success() => {
                    reverted_commit = Some(culprit.clone());
                    if let Ok(head) = Command::new("git")
                        .args(["rev-parse", "HEAD"])
                        .current_dir(repo_root)
                        .output()
                    {
                        if head.status.success() {
                            revert_commit_sha =
                                Some(String::from_utf8_lossy(&head.stdout).trim().to_owned());
                        }
                    }
                }
                Ok(out) => {
                    let _ = Command::new("git")
                        .args(["revert", "--abort"])
                        .current_dir(repo_root)
                        .output();
                    error = Some(format!(
                        "auto-revert of {culprit} failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                Err(err) => {
                    error = Some(format!("auto-revert spawn failed: {err}"));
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
mod tests {
    use super::*;

    #[test]
    fn radar_detects_cross_lane_path_overlap_and_clears_finished_actor() {
        let radar = IntegrationRadar::default();
        assert!(radar
            .record_touch_at("/repo/demo", "worker-a", "src/api.rs", 10_000, 60_000)
            .is_none());
        // Same actor editing again is not an overlap.
        assert!(radar
            .record_touch_at("/repo/demo", "worker-a", "src/api.rs", 11_000, 60_000)
            .is_none());
        // Sibling worker touching the same file triggers immediate overlap alert.
        let alert = radar
            .record_touch_at("/repo/demo", "worker-b", "./src/api.rs", 12_000, 60_000)
            .expect("must detect sibling overlap");
        assert_eq!(alert.overlapping_actors, vec!["worker-a".to_owned()]);
        assert!(alert.format_advisory().contains("path_overlap"));

        radar.clear_actor("worker-a");
        assert!(radar
            .record_touch_at("/repo/demo", "worker-b", "src/api.rs", 13_000, 60_000)
            .is_none());
    }

    #[test]
    fn bisect_pinpoints_exact_culprit_in_logarithmic_probes() {
        let commits: Vec<String> = (0..16).map(|i| format!("c{i:02}")).collect();
        // Commits c00..c09 pass; c10 introduces regression and c10..c15 fail.
        let outcome = bisect_first_bad_commit(&commits, |sha| {
            let idx: usize = sha[1..].parse().unwrap();
            idx < 10
        });
        assert!(!outcome.head_passed);
        assert_eq!(outcome.culprit_commit.as_deref(), Some("c10"));
        assert_eq!(outcome.culprit_index, Some(10));
        // 1 tip probe + <= 4 binary-search probes for N=16.
        assert!(
            outcome.probes_executed <= 5,
            "expected O(log N) probes <= 5, got {}",
            outcome.probes_executed
        );
    }

    #[test]
    fn green_spine_verifies_bisects_and_auto_reverts_real_git_regression() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-green-spine-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "ToFu")
                .env("GIT_AUTHOR_EMAIL", "tofu@example.com")
                .env("GIT_COMMITTER_NAME", "ToFu")
                .env("GIT_COMMITTER_EMAIL", "tofu@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        let rev_head = || -> String {
            let out = Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&dir)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };

        git(&["init", "-b", "main"]);
        std::fs::write(dir.join("health.txt"), "ok\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "base green"]);

        let mut landed = Vec::new();
        // Commit 1 (good)
        std::fs::write(dir.join("f1.txt"), "good1\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "good1"]);
        landed.push(rev_head());

        // Commit 2 (bad — breaks health.txt)
        std::fs::write(dir.join("health.txt"), "broken\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "bad regression"]);
        let bad_sha = rev_head();
        landed.push(bad_sha.clone());

        // Commit 3 (unrelated doc edit after regression)
        std::fs::write(dir.join("f3.txt"), "doc\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "doc"]);
        landed.push(rev_head());

        let report = verify_and_bisect_green_spine(
            &dir,
            &landed,
            &GreenSpineConfig {
                check_command: "grep -qx ok health.txt".into(),
                auto_revert: true,
                max_bisect_window: 16,
            },
        );
        assert!(!report.passed);
        assert_eq!(
            report.bisect.culprit_commit.as_deref(),
            Some(bad_sha.as_str())
        );
        assert_eq!(report.reverted_commit.as_deref(), Some(bad_sha.as_str()));
        assert!(report.revert_commit_sha.is_some());
        assert_eq!(
            std::fs::read_to_string(dir.join("health.txt")).unwrap(),
            "ok\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
