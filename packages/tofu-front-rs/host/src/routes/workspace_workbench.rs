//! Native Rust API v4 Developer Workbench handlers for conversation workspaces:
//! - `GET`  / `HEAD` `/api/v4/conversations/{conv_id}/workbench/git/status`
//! - `GET`  / `HEAD` `/api/v4/conversations/{conv_id}/workbench/git/diff`
//! - `POST`          `/api/v4/conversations/{conv_id}/workbench/git/stage`
//! - `POST`          `/api/v4/conversations/{conv_id}/workbench/git/branch`
//! - `POST`          `/api/v4/conversations/{conv_id}/workbench/git/commit`
//! - `GET`  / `HEAD` `/api/v4/conversations/{conv_id}/workbench/files`
//! - `GET`  / `HEAD` `/api/v4/conversations/{conv_id}/workbench/file`
//! - `GET`  / `HEAD` `/api/v4/conversations/{conv_id}/workbench/search`
//! - `GET`  / `HEAD` `/api/v4/conversations/{conv_id}/workbench/scripts`
//!
//! Security & enterprise invariants (Design Principle 1):
//! - Reuses `workspace_checkpoints::resolve_owned_conversation_workspace` as the
//!   single fail-closed owner/tenant/managed-workspace authorization boundary.
//! - Reuses `workspace_checkpoints::resolve_confined_relative_path` for every
//!   file read, stage target, diff filter, and worktree/path check (zero `..`,
//!   zero `.git/`, zero symlink escape).
//! - All git / gh subprocesses use bounded timeouts and bounded stream buffers
//!   via `tofu_paper::build_runner::toolchain::run_command_bounded` with
//!   `GIT_TERMINAL_PROMPT=0` so no request can hang or blow memory.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tofu_paper::build_runner::toolchain::{
    helper_subprocess_timeout, run_command_bounded, subprocess_output_max_bytes, BoundedOutput,
};

use crate::auth::AuthContext;
use crate::routes::database_panel::{read_regular_nofollow_to_string_bounded, BoundedReadError};
use crate::routes::workspace_checkpoints::{
    authz_error_response, path_touches_dot_git, resolve_confined_relative_path,
    resolve_owned_conversation_workspace, CheckpointOpError, WorkspaceResolution,
};
use crate::routes::{
    parse_json_body, percent_decode_segment, query_param, require_owner_id, require_principal,
    sha256_hex, v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_internal_error,
    v4_json_response, v4_not_found, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;

fn map_bool(map: &Map<String, Value>, key: &str) -> Option<bool> {
    map.get(key).and_then(Value::as_bool)
}

fn map_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

fn map_list_str(map: &Map<String, Value>, key: &str) -> Option<Vec<String>> {
    map.get(key).and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

const MAX_DIFF_INLINE_FILES: usize = 40;
const MAX_DIFF_SINGLE_FILE_BYTES: usize = 256 * 1024;
const MAX_DIFF_TOTAL_BYTES: usize = 1024 * 1024;
const MAX_FILE_READ_BYTES: usize = 512 * 1024;
const MAX_SEARCH_MATCHES: usize = 200;
const GH_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const GH_MUTATION_TIMEOUT: Duration = Duration::from_secs(30);

// ── Route matching ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkbenchRoute {
    GitStatus { conv_id: String },
    GitDiff { conv_id: String },
    GitStage { conv_id: String },
    GitBranch { conv_id: String },
    GitCommit { conv_id: String },
    Files { conv_id: String },
    FileRead { conv_id: String },
    Search { conv_id: String },
    Scripts { conv_id: String },
}

fn match_route(method: &Method, path: &str) -> Option<WorkbenchRoute> {
    let rest = path.strip_prefix("/api/v4/conversations/")?;
    let segs: Vec<&str> = rest.split('/').collect();
    if segs.len() < 3 || segs[0].is_empty() || segs[1] != "workbench" {
        return None;
    }
    let conv_id = percent_decode_segment(segs[0])?;
    if conv_id.is_empty() || conv_id.contains('/') || conv_id.contains('\0') {
        return None;
    }
    match (method, &segs[2..]) {
        (&Method::GET | &Method::HEAD, ["git", "status"]) => {
            Some(WorkbenchRoute::GitStatus { conv_id })
        }
        (&Method::GET | &Method::HEAD, ["git", "diff"]) => {
            Some(WorkbenchRoute::GitDiff { conv_id })
        }
        (&Method::POST, ["git", "stage"]) => Some(WorkbenchRoute::GitStage { conv_id }),
        (&Method::POST, ["git", "branch"]) => Some(WorkbenchRoute::GitBranch { conv_id }),
        (&Method::POST, ["git", "commit"]) => Some(WorkbenchRoute::GitCommit { conv_id }),
        (&Method::GET | &Method::HEAD, ["files"]) => Some(WorkbenchRoute::Files { conv_id }),
        (&Method::GET | &Method::HEAD, ["file"]) => Some(WorkbenchRoute::FileRead { conv_id }),
        (&Method::GET | &Method::HEAD, ["search"]) => Some(WorkbenchRoute::Search { conv_id }),
        (&Method::GET | &Method::HEAD, ["scripts"]) => Some(WorkbenchRoute::Scripts { conv_id }),
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    !matches!(method, &Method::GET | &Method::HEAD) && match_route(method, path).is_some()
}

// ── Git subprocess helpers ───────────────────────────────────────────────────

fn git_cmd(ws: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(ws)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(["-c", "core.quotepath=false"])
        .args(args);
    cmd
}

fn run_git_raw(
    ws: &Path,
    args: &[&str],
    max_bytes: usize,
    ctx: &str,
) -> Result<BoundedOutput, String> {
    let mut cmd = git_cmd(ws, args);
    cmd.stdin(Stdio::null());
    run_command_bounded(&mut cmd, helper_subprocess_timeout(), max_bytes, ctx)
        .map_err(|err| format!("{ctx}: {err}"))
}

fn run_git_ok(ws: &Path, args: &[&str], ctx: &str) -> Result<Vec<u8>, String> {
    let out = run_git_raw(ws, args, subprocess_output_max_bytes(), ctx)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!("{ctx} failed: {detail}"));
    }
    Ok(out.stdout)
}

fn is_git_workspace(ws: &Path) -> bool {
    run_git_raw(
        ws,
        &["rev-parse", "--is-inside-work-tree"],
        1024,
        "git rev-parse",
    )
    .is_ok_and(|out| out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true")
}

fn git_trim(ws: &Path, args: &[&str]) -> Option<String> {
    let out = run_git_raw(ws, args, 16 * 1024, "git").ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn detect_base_branch(ws: &Path, current_branch: &str) -> String {
    if let Some(sym) = git_trim(ws, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]) {
        if let Some(stripped) = sym.strip_prefix("origin/") {
            if !stripped.is_empty() {
                return stripped.to_owned();
            }
        }
    }
    for candidate in ["main", "master", "develop"] {
        if git_trim(ws, &["rev-parse", "--verify", "--quiet", candidate]).is_some() {
            return candidate.to_owned();
        }
    }
    if !current_branch.is_empty() {
        current_branch.to_owned()
    } else {
        "main".to_owned()
    }
}

fn sanitize_worktree_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 40 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "worktree".to_owned()
    } else {
        trimmed
    }
}

fn validate_branch_name(ws: &Path, branch: &str) -> Result<String, String> {
    let trimmed = branch.trim();
    if trimmed.is_empty()
        || trimmed.len() > 120
        || trimmed.starts_with('-')
        || trimmed.contains('\0')
    {
        return Err("Invalid git branch name".into());
    }
    let out = run_git_raw(
        ws,
        &["check-ref-format", "--branch", trimmed],
        4096,
        "git check-ref-format",
    )?;
    if !out.status.success() {
        return Err(format!("Invalid git branch name: {trimmed:?}"));
    }
    Ok(trimmed.to_owned())
}

fn validate_commit_sha(sha: &str) -> Result<String, String> {
    let trimmed = sha.trim();
    if trimmed.len() < 4 || trimmed.len() > 64 || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("Invalid commit SHA".into());
    }
    Ok(trimmed.to_owned())
}

// ── Git Status ───────────────────────────────────────────────────────────────

fn parse_porcelain_status(raw: &[u8]) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut untracked = Vec::new();
    let mut iter = raw.split(|&b| b == 0).peekable();
    while let Some(rec) = iter.next() {
        if rec.len() < 4 {
            continue;
        }
        let x = rec[0] as char;
        let y = rec[1] as char;
        let path_bytes = &rec[3..];
        let path = String::from_utf8_lossy(path_bytes).into_owned();
        if path.is_empty() || path_touches_dot_git(&path) {
            continue;
        }
        // Renames/copies emit an extra NUL-terminated original path record.
        let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            iter.next().map(|b| String::from_utf8_lossy(b).into_owned())
        } else {
            None
        };
        if x == '?' && y == '?' {
            untracked.push(json!({ "path": path, "status": "untracked" }));
            continue;
        }
        if x != ' ' && x != '?' {
            staged.push(json!({
                "path": path,
                "status": map_xy_status(x),
                "origPath": orig_path,
            }));
        }
        if y != ' ' && y != '?' {
            unstaged.push(json!({
                "path": path,
                "status": map_xy_status(y),
                "origPath": orig_path,
            }));
        }
    }
    (staged, unstaged, untracked)
}

fn map_xy_status(c: char) -> &'static str {
    match c {
        'A' => "added",
        'D' => "deleted",
        'R' => "renamed",
        'C' => "copied",
        'U' => "conflicted",
        _ => "modified",
    }
}

fn parse_worktrees(ws: &Path) -> (Vec<Value>, bool, Option<String>) {
    let Ok(raw) = run_git_ok(
        ws,
        &["worktree", "list", "--porcelain"],
        "git worktree list",
    ) else {
        return (Vec::new(), false, None);
    };
    let text = String::from_utf8_lossy(&raw);
    let canon_ws = fs::canonicalize(ws).unwrap_or_else(|_| ws.to_path_buf());
    let mut entries = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_head: Option<String> = None;
    let mut cur_branch: Option<String> = None;
    let mut cur_detached = false;
    let mut main_path: Option<String> = None;
    let mut is_current_worktree = false;

    let flush = |entries: &mut Vec<Value>,
                 main_path: &mut Option<String>,
                 is_current_worktree: &mut bool,
                 cur_path: &mut Option<String>,
                 cur_head: &mut Option<String>,
                 cur_branch: &mut Option<String>,
                 cur_detached: &mut bool| {
        let Some(wt_path) = cur_path.take() else {
            return;
        };
        let is_main = entries.is_empty();
        if is_main {
            *main_path = Some(wt_path.clone());
        }
        let canon_entry = fs::canonicalize(&wt_path).unwrap_or_else(|_| PathBuf::from(&wt_path));
        let is_current = canon_entry == canon_ws;
        if is_current && !is_main {
            *is_current_worktree = true;
        }
        let branch_short = cur_branch
            .take()
            .map(|b| b.strip_prefix("refs/heads/").unwrap_or(&b).to_owned());
        entries.push(json!({
            "path": wt_path,
            "branch": branch_short,
            "head": cur_head.take(),
            "detached": *cur_detached,
            "isMain": is_main,
            "isCurrent": is_current,
        }));
        *cur_detached = false;
    };

    for line in text.lines() {
        if line.trim().is_empty() {
            flush(
                &mut entries,
                &mut main_path,
                &mut is_current_worktree,
                &mut cur_path,
                &mut cur_head,
                &mut cur_branch,
                &mut cur_detached,
            );
            continue;
        }
        if let Some(p) = line.strip_prefix("worktree ") {
            cur_path = Some(p.trim().to_owned());
        } else if let Some(h) = line.strip_prefix("HEAD ") {
            cur_head = Some(h.trim().to_owned());
        } else if let Some(b) = line.strip_prefix("branch ") {
            cur_branch = Some(b.trim().to_owned());
        } else if line.trim() == "detached" {
            cur_detached = true;
        }
    }
    flush(
        &mut entries,
        &mut main_path,
        &mut is_current_worktree,
        &mut cur_path,
        &mut cur_head,
        &mut cur_branch,
        &mut cur_detached,
    );
    (entries, is_current_worktree, main_path)
}

fn list_local_branches(ws: &Path) -> Vec<String> {
    let Ok(raw) = run_git_ok(
        ws,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:short)",
            "refs/heads",
        ],
        "git branches",
    ) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&raw)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(50)
        .map(str::to_owned)
        .collect()
}

fn list_recent_commits(ws: &Path) -> Vec<Value> {
    let Ok(raw) = run_git_ok(
        ws,
        &["log", "-n", "20", "--format=%H%x1f%h%x1f%s%x1f%an%x1f%at"],
        "git log",
    ) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&raw)
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split('\x1f').collect();
            if parts.len() < 5 {
                return None;
            }
            let ts_sec = parts[4].trim().parse::<u64>().unwrap_or(0);
            Some(json!({
                "sha": parts[0],
                "shortSha": parts[1],
                "subject": parts[2],
                "author": parts[3],
                "timestampMs": ts_sec.saturating_mul(1000),
            }))
        })
        .collect()
}

fn probe_gh_pr(ws: &Path, branch: &str, base_branch: &str, has_remote: bool) -> (bool, Value) {
    let mut version_cmd = Command::new("gh");
    version_cmd.arg("--version").stdin(Stdio::null());
    let gh_available = run_command_bounded(
        &mut version_cmd,
        Duration::from_secs(2),
        4096,
        "gh --version",
    )
    .is_ok_and(|o| o.status.success());
    if !gh_available || !has_remote || branch.is_empty() || branch == base_branch {
        return (gh_available, Value::Null);
    }
    let mut pr_cmd = Command::new("gh");
    pr_cmd
        .current_dir(ws)
        .args(["pr", "view", "--json", "number,title,url,state,isDraft"])
        .stdin(Stdio::null());
    let open_pr = run_command_bounded(&mut pr_cmd, GH_PROBE_TIMEOUT, 32 * 1024, "gh pr view")
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
        .unwrap_or(Value::Null);
    (gh_available, open_pr)
}

fn compute_git_status(ws: &Path) -> Value {
    let ws_str = ws.to_string_lossy().into_owned();
    if !is_git_workspace(ws) {
        return json!({
            "hasWorkspace": true,
            "workspacePath": ws_str,
            "isGitRepo": false,
            "branch": null,
            "baseBranch": null,
            "headSha": null,
            "ahead": 0,
            "behind": 0,
            "isWorktree": false,
            "mainWorktreePath": null,
            "branches": [],
            "worktrees": [],
            "staged": [],
            "unstaged": [],
            "untracked": [],
            "recentCommits": [],
            "hasRemote": false,
            "ghAvailable": false,
            "openPr": null,
        });
    }

    let branch = git_trim(ws, &["symbolic-ref", "--short", "HEAD"])
        .unwrap_or_else(|| git_trim(ws, &["rev-parse", "--short", "HEAD"]).unwrap_or_default());
    let head_sha = git_trim(ws, &["rev-parse", "--short", "HEAD"]);
    let base_branch = detect_base_branch(ws, &branch);
    let has_remote = git_trim(ws, &["remote"]).is_some();

    let (ahead, behind) = if !branch.is_empty() && branch != base_branch {
        let rev_range = format!("{base_branch}...HEAD");
        git_trim(ws, &["rev-list", "--left-right", "--count", &rev_range])
            .and_then(|s| {
                let mut parts = s.split_whitespace();
                let b = parts.next()?.parse::<usize>().ok()?;
                let a = parts.next()?.parse::<usize>().ok()?;
                Some((a, b))
            })
            .unwrap_or((0, 0))
    } else {
        (0, 0)
    };

    let status_raw = run_git_ok(
        ws,
        &["status", "--porcelain=v1", "-z", "-uall"],
        "git status",
    )
    .unwrap_or_default();
    let (staged, unstaged, untracked) = parse_porcelain_status(&status_raw);
    let (worktrees, is_worktree, main_worktree_path) = parse_worktrees(ws);
    let branches = list_local_branches(ws);
    let recent_commits = list_recent_commits(ws);
    let (gh_available, open_pr) = probe_gh_pr(ws, &branch, &base_branch, has_remote);

    json!({
        "hasWorkspace": true,
        "workspacePath": ws_str,
        "isGitRepo": true,
        "branch": branch,
        "baseBranch": base_branch,
        "headSha": head_sha,
        "ahead": ahead,
        "behind": behind,
        "isWorktree": is_worktree,
        "mainWorktreePath": main_worktree_path,
        "branches": branches,
        "worktrees": worktrees,
        "staged": staged,
        "unstaged": unstaged,
        "untracked": untracked,
        "recentCommits": recent_commits,
        "hasRemote": has_remote,
        "ghAvailable": gh_available,
        "openPr": open_pr,
    })
}

// ── Git Diff across Scopes (uncommitted / branch / commit) ──────────────────

fn parse_name_status_z(raw: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let parts: Vec<&[u8]> = raw.split(|&b| b == 0).filter(|p| !p.is_empty()).collect();
    let mut i = 0;
    while i < parts.len() {
        let code = String::from_utf8_lossy(parts[i]);
        let first = code.chars().next().unwrap_or('M');
        if matches!(first, 'R' | 'C') && i + 2 < parts.len() {
            let new_path = String::from_utf8_lossy(parts[i + 2]).into_owned();
            map.insert(new_path, map_xy_status(first).to_owned());
            i += 3;
        } else if i + 1 < parts.len() {
            let path = String::from_utf8_lossy(parts[i + 1]).into_owned();
            map.insert(path, map_xy_status(first).to_owned());
            i += 2;
        } else {
            break;
        }
    }
    map
}

fn parse_numstat_z(raw: &[u8]) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    for rec in raw.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let line = String::from_utf8_lossy(rec);
        let mut cols = line.splitn(3, '\t');
        let (Some(add_s), Some(del_s), Some(path)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        if path.is_empty() || path_touches_dot_git(path) {
            continue;
        }
        let additions = add_s.parse::<usize>().unwrap_or(0);
        let deletions = del_s.parse::<usize>().unwrap_or(0);
        out.push((path.to_owned(), additions, deletions));
    }
    out
}

fn synthesize_added_file_patch(ws: &Path, rel: &str) -> (usize, String, bool) {
    let Ok((_, abs)) = resolve_confined_relative_path(ws, rel) else {
        return (0, String::new(), false);
    };
    let text = match read_regular_nofollow_to_string_bounded(&abs, MAX_DIFF_SINGLE_FILE_BYTES) {
        Ok(t) => t,
        Err(BoundedReadError::TooLarge { .. }) => return (0, String::new(), true),
        Err(_) => return (0, String::new(), false),
    };
    if text.as_bytes().contains(&0) {
        return (0, String::new(), false);
    }
    let lines: Vec<&str> = text.lines().collect();
    let count = lines.len();
    let mut patch = format!(
        "diff --git a/{rel} b/{rel}\nnew file mode 100644\n--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{count} @@\n"
    );
    for line in lines {
        patch.push('+');
        patch.push_str(line);
        patch.push('\n');
    }
    (count, patch, false)
}

fn compute_git_diff(
    ws: &Path,
    scope: &str,
    base_opt: Option<&str>,
    sha_opt: Option<&str>,
    path_filters: &[String],
) -> Result<Value, String> {
    if !is_git_workspace(ws) {
        return Err("Conversation workspace is not a git repository".into());
    }
    let mut clean_filters = Vec::new();
    for raw in path_filters {
        let (rel, _) = resolve_confined_relative_path(ws, raw).map_err(|e| match e {
            CheckpointOpError::BadRequest(m)
            | CheckpointOpError::NotFound(m)
            | CheckpointOpError::Internal(m) => m,
        })?;
        clean_filters.push(rel);
    }

    let current_branch = git_trim(ws, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_else(|| {
        git_trim(ws, &["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "HEAD".into())
    });

    let (base_args, from_label, to_label, include_untracked): (Vec<String>, String, String, bool) =
        match scope {
            "uncommitted" => {
                let has_head =
                    git_trim(ws, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_some();
                if has_head {
                    (
                        vec!["diff".into(), "HEAD".into()],
                        "HEAD".into(),
                        "Working Tree".into(),
                        true,
                    )
                } else {
                    (
                        vec!["diff".into(), "--cached".into()],
                        "Empty".into(),
                        "Working Tree".into(),
                        true,
                    )
                }
            }
            "branch" => {
                let base = match base_opt.map(str::trim).filter(|s| !s.is_empty()) {
                    Some(b) => validate_branch_name(ws, b)?,
                    None => detect_base_branch(ws, &current_branch),
                };
                let range = format!("{base}...HEAD");
                (
                    vec!["diff".into(), range],
                    base,
                    current_branch.clone(),
                    false,
                )
            }
            "commit" => {
                let sha = match sha_opt.map(str::trim).filter(|s| !s.is_empty()) {
                    Some(s) => validate_commit_sha(s)?,
                    None => git_trim(ws, &["rev-parse", "HEAD"])
                        .ok_or_else(|| "Repository has no commits yet".to_owned())?,
                };
                let short =
                    git_trim(ws, &["rev-parse", "--short", &sha]).unwrap_or_else(|| sha.clone());
                let parent_exists = git_trim(
                    ws,
                    &["rev-parse", "--verify", "--quiet", &format!("{sha}^")],
                )
                .is_some();
                if parent_exists {
                    (
                        vec!["diff".into(), format!("{sha}^"), sha],
                        format!("{short}^"),
                        short,
                        false,
                    )
                } else {
                    (
                        vec![
                            "diff-tree".into(),
                            "--root".into(),
                            "-r".into(),
                            "--no-commit-id".into(),
                            sha,
                        ],
                        "root".into(),
                        short,
                        false,
                    )
                }
            }
            other => {
                return Err(format!(
                    "Unsupported diff scope {other:?}; expected uncommitted, branch, or commit"
                ))
            }
        };

    let build_args = |extra: &[&str], path: Option<&str>| -> Vec<String> {
        let mut a = base_args.clone();
        for e in extra {
            a.push((*e).to_owned());
        }
        if let Some(p) = path {
            a.push("--".into());
            a.push(p.to_owned());
        } else if !clean_filters.is_empty() {
            a.push("--".into());
            a.extend(clean_filters.iter().cloned());
        }
        a
    };

    let ns_args = build_args(&["-z", "--name-status"], None);
    let ns_refs: Vec<&str> = ns_args.iter().map(String::as_str).collect();
    let statuses = run_git_ok(ws, &ns_refs, "git diff --name-status")
        .map(|b| parse_name_status_z(&b))
        .unwrap_or_default();

    let num_args = build_args(&["-z", "--numstat"], None);
    let num_refs: Vec<&str> = num_args.iter().map(String::as_str).collect();
    let numstats = run_git_ok(ws, &num_refs, "git diff --numstat")
        .map(|b| parse_numstat_z(&b))
        .unwrap_or_default();

    let mut seen_paths = BTreeSet::new();
    let mut raw_entries: Vec<(String, String, usize, usize, bool)> = Vec::new();
    for (path, add, del) in numstats {
        seen_paths.insert(path.clone());
        let st = statuses
            .get(&path)
            .cloned()
            .unwrap_or_else(|| "modified".into());
        raw_entries.push((path, st, add, del, false));
    }

    if include_untracked {
        if let Ok(untracked_raw) = run_git_ok(
            ws,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            "git ls-files untracked",
        ) {
            for rec in untracked_raw.split(|&b| b == 0) {
                if rec.is_empty() {
                    continue;
                }
                let rel = String::from_utf8_lossy(rec).into_owned();
                if path_touches_dot_git(&rel) || seen_paths.contains(&rel) {
                    continue;
                }
                if !clean_filters.is_empty() && !clean_filters.iter().any(|f| f == &rel) {
                    continue;
                }
                seen_paths.insert(rel.clone());
                raw_entries.push((rel, "added".into(), 0, 0, true));
            }
        }
    }

    let explicit_single = clean_filters.len() == 1;
    let inline_all = explicit_single || raw_entries.len() <= MAX_DIFF_INLINE_FILES;
    let mut total_bytes = 0usize;
    let mut total_additions = 0usize;
    let mut total_deletions = 0usize;
    let mut files_json = Vec::with_capacity(raw_entries.len());

    for (path, status, mut additions, deletions, is_untracked) in raw_entries {
        let mut patch = String::new();
        let mut patch_omitted = false;
        let mut patch_truncated = false;

        if !inline_all && total_bytes >= MAX_DIFF_TOTAL_BYTES {
            patch_omitted = true;
        } else if is_untracked {
            let (count, synth, trunc) = synthesize_added_file_patch(ws, &path);
            additions = count;
            if trunc {
                patch_truncated = true;
            } else if !explicit_single && total_bytes + synth.len() > MAX_DIFF_TOTAL_BYTES {
                patch_omitted = true;
            } else {
                total_bytes += synth.len();
                patch = synth;
            }
        } else {
            let p_args = build_args(&["-U3", "--no-color"], Some(&path));
            let p_refs: Vec<&str> = p_args.iter().map(String::as_str).collect();
            if let Ok(out) = run_git_raw(ws, &p_refs, MAX_DIFF_SINGLE_FILE_BYTES, "git diff file") {
                if out.stdout_truncated {
                    patch_truncated = true;
                } else if !explicit_single && total_bytes + out.stdout.len() > MAX_DIFF_TOTAL_BYTES
                {
                    patch_omitted = true;
                } else {
                    total_bytes += out.stdout.len();
                    patch = String::from_utf8_lossy(&out.stdout).into_owned();
                }
            }
        }

        total_additions = total_additions.saturating_add(additions);
        total_deletions = total_deletions.saturating_add(deletions);
        files_json.push(json!({
            "path": path,
            "status": status,
            "additions": additions,
            "deletions": deletions,
            "patch": patch,
            "patchOmitted": patch_omitted,
            "patchTruncated": patch_truncated,
        }));
    }

    Ok(json!({
        "scope": scope,
        "fromLabel": from_label,
        "toLabel": to_label,
        "hasChanges": !files_json.is_empty(),
        "totalAdditions": total_additions,
        "totalDeletions": total_deletions,
        "files": files_json,
    }))
}

// ── Git Mutations (Stage / Branch / Worktree / Commit & PR) ──────────────────

fn handle_git_stage(ws: &Path, body: &Map<String, Value>) -> Result<Value, String> {
    if !is_git_workspace(ws) {
        return Err("Workspace is not a git repository".into());
    }
    let unstage = map_bool(body, "unstage").unwrap_or(false);
    let all = map_bool(body, "all").unwrap_or(false);
    let paths = map_list_str(body, "paths").unwrap_or_default();

    if all {
        if unstage {
            let _ = run_git_ok(ws, &["reset", "HEAD"], "git reset HEAD")?;
        } else {
            let _ = run_git_ok(ws, &["add", "-A"], "git add -A")?;
        }
    } else if !paths.is_empty() {
        let mut clean = Vec::with_capacity(paths.len());
        for raw in &paths {
            let (rel, _) = resolve_confined_relative_path(ws, raw).map_err(|e| match e {
                CheckpointOpError::BadRequest(m)
                | CheckpointOpError::NotFound(m)
                | CheckpointOpError::Internal(m) => m,
            })?;
            clean.push(rel);
        }
        let mut args: Vec<&str> = if unstage {
            vec!["reset", "HEAD", "--"]
        } else {
            vec!["add", "--"]
        };
        for p in &clean {
            args.push(p.as_str());
        }
        let _ = run_git_ok(ws, &args, "git stage/unstage")?;
    } else {
        return Err("Provide either all=true or non-empty paths[]".into());
    }

    Ok(compute_git_status(ws))
}

fn handle_git_branch(
    ws: &Path,
    data_dir: &Path,
    owner: i64,
    conv_id: &str,
    body: &Map<String, Value>,
) -> Result<Value, String> {
    if !is_git_workspace(ws) {
        return Err("Workspace is not a git repository".into());
    }
    let action = map_str(body, "action")
        .unwrap_or_default()
        .trim()
        .to_lowercase();

    match action.as_str() {
        "checkout" => {
            let branch = validate_branch_name(ws, map_str(body, "branch").unwrap_or_default())?;
            let _ = run_git_ok(ws, &["checkout", &branch], "git checkout")?;
            Ok(json!({ "action": "checkout", "branch": branch, "status": compute_git_status(ws) }))
        }
        "create" => {
            let branch = validate_branch_name(ws, map_str(body, "branch").unwrap_or_default())?;
            let base = map_str(body, "base")
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(base_ref) = base {
                let valid_base = validate_branch_name(ws, base_ref)?;
                let _ = run_git_ok(
                    ws,
                    &["checkout", "-b", &branch, &valid_base],
                    "git checkout -b",
                )?;
            } else {
                let _ = run_git_ok(ws, &["checkout", "-b", &branch], "git checkout -b")?;
            }
            Ok(json!({ "action": "create", "branch": branch, "status": compute_git_status(ws) }))
        }
        "create_worktree" => {
            let raw_branch = map_str(body, "branch").unwrap_or_default().trim();
            let branch = if raw_branch.is_empty() {
                let conv_short =
                    sanitize_worktree_slug(&conv_id.chars().take(12).collect::<String>());
                let nonce =
                    &sha256_hex(format!("{conv_id}:{}", crate::routes::now_millis()).as_bytes())
                        [..6];
                format!("tofu/{conv_short}-{nonce}")
            } else {
                validate_branch_name(ws, raw_branch)?
            };
            let base = map_str(body, "base")
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let wt_root = data_dir
                .join("conversation-worktrees")
                .join(owner.to_string())
                .join(sanitize_worktree_slug(conv_id));
            fs::create_dir_all(&wt_root)
                .map_err(|e| format!("Failed creating worktree root: {e}"))?;
            let slug = sanitize_worktree_slug(&branch);
            let mut wt_dir = wt_root.join(&slug);
            if wt_dir.exists() {
                let suffix =
                    &sha256_hex(format!("{slug}:{}", crate::routes::now_millis()).as_bytes())[..6];
                wt_dir = wt_root.join(format!("{slug}-{suffix}"));
            }
            let wt_dir_str = wt_dir.to_string_lossy().into_owned();

            // Check if branch already exists locally; if so, attach it; otherwise create `-b`.
            let branch_exists = run_git_raw(
                ws,
                &[
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{branch}"),
                ],
                1024,
                "git show-ref",
            )
            .is_ok_and(|o| o.status.success());
            if branch_exists {
                let _ = run_git_ok(
                    ws,
                    &["worktree", "add", &wt_dir_str, &branch],
                    "git worktree add",
                )?;
            } else if let Some(base_ref) = base {
                let valid_base = validate_branch_name(ws, base_ref)?;
                let _ = run_git_ok(
                    ws,
                    &["worktree", "add", "-b", &branch, &wt_dir_str, &valid_base],
                    "git worktree add -b",
                )?;
            } else {
                let _ = run_git_ok(
                    ws,
                    &["worktree", "add", "-b", &branch, &wt_dir_str],
                    "git worktree add -b",
                )?;
            }
            let canon_wt = fs::canonicalize(&wt_dir).unwrap_or(wt_dir);
            Ok(json!({
                "action": "create_worktree",
                "branch": branch,
                "worktreePath": canon_wt.to_string_lossy(),
                "status": compute_git_status(&canon_wt),
            }))
        }
        "remove_worktree" => {
            let target_raw = map_str(body, "path").unwrap_or_default().trim().to_owned();
            if target_raw.is_empty() {
                return Err("path is required for remove_worktree".into());
            }
            let force = map_bool(body, "force").unwrap_or(false);
            let (worktrees, _, main_path) = parse_worktrees(ws);
            let target_canon =
                fs::canonicalize(&target_raw).unwrap_or_else(|_| PathBuf::from(&target_raw));
            if main_path
                .as_deref()
                .map(|m| fs::canonicalize(m).unwrap_or_else(|_| PathBuf::from(m)))
                .is_some_and(|m| m == target_canon)
            {
                return Err("Refusing to remove the primary repository checkout".into());
            }
            let known = worktrees.iter().any(|w| {
                w.get("path")
                    .and_then(Value::as_str)
                    .map(|p| fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)))
                    .is_some_and(|p| p == target_canon)
            });
            if !known {
                return Err("Target path is not a registered worktree of this repository".into());
            }
            let target_str = target_canon.to_string_lossy().into_owned();
            let args: Vec<&str> = if force {
                vec!["worktree", "remove", "--force", &target_str]
            } else {
                vec!["worktree", "remove", &target_str]
            };
            let _ = run_git_ok(ws, &args, "git worktree remove")?;
            Ok(json!({
                "action": "remove_worktree",
                "removedPath": target_str,
                "status": compute_git_status(ws),
            }))
        }
        other => Err(format!("Unsupported branch action {other:?}")),
    }
}

fn synthesize_commit_message(ws: &Path) -> String {
    let raw = run_git_ok(
        ws,
        &["diff", "--cached", "-z", "--numstat"],
        "git diff --cached",
    )
    .unwrap_or_default();
    let entries = parse_numstat_z(&raw);
    if entries.is_empty() {
        return "chore: update workspace".to_owned();
    }
    let total_add: usize = entries.iter().map(|e| e.1).sum();
    let total_del: usize = entries.iter().map(|e| e.2).sum();
    if entries.len() == 1 {
        let name = Path::new(&entries[0].0)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&entries[0].0);
        return format!("chore: update {name} (+{total_add} -{total_del})");
    }
    let first_dir = entries[0]
        .0
        .split('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("workspace");
    let same_dir = entries
        .iter()
        .all(|e| e.0.split('/').next().unwrap_or("") == first_dir);
    if same_dir {
        format!(
            "chore({first_dir}): update {} files (+{total_add} -{total_del})",
            entries.len()
        )
    } else {
        format!(
            "chore: update {} files (+{total_add} -{total_del})",
            entries.len()
        )
    }
}

fn handle_git_commit(ws: &Path, body: &Map<String, Value>) -> Result<Value, String> {
    if !is_git_workspace(ws) {
        return Err("Workspace is not a git repository".into());
    }
    let stage_all = map_bool(body, "stageAll").unwrap_or(false);
    let push = map_bool(body, "push").unwrap_or(false);
    let create_pr = map_bool(body, "createPr").unwrap_or(false);
    let pr_draft = map_bool(body, "prDraft").unwrap_or(false);

    if stage_all {
        let _ = run_git_ok(ws, &["add", "-A"], "git add -A")?;
    }

    let staged_check = run_git_raw(
        ws,
        &["diff", "--cached", "--quiet"],
        1024,
        "git diff --cached",
    )?;
    let has_staged = !staged_check.status.success();

    let mut commit_sha = git_trim(ws, &["rev-parse", "HEAD"]);
    let mut committed = false;
    let mut message_used = map_str(body, "message")
        .unwrap_or_default()
        .trim()
        .to_owned();

    if has_staged {
        if message_used.is_empty() {
            message_used = synthesize_commit_message(ws);
        }
        let _ = run_git_ok(ws, &["commit", "-m", &message_used], "git commit")?;
        commit_sha = git_trim(ws, &["rev-parse", "HEAD"]);
        committed = true;
    } else if !push && !create_pr {
        return Err("Nothing staged to commit".into());
    }

    let branch = git_trim(ws, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_default();
    let mut pushed = false;
    let mut push_output = String::new();
    if push || create_pr {
        if branch.is_empty() {
            return Err("Cannot push from detached HEAD; checkout or create a branch first".into());
        }
        let out = run_git_raw(
            ws,
            &["push", "-u", "origin", &branch],
            64 * 1024,
            "git push",
        )?;
        push_output = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .trim()
        .to_owned();
        if !out.status.success() {
            return Err(format!("git push failed: {push_output}"));
        }
        pushed = true;
    }

    let mut pr_url: Option<String> = None;
    let mut pr_error: Option<String> = None;
    if create_pr {
        let title = map_str(body, "prTitle")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if !message_used.is_empty() {
                    message_used.lines().next().unwrap_or(&branch).to_owned()
                } else {
                    git_trim(ws, &["log", "-1", "--format=%s"]).unwrap_or_else(|| branch.clone())
                }
            });
        let pr_body = map_str(body, "prBody").unwrap_or("").trim().to_owned();
        let mut cmd = Command::new("gh");
        cmd.current_dir(ws)
            .args(["pr", "create", "--title", &title, "--body", &pr_body])
            .stdin(Stdio::null());
        if let Some(base) = map_str(body, "prBase")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(valid_base) = validate_branch_name(ws, base) {
                cmd.args(["--base", &valid_base]);
            }
        }
        if pr_draft {
            cmd.arg("--draft");
        }
        match run_command_bounded(&mut cmd, GH_MUTATION_TIMEOUT, 64 * 1024, "gh pr create") {
            Ok(out) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                pr_url = stdout
                    .lines()
                    .rev()
                    .find(|l| l.starts_with("http://") || l.starts_with("https://"))
                    .map(str::to_owned)
                    .or(if stdout.is_empty() {
                        None
                    } else {
                        Some(stdout)
                    });
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                pr_error = Some(if err.is_empty() {
                    format!("gh pr create exited with {:?}", out.status.code())
                } else {
                    err
                });
            }
            Err(err) => {
                pr_error = Some(format!("gh pr create failed: {err}"));
            }
        }
    }

    let short_sha = commit_sha
        .as_deref()
        .map(|s| s.chars().take(8).collect::<String>());
    Ok(json!({
        "committed": committed,
        "commitSha": commit_sha,
        "shortSha": short_sha,
        "message": message_used,
        "branch": branch,
        "pushed": pushed,
        "pushOutput": push_output,
        "prUrl": pr_url,
        "prError": pr_error,
        "status": compute_git_status(ws),
    }))
}

// ── Workspace File Picker (`⌘P` / `@file`) & Confined File Viewer ────────────

fn skip_walk_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "node_modules" | "target" | ".venv" | "__pycache__" | ".next" | "dist" | ".tofu"
    )
}

fn walk_workspace_files(root: &Path, cur: &Path, out: &mut Vec<String>, max_collect: usize) {
    if out.len() >= max_collect {
        return;
    }
    let Ok(rd) = fs::read_dir(cur) else { return };
    for entry in rd.flatten() {
        if out.len() >= max_collect {
            break;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        if ft.is_dir() {
            if !skip_walk_dir(&name_str) {
                walk_workspace_files(root, &path, out, max_collect);
            }
        } else if ft.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if !rel_str.is_empty() && !path_touches_dot_git(&rel_str) {
                    out.push(rel_str);
                }
            }
        }
    }
}

fn score_file_match(path: &str, query_lower: &str) -> u32 {
    if query_lower.is_empty() {
        return 1;
    }
    let lower = path.to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    if name == query_lower {
        return 1000;
    }
    if name.starts_with(query_lower) {
        return 800;
    }
    if name.contains(query_lower) {
        return 600;
    }
    if lower.contains(query_lower) {
        return 400;
    }
    let tokens: Vec<&str> = query_lower
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.len() > 1 && tokens.iter().all(|t| lower.contains(t)) {
        return 300;
    }
    // Subsequence match on path
    let mut qi = 0usize;
    let q_bytes = query_lower.as_bytes();
    for b in lower.as_bytes() {
        if qi < q_bytes.len() && *b == q_bytes[qi] {
            qi += 1;
        }
    }
    if qi == q_bytes.len() {
        150
    } else {
        0
    }
}

fn list_workspace_files(ws: &Path, query: &str, limit: usize) -> Value {
    let mut all_paths = Vec::new();
    if is_git_workspace(ws) {
        if let Ok(raw) = run_git_ok(
            ws,
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ],
            "git ls-files",
        ) {
            for rec in raw.split(|&b| b == 0) {
                if rec.is_empty() {
                    continue;
                }
                let p = String::from_utf8_lossy(rec).into_owned();
                if !path_touches_dot_git(&p) {
                    all_paths.push(p);
                }
            }
        }
    }
    if all_paths.is_empty() {
        walk_workspace_files(ws, ws, &mut all_paths, 25_000);
    }
    let total_count = all_paths.len();
    let q_lower = query.trim().to_lowercase();
    let mut scored: Vec<(u32, String)> = all_paths
        .into_iter()
        .filter_map(|p| {
            let s = score_file_match(&p, &q_lower);
            (s > 0).then_some((s, p))
        })
        .collect();
    if !q_lower.is_empty() {
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.len().cmp(&b.1.len()))
                .then_with(|| a.1.cmp(&b.1))
        });
    } else {
        scored.sort_by(|a, b| a.1.cmp(&b.1));
    }
    let take_n = limit.clamp(1, 500);
    let files: Vec<Value> = scored
        .into_iter()
        .take(take_n)
        .map(|(_, path)| {
            let (dir, name) = match path.rsplit_once('/') {
                Some((d, n)) => (d, n),
                None => ("", path.as_str()),
            };
            let ext = name
                .rsplit_once('.')
                .map(|(_, e)| e.to_lowercase())
                .unwrap_or_default();
            json!({
                "path": path,
                "name": name,
                "dir": dir,
                "ext": ext,
            })
        })
        .collect();

    json!({
        "hasWorkspace": true,
        "workspacePath": ws.to_string_lossy(),
        "totalCount": total_count,
        "files": files,
    })
}

fn read_workspace_file(
    ws: &Path,
    raw_path: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Result<Value, String> {
    let (rel, abs) = resolve_confined_relative_path(ws, raw_path).map_err(|e| match e {
        CheckpointOpError::BadRequest(m)
        | CheckpointOpError::NotFound(m)
        | CheckpointOpError::Internal(m) => m,
    })?;
    let content = match read_regular_nofollow_to_string_bounded(&abs, MAX_FILE_READ_BYTES) {
        Ok(s) => s,
        Err(BoundedReadError::TooLarge { .. }) => {
            return Ok(json!({
                "path": rel,
                "truncated": true,
                "isBinary": false,
                "totalLines": 0,
                "startLine": 1,
                "endLine": 0,
                "content": "",
            }));
        }
        Err(err) => return Err(format!("Failed reading {rel}: {err}")),
    };
    if content.as_bytes().contains(&0) {
        return Ok(json!({
            "path": rel,
            "truncated": false,
            "isBinary": true,
            "totalLines": 0,
            "startLine": 1,
            "endLine": 0,
            "content": "",
        }));
    }
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();
    let s = start_line.unwrap_or(1).max(1);
    let e = end_line.unwrap_or(total_lines).min(total_lines);
    let slice = if s <= e && s <= total_lines {
        lines[s - 1..e].join("\n")
    } else {
        String::new()
    };
    Ok(json!({
        "path": rel,
        "truncated": false,
        "isBinary": false,
        "totalLines": total_lines,
        "startLine": s,
        "endLine": e,
        "content": slice,
    }))
}

// ── Workspace Code Search (`⌘⇧F`) ────────────────────────────────────────────

fn search_workspace_code(
    ws: &Path,
    query: &str,
    case_sensitive: bool,
    use_regex: bool,
    glob: Option<&str>,
) -> Result<Value, String> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(json!({
            "query": "",
            "totalMatches": 0,
            "totalFiles": 0,
            "truncated": false,
            "files": [],
        }));
    }
    let mut grouped: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut total_matches = 0usize;
    let mut truncated = false;

    if is_git_workspace(ws) {
        let mut args: Vec<String> = vec![
            "grep".into(),
            "-n".into(),
            "-I".into(),
            "--column".into(),
            "--no-color".into(),
        ];
        if !case_sensitive {
            args.push("-i".into());
        }
        if !use_regex {
            args.push("-F".into());
        } else {
            args.push("-E".into());
        }
        args.push("--".into());
        args.push(q.to_owned());
        if let Some(g) = glob.map(str::trim).filter(|s| !s.is_empty()) {
            args.push(g.to_owned());
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        if let Ok(out) = run_git_raw(ws, &refs, subprocess_output_max_bytes(), "git grep") {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                if total_matches >= MAX_SEARCH_MATCHES {
                    truncated = true;
                    break;
                }
                let mut parts = line.splitn(4, ':');
                let (Some(path), Some(ln_s), Some(col_s), Some(text)) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };
                if path_touches_dot_git(path) {
                    continue;
                }
                let ln = ln_s.parse::<usize>().unwrap_or(1);
                let col = col_s.parse::<usize>().unwrap_or(1);
                let snippet: String = text.chars().take(240).collect();
                grouped.entry(path.to_owned()).or_default().push(json!({
                    "line": ln,
                    "column": col,
                    "text": snippet,
                }));
                total_matches += 1;
            }
        }
    } else {
        // Pure Rust fallback for non-git workspaces
        let mut all_paths = Vec::new();
        walk_workspace_files(ws, ws, &mut all_paths, 5000);
        let needle_lower = q.to_lowercase();
        'outer: for rel in all_paths {
            let abs = ws.join(&rel);
            let Ok(content) = read_regular_nofollow_to_string_bounded(&abs, 256 * 1024) else {
                continue;
            };
            if content.as_bytes().contains(&0) {
                continue;
            }
            for (idx, line) in content.lines().enumerate() {
                let matched_col = if case_sensitive {
                    line.find(q)
                } else {
                    line.to_lowercase().find(&needle_lower)
                };
                if let Some(byte_idx) = matched_col {
                    if total_matches >= MAX_SEARCH_MATCHES {
                        truncated = true;
                        break 'outer;
                    }
                    let snippet: String = line.chars().take(240).collect();
                    grouped.entry(rel.clone()).or_default().push(json!({
                        "line": idx + 1,
                        "column": byte_idx + 1,
                        "text": snippet,
                    }));
                    total_matches += 1;
                }
            }
        }
    }

    let files: Vec<Value> = grouped
        .into_iter()
        .map(|(path, matches)| json!({ "path": path, "matches": matches }))
        .collect();
    Ok(json!({
        "query": q,
        "totalMatches": total_matches,
        "totalFiles": files.len(),
        "truncated": truncated,
        "files": files,
    }))
}

// ── Project Scripts Discovery (t3.json + tofu.toolchains.json + package.json + Makefile + Cargo) ─

fn classify_script_category(name: &str, cmd: &str) -> &'static str {
    let hay = format!("{} {}", name.to_lowercase(), cmd.to_lowercase());
    if hay.contains("test")
        || hay.contains("vitest")
        || hay.contains("pytest")
        || hay.contains("jest")
    {
        "test"
    } else if hay.contains("dev")
        || hay.contains("serve")
        || hay.contains("start")
        || hay.contains("watch")
    {
        "dev"
    } else if hay.contains("lint")
        || hay.contains("clippy")
        || hay.contains("fmt")
        || hay.contains("check")
        || hay.contains("typecheck")
    {
        "check"
    } else if hay.contains("build") || hay.contains("compile") || hay.contains("bundle") {
        "build"
    } else {
        "task"
    }
}

fn discover_project_scripts(ws: &Path) -> Value {
    let mut scripts: Vec<Value> = Vec::new();
    let mut seen_ids = BTreeSet::new();

    let mut push_script =
        |id: String, name: String, command: String, source: &str, description: Option<String>| {
            if command.trim().is_empty() || !seen_ids.insert(id.clone()) {
                return;
            }
            let category = classify_script_category(&name, &command);
            scripts.push(json!({
                "id": id,
                "name": name,
                "command": command,
                "source": source,
                "category": category,
                "description": description,
            }));
        };

    // 1. T3 Code compatibility: `t3.json` (`scripts` object or array)
    let t3_path = ws.join("t3.json");
    if let Ok(raw) = read_regular_nofollow_to_string_bounded(&t3_path, 128 * 1024) {
        if let Ok(doc) = serde_json::from_str::<Value>(&raw) {
            if let Some(obj) = doc.get("scripts").and_then(Value::as_object) {
                for (name, val) in obj {
                    let (cmd, desc) = if let Some(s) = val.as_str() {
                        (s.to_owned(), None)
                    } else if let Some(o) = val.as_object() {
                        (
                            o.get("command")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            o.get("description")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        )
                    } else {
                        continue;
                    };
                    push_script(format!("t3:{name}"), name.clone(), cmd, "t3.json", desc);
                }
            } else if let Some(arr) = doc.get("scripts").and_then(Value::as_array) {
                for item in arr {
                    let Some(name) = item.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(cmd) = item.get("command").and_then(Value::as_str) else {
                        continue;
                    };
                    let desc = item
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    push_script(
                        format!("t3:{name}"),
                        name.to_owned(),
                        cmd.to_owned(),
                        "t3.json",
                        desc,
                    );
                }
            }
        }
    }

    // 2. ToFu native `tofu.toolchains.json` (`scripts` or `commands` map)
    let tc_path = ws.join("tofu.toolchains.json");
    if let Ok(raw) = read_regular_nofollow_to_string_bounded(&tc_path, 128 * 1024) {
        if let Ok(doc) = serde_json::from_str::<Value>(&raw) {
            for key in ["scripts", "commands"] {
                if let Some(obj) = doc.get(key).and_then(Value::as_object) {
                    for (name, val) in obj {
                        if let Some(cmd) = val.as_str() {
                            push_script(
                                format!("tofu:{name}"),
                                name.clone(),
                                cmd.to_owned(),
                                "tofu.toolchains.json",
                                None,
                            );
                        }
                    }
                }
            }
        }
    }

    // 3. `package.json` (`scripts`)
    let pkg_path = ws.join("package.json");
    if let Ok(raw) = read_regular_nofollow_to_string_bounded(&pkg_path, 256 * 1024) {
        if let Ok(doc) = serde_json::from_str::<Value>(&raw) {
            if let Some(obj) = doc.get("scripts").and_then(Value::as_object) {
                for (name, val) in obj {
                    if let Some(script_body) = val.as_str() {
                        push_script(
                            format!("npm:{name}"),
                            format!("npm run {name}"),
                            format!("npm run {name}"),
                            "package.json",
                            Some(script_body.chars().take(120).collect()),
                        );
                    }
                }
            }
        }
    }

    // 4. `Makefile` documented (`target: ... ## description`) or common targets
    let make_path = ws.join("Makefile");
    if let Ok(raw) = read_regular_nofollow_to_string_bounded(&make_path, 256 * 1024) {
        let common = [
            "dev",
            "test",
            "test-frontend",
            "build",
            "check",
            "lint",
            "fmt",
            "clippy",
            "ci",
            "verify-live",
            "contracts-check",
        ];
        for line in raw.lines() {
            if line.starts_with('\t') || line.starts_with('#') || line.starts_with('.') {
                continue;
            }
            let Some((lhs, rhs)) = line.split_once(':') else {
                continue;
            };
            if rhs.starts_with('=') {
                continue;
            }
            let target = lhs.trim();
            if target.is_empty()
                || target.contains(' ')
                || target.contains('$')
                || target.contains('%')
                || target.contains('/')
            {
                continue;
            }
            let doc_comment = rhs
                .split_once("##")
                .map(|(_, d)| d.trim().to_owned())
                .filter(|s| !s.is_empty());
            if doc_comment.is_some() || common.contains(&target) {
                push_script(
                    format!("make:{target}"),
                    format!("make {target}"),
                    format!("make {target}"),
                    "Makefile",
                    doc_comment,
                );
            }
        }
    }

    // 5. `Cargo.toml` convenience commands
    if ws.join("Cargo.toml").is_file() {
        push_script(
            "cargo:test".into(),
            "cargo test".into(),
            "cargo test --locked".into(),
            "Cargo.toml",
            Some("Run Rust unit and integration tests".into()),
        );
        push_script(
            "cargo:check".into(),
            "cargo check".into(),
            "cargo check --locked".into(),
            "Cargo.toml",
            Some("Type-check Rust workspace".into()),
        );
        push_script(
            "cargo:clippy".into(),
            "cargo clippy".into(),
            "cargo clippy --locked --all-targets".into(),
            "Cargo.toml",
            Some("Run Clippy lints".into()),
        );
    }

    json!({
        "hasWorkspace": true,
        "workspacePath": ws.to_string_lossy(),
        "scripts": scripts,
    })
}

// ── Main HTTP handler ────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;

    let principal = match require_principal(principal, method, path, request_id) {
        Ok(p) => p,
        Err(resp) => return Some(resp),
    };
    let Some(owner) = require_owner_id(Some(principal)) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !principal.has_scope("conversations") {
        return Some(v4_forbidden(
            method,
            "Missing required scope: conversations",
            path,
            request_id,
        ));
    }

    let conv_id = match &route {
        WorkbenchRoute::GitStatus { conv_id }
        | WorkbenchRoute::GitDiff { conv_id }
        | WorkbenchRoute::GitStage { conv_id }
        | WorkbenchRoute::GitBranch { conv_id }
        | WorkbenchRoute::GitCommit { conv_id }
        | WorkbenchRoute::Files { conv_id }
        | WorkbenchRoute::FileRead { conv_id }
        | WorkbenchRoute::Search { conv_id }
        | WorkbenchRoute::Scripts { conv_id } => conv_id.clone(),
    };

    let ws = match resolve_owned_conversation_workspace(routes, principal, owner, &conv_id).await {
        Ok(WorkspaceResolution::Authorized(ws)) => ws,
        Ok(WorkspaceResolution::NoneConfigured) => {
            return Some(match route {
                WorkbenchRoute::GitStatus { .. } => v4_conditional_read_response(
                    method,
                    headers,
                    &json!({
                        "hasWorkspace": false,
                        "workspacePath": null,
                        "isGitRepo": false,
                        "branches": [],
                        "worktrees": [],
                        "staged": [],
                        "unstaged": [],
                        "untracked": [],
                        "recentCommits": [],
                    }),
                    request_id,
                ),
                WorkbenchRoute::Files { .. } => v4_conditional_read_response(
                    method,
                    headers,
                    &json!({ "hasWorkspace": false, "workspacePath": null, "totalCount": 0, "files": [] }),
                    request_id,
                ),
                WorkbenchRoute::Scripts { .. } => v4_conditional_read_response(
                    method,
                    headers,
                    &json!({ "hasWorkspace": false, "workspacePath": null, "scripts": [] }),
                    request_id,
                ),
                WorkbenchRoute::Search { .. } => v4_conditional_read_response(
                    method,
                    headers,
                    &json!({ "query": "", "totalMatches": 0, "totalFiles": 0, "truncated": false, "files": [] }),
                    request_id,
                ),
                _ => v4_not_found(
                    method,
                    "No workspace directory is attached to this conversation",
                    path,
                    request_id,
                ),
            });
        }
        Err(err) => return Some(authz_error_response(method, err, path, request_id)),
    };

    match route {
        WorkbenchRoute::GitStatus { .. } => {
            let res = crate::spawn_blocking(move || compute_git_status(&ws)).await;
            match res {
                Ok(data) => Some(v4_conditional_read_response(
                    method, headers, &data, request_id,
                )),
                Err(err) => Some(v4_internal_error(
                    method,
                    &format!("git status task failed: {err}"),
                    path,
                    request_id,
                )),
            }
        }
        WorkbenchRoute::GitDiff { .. } => {
            let scope = query_param(query, "scope")
                .unwrap_or_else(|| "uncommitted".to_owned())
                .trim()
                .to_lowercase();
            let base = query_param(query, "base");
            let sha = query_param(query, "sha");
            let path_filters: Vec<String> = query_param(query, "paths")
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let res = crate::spawn_blocking(move || {
                compute_git_diff(&ws, &scope, base.as_deref(), sha.as_deref(), &path_filters)
            })
            .await;
            match res {
                Ok(Ok(data)) => Some(v4_conditional_read_response(
                    method, headers, &data, request_id,
                )),
                Ok(Err(msg)) => Some(v4_bad_request(method, &msg, path, request_id)),
                Err(err) => Some(v4_internal_error(
                    method,
                    &format!("git diff task failed: {err}"),
                    path,
                    request_id,
                )),
            }
        }
        WorkbenchRoute::GitStage { .. } => {
            let payload = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["paths", "all", "unstage"]),
            ) {
                Ok(v) => v,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let res = crate::spawn_blocking(move || handle_git_stage(&ws, &payload)).await;
            match res {
                Ok(Ok(data)) => Some(v4_json_response(method, StatusCode::OK, &data, request_id)),
                Ok(Err(msg)) => Some(v4_bad_request(method, &msg, path, request_id)),
                Err(err) => Some(v4_internal_error(
                    method,
                    &format!("git stage task failed: {err}"),
                    path,
                    request_id,
                )),
            }
        }
        WorkbenchRoute::GitBranch { conv_id } => {
            let payload = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["action", "branch", "base", "path", "force"]),
            ) {
                Ok(v) => v,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let data_dir = routes.data_dir();
            let res = crate::spawn_blocking(move || {
                handle_git_branch(&ws, &data_dir, owner, &conv_id, &payload)
            })
            .await;
            match res {
                Ok(Ok(data)) => Some(v4_json_response(method, StatusCode::OK, &data, request_id)),
                Ok(Err(msg)) => Some(v4_bad_request(method, &msg, path, request_id)),
                Err(err) => Some(v4_internal_error(
                    method,
                    &format!("git branch task failed: {err}"),
                    path,
                    request_id,
                )),
            }
        }
        WorkbenchRoute::GitCommit { .. } => {
            let payload = match parse_json_body(
                body,
                headers,
                true,
                false,
                Some(&[
                    "message", "stageAll", "push", "createPr", "prTitle", "prBody", "prBase",
                    "prDraft",
                ]),
            ) {
                Ok(v) => v,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let res = crate::spawn_blocking(move || handle_git_commit(&ws, &payload)).await;
            match res {
                Ok(Ok(data)) => Some(v4_json_response(method, StatusCode::OK, &data, request_id)),
                Ok(Err(msg)) => Some(v4_bad_request(method, &msg, path, request_id)),
                Err(err) => Some(v4_internal_error(
                    method,
                    &format!("git commit task failed: {err}"),
                    path,
                    request_id,
                )),
            }
        }
        WorkbenchRoute::Files { .. } => {
            let q = query_param(query, "q").unwrap_or_default();
            let limit = query_param(query, "limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(200);
            let res = crate::spawn_blocking(move || list_workspace_files(&ws, &q, limit)).await;
            match res {
                Ok(data) => Some(v4_conditional_read_response(
                    method, headers, &data, request_id,
                )),
                Err(err) => Some(v4_internal_error(
                    method,
                    &format!("workspace files task failed: {err}"),
                    path,
                    request_id,
                )),
            }
        }
        WorkbenchRoute::FileRead { .. } => {
            let raw_path = match query_param(query, "path")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                Some(p) => p,
                None => {
                    return Some(v4_bad_request(
                        method,
                        "Missing required query parameter: path",
                        path,
                        request_id,
                    ))
                }
            };
            let start_line = query_param(query, "startLine").and_then(|s| s.parse::<usize>().ok());
            let end_line = query_param(query, "endLine").and_then(|s| s.parse::<usize>().ok());
            let res = crate::spawn_blocking(move || {
                read_workspace_file(&ws, &raw_path, start_line, end_line)
            })
            .await;
            match res {
                Ok(Ok(data)) => Some(v4_conditional_read_response(
                    method, headers, &data, request_id,
                )),
                Ok(Err(msg)) => Some(v4_bad_request(method, &msg, path, request_id)),
                Err(err) => Some(v4_internal_error(
                    method,
                    &format!("workspace file read failed: {err}"),
                    path,
                    request_id,
                )),
            }
        }
        WorkbenchRoute::Search { .. } => {
            let q = query_param(query, "q").unwrap_or_default();
            let case_sensitive = matches!(
                query_param(query, "caseSensitive").as_deref(),
                Some("1" | "true")
            );
            let use_regex = matches!(query_param(query, "regex").as_deref(), Some("1" | "true"));
            let glob = query_param(query, "glob");
            let res = crate::spawn_blocking(move || {
                search_workspace_code(&ws, &q, case_sensitive, use_regex, glob.as_deref())
            })
            .await;
            match res {
                Ok(Ok(data)) => Some(v4_conditional_read_response(
                    method, headers, &data, request_id,
                )),
                Ok(Err(msg)) => Some(v4_bad_request(method, &msg, path, request_id)),
                Err(err) => Some(v4_internal_error(
                    method,
                    &format!("workspace search failed: {err}"),
                    path,
                    request_id,
                )),
            }
        }
        WorkbenchRoute::Scripts { .. } => {
            let res = crate::spawn_blocking(move || discover_project_scripts(&ws)).await;
            match res {
                Ok(data) => Some(v4_conditional_read_response(
                    method, headers, &data, request_id,
                )),
                Err(err) => Some(v4_internal_error(
                    method,
                    &format!("workspace scripts task failed: {err}"),
                    path,
                    request_id,
                )),
            }
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use serde_json::Map;
    use std::sync::Arc;

    struct FakeConvStorage {
        owner: i64,
        conv_id: String,
        workspace: Option<PathBuf>,
    }

    impl ApiStoragePort for FakeConvStorage {
        fn query(
            &self,
            name: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(name, "conversation.get");
            let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let uid = payload.get("user_id").and_then(Value::as_i64).unwrap_or(-1);
            if cid != self.conv_id || uid != self.owner {
                return Err(RouteStorageError::new(
                    "database_not_found",
                    "not found",
                    false,
                    None,
                    None,
                ));
            }
            let settings = match &self.workspace {
                Some(ws) => json!({ "projectPath": ws.to_string_lossy() }),
                None => json!({}),
            };
            Ok(json!({
                "id": self.conv_id,
                "userId": self.owner,
                "settings": settings,
            }))
        }

        fn command(
            &self,
            _name: &str,
            _payload: &Map<String, Value>,
            _idempotency_key: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    fn auth_for(owner: i64, scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: format!("key-{owner}"),
            name: format!("user-{owner}"),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: String::new(),
            tenant_id: None,
        }
    }

    async fn read_json(resp: Response<BoxBody>) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn init_test_git_repo(ws: &Path) {
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(ws)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {:?} failed", args);
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.name", "Test User"]);
        run(&["config", "user.email", "test@example.com"]);
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(
            ws.join("src/app.ts"),
            "export const version = 1;\nexport const greet = () => 'hi';\n",
        )
        .unwrap();
        fs::write(
            ws.join("package.json"),
            r#"{"name":"demo","scripts":{"test":"vitest run","dev":"vite"}}"#,
        )
        .unwrap();
        fs::write(
            ws.join("t3.json"),
            r#"{"scripts":{"lint":{"command":"npm run lint","description":"Lint sources"}}}"#,
        )
        .unwrap();
        fs::write(
            ws.join("Makefile"),
            "build: ## Build project\n\techo build\n",
        )
        .unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-m", "init: seed repo"]);
    }

    #[tokio::test]
    async fn workbench_git_diff_stage_commit_worktree_files_search_scripts_end_to_end() {
        let ws = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        init_test_git_repo(ws.path());

        // Make tracked edit + untracked file
        fs::write(
            ws.path().join("src/app.ts"),
            "export const version = 2;\nexport const greet = () => 'hello';\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("src/new_feature.ts"),
            "export const magic = 42;\n",
        )
        .unwrap();

        let routes = NativeRoutes::with_store(Arc::new(FakeConvStorage {
            owner: 9,
            conv_id: "conv-wb".into(),
            workspace: Some(ws.path().to_path_buf()),
        }))
        .with_data_dir(data.path().to_path_buf());
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        let auth = auth_for(9, &["conversations"]);

        // 1. Authz fail-closed
        let unauth = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-wb/workbench/git/status",
                None,
                &headers,
                Bytes::new(),
                None,
                "r1",
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let wrong_owner = auth_for(99, &["conversations"]);
        let foreign = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-wb/workbench/git/status",
                None,
                &headers,
                Bytes::new(),
                Some(&wrong_owner),
                "r2",
            )
            .await
            .unwrap();
        assert_eq!(foreign.status(), StatusCode::NOT_FOUND);

        // 2. Git status reports branch, unstaged, untracked, commits
        let status_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-wb/workbench/git/status",
                None,
                &headers,
                Bytes::new(),
                Some(&auth),
                "r3",
            )
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_body = read_json(status_resp).await;
        assert_eq!(status_body["data"]["isGitRepo"], true);
        assert_eq!(status_body["data"]["branch"], "main");
        assert_eq!(status_body["data"]["unstaged"].as_array().unwrap().len(), 1);
        assert_eq!(
            status_body["data"]["untracked"].as_array().unwrap().len(),
            1
        );

        // 3. Uncommitted diff includes BOTH tracked edit AND untracked new file patch
        let diff_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-wb/workbench/git/diff",
                Some("scope=uncommitted"),
                &headers,
                Bytes::new(),
                Some(&auth),
                "r4",
            )
            .await
            .unwrap();
        assert_eq!(diff_resp.status(), StatusCode::OK);
        let diff_body = read_json(diff_resp).await;
        let files = diff_body["data"]["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f["path"] == "src/new_feature.ts"
            && f["patch"]
                .as_str()
                .unwrap()
                .contains("+export const magic = 42;")));

        // 4. Stage & commit with auto-generated message
        let commit_resp = routes
            .handle(
                &Method::POST,
                "/api/v4/conversations/conv-wb/workbench/git/commit",
                None,
                &headers,
                Bytes::from(r#"{"stageAll":true}"#),
                Some(&auth),
                "r5",
            )
            .await
            .unwrap();
        assert_eq!(commit_resp.status(), StatusCode::OK);
        let commit_body = read_json(commit_resp).await;
        assert_eq!(commit_body["data"]["committed"], true);
        let new_sha = commit_body["data"]["commitSha"]
            .as_str()
            .unwrap()
            .to_owned();

        // 5. Commit diff scope inspects that exact commit
        let cdiff_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-wb/workbench/git/diff",
                Some(&format!("scope=commit&sha={new_sha}")),
                &headers,
                Bytes::new(),
                Some(&auth),
                "r6",
            )
            .await
            .unwrap();
        assert_eq!(cdiff_resp.status(), StatusCode::OK);
        let cdiff_body = read_json(cdiff_resp).await;
        assert_eq!(cdiff_body["data"]["files"].as_array().unwrap().len(), 2);

        // 6. Isolated worktree creation & removal
        let wt_resp = routes
            .handle(
                &Method::POST,
                "/api/v4/conversations/conv-wb/workbench/git/branch",
                None,
                &headers,
                Bytes::from(r#"{"action":"create_worktree","branch":"feat/isolated-wt"}"#),
                Some(&auth),
                "r7",
            )
            .await
            .unwrap();
        assert_eq!(wt_resp.status(), StatusCode::OK);
        let wt_body = read_json(wt_resp).await;
        let wt_path = wt_body["data"]["worktreePath"].as_str().unwrap().to_owned();
        assert!(Path::new(&wt_path).is_dir());
        assert_eq!(wt_body["data"]["status"]["isWorktree"], true);

        let rm_resp = routes
            .handle(
                &Method::POST,
                "/api/v4/conversations/conv-wb/workbench/git/branch",
                None,
                &headers,
                Bytes::from(
                    serde_json::to_vec(&json!({"action":"remove_worktree","path":wt_path}))
                        .unwrap(),
                ),
                Some(&auth),
                "r8",
            )
            .await
            .unwrap();
        assert_eq!(rm_resp.status(), StatusCode::OK);
        assert!(!Path::new(&wt_path).exists());

        // 7. Files fuzzy search + confined file read + traversal blocked
        let files_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-wb/workbench/files",
                Some("q=new_feat"),
                &headers,
                Bytes::new(),
                Some(&auth),
                "r9",
            )
            .await
            .unwrap();
        let files_body = read_json(files_resp).await;
        assert_eq!(files_body["data"]["files"][0]["path"], "src/new_feature.ts");

        let read_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-wb/workbench/file",
                Some("path=src/app.ts&startLine=1&endLine=1"),
                &headers,
                Bytes::new(),
                Some(&auth),
                "r10",
            )
            .await
            .unwrap();
        let read_body = read_json(read_resp).await;
        assert_eq!(read_body["data"]["content"], "export const version = 2;");

        let traversal = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-wb/workbench/file",
                Some("path=../etc/passwd"),
                &headers,
                Bytes::new(),
                Some(&auth),
                "r11",
            )
            .await
            .unwrap();
        assert_eq!(traversal.status(), StatusCode::BAD_REQUEST);

        // 8. Code search & script discovery (t3.json + package.json + Makefile)
        let search_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-wb/workbench/search",
                Some("q=magic"),
                &headers,
                Bytes::new(),
                Some(&auth),
                "r12",
            )
            .await
            .unwrap();
        let search_body = read_json(search_resp).await;
        assert_eq!(search_body["data"]["totalMatches"], 1);
        assert_eq!(
            search_body["data"]["files"][0]["path"],
            "src/new_feature.ts"
        );

        let scripts_resp = routes
            .handle(
                &Method::GET,
                "/api/v4/conversations/conv-wb/workbench/scripts",
                None,
                &headers,
                Bytes::new(),
                Some(&auth),
                "r13",
            )
            .await
            .unwrap();
        let scripts_body = read_json(scripts_resp).await;
        let scripts = scripts_body["data"]["scripts"].as_array().unwrap();
        assert!(scripts
            .iter()
            .any(|s| s["source"] == "t3.json" && s["name"] == "lint"));
        assert!(scripts
            .iter()
            .any(|s| s["source"] == "package.json" && s["name"] == "npm run test"));
        assert!(scripts
            .iter()
            .any(|s| s["source"] == "Makefile" && s["name"] == "make build"));
    }
}
