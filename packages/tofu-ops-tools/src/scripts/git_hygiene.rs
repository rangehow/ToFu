#![forbid(unsafe_code)]
//! Pure-Rust engine for `scripts/git_hygiene.py`.

use crate::error::{RpcError, RpcResult};
use base64::Engine as _;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

const FORMAT: &str = "tofu.git-hygiene/v1";
const FILE_HISTORY_MARKER: &str = ".tofu/file-history/README.txt";
const MAX_MARKER_BYTES: u64 = 64 * 1024;
const REBUILDABLE_CACHE_PARTS: &[&str] = &["__pycache__", ".pytest_cache", ".ruff_cache"];
const LINKED_RUNTIME_NAMES: &[&str] = &[".venv", "node_modules"];
const WORKTREE_IDLE_SECONDS: f64 = 24.0 * 3600.0;
const MAX_POOL_DIRECTORY_ENTRIES: usize = 256;
const PREVIEW: usize = 20;
const CLASSES: &[&str] = &["merged_head", "merged_also", "patch_equivalent", "unmerged"];

fn workers() -> usize {
    thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(4)
}

fn hygiene_err(msg: impl Into<String>) -> RpcError {
    RpcError::custom("HygieneError", msg)
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn iso_utc(timestamp: Option<f64>) -> Value {
    let Some(ts) = timestamp else {
        return Value::Null;
    };
    let secs = ts.floor() as i64;
    let nanos = ((ts - ts.floor()).clamp(0.0, 0.999_999_999) * 1e9) as u32;
    let dt: DateTime<Utc> = Utc
        .timestamp_opt(secs, nanos)
        .single()
        .unwrap_or_else(|| Utc.timestamp_opt(0, 0).unwrap());
    Value::String(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

fn shlex_join(args: &[String]) -> String {
    args.iter()
        .map(|a| shlex_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

fn sanitized_git_command(cwd: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear();
    for (k, v) in std::env::vars_os() {
        if !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_") {
            cmd.env(&k, &v);
        }
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    cmd.env("LC_ALL", "C");
    cmd.current_dir(cwd);
    cmd.args(["-c", "core.fsmonitor=false", "-c", "core.quotePath=false"]);
    cmd.args(args);
    cmd
}

struct GitOutput {
    returncode: i32,
    stdout: String,
    stderr: String,
}

fn run_git(
    cwd: &Path,
    args: &[&str],
    stdin_data: Option<&str>,
    check: bool,
) -> RpcResult<GitOutput> {
    let mut cmd = sanitized_git_command(cwd, args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| RpcError::os_error(format!("failed to spawn git: {e}")))?;

    let feeder = stdin_data.map(|data| {
        let owned = data.as_bytes().to_vec();
        let mut child_stdin = child.stdin.take().expect("piped stdin");
        thread::spawn(move || {
            let _ = child_stdin.write_all(&owned);
            drop(child_stdin);
        })
    });

    let output = child
        .wait_with_output()
        .map_err(|e| RpcError::os_error(format!("failed waiting for git: {e}")))?;
    if let Some(handle) = feeder {
        let _ = handle.join();
    }

    let returncode = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if check && returncode != 0 {
        let raw_detail = if !stderr.is_empty() { &stderr } else { &stdout };
        let detail = truncate_chars(raw_detail.trim(), 500);
        let prefix: Vec<&str> = args.iter().take(2).copied().collect();
        return Err(hygiene_err(format!(
            "git {} failed: {detail}",
            prefix.join(" ")
        )));
    }
    Ok(GitOutput {
        returncode,
        stdout,
        stderr,
    })
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if path == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(path)
}

fn realpath(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn read_text(path: &Path) -> String {
    fs::read(path)
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
        .unwrap_or_default()
}

fn path_to_posix(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

#[cfg(unix)]
fn mtime_f64(meta: &fs::Metadata) -> f64 {
    meta.mtime() as f64 + (meta.mtime_nsec() as f64) / 1e9
}

#[cfg(not(unix))]
fn mtime_f64(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> (u64, i128) {
    (
        meta.ino(),
        (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128),
    )
}

#[cfg(not(unix))]
fn file_identity(meta: &fs::Metadata) -> (u64, i128) {
    let ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    (0, ns)
}

// ── Repository identity ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct RepoInfo {
    top: PathBuf,
    common: PathBuf,
    head: String,
    current_branch: String,
}

fn repository(path: &str) -> RpcResult<RepoInfo> {
    let expanded = expand_tilde(path);
    let top = fs::canonicalize(&expanded)
        .map_err(|e| RpcError::os_error(format!("{}: {e}", expanded.display())))?;
    let out = run_git(
        &top,
        &[
            "rev-parse",
            "--show-toplevel",
            "--git-common-dir",
            "--verify",
            "HEAD^{commit}",
        ],
        None,
        true,
    )?;
    let lines: Vec<&str> = out.stdout.lines().collect();
    if lines.len() != 3 {
        return Err(hygiene_err("ambiguous repository identity"));
    }
    let shown_top = fs::canonicalize(lines[0]).unwrap_or_else(|_| PathBuf::from(lines[0]));
    if shown_top != top {
        return Err(hygiene_err(format!(
            "--repo must name a checkout root, not {}",
            top.display()
        )));
    }
    let raw_common = PathBuf::from(lines[1]);
    let joined_common = if raw_common.is_absolute() {
        raw_common
    } else {
        top.join(raw_common)
    };
    let common = fs::canonicalize(&joined_common).unwrap_or(joined_common);
    let current_branch = run_git(&top, &["symbolic-ref", "-q", "HEAD"], None, false)?
        .stdout
        .trim()
        .to_string();
    Ok(RepoInfo {
        top,
        common,
        head: lines[2].to_string(),
        current_branch,
    })
}

#[derive(Debug, Clone)]
struct ResolvedRevision {
    rev: String,
    sha: String,
}

fn resolve_revisions(top: &Path, revisions: &[String]) -> RpcResult<Vec<ResolvedRevision>> {
    let mut resolved = Vec::with_capacity(revisions.len());
    for rev in revisions {
        let target = format!("{rev}^{{commit}}");
        let sha = run_git(
            top,
            &["rev-parse", "--verify", "--end-of-options", &target],
            None,
            false,
        )?
        .stdout
        .trim()
        .to_string();
        if sha.is_empty() {
            return Err(hygiene_err(format!(
                "--also-merged-into '{rev}' is not a commit"
            )));
        }
        resolved.push(ResolvedRevision {
            rev: rev.clone(),
            sha,
        });
    }
    Ok(resolved)
}

fn revision_containers(
    top: &Path,
    head: &str,
    also: &[ResolvedRevision],
) -> RpcResult<HashMap<String, Option<HashSet<String>>>> {
    let mut containers = HashMap::new();
    for revision in also {
        let ancestor = run_git(
            top,
            &["merge-base", "--is-ancestor", &revision.sha, head],
            None,
            false,
        )?;
        if ancestor.returncode == 0 {
            containers.insert(revision.sha.clone(), None);
            continue;
        }
        let refs_out = run_git(
            top,
            &[
                "for-each-ref",
                "--contains",
                &revision.sha,
                "--format=%(refname)",
            ],
            None,
            true,
        )?;
        let refs: HashSet<String> = refs_out
            .stdout
            .split_whitespace()
            .map(ToString::to_string)
            .collect();
        if refs.is_empty() {
            return Err(hygiene_err(format!(
                "--also-merged-into '{}' is not reachable from any ref; anchor it with a branch first",
                revision.rev
            )));
        }
        containers.insert(revision.sha.clone(), Some(refs));
    }
    Ok(containers)
}

// ── Worktrees ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct WorktreeRaw {
    path: String,
    head: String,
    branch: String,
    main: bool,
    locked: bool,
    prunable: bool,
    bare: bool,
}

fn parse_worktrees_porcelain(stdout: &str) -> Vec<WorktreeRaw> {
    let mut items: Vec<WorktreeRaw> = Vec::new();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("worktree ") {
            let is_main = items.is_empty();
            items.push(WorktreeRaw {
                path: rest.to_string(),
                head: String::new(),
                branch: String::new(),
                main: is_main,
                locked: false,
                prunable: false,
                bare: false,
            });
        } else if let Some(last) = items.last_mut() {
            if let Some(rest) = line.strip_prefix("HEAD ") {
                last.head = if rest.bytes().all(|b| b == b'0') {
                    String::new()
                } else {
                    rest.to_string()
                };
            } else if let Some(rest) = line.strip_prefix("branch ") {
                last.branch = rest.to_string();
            } else if line == "bare" {
                last.bare = true;
            } else if line == "locked" || line.starts_with("locked ") {
                last.locked = true;
            } else if line == "prunable" || line.starts_with("prunable ") {
                last.prunable = true;
            }
        }
    }
    items
}

fn worktrees_list(top: &Path) -> RpcResult<Vec<WorktreeRaw>> {
    let out = run_git(top, &["worktree", "list", "--porcelain"], None, true)?;
    Ok(parse_worktrees_porcelain(&out.stdout))
}

fn admin_directories(common: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![common.to_path_buf()];
    let linked = common.join("worktrees");
    if linked.is_dir() {
        if let Ok(entries) = fs::read_dir(&linked) {
            let mut children: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            children.sort();
            dirs.extend(children);
        }
    }
    dirs
}

fn busy_branches(common: &Path) -> HashSet<String> {
    let mut busy = HashSet::new();
    for admin in admin_directories(common) {
        for name in ["rebase-merge/head-name", "rebase-apply/head-name"] {
            let value = read_text(&admin.join(name));
            if value.starts_with("refs/heads/") {
                busy.insert(value);
            }
        }
        let value = read_text(&admin.join("BISECT_START"));
        if !value.is_empty() && !value.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
            if value.starts_with("refs/heads/") {
                busy.insert(value);
            } else {
                busy.insert(format!("refs/heads/{value}"));
            }
        }
    }
    busy
}

fn admin_directory(path: &Path) -> Option<PathBuf> {
    let dotgit = path.join(".git");
    if dotgit.is_dir() {
        return Some(dotgit);
    }
    let value = read_text(&dotgit);
    let rest = value.strip_prefix("gitdir: ")?;
    let admin = PathBuf::from(rest);
    if admin.is_absolute() {
        Some(admin)
    } else {
        let joined = path.join(admin);
        Some(fs::canonicalize(&joined).unwrap_or(joined))
    }
}

fn last_activity(path: &Path) -> f64 {
    let mut candidates = vec![path.to_path_buf()];
    if let Some(admin) = admin_directory(path) {
        candidates.push(admin.join("HEAD"));
        candidates.push(admin.join("logs").join("HEAD"));
    }
    let mut max_stamp = 0.0_f64;
    for candidate in candidates {
        if let Ok(meta) = fs::metadata(&candidate) {
            let stamp = mtime_f64(&meta);
            if stamp > max_stamp {
                max_stamp = stamp;
            }
        }
    }
    max_stamp
}

fn rebuildable_tree(root: &Path, relative: &str) -> bool {
    let mut entries = 0usize;
    let start = root.join(relative);
    for entry_res in WalkDir::new(&start).follow_links(false).min_depth(1) {
        let Ok(entry) = entry_res else {
            return false;
        };
        entries += 1;
        if entries > MAX_POOL_DIRECTORY_ENTRIES {
            return false;
        }
        if entry.file_type().is_symlink() {
            return false;
        }
        if !entry.file_type().is_dir() {
            let Ok(rel) = entry.path().strip_prefix(root) else {
                return false;
            };
            if path_to_posix(rel) != FILE_HISTORY_MARKER {
                return false;
            }
        }
    }
    true
}

fn rebuildable_ignored(root: &Path, entry: &str) -> bool {
    let relative = entry.trim_end_matches('/');
    if Path::new(relative).components().any(|c| {
        let part = c.as_os_str().to_string_lossy();
        REBUILDABLE_CACHE_PARTS.iter().any(|&p| p == part)
    }) {
        return true;
    }
    if LINKED_RUNTIME_NAMES.contains(&relative) {
        return is_symlink(&root.join(relative));
    }
    if relative == FILE_HISTORY_MARKER {
        return !is_symlink(&root.join(relative));
    }
    if entry.ends_with('/') && FILE_HISTORY_MARKER.starts_with(&format!("{relative}/")) {
        return rebuildable_tree(root, relative);
    }
    false
}

fn worktree_base_map(item: &WorktreeRaw) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("path".into(), Value::String(item.path.clone()));
    m.insert("head".into(), Value::String(item.head.clone()));
    m.insert("branch".into(), Value::String(item.branch.clone()));
    m.insert("main".into(), Value::Bool(item.main));
    m.insert("locked".into(), Value::Bool(item.locked));
    m.insert("prunable".into(), Value::Bool(item.prunable));
    m.insert("bare".into(), Value::Bool(item.bare));
    m
}

fn inspect_worktree(item: &WorktreeRaw, now: f64) -> RpcResult<Map<String, Value>> {
    let mut result = worktree_base_map(item);
    let path = Path::new(&item.path);
    if item.prunable || item.bare || !path.is_dir() {
        result.insert(
            "state".into(),
            Value::String(
                if item.prunable {
                    "prunable"
                } else {
                    "unavailable"
                }
                .to_string(),
            ),
        );
        return Ok(result);
    }
    let status = run_git(
        path,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
        None,
        false,
    )?;
    if status.returncode != 0 {
        result.insert("state".into(), Value::String("unknown".into()));
        result.insert(
            "detail".into(),
            Value::String(truncate_chars(status.stderr.trim(), 300)),
        );
        return Ok(result);
    }
    let changes = status.stdout.split('\0').filter(|e| !e.is_empty()).count();
    let activity = last_activity(path);
    result.insert(
        "state".into(),
        Value::String(if changes > 0 { "dirty" } else { "clean" }.to_string()),
    );
    result.insert("changes".into(), json!(changes));
    result.insert("lastActivity".into(), iso_utc(Some(activity)));
    result.insert(
        "idle".into(),
        Value::Bool(now - activity >= WORKTREE_IDLE_SECONDS),
    );
    if changes == 0 && !item.main {
        let ignored = run_git(
            path,
            &[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "-z",
            ],
            None,
            false,
        )?;
        let blockers: Vec<Value> = if ignored.returncode != 0 {
            vec![Value::String("(ignored files could not be listed)".into())]
        } else {
            ignored
                .stdout
                .split('\0')
                .filter(|e| !e.is_empty() && !rebuildable_ignored(path, e))
                .take(PREVIEW)
                .map(|e| Value::String(e.to_string()))
                .collect()
        };
        result.insert("ignoredBlockers".into(), Value::Array(blockers));
    }
    Ok(result)
}

fn inspect_worktrees(items: &[WorktreeRaw]) -> RpcResult<Vec<Map<String, Value>>> {
    let now = now_secs();
    let n_threads = workers().min(items.len().max(1));
    if n_threads <= 1 || items.len() <= 1 {
        return items.iter().map(|it| inspect_worktree(it, now)).collect();
    }
    let mut results: Vec<Option<RpcResult<Map<String, Value>>>> =
        (0..items.len()).map(|_| None).collect();
    let chunk_size = items.len().div_ceil(n_threads);
    thread::scope(|s| {
        let mut handles = Vec::new();
        for (chunk_idx, chunk) in items.chunks(chunk_size).enumerate() {
            let offset = chunk_idx * chunk_size;
            handles.push(s.spawn(move || {
                let mut part = Vec::with_capacity(chunk.len());
                for (i, item) in chunk.iter().enumerate() {
                    part.push((offset + i, inspect_worktree(item, now)));
                }
                part
            }));
        }
        for handle in handles {
            if let Ok(part) = handle.join() {
                for (idx, res) in part {
                    results[idx] = Some(res);
                }
            }
        }
    });
    results
        .into_iter()
        .map(|opt| opt.unwrap_or_else(|| Err(hygiene_err("worktree inspection worker panicked"))))
        .collect()
}

// ── Index locks ──────────────────────────────────────────────────────────────

fn process_command(process: &Path) -> String {
    let Ok(raw) = fs::read(process.join("cmdline")) else {
        return String::new();
    };
    let joined = raw
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    truncate_chars(&joined, 300)
}

fn lock_owners(
    checkouts: &HashMap<String, String>,
    caller_pid: Option<u32>,
) -> Option<HashMap<String, Vec<Value>>> {
    let proc_dir = Path::new("/proc");
    if !proc_dir.is_dir() {
        return None;
    }
    let self_pid = std::process::id();
    let mut owners: HashMap<String, Vec<Value>> = checkouts
        .keys()
        .map(|lock| (lock.clone(), Vec::new()))
        .collect();
    let Ok(entries) = fs::read_dir(proc_dir) else {
        return Some(owners);
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == self_pid || Some(pid) == caller_pid {
            continue;
        }
        let process = entry.path();
        let Ok(fd_entries) = fs::read_dir(process.join("fd")) else {
            continue;
        };
        let descriptors: Vec<PathBuf> = fd_entries.flatten().map(|e| e.path()).collect();
        let Ok(comm_raw) = fs::read_to_string(process.join("comm")) else {
            continue;
        };
        let is_git = comm_raw.trim().starts_with("git");
        let cwd = if is_git {
            match fs::read_link(process.join("cwd")) {
                Ok(link) => link.to_string_lossy().into_owned(),
                Err(_) => continue,
            }
        } else {
            String::new()
        };
        let mut opened: HashSet<String> = HashSet::new();
        for desc in descriptors {
            if let Ok(target) = fs::read_link(&desc) {
                opened.insert(target.to_string_lossy().into_owned());
            }
        }
        for (lock, checkout) in checkouts {
            let evidence = if opened.contains(lock) {
                "holds it open"
            } else if is_git
                && !checkout.is_empty()
                && (cwd == *checkout || cwd.starts_with(&format!("{checkout}/")))
            {
                "Git running in the checkout"
            } else {
                continue;
            };
            if let Some(list) = owners.get_mut(lock) {
                list.push(json!({
                    "pid": pid,
                    "evidence": evidence,
                    "command": process_command(&process),
                }));
            }
        }
    }
    Some(owners)
}

fn index_head_paths(admin: &Path) -> RpcResult<Option<usize>> {
    let git_dir_arg = format!("--git-dir={}", admin.display());
    let res = run_git(
        admin,
        &[
            &git_dir_arg,
            "diff-index",
            "--cached",
            "--name-only",
            "-z",
            "HEAD",
        ],
        None,
        false,
    )?;
    if res.returncode != 0 {
        return Ok(None);
    }
    Ok(Some(
        res.stdout.split('\0').filter(|p| !p.is_empty()).count(),
    ))
}

fn index_locks(top: &Path, common: &Path, caller_pid: Option<u32>) -> RpcResult<Value> {
    let now = now_secs();
    let mut found: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut identities: HashMap<String, (u64, i128)> = HashMap::new();
    let mut admins: HashMap<String, PathBuf> = HashMap::new();
    let mut checkouts: HashMap<String, String> = HashMap::new();

    for admin in admin_directories(common) {
        let lock = admin.join("index.lock");
        let Ok(info) = fs::metadata(&lock) else {
            continue;
        };
        let pointer = if admin == common {
            String::new()
        } else {
            read_text(&admin.join("gitdir"))
        };
        let checkout = if admin == common {
            top.to_string_lossy().into_owned()
        } else if !pointer.is_empty() {
            Path::new(&pointer)
                .parent()
                .map(realpath)
                .unwrap_or_default()
        } else {
            String::new()
        };
        let real = realpath(&lock);
        let mtime = mtime_f64(&info);
        identities.insert(real.clone(), file_identity(&info));
        admins.insert(real.clone(), admin);
        checkouts.insert(real.clone(), checkout.clone());
        let mut item = Map::new();
        item.insert(
            "lock".into(),
            Value::String(lock.to_string_lossy().into_owned()),
        );
        item.insert("checkout".into(), Value::String(checkout));
        item.insert("bytes".into(), json!(info.len()));
        item.insert("modified".into(), iso_utc(Some(mtime)));
        item.insert("ageSeconds".into(), json!((now - mtime) as i64));
        found.insert(real, item);
    }

    let owners = if found.is_empty() {
        Some(HashMap::new())
    } else {
        lock_owners(&checkouts, caller_pid)
    };

    let mut items: Vec<Map<String, Value>> = Vec::new();
    for (lock, mut item) in found {
        let Ok(again) = fs::metadata(&lock) else {
            continue;
        };
        let (owners_val, ownerless) = match &owners {
            None => (Value::Null, false),
            Some(map) => {
                let list = map.get(&lock).cloned().unwrap_or_default();
                let is_ownerless = list.is_empty() && file_identity(&again) == identities[&lock];
                (Value::Array(list), is_ownerless)
            }
        };
        item.insert("owners".into(), owners_val);
        item.insert("ownerless".into(), Value::Bool(ownerless));
        let paths = index_head_paths(&admins[&lock])?;
        item.insert(
            "indexHeadPaths".into(),
            paths.map_or(Value::Null, |n| json!(n)),
        );
        items.push(item);
    }
    items.sort_by(|a, b| {
        let ma = a.get("modified").and_then(Value::as_str).unwrap_or("");
        let mb = b.get("modified").and_then(Value::as_str).unwrap_or("");
        ma.cmp(mb)
    });
    let ownerless_count = items
        .iter()
        .filter(|it| {
            it.get("ownerless")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .count();
    Ok(json!({
        "total": items.len(),
        "ownerless": ownerless_count,
        "items": items.into_iter().map(Value::Object).collect::<Vec<_>>(),
    }))
}

// ── Integration pool ─────────────────────────────────────────────────────────

fn classify_pool_directory(path: &Path) -> Value {
    let mut files: Vec<String> = Vec::new();
    let mut directories: Vec<String> = Vec::new();
    let mut blockers: Vec<String> = Vec::new();
    let mut entries = 0usize;
    let mut stack = vec![path.to_path_buf()];

    while let Some(current) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&current) else {
            continue;
        };
        let mut children: Vec<fs::DirEntry> = read_dir.flatten().collect();
        children.sort_by_key(|e| e.file_name());
        entries += children.len();
        if entries > MAX_POOL_DIRECTORY_ENTRIES {
            blockers.push(format!("(more than {MAX_POOL_DIRECTORY_ENTRIES} entries)"));
            break;
        }
        let mut subdirs = Vec::new();
        for child in children {
            let target = child.path();
            let rel = target
                .strip_prefix(path)
                .map(path_to_posix)
                .unwrap_or_default();
            let Ok(ft) = child.file_type() else {
                blockers.push(rel);
                continue;
            };
            if ft.is_symlink() {
                blockers.push(rel);
            } else if ft.is_dir() {
                directories.push(rel);
                subdirs.push(target);
            } else if rel == FILE_HISTORY_MARKER
                && fs::metadata(&target)
                    .map(|m| m.len() <= MAX_MARKER_BYTES)
                    .unwrap_or(false)
            {
                files.push(rel);
            } else {
                blockers.push(rel);
            }
        }
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    files.sort();
    directories.sort();
    let modified = fs::metadata(path).ok().map(|m| mtime_f64(&m));
    let rebuildable = blockers.is_empty();
    blockers.truncate(PREVIEW);
    json!({
        "path": path.to_string_lossy().into_owned(),
        "rebuildable": rebuildable,
        "files": files,
        "directories": directories,
        "blockers": blockers,
        "modifiedAt": iso_utc(modified),
    })
}

fn pool_directories(top: &Path, pool_roots: &[String], registered: &HashSet<String>) -> Value {
    let mut hasher = Sha256::new();
    hasher.update(top.to_string_lossy().as_bytes());
    let key = &hex::encode(hasher.finalize())[..12];
    let bases: Vec<PathBuf> = pool_roots
        .iter()
        .map(|r| PathBuf::from(r).join(key))
        .collect();
    let mut items: Vec<Value> = Vec::new();

    for base in &bases {
        if !base.is_dir() || is_symlink(base) {
            continue;
        }
        let Ok(owner_entries) = fs::read_dir(base) else {
            continue;
        };
        let mut owners: Vec<PathBuf> = owner_entries.flatten().map(|e| e.path()).collect();
        owners.sort();
        for owner in owners {
            let name = owner
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.starts_with('.') || is_symlink(&owner) || !owner.is_dir() {
                continue;
            }
            let Ok(cand_entries) = fs::read_dir(&owner) else {
                continue;
            };
            let mut candidates: Vec<PathBuf> = cand_entries.flatten().map(|e| e.path()).collect();
            candidates.sort();
            for candidate in candidates {
                if is_symlink(&candidate)
                    || !candidate.is_dir()
                    || registered.contains(&realpath(&candidate))
                {
                    continue;
                }
                items.push(classify_pool_directory(&candidate));
            }
        }
    }

    let roots: Vec<String> = bases
        .iter()
        .map(|b| b.to_string_lossy().into_owned())
        .collect();
    json!({
        "roots": roots,
        "items": items,
    })
}

// ── Branch classification & topological bitset reachability ──────────────────

#[derive(Debug, Clone)]
struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    fn new(num_bits: usize) -> Self {
        Self {
            words: vec![0u64; num_bits.div_ceil(64)],
        }
    }

    fn set(&mut self, bit: usize) {
        self.words[bit / 64] |= 1u64 << (bit % 64);
    }

    fn get(&self, bit: usize) -> bool {
        (self.words[bit / 64] & (1u64 << (bit % 64))) != 0
    }

    fn or_assign(&mut self, other: &Self) {
        for (dst, src) in self.words.iter_mut().zip(other.words.iter()) {
            *dst |= *src;
        }
    }
}

#[derive(Debug, Clone)]
struct BranchItem {
    ref_name: String,
    name: String,
    sha: String,
    committed_at: Value,
    worktree: String,
    class: String,
    merged_into: Vec<String>,
    protection: String,
    deletable: bool,
}

impl BranchItem {
    fn to_value(&self) -> Value {
        json!({
            "ref": self.ref_name,
            "name": self.name,
            "sha": self.sha,
            "committedAt": self.committed_at,
            "worktree": self.worktree,
            "class": self.class,
            "mergedInto": self.merged_into,
            "protection": self.protection,
            "deletable": self.deletable,
        })
    }
}

fn branches_list(top: &Path) -> RpcResult<Vec<BranchItem>> {
    let fmt = "--format=%(refname)%00%(objectname)%00%(committerdate:unix)%00%(worktreepath)";
    let out = run_git(top, &["for-each-ref", fmt, "refs/heads/"], None, true)?;
    let mut branches = Vec::new();
    for line in out.stdout.lines() {
        let parts: Vec<&str> = line.split('\0').collect();
        if parts.len() != 4 {
            continue;
        }
        let ref_name = parts[0].to_string();
        let name = ref_name
            .strip_prefix("refs/heads/")
            .unwrap_or(&ref_name)
            .to_string();
        let committed_at = if parts[2].is_empty() {
            Value::Null
        } else {
            iso_utc(parts[2].parse::<f64>().ok())
        };
        branches.push(BranchItem {
            ref_name,
            name,
            sha: parts[1].to_string(),
            committed_at,
            worktree: parts[3].to_string(),
            class: String::new(),
            merged_into: Vec::new(),
            protection: String::new(),
            deletable: false,
        });
    }
    Ok(branches)
}

fn merged_into(top: &Path, sha: &str) -> RpcResult<HashSet<String>> {
    let out = run_git(
        top,
        &[
            "for-each-ref",
            "--merged",
            sha,
            "--format=%(refname)",
            "refs/heads/",
        ],
        None,
        true,
    )?;
    Ok(out
        .stdout
        .split_whitespace()
        .map(ToString::to_string)
        .collect())
}

fn raw_signatures(top: &Path, commits: &[String]) -> RpcResult<HashMap<String, Vec<String>>> {
    if commits.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stdin = String::with_capacity(commits.len() * 42);
    for sha in commits {
        stdin.push_str(sha);
        stdin.push('\n');
    }
    let out = run_git(
        top,
        &[
            "diff-tree",
            "--stdin",
            "-r",
            "--root",
            "--no-renames",
            "--always",
        ],
        Some(&stdin),
        true,
    )?;
    let mut signatures: HashMap<String, Vec<String>> = HashMap::new();
    let mut current: Option<String> = None;
    for line in out.stdout.lines() {
        if line.starts_with(':') {
            if let Some(ref sha) = current {
                if let Some(entries) = signatures.get_mut(sha) {
                    entries.push(line.to_string());
                }
            }
        } else if !line.is_empty() {
            if let Some(sha) = line.split_whitespace().next() {
                let s = sha.to_string();
                signatures.insert(s.clone(), Vec::new());
                current = Some(s);
            }
        }
    }
    for entries in signatures.values_mut() {
        entries.sort();
    }
    Ok(signatures)
}

fn signature_paths(sig: &[String]) -> Vec<String> {
    let mut paths: Vec<String> = sig
        .iter()
        .filter_map(|e| e.split_once('\t').map(|(_, p)| p.to_string()))
        .collect();
    paths.sort();
    paths
}

fn patch_id_chunk(top: &Path, commits: &[String]) -> RpcResult<HashMap<String, String>> {
    if commits.is_empty() {
        return Ok(HashMap::new());
    }
    let mut diff_cmd = sanitized_git_command(
        top,
        &[
            "diff-tree",
            "--stdin",
            "-p",
            "--binary",
            "--root",
            "--no-renames",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--full-index",
        ],
    );
    diff_cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut diff_child = diff_cmd
        .spawn()
        .map_err(|e| RpcError::os_error(format!("failed to spawn git diff-tree: {e}")))?;
    let diff_stdout = diff_child.stdout.take().expect("piped diff stdout");

    let mut patch_cmd = sanitized_git_command(top, &["patch-id", "--stable"]);
    patch_cmd
        .stdin(Stdio::from(diff_stdout))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let patch_child = patch_cmd
        .spawn()
        .map_err(|e| RpcError::os_error(format!("failed to spawn git patch-id: {e}")))?;

    let mut stdin_bytes = Vec::with_capacity(commits.len() * 42);
    for sha in commits {
        stdin_bytes.extend_from_slice(sha.as_bytes());
        stdin_bytes.push(b'\n');
    }
    let mut diff_stdin = diff_child.stdin.take().expect("piped diff stdin");
    let feeder = thread::spawn(move || {
        let _ = diff_stdin.write_all(&stdin_bytes);
        drop(diff_stdin);
    });

    let patch_output = patch_child
        .wait_with_output()
        .map_err(|e| RpcError::os_error(format!("git patch-id wait failed: {e}")))?;
    let diff_status = diff_child
        .wait()
        .map_err(|e| RpcError::os_error(format!("git diff-tree wait failed: {e}")))?;
    let _ = feeder.join();

    if !diff_status.success() || !patch_output.status.success() {
        return Err(hygiene_err("git patch-id pipeline failed"));
    }
    let stdout = String::from_utf8_lossy(&patch_output.stdout);
    let mut result = HashMap::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(pid), Some(commit)) = (parts.next(), parts.next()) {
            result.insert(commit.to_string(), pid.to_string());
        }
    }
    Ok(result)
}

fn patch_ids(top: &Path, commits: &[String]) -> RpcResult<HashMap<String, String>> {
    let w = workers();
    let mut chunks: Vec<Vec<String>> = (0..w).map(|_| Vec::new()).collect();
    for (idx, sha) in commits.iter().enumerate() {
        chunks[idx % w].push(sha.clone());
    }
    let non_empty: Vec<Vec<String>> = chunks.into_iter().filter(|c| !c.is_empty()).collect();
    if non_empty.len() <= 1 {
        return match non_empty.first() {
            Some(c) => patch_id_chunk(top, c),
            None => Ok(HashMap::new()),
        };
    }
    let mut all_results: Vec<RpcResult<HashMap<String, String>>> = Vec::new();
    thread::scope(|s| {
        let handles: Vec<_> = non_empty
            .iter()
            .map(|chunk| s.spawn(move || patch_id_chunk(top, chunk)))
            .collect();
        for handle in handles {
            match handle.join() {
                Ok(res) => all_results.push(res),
                Err(_) => all_results.push(Err(hygiene_err("patch-id worker panicked"))),
            }
        }
    });
    let mut merged = HashMap::new();
    for part in all_results {
        merged.extend(part?);
    }
    Ok(merged)
}

fn twin_commits(
    top: &Path,
    unique: &[String],
    kept: &[String],
) -> RpcResult<HashMap<String, HashSet<String>>> {
    let candidate_signatures = raw_signatures(top, unique)?;
    let mut rev_args: Vec<&str> = vec!["rev-list", "--no-merges"];
    for k in kept {
        rev_args.push(k.as_str());
    }
    let kept_commits: Vec<String> = run_git(top, &rev_args, None, true)?
        .stdout
        .split_whitespace()
        .map(ToString::to_string)
        .collect();
    let kept_signatures = raw_signatures(top, &kept_commits)?;

    let mut by_signature: HashMap<Vec<String>, HashSet<String>> = HashMap::new();
    let mut by_paths: HashMap<Vec<String>, Vec<String>> = HashMap::new();
    for (sha, sig) in &kept_signatures {
        by_signature
            .entry(sig.clone())
            .or_default()
            .insert(sha.clone());
        by_paths
            .entry(signature_paths(sig))
            .or_default()
            .push(sha.clone());
    }

    let mut twins: HashMap<String, HashSet<String>> = HashMap::new();
    let mut pending: Vec<String> = Vec::new();
    for (sha, sig) in &candidate_signatures {
        if let Some(found) = by_signature.get(sig) {
            twins.insert(sha.clone(), found.clone());
        } else if by_paths.contains_key(&signature_paths(sig)) {
            pending.push(sha.clone());
        }
    }

    if !pending.is_empty() {
        let mut partner_set: BTreeSet<String> = BTreeSet::new();
        for sha in &pending {
            if let Some(sig) = candidate_signatures.get(sha) {
                if let Some(ps) = by_paths.get(&signature_paths(sig)) {
                    for p in ps {
                        partner_set.insert(p.clone());
                    }
                }
            }
        }
        let partners: Vec<String> = partner_set.into_iter().collect();
        let mut both = Vec::with_capacity(pending.len() + partners.len());
        both.extend(pending.iter().cloned());
        both.extend(partners.iter().cloned());
        let ids = patch_ids(top, &both)?;
        let mut by_id: HashMap<String, HashSet<String>> = HashMap::new();
        for sha in &partners {
            if let Some(pid) = ids.get(sha) {
                by_id.entry(pid.clone()).or_default().insert(sha.clone());
            }
        }
        for sha in &pending {
            if let Some(pid) = ids.get(sha) {
                if let Some(found) = by_id.get(pid) {
                    twins.insert(sha.clone(), found.clone());
                }
            }
        }
    }
    Ok(twins)
}

fn unique_commits(graph: &HashMap<String, Vec<String>>, tip: &str) -> HashSet<String> {
    let mut seen = HashSet::new();
    let mut stack = vec![tip.to_string()];
    while let Some(sha) = stack.pop() {
        if let Some(parents) = graph.get(&sha) {
            if seen.insert(sha) {
                for p in parents {
                    stack.push(p.clone());
                }
            }
        }
    }
    seen
}

fn patch_equivalent_tips(
    top: &Path,
    tips: &HashSet<String>,
    kept: &[String],
) -> RpcResult<HashSet<String>> {
    if tips.is_empty() {
        return Ok(HashSet::new());
    }
    let mut sorted_tips: Vec<String> = tips.iter().cloned().collect();
    sorted_tips.sort();
    let mut stdin = String::new();
    for sha in &sorted_tips {
        stdin.push_str(sha);
        stdin.push('\n');
    }
    for sha in kept {
        stdin.push('^');
        stdin.push_str(sha);
        stdin.push('\n');
    }
    let out = run_git(
        top,
        &["rev-list", "--parents", "--stdin"],
        Some(&stdin),
        true,
    )?;
    let mut graph: HashMap<String, Vec<String>> = HashMap::new();
    for line in out.stdout.lines() {
        let mut parts = line.split_whitespace();
        if let Some(sha) = parts.next() {
            graph.insert(sha.to_string(), parts.map(ToString::to_string).collect());
        }
    }
    let non_merge: Vec<String> = graph
        .iter()
        .filter(|(_, parents)| parents.len() <= 1)
        .map(|(sha, _)| sha.clone())
        .collect();
    let twins = twin_commits(top, &non_merge, kept)?;

    let mut unique: HashMap<String, Vec<String>> = HashMap::new();
    for tip in &sorted_tips {
        let commits: Vec<String> = unique_commits(&graph, tip)
            .into_iter()
            .filter(|sha| graph.get(sha).map(|p| p.len() <= 1).unwrap_or(false))
            .collect();
        unique.insert(tip.clone(), commits);
    }

    let mut candidates: Vec<String> = sorted_tips
        .into_iter()
        .filter(|tip| {
            unique
                .get(tip)
                .map(|cs| cs.iter().all(|sha| twins.contains_key(sha)))
                .unwrap_or(false)
        })
        .collect();
    candidates.sort();
    if candidates.is_empty() {
        return Ok(HashSet::new());
    }

    let mut all_twins: BTreeSet<String> = BTreeSet::new();
    for found in twins.values() {
        for t in found {
            all_twins.insert(t.clone());
        }
    }
    let num_twins = all_twins.len();
    let bits: HashMap<String, usize> = all_twins
        .into_iter()
        .enumerate()
        .map(|(idx, sha)| (sha, idx))
        .collect();

    let mut cand_stdin = String::new();
    for sha in &candidates {
        cand_stdin.push_str(sha);
        cand_stdin.push('\n');
    }
    let topo_out = run_git(
        top,
        &["rev-list", "--topo-order", "--parents", "--stdin"],
        Some(&cand_stdin),
        true,
    )?;
    let order: Vec<&str> = topo_out.stdout.lines().collect();
    let mut ancestors: HashMap<String, BitSet> = HashMap::with_capacity(order.len());
    for line in order.into_iter().rev() {
        let mut parts = line.split_whitespace();
        let Some(sha) = parts.next() else {
            continue;
        };
        let mut mask = BitSet::new(num_twins);
        for parent in parts {
            if let Some(pmask) = ancestors.get(parent) {
                mask.or_assign(pmask);
            }
            if let Some(&bit_idx) = bits.get(parent) {
                mask.set(bit_idx);
            }
        }
        ancestors.insert(sha.to_string(), mask);
    }

    let mut equiv = HashSet::new();
    for tip in candidates {
        let tip_mask = ancestors.get(&tip);
        let all_ok = unique[&tip].iter().all(|sha| {
            twins[sha].iter().any(|twin| {
                let bit_idx = bits[twin];
                !tip_mask.map(|m| m.get(bit_idx)).unwrap_or(false)
            })
        });
        if all_ok {
            equiv.insert(tip);
        }
    }
    Ok(equiv)
}

fn protect_unanchored_revisions(
    containers: &HashMap<String, Option<HashSet<String>>>,
    branches: &mut [BranchItem],
) {
    let deleting: HashSet<String> = branches
        .iter()
        .filter(|b| b.deletable)
        .map(|b| b.ref_name.clone())
        .collect();
    for containing_opt in containers.values() {
        let Some(containing) = containing_opt else {
            continue;
        };
        if containing.iter().any(|r| !deleting.contains(r)) {
            continue;
        }
        for branch in branches.iter_mut() {
            if containing.contains(&branch.ref_name) && branch.deletable {
                branch.deletable = false;
                branch.protection = "anchor".to_string();
            }
        }
    }
}

fn classify_branches(
    repo: &RepoInfo,
    also: &[ResolvedRevision],
    branches: &mut [BranchItem],
    busy: &HashSet<String>,
    containers: &HashMap<String, Option<HashSet<String>>>,
) -> RpcResult<()> {
    let merged_head = merged_into(&repo.top, &repo.head)?;
    let mut merged_also: HashMap<String, HashSet<String>> = HashMap::new();
    for rev in also {
        merged_also.insert(rev.sha.clone(), merged_into(&repo.top, &rev.sha)?);
    }
    let unmerged_tips: HashSet<String> = branches
        .iter()
        .filter(|b| {
            !merged_head.contains(&b.ref_name)
                && !merged_also.values().any(|refs| refs.contains(&b.ref_name))
        })
        .map(|b| b.sha.clone())
        .collect();
    let mut kept = vec![repo.head.clone()];
    kept.extend(also.iter().map(|r| r.sha.clone()));
    let equivalent = patch_equivalent_tips(&repo.top, &unmerged_tips, &kept)?;
    let anchors: HashSet<&str> = also.iter().map(|r| r.sha.as_str()).collect();

    for branch in branches.iter_mut() {
        let into: Vec<String> = also
            .iter()
            .filter(|rev| {
                merged_also
                    .get(&rev.sha)
                    .map(|refs| refs.contains(&branch.ref_name))
                    .unwrap_or(false)
            })
            .map(|rev| rev.rev.clone())
            .collect();
        if merged_head.contains(&branch.ref_name) {
            branch.class = "merged_head".to_string();
            let mut m = vec!["HEAD".to_string()];
            m.extend(into);
            branch.merged_into = m;
        } else if !into.is_empty() {
            branch.class = "merged_also".to_string();
            branch.merged_into = into;
        } else {
            branch.class = if equivalent.contains(&branch.sha) {
                "patch_equivalent"
            } else {
                "unmerged"
            }
            .to_string();
            branch.merged_into = Vec::new();
        }

        if branch.ref_name == repo.current_branch {
            branch.protection = "current".to_string();
        } else if !branch.worktree.is_empty() || busy.contains(&branch.ref_name) {
            branch.protection = "checked_out".to_string();
        } else if anchors.contains(branch.sha.as_str()) {
            branch.protection = "anchor".to_string();
        } else {
            branch.protection = String::new();
        }
        branch.deletable = (branch.class == "merged_head" || branch.class == "merged_also")
            && branch.protection.is_empty();
    }
    protect_unanchored_revisions(containers, branches);
    Ok(())
}

// ── refs/tofu (report only) ──────────────────────────────────────────────────

fn tofu_refs(top: &Path) -> RpcResult<Value> {
    let out = run_git(
        top,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(creatordate:unix)",
            "refs/tofu/",
        ],
        None,
        true,
    )?;
    struct NsStats {
        count: usize,
        oldest: Option<f64>,
        newest: Option<f64>,
    }
    let mut namespaces: BTreeMap<String, NsStats> = BTreeMap::new();
    for line in out.stdout.lines() {
        let Some((ref_name, stamp)) = line.split_once('\0') else {
            continue;
        };
        let parts: Vec<&str> = ref_name.split('/').collect();
        let ns = if parts.len() > 3 {
            parts[..3].join("/")
        } else {
            ref_name.to_string()
        };
        let entry = namespaces.entry(ns).or_insert(NsStats {
            count: 0,
            oldest: None,
            newest: None,
        });
        entry.count += 1;
        if !stamp.is_empty() {
            if let Ok(moment) = stamp.parse::<f64>() {
                entry.oldest = Some(entry.oldest.map_or(moment, |o| o.min(moment)));
                entry.newest = Some(entry.newest.map_or(moment, |n| n.max(moment)));
            }
        }
    }
    let mut map = Map::new();
    for (name, stats) in namespaces {
        map.insert(
            name,
            json!({
                "count": stats.count,
                "oldest": iso_utc(stats.oldest),
                "newest": iso_utc(stats.newest),
            }),
        );
    }
    Ok(Value::Object(map))
}

// ── Inventory ────────────────────────────────────────────────────────────────

fn kept_tips(top: &Path, head: &str, deleting: &HashSet<String>) -> RpcResult<Vec<String>> {
    let out = run_git(
        top,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
        None,
        true,
    )?;
    let mut tips: BTreeSet<String> = BTreeSet::new();
    tips.insert(head.to_string());
    for line in out.stdout.lines() {
        if let Some((ref_name, sha)) = line.split_once(' ') {
            if !deleting.contains(ref_name) {
                tips.insert(sha.to_string());
            }
        }
    }
    Ok(tips.into_iter().collect())
}

fn unreachable_heads(
    top: &Path,
    heads: &HashSet<String>,
    kept: &[String],
) -> RpcResult<HashSet<String>> {
    if heads.is_empty() {
        return Ok(HashSet::new());
    }
    let mut sorted_heads: Vec<&String> = heads.iter().collect();
    sorted_heads.sort();
    let mut stdin = String::new();
    for sha in sorted_heads {
        stdin.push_str(sha);
        stdin.push('\n');
    }
    for sha in kept {
        stdin.push('^');
        stdin.push_str(sha);
        stdin.push('\n');
    }
    let out = run_git(top, &["rev-list", "--stdin"], Some(&stdin), true)?;
    let listed: HashSet<&str> = out.stdout.split_whitespace().collect();
    Ok(heads
        .iter()
        .filter(|h| listed.contains(h.as_str()))
        .cloned()
        .collect())
}

fn is_removable(wt: &Map<String, Value>) -> bool {
    let main = wt.get("main").and_then(Value::as_bool).unwrap_or(true);
    let locked = wt.get("locked").and_then(Value::as_bool).unwrap_or(true);
    let state = wt.get("state").and_then(Value::as_str).unwrap_or("");
    let idle = wt.get("idle").and_then(Value::as_bool).unwrap_or(false);
    let reachable = wt
        .get("headReachable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let blockers_empty = wt
        .get("ignoredBlockers")
        .and_then(Value::as_array)
        .map(|a| a.is_empty())
        .unwrap_or(true);
    let index_locked = wt
        .get("indexLocked")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    !main && !locked && state == "clean" && idle && reachable && blockers_empty && !index_locked
}

fn branch_summary(branches: &[BranchItem]) -> Value {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut protected: BTreeMap<&str, usize> = BTreeMap::new();
    let mut by_prefix_raw: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut prefix_totals: HashMap<String, usize> = HashMap::new();

    for b in branches {
        *counts.entry(b.class.as_str()).or_insert(0) += 1;
        if !b.protection.is_empty() {
            *protected.entry(b.protection.as_str()).or_insert(0) += 1;
        }
        let prefix = match b.name.split_once('/') {
            Some((p, _)) => p.to_string(),
            None => "(none)".to_string(),
        };
        *prefix_totals.entry(prefix.clone()).or_insert(0) += 1;
        let stats = by_prefix_raw.entry(prefix).or_default();
        let total = stats.get("total").and_then(Value::as_u64).unwrap_or(0) + 1;
        stats.insert("total".into(), json!(total));
        let cls_count = stats.get(&b.class).and_then(Value::as_u64).unwrap_or(0) + 1;
        stats.insert(b.class.clone(), json!(cls_count));
        let del_count =
            stats.get("deletable").and_then(Value::as_u64).unwrap_or(0) + u64::from(b.deletable);
        stats.insert("deletable".into(), json!(del_count));
    }

    let mut counts_map = Map::new();
    for &cls in CLASSES {
        counts_map.insert(cls.into(), json!(counts.get(cls).copied().unwrap_or(0)));
    }
    let mut prot_map = Map::new();
    for (name, count) in protected {
        prot_map.insert(name.into(), json!(count));
    }
    let mut prefix_vec: Vec<(String, Map<String, Value>)> = by_prefix_raw.into_iter().collect();
    prefix_vec.sort_by(|a, b| {
        let ta = prefix_totals.get(&a.0).copied().unwrap_or(0);
        let tb = prefix_totals.get(&b.0).copied().unwrap_or(0);
        tb.cmp(&ta).then_with(|| a.0.cmp(&b.0))
    });
    let mut by_prefix_map = Map::new();
    for (p, stats) in prefix_vec {
        by_prefix_map.insert(p, Value::Object(stats));
    }
    let deletable = branches.iter().filter(|b| b.deletable).count();
    json!({
        "total": branches.len(),
        "counts": Value::Object(counts_map),
        "protected": Value::Object(prot_map),
        "deletable": deletable,
        "byPrefix": Value::Object(by_prefix_map),
        "items": branches.iter().map(BranchItem::to_value).collect::<Vec<_>>(),
    })
}

fn worktree_summary(worktrees: &[Map<String, Value>]) -> Value {
    let mut states: BTreeMap<String, usize> = BTreeMap::new();
    let mut locked = 0usize;
    let mut head_unreachable = 0usize;
    let mut clean_idle_reachable = 0usize;
    let mut removable = 0usize;

    for wt in worktrees {
        let state = wt
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        *states.entry(state.clone()).or_insert(0) += 1;
        if wt.get("locked").and_then(Value::as_bool).unwrap_or(false) {
            locked += 1;
        }
        let reachable = wt
            .get("headReachable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !reachable {
            head_unreachable += 1;
        }
        let main = wt.get("main").and_then(Value::as_bool).unwrap_or(false);
        let idle = wt.get("idle").and_then(Value::as_bool).unwrap_or(false);
        if !main && state == "clean" && idle && reachable {
            clean_idle_reachable += 1;
        }
        if wt
            .get("removable")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            removable += 1;
        }
    }

    let mut states_map = Map::new();
    for (s, c) in states {
        states_map.insert(s, json!(c));
    }
    json!({
        "total": worktrees.len(),
        "states": Value::Object(states_map),
        "locked": locked,
        "headUnreachable": head_unreachable,
        "cleanIdleReachable": clean_idle_reachable,
        "removable": removable,
        "items": worktrees.iter().cloned().map(Value::Object).collect::<Vec<_>>(),
    })
}

fn do_inventory(
    repo_path: &str,
    also_merged_into: &[String],
    pool_roots: &[String],
    include_worktrees: bool,
    caller_pid: Option<u32>,
) -> RpcResult<Value> {
    let repo = repository(repo_path)?;
    let raw_worktrees = worktrees_list(&repo.top)?;
    let top_str = repo.top.to_string_lossy().into_owned();
    if raw_worktrees.is_empty() || realpath(Path::new(&raw_worktrees[0].path)) != top_str {
        let first = raw_worktrees
            .first()
            .map(|w| w.path.as_str())
            .unwrap_or("?");
        return Err(hygiene_err(format!(
            "--repo must be the main worktree ({first})"
        )));
    }
    let also = resolve_revisions(&repo.top, also_merged_into)?;
    let containers = revision_containers(&repo.top, &repo.head, &also)?;
    let mut branches = branches_list(&repo.top)?;
    let busy = busy_branches(&repo.common);
    classify_branches(&repo, &also, &mut branches, &busy, &containers)?;
    let deleting: HashSet<String> = branches
        .iter()
        .filter(|b| b.deletable)
        .map(|b| b.ref_name.clone())
        .collect();
    let mut worktrees = inspect_worktrees(&raw_worktrees)?;
    let locks = index_locks(&repo.top, &repo.common, caller_pid)?;
    let locked_checkouts: HashSet<String> = locks
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|it| {
                    it.get("checkout")
                        .and_then(Value::as_str)
                        .map(ToString::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    let kept = kept_tips(&repo.top, &repo.head, &deleting)?;
    let wt_heads: HashSet<String> = worktrees
        .iter()
        .filter_map(|wt| {
            let h = wt.get("head").and_then(Value::as_str).unwrap_or("");
            if h.is_empty() {
                None
            } else {
                Some(h.to_string())
            }
        })
        .collect();
    let unreachable = unreachable_heads(&repo.top, &wt_heads, &kept)?;

    for wt in &mut worktrees {
        let head = wt
            .get("head")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let path_str = wt
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let head_reachable = !head.is_empty() && !unreachable.contains(&head);
        let index_locked = locked_checkouts.contains(&realpath(Path::new(&path_str)));
        wt.insert("headReachable".into(), Value::Bool(head_reachable));
        wt.insert("indexLocked".into(), Value::Bool(index_locked));
        let rem = include_worktrees && is_removable(wt);
        wt.insert("removable".into(), Value::Bool(rem));
    }

    let registered: HashSet<String> = raw_worktrees
        .iter()
        .map(|w| realpath(Path::new(&w.path)))
        .collect();
    let pool = pool_directories(&repo.top, pool_roots, &registered);
    let pool_items = pool
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rebuildable_only = pool_items
        .iter()
        .filter(|it| {
            it.get("rebuildable")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .count();
    let mut pool_obj = pool.as_object().cloned().unwrap_or_default();
    pool_obj.insert("unregistered".into(), json!(pool_items.len()));
    pool_obj.insert("rebuildableOnly".into(), json!(rebuildable_only));

    let also_val: Vec<Value> = also
        .iter()
        .map(|r| json!({"rev": r.rev, "sha": r.sha}))
        .collect();
    let plan_branches: Vec<Value> = branches
        .iter()
        .filter(|b| b.deletable)
        .map(|b| {
            json!({
                "ref": b.ref_name,
                "sha": b.sha,
                "class": b.class,
                "mergedInto": b.merged_into,
            })
        })
        .collect();
    let plan_pool: Vec<Value> = pool_items
        .into_iter()
        .filter(|it| {
            it.get("rebuildable")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .collect();
    let plan_worktrees: Vec<Value> = worktrees
        .iter()
        .filter(|wt| {
            wt.get("removable")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .map(|wt| {
            json!({
                "path": wt.get("path").cloned().unwrap_or(Value::String(String::new())),
                "head": wt.get("head").cloned().unwrap_or(Value::String(String::new())),
                "branch": wt.get("branch").cloned().unwrap_or(Value::String(String::new())),
            })
        })
        .collect();

    Ok(json!({
        "format": FORMAT,
        "repository": top_str,
        "head": {
            "sha": repo.head,
            "branch": if repo.current_branch.is_empty() { Value::Null } else { Value::String(repo.current_branch) },
        },
        "alsoMergedInto": also_val,
        "branches": branch_summary(&branches),
        "worktrees": worktree_summary(&worktrees),
        "indexLocks": locks,
        "poolDirectories": Value::Object(pool_obj),
        "tofuRefs": tofu_refs(&repo.top)?,
        "plan": {
            "branches": plan_branches,
            "poolDirectories": plan_pool,
            "worktrees": plan_worktrees,
        },
    }))
}

// ── Apply and restore ────────────────────────────────────────────────────────

fn write_manifest(top: &Path, report: &Value, caller_pid: Option<u32>) -> RpcResult<PathBuf> {
    let directory = top.join("data").join("git-hygiene");
    fs::create_dir_all(&directory).map_err(|e| {
        RpcError::os_error(format!("failed to create {}: {e}", directory.display()))
    })?;
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut pool = Vec::new();
    if let Some(pool_dirs) = report
        .get("plan")
        .and_then(|p| p.get("poolDirectories"))
        .and_then(Value::as_array)
    {
        for item in pool_dirs {
            let base_path = item
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("pool directory entry missing path"))?;
            let mut files = Vec::new();
            if let Some(names) = item.get("files").and_then(Value::as_array) {
                for name_val in names {
                    let name = name_val.as_str().unwrap_or("");
                    let raw = fs::read(Path::new(base_path).join(name)).map_err(|e| {
                        RpcError::os_error(format!("failed reading {base_path}/{name}: {e}"))
                    })?;
                    let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
                    files.push(json!({"path": name, "base64": encoded}));
                }
            }
            pool.push(json!({
                "path": base_path,
                "directories": item.get("directories").cloned().unwrap_or_else(|| json!([])),
                "files": files,
            }));
        }
    }

    let manifest = json!({
        "format": FORMAT,
        "kind": "restore-manifest",
        "createdAt": iso_utc(Some(now_secs())),
        "repository": report.get("repository").cloned().unwrap_or(Value::Null),
        "head": report.get("head").cloned().unwrap_or(Value::Null),
        "alsoMergedInto": report.get("alsoMergedInto").cloned().unwrap_or_else(|| json!([])),
        "branches": report.get("plan").and_then(|p| p.get("branches")).cloned().unwrap_or_else(|| json!([])),
        "worktrees": report.get("plan").and_then(|p| p.get("worktrees")).cloned().unwrap_or_else(|| json!([])),
        "poolDirectories": pool,
    });

    let mut chosen: Option<PathBuf> = None;
    for attempt in 0..100 {
        let candidate = directory.join(if attempt == 0 {
            format!("{stamp}.json")
        } else {
            format!("{stamp}-{attempt}.json")
        });
        if !candidate.exists() {
            chosen = Some(candidate);
            break;
        }
    }
    let target = chosen.ok_or_else(|| hygiene_err("could not choose a unique manifest name"))?;
    let pid = caller_pid.unwrap_or_else(std::process::id);
    let target_name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "manifest.json".to_string());
    let temporary = directory.join(format!(".{target_name}.{pid}.tmp"));
    let body = serde_json::to_string_pretty(&manifest)
        .map_err(|e| RpcError::value_error(format!("failed to serialize manifest: {e}")))?
        + "\n";
    {
        let mut handle = File::create(&temporary)
            .map_err(|e| RpcError::os_error(format!("failed to create temp manifest: {e}")))?;
        handle
            .write_all(body.as_bytes())
            .map_err(|e| RpcError::os_error(format!("failed to write temp manifest: {e}")))?;
        handle
            .flush()
            .map_err(|e| RpcError::os_error(format!("failed to flush temp manifest: {e}")))?;
        handle
            .sync_all()
            .map_err(|e| RpcError::os_error(format!("failed to fsync temp manifest: {e}")))?;
    }
    fs::rename(&temporary, &target)
        .map_err(|e| RpcError::os_error(format!("failed to rename manifest: {e}")))?;
    Ok(target)
}

fn update_refs(
    top: &Path,
    commands: &[(String, Vec<String>)],
) -> RpcResult<(Vec<String>, Vec<Value>)> {
    if commands.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut stdin = String::new();
    for (cmd_line, _) in commands {
        stdin.push_str(cmd_line);
        stdin.push('\n');
    }
    let batch = run_git(top, &["update-ref", "--stdin"], Some(&stdin), false)?;
    if batch.returncode == 0 {
        let done: Vec<String> = commands
            .iter()
            .filter_map(|(line, _)| line.split_whitespace().nth(1).map(ToString::to_string))
            .collect();
        return Ok((done, Vec::new()));
    }
    let mut done = Vec::new();
    let mut failed = Vec::new();
    for (cmd_line, argv) in commands {
        let ref_name = cmd_line.split_whitespace().nth(1).unwrap_or("").to_string();
        let mut args: Vec<&str> = vec!["update-ref"];
        args.extend(argv.iter().map(String::as_str));
        let res = run_git(top, &args, None, false)?;
        if res.returncode != 0 {
            failed.push(json!({
                "ref": ref_name,
                "error": truncate_chars(res.stderr.trim(), 300),
            }));
        } else {
            done.push(ref_name);
        }
    }
    Ok((done, failed))
}

fn delete_branches(
    top: &Path,
    repo: &RepoInfo,
    also: &[Value],
    planned: &[Value],
) -> RpcResult<Value> {
    let head = run_git(top, &["rev-parse", "--verify", "HEAD^{commit}"], None, true)?
        .stdout
        .trim()
        .to_string();
    let mut merged = merged_into(top, &head)?;
    for rev in also {
        if let Some(sha) = rev.get("sha").and_then(Value::as_str) {
            merged.extend(merged_into(top, sha)?);
        }
    }
    let mut in_use: HashSet<String> = worktrees_list(top)?
        .into_iter()
        .filter(|w| !w.branch.is_empty())
        .map(|w| w.branch)
        .collect();
    in_use.extend(busy_branches(&repo.common));

    let mut commands = Vec::new();
    let mut skipped = Vec::new();
    for branch in planned {
        let ref_name = branch.get("ref").and_then(Value::as_str).unwrap_or("");
        let sha = branch.get("sha").and_then(Value::as_str).unwrap_or("");
        if in_use.contains(ref_name) || !merged.contains(ref_name) {
            skipped.push(Value::String(ref_name.to_string()));
            continue;
        }
        commands.push((
            format!("delete {ref_name} {sha}"),
            vec!["-d".to_string(), ref_name.to_string(), sha.to_string()],
        ));
    }
    let (deleted, failed) = update_refs(top, &commands)?;
    Ok(json!({
        "deleted": deleted.len(),
        "skipped": skipped,
        "failed": failed,
    }))
}

fn delete_pool_directories(top: &Path, planned: &[Value]) -> RpcResult<Value> {
    let registered: HashSet<String> = worktrees_list(top)?
        .into_iter()
        .map(|w| realpath(Path::new(&w.path)))
        .collect();
    let mut deleted: Vec<String> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();

    for item in planned {
        let path_str = item.get("path").and_then(Value::as_str).unwrap_or("");
        let path = Path::new(path_str);
        let current = if path.is_dir() {
            Some(classify_pool_directory(path))
        } else {
            None
        };
        let unchanged = match &current {
            None => false,
            Some(cur) => {
                !registered.contains(&realpath(path))
                    && cur
                        .get("rebuildable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    && cur.get("files") == item.get("files")
                    && cur.get("directories") == item.get("directories")
            }
        };
        if !unchanged {
            failed.push(json!({"path": path_str, "error": "changed since inventory"}));
            continue;
        }
        let step = (|| -> Result<(), std::io::Error> {
            if let Some(files) = item.get("files").and_then(Value::as_array) {
                for f in files {
                    if let Some(name) = f.as_str() {
                        fs::remove_file(path.join(name))?;
                    }
                }
            }
            if let Some(dirs) = item.get("directories").and_then(Value::as_array) {
                let mut dir_names: Vec<&str> = dirs.iter().filter_map(Value::as_str).collect();
                dir_names.sort_by(|a, b| {
                    b.matches('/')
                        .count()
                        .cmp(&a.matches('/').count())
                        .then_with(|| a.cmp(b))
                });
                for name in dir_names {
                    fs::remove_dir(path.join(name))?;
                }
            }
            fs::remove_dir(path)?;
            Ok(())
        })();
        match step {
            Ok(()) => deleted.push(path_str.to_string()),
            Err(err) => failed.push(json!({
                "path": path_str,
                "error": truncate_chars(&err.to_string(), 300),
            })),
        }
    }
    Ok(json!({
        "deleted": deleted.len(),
        "failed": failed,
    }))
}

fn remove_worktrees(top: &Path, planned: &[Value]) -> RpcResult<Value> {
    let current: HashMap<String, WorktreeRaw> = worktrees_list(top)?
        .into_iter()
        .map(|w| (w.path.clone(), w))
        .collect();
    let mut removed: Vec<String> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();

    for item in planned {
        let path_str = item.get("path").and_then(Value::as_str).unwrap_or("");
        let head = item.get("head").and_then(Value::as_str).unwrap_or("");
        let branch = item.get("branch").and_then(Value::as_str).unwrap_or("");
        let Some(live) = current.get(path_str) else {
            failed.push(json!({"path": path_str, "error": "changed since inventory"}));
            continue;
        };
        if live.head != head || live.branch != branch {
            failed.push(json!({"path": path_str, "error": "changed since inventory"}));
            continue;
        }
        let checked = inspect_worktree(live, now_secs())?;
        let state = checked.get("state").and_then(Value::as_str).unwrap_or("");
        let idle = checked
            .get("idle")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_blockers = checked
            .get("ignoredBlockers")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        if state != "clean" || !idle || has_blockers {
            failed.push(json!({"path": path_str, "error": "no longer clean and idle"}));
            continue;
        }
        if let Some(admin) = admin_directory(Path::new(path_str)) {
            if admin.join("index.lock").exists() {
                failed.push(json!({"path": path_str, "error": "its index is locked"}));
                continue;
            }
        }
        let res = run_git(top, &["worktree", "remove", path_str], None, false)?;
        if res.returncode != 0 {
            failed.push(json!({
                "path": path_str,
                "error": truncate_chars(res.stderr.trim(), 300),
            }));
        } else {
            removed.push(path_str.to_string());
        }
    }
    Ok(json!({
        "removed": removed.len(),
        "failed": failed,
    }))
}

fn do_apply(
    report: &Value,
    also: &[Value],
    python_executable: &str,
    script_path: &str,
    caller_pid: Option<u32>,
) -> RpcResult<Value> {
    let repo_path = report
        .get("repository")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("report missing repository"))?;
    let repo = repository(repo_path)?;
    let manifest = write_manifest(&repo.top, report, caller_pid)?;
    let manifest_str = manifest.to_string_lossy().into_owned();
    let top_str = repo.top.to_string_lossy().into_owned();
    let command = shlex_join(&[
        python_executable.to_string(),
        script_path.to_string(),
        "--repo".to_string(),
        top_str,
        "--restore".to_string(),
        manifest_str.clone(),
    ]);
    let plan = report
        .get("plan")
        .ok_or_else(|| RpcError::value_error("report missing plan"))?;
    let empty = Vec::new();
    let plan_branches = plan
        .get("branches")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let plan_pool = plan
        .get("poolDirectories")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let plan_worktrees = plan
        .get("worktrees")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(json!({
        "manifest": manifest_str,
        "restoreCommand": command,
        "branches": delete_branches(&repo.top, &repo, also, plan_branches)?,
        "poolDirectories": delete_pool_directories(&repo.top, plan_pool)?,
        "worktrees": remove_worktrees(&repo.top, plan_worktrees)?,
    }))
}

fn do_restore(repo_path: &str, manifest_path: &str) -> RpcResult<Value> {
    let repo = repository(repo_path)?;
    let top_str = repo.top.to_string_lossy().into_owned();
    let raw = fs::read_to_string(manifest_path)
        .map_err(|e| RpcError::os_error(format!("failed to read {manifest_path}: {e}")))?;
    let manifest: Value = serde_json::from_str(&raw)
        .map_err(|e| RpcError::value_error(format!("invalid manifest JSON: {e}")))?;
    if manifest.get("format").and_then(Value::as_str) != Some(FORMAT)
        || manifest.get("kind").and_then(Value::as_str) != Some("restore-manifest")
    {
        return Err(hygiene_err("not a git hygiene restore manifest"));
    }
    let manifest_repo = manifest.get("repository").and_then(Value::as_str);
    if manifest_repo != Some(top_str.as_str()) {
        return Err(hygiene_err(format!(
            "manifest belongs to {}, not {top_str}",
            manifest_repo.unwrap_or("None")
        )));
    }
    let zero = "0".repeat(repo.head.len());
    let empty = Vec::new();
    let branches = manifest
        .get("branches")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let ref_cmds: Vec<(String, Vec<String>)> = branches
        .iter()
        .map(|b| {
            let r = b.get("ref").and_then(Value::as_str).unwrap_or("");
            let s = b.get("sha").and_then(Value::as_str).unwrap_or("");
            (
                format!("create {r} {s}"),
                vec![r.to_string(), s.to_string(), zero.clone()],
            )
        })
        .collect();
    let (restored_branches, failed_branches) = update_refs(&repo.top, &ref_cmds)?;

    let mut wt_restored: Vec<Value> = Vec::new();
    let mut wt_failed: Vec<Value> = Vec::new();
    for item in manifest
        .get("worktrees")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
    {
        let wt_path = item.get("path").and_then(Value::as_str).unwrap_or("");
        if Path::new(wt_path).exists() {
            wt_failed.push(json!({"path": wt_path, "error": "path exists"}));
            continue;
        }
        let branch = item.get("branch").and_then(Value::as_str).unwrap_or("");
        let head = item.get("head").and_then(Value::as_str).unwrap_or("");
        let name = branch.strip_prefix("refs/heads/").unwrap_or("");
        let res = if !name.is_empty() {
            run_git(&repo.top, &["worktree", "add", wt_path, name], None, false)?
        } else {
            run_git(
                &repo.top,
                &["worktree", "add", "--detach", wt_path, head],
                None,
                false,
            )?
        };
        if res.returncode != 0 {
            wt_failed.push(json!({
                "path": wt_path,
                "error": truncate_chars(res.stderr.trim(), 300),
            }));
        } else {
            wt_restored.push(Value::String(wt_path.to_string()));
        }
    }

    let mut pool_restored: Vec<Value> = Vec::new();
    let mut pool_failed: Vec<Value> = Vec::new();
    for item in manifest
        .get("poolDirectories")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
    {
        let p_str = item.get("path").and_then(Value::as_str).unwrap_or("");
        let path = Path::new(p_str);
        if path.exists() {
            pool_failed.push(json!({"path": p_str, "error": "path exists"}));
            continue;
        }
        fs::create_dir_all(path)
            .map_err(|e| RpcError::os_error(format!("failed creating {p_str}: {e}")))?;
        for dir_val in item
            .get("directories")
            .and_then(Value::as_array)
            .unwrap_or(&empty)
        {
            if let Some(name) = dir_val.as_str() {
                fs::create_dir_all(path.join(name))
                    .map_err(|e| RpcError::os_error(format!("failed creating {name}: {e}")))?;
            }
        }
        for entry in item
            .get("files")
            .and_then(Value::as_array)
            .unwrap_or(&empty)
        {
            let rel = entry.get("path").and_then(Value::as_str).unwrap_or("");
            let b64 = entry.get("base64").and_then(Value::as_str).unwrap_or("");
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| RpcError::value_error(format!("invalid base64 in manifest: {e}")))?;
            let target = path.join(rel);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| RpcError::os_error(format!("failed creating parent: {e}")))?;
            }
            fs::write(&target, bytes)
                .map_err(|e| RpcError::os_error(format!("failed writing {rel}: {e}")))?;
        }
        pool_restored.push(Value::String(p_str.to_string()));
    }

    Ok(json!({
        "format": FORMAT,
        "mode": "restore",
        "manifest": manifest_path,
        "branches": {
            "restored": restored_branches.len(),
            "failed": failed_branches,
        },
        "worktrees": {
            "restored": wt_restored,
            "failed": wt_failed,
        },
        "poolDirectories": {
            "restored": pool_restored,
            "failed": pool_failed,
        },
    }))
}

// ── Presentation ─────────────────────────────────────────────────────────────

fn render_index_locks_lines(census: &Value) -> Vec<String> {
    let total = census.get("total").and_then(Value::as_u64).unwrap_or(0);
    let ownerless = census.get("ownerless").and_then(Value::as_u64).unwrap_or(0);
    let mut lines = vec![format!(
        "Index locks: {total} (ownerless {ownerless}; report only, never removed)"
    )];
    let empty = Vec::new();
    let items = census
        .get("items")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let mut any_differs = false;

    for item in items {
        let state = match item.get("owners") {
            Some(Value::Null) | None => "owners unknown (no /proc)".to_string(),
            Some(Value::Array(owners)) if !owners.is_empty() => {
                let parts: Vec<String> = owners
                    .iter()
                    .map(|o| {
                        let pid = o.get("pid").and_then(Value::as_u64).unwrap_or(0);
                        let ev = o.get("evidence").and_then(Value::as_str).unwrap_or("");
                        let cmd = truncate_chars(
                            o.get("command").and_then(Value::as_str).unwrap_or(""),
                            80,
                        );
                        format!("pid {pid} ({ev}: {cmd})")
                    })
                    .collect();
                format!("owned by {}", parts.join(", "))
            }
            _ => {
                if item
                    .get("ownerless")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    "no process owns it; an exited Git process left it".to_string()
                } else {
                    "replaced while inspected: busy".to_string()
                }
            }
        };
        let paths_opt = item.get("indexHeadPaths").and_then(Value::as_u64);
        let head = match paths_opt {
            None => "index-to-HEAD distance unknown".to_string(),
            Some(0) => "index matches HEAD".to_string(),
            Some(n) => {
                any_differs = true;
                format!(
                    "index differs from HEAD in {n} path{}",
                    if n != 1 { "s" } else { "" }
                )
            }
        };
        let lock = item.get("lock").and_then(Value::as_str).unwrap_or("");
        let bytes = item.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let modified = item.get("modified").and_then(Value::as_str).unwrap_or("");
        let age = item.get("ageSeconds").and_then(Value::as_i64).unwrap_or(0);
        lines.push(format!(
            "  {lock}  {bytes} bytes, modified {modified} ({age} s ago): {state}; {head}"
        ));
    }

    if ownerless > 0 {
        lines.push(
            "  An ownerless lock blocks every Git writer of its checkout. Once no Git command runs there, the checkout owner moves it aside (Git requires this manual step): mv index.lock index.lock.stale-<UTC>"
                .to_string(),
        );
    }
    if any_differs {
        lines.push(
            "  A plain `git commit` records the index as it is, reverting every path in which it differs from HEAD. When that work was committed through a private index, reset the index to HEAD once the lock is moved aside: git read-tree -m HEAD (working files are untouched)."
                .to_string(),
        );
    }
    lines
}

fn render_report(report: &Value) -> String {
    let empty_map = Map::new();
    let empty_vec = Vec::new();
    let branches = report.get("branches").unwrap_or(&Value::Null);
    let worktrees = report.get("worktrees").unwrap_or(&Value::Null);
    let pool = report.get("poolDirectories").unwrap_or(&Value::Null);
    let head = report.get("head").unwrap_or(&Value::Null);
    let mode = report.get("mode").and_then(Value::as_str).unwrap_or("");
    let repo = report
        .get("repository")
        .and_then(Value::as_str)
        .unwrap_or("");
    let sha = head.get("sha").and_then(Value::as_str).unwrap_or("");
    let sha9 = truncate_chars(sha, 9);
    let head_suffix = match head.get("branch").and_then(Value::as_str) {
        Some(b) if !b.is_empty() => format!(" on {b}"),
        _ => ", detached".to_string(),
    };
    let branch_total = branches.get("total").and_then(Value::as_u64).unwrap_or(0);

    let mut lines = vec![
        format!("Git hygiene {mode}: {repo} (HEAD {sha9}{head_suffix})"),
        format!("Branches: {branch_total} local"),
    ];

    let also_revs: Vec<&str> = report
        .get("alsoMergedInto")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec)
        .iter()
        .filter_map(|r| r.get("rev").and_then(Value::as_str))
        .collect();
    let merged_also_label = format!(
        "merged into {}",
        if also_revs.is_empty() {
            "-".to_string()
        } else {
            also_revs.join(", ")
        }
    );
    let counts = branches
        .get("counts")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    for &name in CLASSES {
        let label = match name {
            "merged_head" => "merged into HEAD",
            "merged_also" => merged_also_label.as_str(),
            "patch_equivalent" => "patch-equivalent (report only)",
            _ => "unmerged",
        };
        let cnt = counts.get(name).and_then(Value::as_u64).unwrap_or(0);
        lines.push(format!("  {label:<40} {cnt:>6}"));
    }

    let protected_map = branches
        .get("protected")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let protected_str = if protected_map.is_empty() {
        "none".to_string()
    } else {
        protected_map
            .iter()
            .map(|(k, v)| format!("{k} {}", v.as_u64().unwrap_or(0)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    lines.push(format!("  protected: {protected_str}"));
    let deletable = branches
        .get("deletable")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    lines.push(format!("  deletable with --apply: {deletable}"));

    let by_prefix = branches
        .get("byPrefix")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let prefix_str = by_prefix
        .iter()
        .take(12)
        .map(|(prefix, stats)| {
            let tot = stats.get("total").and_then(Value::as_u64).unwrap_or(0);
            let mh = stats
                .get("merged_head")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let ma = stats
                .get("merged_also")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let eq = stats
                .get("patch_equivalent")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let un = stats.get("unmerged").and_then(Value::as_u64).unwrap_or(0);
            format!(
                "{prefix} {tot} (merged {}, equivalent {eq}, unmerged {un})",
                mh + ma
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    lines.push(format!("  by prefix: {prefix_str}"));

    let wt_states = worktrees
        .get("states")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map)
        .iter()
        .map(|(k, v)| format!("{k} {}", v.as_u64().unwrap_or(0)))
        .collect::<Vec<_>>()
        .join(", ");
    lines.push(format!(
        "Worktrees: {} registered ({wt_states}); locked {}; HEAD unreachable from kept refs {}; clean+idle+reachable {}; removable with --remove-clean-worktrees {}",
        worktrees.get("total").and_then(Value::as_u64).unwrap_or(0),
        worktrees.get("locked").and_then(Value::as_u64).unwrap_or(0),
        worktrees.get("headUnreachable").and_then(Value::as_u64).unwrap_or(0),
        worktrees.get("cleanIdleReachable").and_then(Value::as_u64).unwrap_or(0),
        worktrees.get("removable").and_then(Value::as_u64).unwrap_or(0),
    ));

    if let Some(locks) = report.get("indexLocks") {
        lines.extend(render_index_locks_lines(locks));
    }

    let pool_roots = pool
        .get("roots")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec)
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    lines.push(format!(
        "Integration pools {pool_roots}: unregistered {}, rebuildable-only {}",
        pool.get("unregistered")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        pool.get("rebuildableOnly")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    ));

    let tofu_map = report
        .get("tofuRefs")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    let tofu_str = if tofu_map.is_empty() {
        "none".to_string()
    } else {
        tofu_map
            .iter()
            .map(|(name, entry)| {
                let short = name.strip_prefix("refs/tofu/").unwrap_or(name);
                let cnt = entry.get("count").and_then(Value::as_u64).unwrap_or(0);
                let old = truncate_chars(
                    entry.get("oldest").and_then(Value::as_str).unwrap_or("?"),
                    10,
                );
                let new = truncate_chars(
                    entry.get("newest").and_then(Value::as_str).unwrap_or("?"),
                    10,
                );
                format!("{short} {cnt} [{old} .. {new}]")
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    lines.push(format!("refs/tofu (report only): {tofu_str}"));

    let plan = report.get("plan").unwrap_or(&Value::Null);
    let pb = plan
        .get("branches")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let pp = plan
        .get("poolDirectories")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let pw = plan
        .get("worktrees")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    lines.push(format!(
        "Plan: {pb} branches, {pp} pool directories, {pw} worktrees."
    ));

    if let Some(applied) = report.get("applied") {
        let b = applied.get("branches").unwrap_or(&Value::Null);
        let p = applied.get("poolDirectories").unwrap_or(&Value::Null);
        let w = applied.get("worktrees").unwrap_or(&Value::Null);
        lines.push(format!(
            "Applied: branches deleted {}, skipped {}, failed {}; pool directories deleted {}, failed {}; worktrees removed {}, failed {}.",
            b.get("deleted").and_then(Value::as_u64).unwrap_or(0),
            b.get("skipped").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
            b.get("failed").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
            p.get("deleted").and_then(Value::as_u64).unwrap_or(0),
            p.get("failed").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
            w.get("removed").and_then(Value::as_u64).unwrap_or(0),
            w.get("failed").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
        ));
        let restore_cmd = applied
            .get("restoreCommand")
            .and_then(Value::as_str)
            .unwrap_or("");
        lines.push(format!("Restore with: {restore_cmd}"));
    } else {
        lines.push(
            "Nothing was changed (dry run). Use --json for item lists and --apply to delete the plan."
                .to_string(),
        );
    }
    lines.join("\n")
}

// ── RPC dispatch ─────────────────────────────────────────────────────────────

fn req_str<'a>(payload: &'a Value, key: &str) -> RpcResult<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error(format!("missing string field: {key}")))
}

fn opt_u32(payload: &Value, key: &str) -> Option<u32> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
}

fn str_list(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "repository" => {
            let path = req_str(payload, "path")?;
            let repo = repository(path)?;
            Ok(json!({
                "top": repo.top.to_string_lossy().into_owned(),
                "common": repo.common.to_string_lossy().into_owned(),
                "head": repo.head,
                "currentBranch": repo.current_branch,
            }))
        }
        "index_locks" => {
            let repo_path = req_str(payload, "repo")?;
            let caller_pid = opt_u32(payload, "caller_pid");
            let repo = repository(repo_path)?;
            let census = index_locks(&repo.top, &repo.common, caller_pid)?;
            let top_str = repo.top.to_string_lossy().into_owned();
            let mut rendered = vec![format!("Git index locks: {top_str}")];
            rendered.extend(render_index_locks_lines(&census));
            Ok(json!({
                "census": {
                    "format": FORMAT,
                    "repository": top_str,
                    "indexLocks": census,
                },
                "rendered": rendered.join("\n"),
            }))
        }
        "inventory" => {
            let repo_path = req_str(payload, "repo")?;
            let also = str_list(payload, "also_merged_into");
            let pool_roots = str_list(payload, "pool_roots");
            let include_worktrees = payload
                .get("include_worktrees")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let caller_pid = opt_u32(payload, "caller_pid");
            do_inventory(repo_path, &also, &pool_roots, include_worktrees, caller_pid)
        }
        "apply" => {
            let report = payload
                .get("report")
                .ok_or_else(|| RpcError::value_error("missing report"))?;
            let empty = Vec::new();
            let also = payload
                .get("also")
                .and_then(Value::as_array)
                .unwrap_or(&empty);
            let python_executable = req_str(payload, "python_executable")?;
            let script_path = req_str(payload, "script_path")?;
            let caller_pid = opt_u32(payload, "caller_pid");
            do_apply(report, also, python_executable, script_path, caller_pid)
        }
        "restore" => {
            let repo_path = req_str(payload, "repo")?;
            let manifest_path = req_str(payload, "manifest_path")?;
            do_restore(repo_path, manifest_path)
        }
        "render" => {
            let report = payload
                .get("report")
                .ok_or_else(|| RpcError::value_error("missing report"))?;
            Ok(Value::String(render_report(report)))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.git_hygiene op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_worktrees_handles_all_zero_head_and_flags() {
        let sample = "\
worktree /repo
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /wt/orphaned
HEAD 0000000000000000000000000000000000000000
branch refs/heads/doomed
locked reason here
prunable gitdir file points to non-existent location
";
        let items = parse_worktrees_porcelain(sample);
        assert_eq!(items.len(), 2);
        assert!(items[0].main);
        assert_eq!(items[0].head, "1111111111111111111111111111111111111111");
        assert!(!items[1].main);
        assert_eq!(items[1].head, "");
        assert_eq!(items[1].branch, "refs/heads/doomed");
        assert!(items[1].locked);
        assert!(items[1].prunable);
    }

    #[test]
    fn bitset_handles_multiword_operations() {
        let mut a = BitSet::new(200);
        let mut b = BitSet::new(200);
        a.set(0);
        a.set(130);
        b.set(64);
        b.set(199);
        a.or_assign(&b);
        assert!(a.get(0));
        assert!(a.get(64));
        assert!(a.get(130));
        assert!(a.get(199));
        assert!(!a.get(65));
    }

    #[test]
    fn shlex_join_matches_python_quoting() {
        let cmd = shlex_join(&[
            "/usr/bin/python3".into(),
            "/tmp/my repo/git_hygiene.py".into(),
            "--restore".into(),
            "/repo/data/git-hygiene/20261202T000000Z.json".into(),
        ]);
        assert_eq!(
            cmd,
            "/usr/bin/python3 '/tmp/my repo/git_hygiene.py' --restore /repo/data/git-hygiene/20261202T000000Z.json"
        );
    }

    #[test]
    fn signature_paths_extracts_and_sorts() {
        let sig = vec![
            ":100644 100644 aaa bbb M\tz.txt".to_string(),
            ":100644 100644 ccc ddd M\ta.txt".to_string(),
        ];
        assert_eq!(signature_paths(&sig), vec!["a.txt", "z.txt"]);
    }

    #[test]
    fn render_index_locks_formats_plural_and_advice() {
        let census = json!({
            "total": 2,
            "ownerless": 1,
            "items": [
                {
                    "lock": "/repo/.git/index.lock",
                    "checkout": "/repo",
                    "bytes": 0,
                    "modified": "2026-12-02T00:00:00Z",
                    "ageSeconds": 3600,
                    "owners": [],
                    "ownerless": true,
                    "indexHeadPaths": 2,
                },
                {
                    "lock": "/repo/.git/worktrees/w/index.lock",
                    "checkout": "/wt/w",
                    "bytes": 0,
                    "modified": "2026-12-02T00:01:00Z",
                    "ageSeconds": 60,
                    "owners": [{"pid": 42, "evidence": "holds it open", "command": "python3 hold.py"}],
                    "ownerless": false,
                    "indexHeadPaths": 0,
                }
            ]
        });
        let text = render_index_locks_lines(&census).join("\n");
        assert!(text.contains("index differs from HEAD in 2 paths"));
        assert!(text.contains("index matches HEAD"));
        assert!(text.contains("pid 42 (holds it open: python3 hold.py)"));
        assert!(text.contains("git read-tree -m HEAD"));
        assert!(text.contains("mv index.lock index.lock.stale-<UTC>"));
    }

    #[test]
    fn unknown_op_fails_closed() {
        let err = dispatch("nope", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }
}
