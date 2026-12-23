//! Workspace-confined directory listing, glob/find matching, and regex grep
//! search tools (`list_dir`, `list_files`, `glob`, `find_files`, `grep_search`,
//! `search_files`).
//!
//! All tools are `EffectClass::ReadOnly` (zero `tool_effect` intent overhead),
//! enforce canonical workspace confinement, respect `.gitignore` & VCS/build
//! ignore rules by default, leverage `tofu_project::tree_index_core` `.tfix`
//! cached path indexes when fresh, support `searches[]` single-call batching,
//! skip binary files on content grep, and emit Top-8 withheld-file distribution
//! summaries via `tofu_project::read_tools_core::render_withheld` on truncation.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::RegexBuilder;
use serde_json::{json, Value};
use tofu_project::read_tools_core::{
    gitignore_match, load_gitignore_patterns, render_withheld, WithheldInfo,
};
use tofu_project::tree_index_core;
use tofu_resource_fabric::{
    workspace::{encode_path, WORKSPACE_URI_PREFIX},
    workspace_directory::{
        ignored_directory, DirectoryListing, DirectoryOptions, DEFAULT_DIRECTORY_ENTRIES,
        MAX_DIRECTORY_ENTRIES,
    },
};

use super::fs_ops::{looks_binary, resolve_confined_path, workspace_relative_display};
use super::repo_map::{search_workspace_symbols, SymbolSearchHit};

const DEFAULT_MAX_GREP_RESULTS: usize = 200;
const DEFAULT_MAX_SYMBOL_RESULTS: usize = 20;
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_GREP_LINE_CHARS: usize = 300;
const MAX_GREP_TOTAL_CHARS: usize = 16_000;
const MAX_BATCH_SEARCHES: usize = 16;
const MAX_BATCH_TOTAL_CHARS: usize = 28_000;
const MAX_INDEX_CACHE_ROOTS: usize = 16;

// ── In-memory + `.tfix` tree index cache (exact mtime validation) ────────────

#[derive(Clone)]
struct CachedTreeIndex {
    root_mtime_ns: i128,
    gitignore_mtime_ns: i128,
    dir_mtimes: Vec<(PathBuf, i128)>,
    paths: Vec<String>,
    sizes: Vec<i64>,
}

fn dir_mtime_ns(path: &Path) -> i128 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

fn index_fastpath_enabled() -> bool {
    match std::env::var("TOFU_INDEX_FASTPATH") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

fn tree_index_cache() -> &'static Mutex<HashMap<PathBuf, CachedTreeIndex>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedTreeIndex>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_index_fresh(root: &Path, entry: &CachedTreeIndex) -> bool {
    if dir_mtime_ns(root) != entry.root_mtime_ns {
        return false;
    }
    if dir_mtime_ns(&root.join(".gitignore")) != entry.gitignore_mtime_ns {
        return false;
    }
    // Verify sampled/recorded directory mtimes so edits inside subdirectories
    // immediately invalidate the index without arbitrary TTL heuristics.
    for (dir, recorded) in &entry.dir_mtimes {
        if dir_mtime_ns(dir) != *recorded {
            return false;
        }
    }
    true
}

fn try_load_tfix_disk_index(canonical_root: &Path) -> Option<CachedTreeIndex> {
    let tfix_path = canonical_root.join(".tofu").join("tree_index.tfix");
    if !tfix_path.is_file() {
        return None;
    }
    let root_str = canonical_root.to_str()?;
    let tfix_str = tfix_path.to_str()?;
    let loaded = tree_index_core::load_disk(tfix_str, root_str)?;
    let built_at = loaded.get("built_at")?.as_f64()?;
    let root_mtime_s = fs::metadata(canonical_root)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(f64::MAX);
    // Reject disk snapshot if workspace root was modified after snapshot build.
    if root_mtime_s > built_at {
        return None;
    }
    let partial_dirs = loaded
        .get("partial_dirs")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    if partial_dirs {
        return None;
    }
    let paths: Vec<String> = loaded
        .get("paths")?
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let sizes: Vec<i64> = loaded
        .get("sizes")?
        .as_array()?
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    if paths.len() != sizes.len() {
        return None;
    }
    Some(CachedTreeIndex {
        root_mtime_ns: dir_mtime_ns(canonical_root),
        gitignore_mtime_ns: dir_mtime_ns(&canonical_root.join(".gitignore")),
        dir_mtimes: Vec::new(),
        paths,
        sizes,
    })
}

fn build_workspace_tree_index(canonical_root: &Path) -> Result<CachedTreeIndex, String> {
    let root_str = canonical_root.to_string_lossy();
    let gitignore_patterns = load_gitignore_patterns(&root_str, &[".gitignore".to_owned()]);
    let mut walked = Vec::new();
    let mut dir_mtimes = Vec::new();
    let truncated = collect_walk_paths_inner(
        canonical_root,
        canonical_root,
        true,
        false,
        None,
        &gitignore_patterns,
        100_000,
        &mut walked,
        Some(&mut dir_mtimes),
    )?;
    let mut rows: Vec<(String, i64)> = walked
        .into_iter()
        .filter_map(|(path, is_dir, size)| {
            if is_dir {
                return None;
            }
            let rel = workspace_relative_display(canonical_root, &path);
            Some((rel, size as i64))
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut paths = Vec::with_capacity(rows.len());
    let mut sizes = Vec::with_capacity(rows.len());
    for (p, s) in rows {
        paths.push(p);
        sizes.push(s);
    }
    // Only cache untruncated snapshots with bounded tracked directory count so
    // freshness checks remain O(dirs) and sub-millisecond.
    let entry = CachedTreeIndex {
        root_mtime_ns: dir_mtime_ns(canonical_root),
        gitignore_mtime_ns: dir_mtime_ns(&canonical_root.join(".gitignore")),
        dir_mtimes,
        paths,
        sizes,
    };
    if !truncated && entry.dir_mtimes.len() <= 2048 {
        if let Ok(mut cache) = tree_index_cache().lock() {
            if cache.len() >= MAX_INDEX_CACHE_ROOTS && !cache.contains_key(canonical_root) {
                if let Some(oldest) = cache.keys().next().cloned() {
                    cache.remove(&oldest);
                }
            }
            cache.insert(canonical_root.to_path_buf(), entry.clone());
        }
    }
    Ok(entry)
}

fn get_or_build_tree_index(canonical_root: &Path) -> Result<CachedTreeIndex, String> {
    if let Ok(cache) = tree_index_cache().lock() {
        if let Some(existing) = cache.get(canonical_root) {
            if is_index_fresh(canonical_root, existing) {
                return Ok(existing.clone());
            }
        }
    }
    if let Some(disk) = try_load_tfix_disk_index(canonical_root) {
        if let Ok(mut cache) = tree_index_cache().lock() {
            cache.insert(canonical_root.to_path_buf(), disk.clone());
        }
        return Ok(disk);
    }
    build_workspace_tree_index(canonical_root)
}

/// Persist a `.tofu/tree_index.tfix` binary snapshot for `workspace` (used by
/// tests and workspace refresh hooks).
pub fn persist_workspace_tree_index(workspace: &Path) -> Result<usize, String> {
    let canonical_root = fs::canonicalize(workspace)
        .map_err(|e| format!("workspace root unavailable ({}): {e}", workspace.display()))?;
    let idx = build_workspace_tree_index(&canonical_root)?;
    let tofu_dir = canonical_root.join(".tofu");
    fs::create_dir_all(&tofu_dir).map_err(|e| format!("failed creating .tofu dir: {e}"))?;
    let target = tofu_dir.join("tree_index.tfix");
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mtimes: Vec<i64> = idx
        .paths
        .iter()
        .map(|rel| (dir_mtime_ns(&canonical_root.join(rel)) / 1_000_000_000) as i64)
        .collect();
    let root_str = canonical_root.to_string_lossy();
    let written = tree_index_core::persist_write(
        &root_str,
        now_s,
        &idx.paths,
        &idx.sizes,
        &mtimes,
        &[],
        &target.to_string_lossy(),
    )
    .map_err(|e| e.to_string())?;
    Ok(written)
}

fn should_skip_dir(name: &str, include_ignored: bool, pattern_hint: Option<&str>) -> bool {
    if include_ignored || !ignored_directory(name) {
        return false;
    }
    if let Some(pat) = pattern_hint {
        if pat.contains(name) {
            return false;
        }
    }
    true
}

fn collect_walk_paths(
    canonical_root: &Path,
    dir: &Path,
    recursive: bool,
    include_ignored: bool,
    pattern_hint: Option<&str>,
    limit: usize,
    out: &mut Vec<(PathBuf, bool, u64)>,
) -> Result<bool, String> {
    let gitignore_patterns = if include_ignored {
        Vec::new()
    } else {
        load_gitignore_patterns(
            &canonical_root.to_string_lossy(),
            &[".gitignore".to_owned()],
        )
    };
    collect_walk_paths_inner(
        canonical_root,
        dir,
        recursive,
        include_ignored,
        pattern_hint,
        &gitignore_patterns,
        limit,
        out,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn collect_walk_paths_inner(
    canonical_root: &Path,
    dir: &Path,
    recursive: bool,
    include_ignored: bool,
    pattern_hint: Option<&str>,
    gitignore_patterns: &[(String, bool)],
    limit: usize,
    out: &mut Vec<(PathBuf, bool, u64)>,
    mut dir_mtimes: Option<&mut Vec<(PathBuf, i128)>>,
) -> Result<bool, String> {
    if let Some(ref mut mtimes) = dir_mtimes {
        if mtimes.len() <= 2048 {
            mtimes.push((dir.to_path_buf(), dir_mtime_ns(dir)));
        }
    }
    let entries = fs::read_dir(dir).map_err(|err| format!("failed reading directory: {err}"))?;
    let mut children: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        children.push((name, entry.path()));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    let mut truncated = false;
    for (name, path) in children {
        let Ok(sym_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let is_symlink = sym_meta.file_type().is_symlink();
        let meta = if is_symlink {
            let Ok(canon) = fs::canonicalize(&path) else {
                continue;
            };
            if !canon.starts_with(canonical_root) {
                continue;
            }
            match fs::metadata(&canon) {
                Ok(m) => m,
                Err(_) => continue,
            }
        } else {
            sym_meta
        };

        let is_dir = meta.is_dir();
        if is_dir && should_skip_dir(&name, include_ignored, pattern_hint) {
            continue;
        }
        if !include_ignored && !gitignore_patterns.is_empty() {
            let rel = workspace_relative_display(canonical_root, &path);
            let explicitly_hinted = pattern_hint.is_some_and(|h| h.contains(&name));
            if !explicitly_hinted && gitignore_match(&rel, is_dir, gitignore_patterns) {
                continue;
            }
        }
        if out.len() >= limit {
            return Ok(true);
        }
        out.push((path.clone(), is_dir, meta.len()));
        if recursive
            && is_dir
            && !is_symlink
            && collect_walk_paths_inner(
                canonical_root,
                &path,
                true,
                include_ignored,
                pattern_hint,
                gitignore_patterns,
                limit,
                out,
                dir_mtimes.as_deref_mut(),
            )?
        {
            truncated = true;
            break;
        }
    }
    Ok(truncated)
}

pub(super) fn list_files_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Project path, or a directory address returned by resource_query or list_files."
            },
            "recursive": {"type": "boolean"},
            "include_ignored": {"type": "boolean"},
            "max_entries": {
                "type": "integer", "minimum": 1, "maximum": MAX_DIRECTORY_ENTRIES,
                "default": DEFAULT_DIRECTORY_ENTRIES
            }
        }
    })
}

pub(super) fn find_files_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pattern": {"type": "string"},
            "path": {"type": "string"},
            "include_ignored": {"type": "boolean"},
            "max_results": {"type": "integer", "minimum": 1},
            "searches": {"type": "array", "items": {"type": "object"}}
        }
    })
}

pub(super) fn search_files_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {"type": "string"},
            "mode": {"type": "string", "enum": ["regex", "symbol", "semantic"]},
            "path": {"type": "string"},
            "glob": {"type": "string"},
            "case_insensitive": {"type": "boolean"},
            "context_lines": {"type": "integer", "minimum": 0},
            "from_line": {"type": "integer", "minimum": 1},
            "count_only": {"type": "boolean"},
            "max_results": {"type": "integer", "minimum": 1},
            "searches": {"type": "array", "items": {"type": "object"}}
        }
    })
}

/// Execute `list_dir` / `list_files`.
pub fn tool_list_dir(workspace: &Path, args: &Value) -> (String, bool) {
    tool_list_dir_with(workspace, args, |_, _| {
        Err("This conversation cannot read registered workspaces.".into())
    })
}

pub(super) fn tool_list_dir_with(
    workspace: &Path,
    args: &Value,
    list_workspace: impl FnOnce(&str, DirectoryOptions) -> Result<DirectoryListing, String>,
) -> (String, bool) {
    let raw_path = args
        .get("path")
        .or_else(|| args.get("directory"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(".");
    let recursive = args
        .get("recursive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_ignored = args
        .get("include_ignored")
        .or_else(|| args.get("includeIgnored"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_entries = args
        .get("max_entries")
        .or_else(|| args.get("maxEntries"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_DIRECTORY_ENTRIES)
        .clamp(1, MAX_DIRECTORY_ENTRIES);

    if raw_path.starts_with(WORKSPACE_URI_PREFIX) {
        let options = DirectoryOptions {
            recursive,
            include_ignored,
            max_entries,
        };
        return match list_workspace(raw_path, options) {
            Ok(listing) => (format_workspace_directory(raw_path, listing), false),
            Err(error) => (format!("Error listing {raw_path}: {error}"), true),
        };
    }

    let canonical_root = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => {
            return (
                format!(
                    "Error: workspace root unavailable ({}): {err}",
                    workspace.display()
                ),
                true,
            )
        }
    };
    let target = match resolve_confined_path(workspace, raw_path) {
        Ok(p) => p,
        Err(err) => return (format!("Error listing {raw_path}: {err}"), true),
    };
    if !target.is_dir() {
        return (format!("Error listing {raw_path}: not a directory"), true);
    }

    let mut items = Vec::new();
    let truncated = match collect_walk_paths(
        &canonical_root,
        &target,
        recursive,
        include_ignored,
        None,
        max_entries,
        &mut items,
    ) {
        Ok(t) => t,
        Err(err) => return (format!("Error listing {raw_path}: {err}"), true),
    };

    let mut lines = Vec::with_capacity(items.len() + 1);
    for (path, is_dir, size) in items {
        let rel = workspace_relative_display(&canonical_root, &path);
        if is_dir {
            lines.push(format!("{rel}/"));
        } else {
            lines.push(format!("{rel}\t({size} bytes)"));
        }
    }
    if truncated {
        lines.push(format!("[truncated at {max_entries} entries]"));
    }
    if lines.is_empty() {
        return ("(empty directory)".into(), false);
    }
    (lines.join("\n"), false)
}

fn format_workspace_directory(uri: &str, listing: DirectoryListing) -> String {
    let parent = uri.trim_end_matches('/');
    let mut lines = Vec::with_capacity(listing.entries.len() + 1);
    for entry in listing.entries {
        let path = format!("{parent}/{}", encode_path(&entry.path));
        lines.push(match entry.size {
            Some(size) => format!("{path}\t({size} bytes)"),
            None => format!("{path}/"),
        });
    }
    if listing.truncated {
        lines.push(
            "[truncated directory listing. List a subdirectory or use recursive=false.]".into(),
        );
    }
    if lines.is_empty() {
        "(empty directory)".into()
    } else {
        lines.join("\n")
    }
}

// ── Pure-Rust glob matcher ───────────────────────────────────────────────────

fn match_segment(pat: &[char], text: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);

    while ti < text.len() {
        if pi < pat.len() && pat[pi] == '?' {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < pat.len() && pat[pi] == '[' {
            if let Some((matched, next_pi)) = match_char_class(&pat[pi..], text[ti]) {
                if matched {
                    pi += next_pi;
                    ti += 1;
                    continue;
                }
            }
            if let Some(sp) = star_pi {
                star_ti += 1;
                ti = star_ti;
                pi = sp + 1;
            } else {
                return false;
            }
        } else if pi < pat.len() && pat[pi] == text[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

fn match_char_class(pat: &[char], ch: char) -> Option<(bool, usize)> {
    debug_assert_eq!(pat.first().copied(), Some('['));
    let mut i = 1;
    let negated = if pat.get(i).is_some_and(|&c| c == '!' || c == '^') {
        i += 1;
        true
    } else {
        false
    };
    let mut matched = false;
    while i < pat.len() {
        if pat[i] == ']' && i > 1 + usize::from(negated) {
            return Some((if negated { !matched } else { matched }, i + 1));
        }
        if i + 2 < pat.len() && pat[i + 1] == '-' && pat[i + 2] != ']' {
            if ch >= pat[i] && ch <= pat[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if ch == pat[i] {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

/// Match a POSIX-style path glob (`*`, `**`, `?`, `[abc]`) against `/`-separated relative path.
pub fn glob_matches(pattern: &str, rel_path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern
        .trim_start_matches("./")
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let path_segs: Vec<&str> = rel_path
        .trim_start_matches("./")
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    // If pattern has no `/`, also allow matching against the basename (like `*.rs`).
    if pat_segs.len() == 1 && pat_segs[0] != "**" {
        let pat_chars: Vec<char> = pat_segs[0].chars().collect();
        if let Some(last) = path_segs.last() {
            let text_chars: Vec<char> = last.chars().collect();
            if match_segment(&pat_chars, &text_chars) {
                return true;
            }
        }
    }
    glob_match_segments(&pat_segs, &path_segs)
}

fn glob_match_segments(pat: &[&str], path: &[&str]) -> bool {
    match (pat.first(), path.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            if glob_match_segments(&pat[1..], path) {
                return true;
            }
            if !path.is_empty() {
                return glob_match_segments(pat, &path[1..]);
            }
            false
        }
        (Some(_), None) | (None, Some(_)) => false,
        (Some(p), Some(s)) => {
            let pc: Vec<char> = p.chars().collect();
            let sc: Vec<char> = s.chars().collect();
            match_segment(&pc, &sc) && glob_match_segments(&pat[1..], &path[1..])
        }
    }
}

fn run_single_glob(workspace: &Path, args: &Value) -> (String, bool) {
    let Some(pattern) = args
        .get("pattern")
        .or_else(|| args.get("glob"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return (
            "Error: find_files/glob requires pattern (pass a single pattern, or a searches array of {pattern: string, path?: string} objects)".into(),
            true,
        );
    };
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(".");
    let include_ignored = args
        .get("include_ignored")
        .or_else(|| args.get("includeIgnored"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let case_sensitive = args
        .get("case_sensitive")
        .or_else(|| args.get("caseSensitive"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_results = args
        .get("max_results")
        .or_else(|| args.get("maxResults"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_DIRECTORY_ENTRIES)
        .clamp(1, 5000);

    let canonical_root = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => {
            return (
                format!(
                    "Error: workspace root unavailable ({}): {err}",
                    workspace.display()
                ),
                true,
            )
        }
    };
    let search_root = match resolve_confined_path(workspace, raw_path) {
        Ok(p) => p,
        Err(err) => return (format!("Error running glob in {raw_path}: {err}"), true),
    };
    if !search_root.is_dir() {
        return (
            format!("Error running glob in {raw_path}: not a directory"),
            true,
        );
    }

    // Fast path: cached `.tfix` / in-memory sorted prefix tree index when
    // `!include_ignored` and the pattern does not explicitly target an ignored dir.
    let explicitly_targets_ignored = [".git", "target", "node_modules", ".venv", "__pycache__"]
        .iter()
        .any(|d| pattern.contains(d) || raw_path.contains(d));
    if !include_ignored && !explicitly_targets_ignored && index_fastpath_enabled() {
        if let Ok(idx) = get_or_build_tree_index(&canonical_root) {
            let rel_prefix = search_root
                .strip_prefix(&canonical_root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let scoped_pattern = if !rel_prefix.is_empty() && !pattern.starts_with(&rel_prefix) {
                if pattern.contains('/') {
                    format!(
                        "{}/{}",
                        rel_prefix.trim_end_matches('/'),
                        pattern.trim_start_matches("./")
                    )
                } else {
                    pattern.to_owned()
                }
            } else {
                pattern.to_owned()
            };
            if let Ok(found) = tree_index_core::find_matching(
                &idx.paths,
                &idx.sizes,
                &rel_prefix,
                &scoped_pattern,
                max_results.saturating_add(1),
                case_sensitive,
            ) {
                let truncated = found.len() > max_results;
                let mut matches: Vec<String> = found
                    .into_iter()
                    .take(max_results)
                    .map(|(p, _)| p)
                    .collect();
                if matches.is_empty() {
                    return ("(no matching files)".into(), false);
                }
                if truncated {
                    matches.push(format!("[truncated at {max_results} matches]"));
                }
                return (matches.join("\n"), false);
            }
        }
    }

    let mut walked = Vec::new();
    let _ = match collect_walk_paths(
        &canonical_root,
        &search_root,
        true,
        include_ignored,
        Some(pattern),
        50_000,
        &mut walked,
    ) {
        Ok(t) => t,
        Err(err) => return (format!("Error running glob: {err}"), true),
    };

    let pat_cmp = if case_sensitive {
        pattern.to_owned()
    } else {
        pattern.to_lowercase()
    };
    let mut matches = Vec::new();
    let mut truncated = false;
    for (path, is_dir, _) in walked {
        if is_dir {
            continue;
        }
        let rel_to_search = path
            .strip_prefix(&search_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let hay = if case_sensitive {
            rel_to_search
        } else {
            rel_to_search.to_lowercase()
        };
        if glob_matches(&pat_cmp, &hay) {
            if matches.len() >= max_results {
                truncated = true;
                break;
            }
            matches.push(workspace_relative_display(&canonical_root, &path));
        }
    }
    if matches.is_empty() {
        return ("(no matching files)".into(), false);
    }
    if truncated {
        matches.push(format!("[truncated at {max_results} matches]"));
    }
    (matches.join("\n"), false)
}

/// Execute `glob` / `find_files` tool confined to workspace root.
/// Supports both single `pattern` and `searches[]` batch arrays.
pub fn tool_glob(workspace: &Path, args: &Value) -> (String, bool) {
    if let Some(batch) = args.get("searches").and_then(Value::as_array) {
        if batch.is_empty() {
            return ("Error: searches array must not be empty".into(), true);
        }
        let shared_path = args
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let shared_include_ignored = args
            .get("include_ignored")
            .or_else(|| args.get("includeIgnored"))
            .and_then(Value::as_bool);
        let shared_case_sensitive = args
            .get("case_sensitive")
            .or_else(|| args.get("caseSensitive"))
            .and_then(Value::as_bool);
        let shared_max_results = args
            .get("max_results")
            .or_else(|| args.get("maxResults"))
            .and_then(Value::as_u64);
        let mut sections = Vec::with_capacity(batch.len().min(MAX_BATCH_SEARCHES));
        let mut any_error = false;
        let mut used_chars = 0usize;
        for (idx, item) in batch.iter().take(MAX_BATCH_SEARCHES).enumerate() {
            let mut normalized_item = match item {
                Value::String(pat) if !pat.trim().is_empty() => {
                    json!({"pattern": pat.trim()})
                }
                Value::Object(map) => Value::Object(map.clone()),
                _ => item.clone(),
            };
            if let Some(obj) = normalized_item.as_object_mut() {
                if !obj.contains_key("pattern") && !obj.contains_key("glob") {
                    for alias in ["file_pattern", "name", "query"] {
                        if let Some(v) = obj
                            .get(alias)
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            obj.insert("pattern".to_owned(), Value::String(v.to_owned()));
                            break;
                        }
                    }
                }
                if !obj.contains_key("path") {
                    if let Some(path) = shared_path {
                        obj.insert("path".to_owned(), Value::String(path.to_owned()));
                    }
                }
                if !obj.contains_key("include_ignored") && !obj.contains_key("includeIgnored") {
                    if let Some(v) = shared_include_ignored {
                        obj.insert("include_ignored".to_owned(), Value::Bool(v));
                    }
                }
                if !obj.contains_key("case_sensitive") && !obj.contains_key("caseSensitive") {
                    if let Some(v) = shared_case_sensitive {
                        obj.insert("case_sensitive".to_owned(), Value::Bool(v));
                    }
                }
                if !obj.contains_key("max_results") && !obj.contains_key("maxResults") {
                    if let Some(v) = shared_max_results {
                        obj.insert("max_results".to_owned(), json!(v));
                    }
                }
            }
            let pat = normalized_item
                .get("pattern")
                .or_else(|| normalized_item.get("glob"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let (out, is_err) = run_single_glob(workspace, &normalized_item);
            if is_err {
                any_error = true;
            }
            let section = format!("=== find[{idx}] pattern={pat:?} ===\n{out}");
            if used_chars + section.len() > MAX_BATCH_TOTAL_CHARS && !sections.is_empty() {
                sections.push(format!(
                    "[{} more searches skipped — batch budget exceeded]",
                    batch.len().saturating_sub(idx)
                ));
                break;
            }
            used_chars += section.len();
            sections.push(section);
        }
        return (sections.join("\n\n"), any_error);
    }
    run_single_glob(workspace, args)
}

/// Alias for `tool_glob` (`find_files` tool surface).
pub fn tool_find_files(workspace: &Path, args: &Value) -> (String, bool) {
    tool_glob(workspace, args)
}

// ── Workspace-confined grep_search / search_files ────────────────────────────

fn run_rg_command(cmd: &mut Command, timeout: Duration) -> Option<std::process::Output> {
    let cancel = crate::engine::cancel::CancelToken::new();
    super::domain_cli::run_domain_command(cmd, &cancel, Some(Instant::now() + timeout)).ok()
}

fn rg_binary_available() -> bool {
    static HAS_RG: OnceLock<bool> = OnceLock::new();
    *HAS_RG.get_or_init(|| {
        let mut cmd = Command::new("rg");
        cmd.arg("--version");
        run_rg_command(&mut cmd, super::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT)
            .is_some_and(|s| s.status.success())
    })
}

#[allow(clippy::too_many_arguments)]
fn try_rg_search(
    canonical_root: &Path,
    search_target: &Path,
    query: &str,
    file_glob: Option<&str>,
    case_insensitive: bool,
    fixed_strings: bool,
    context_lines: usize,
    from_line: Option<usize>,
    count_only: bool,
    include_ignored: bool,
    max_results: usize,
) -> Option<(String, bool)> {
    if !rg_binary_available() || from_line.is_some() {
        return None;
    }
    let mut cmd = Command::new("rg");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(canonical_root)
        .args(["--color=never", "--no-heading", "--no-messages"]);
    if count_only {
        cmd.arg("-c");
    } else {
        cmd.args(["-n", "--with-filename"]);
    }
    if case_insensitive {
        cmd.arg("-i");
    }
    if fixed_strings {
        cmd.arg("-F");
    }
    if context_lines > 0 && !count_only {
        cmd.arg("-C").arg(context_lines.to_string());
    }
    if include_ignored {
        cmd.args(["--no-ignore", "--hidden"]);
    } else {
        // The fallback walker applies .gitignore patterns unconditionally;
        // without this flag rg only respects them inside a git repository,
        // which would make results depend on whether the host has `rg`.
        cmd.arg("--no-require-git");
        for d in [".git", "target", "node_modules", ".venv", "__pycache__"] {
            cmd.args(["-g", &format!("!{d}/")]);
        }
    }
    if let Some(glob_pat) = file_glob {
        cmd.args(["--iglob", glob_pat]);
    }
    cmd.arg("--").arg(query);
    let rel_target = search_target
        .strip_prefix(canonical_root)
        .map(|p| {
            let s = p.to_string_lossy().replace('\\', "/");
            if s.is_empty() {
                ".".to_owned()
            } else {
                s
            }
        })
        .unwrap_or_else(|_| ".".to_owned());
    cmd.arg(&rel_target);

    let output = run_rg_command(&mut cmd, super::domain_cli::DEFAULT_DOMAIN_CLI_TIMEOUT)?;
    let code = output.status.code().unwrap_or(2);
    if code == 2 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.trim().is_empty() {
            return Some((
                tofu_project::read_tools_core::format_backend_rejection(&stderr, "rg"),
                true,
            ));
        }
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Some(("(no matches found)".into(), false));
    }
    if count_only {
        if output.stdout.len() >= super::command_background::PIPE_CAPTURE_MAX_BYTES {
            return None;
        }
        let mut total: usize = 0;
        let mut lines = Vec::new();
        for l in trimmed.lines() {
            let cleaned = l.strip_prefix("./").unwrap_or(l);
            if let Some(n) = cleaned
                .rsplit(':')
                .next()
                .and_then(|s| s.parse::<usize>().ok())
            {
                total += n;
            }
            lines.push(cleaned.to_owned());
        }
        lines.push(format!("total: {total} matches"));
        return Some((lines.join("\n"), false));
    }

    // Parse & bound output while building Top-8 withheld distribution.
    let mut shown = Vec::new();
    let mut shown_matches = 0usize;
    let mut used_chars = 0usize;
    let mut last_lineno = 0usize;
    let mut truncated_reason: Option<&str> = None;
    let mut unshown_files: BTreeMap<String, [usize; 3]> = BTreeMap::new();
    let mut unshown_total = 0usize;

    for raw_line in trimmed.lines() {
        let cleaned = raw_line.strip_prefix("./").unwrap_or(raw_line);
        let parsed_match = parse_colon_match(cleaned);
        if truncated_reason.is_some() {
            if let Some((path, ln)) = parsed_match {
                unshown_total += 1;
                let entry = unshown_files.entry(path.to_owned()).or_insert([0, ln, ln]);
                entry[0] += 1;
                if ln > 0 {
                    entry[1] = if entry[1] == 0 { ln } else { entry[1].min(ln) };
                    entry[2] = entry[2].max(ln);
                }
            }
            continue;
        }
        if let Some((_, ln)) = parsed_match {
            if shown_matches >= max_results {
                truncated_reason = Some("cap");
                unshown_total += 1;
                if let Some((path, ln)) = parsed_match {
                    let entry = unshown_files.entry(path.to_owned()).or_insert([0, ln, ln]);
                    entry[0] += 1;
                    entry[1] = entry[1].min(ln);
                    entry[2] = entry[2].max(ln);
                }
                continue;
            }
            shown_matches += 1;
            last_lineno = ln;
        }
        let line_out = clip_grep_line(cleaned);
        if used_chars + line_out.len() + 1 > MAX_GREP_TOTAL_CHARS && !shown.is_empty() {
            truncated_reason = Some("chars");
            if let Some((path, ln)) = parsed_match {
                unshown_total += 1;
                let entry = unshown_files.entry(path.to_owned()).or_insert([0, ln, ln]);
                entry[0] += 1;
                entry[1] = entry[1].min(ln);
                entry[2] = entry[2].max(ln);
            }
            continue;
        }
        used_chars += line_out.len() + 1;
        shown.push(line_out);
    }

    if let Some(fired) = truncated_reason {
        let summary = render_withheld(
            shown_matches,
            fired,
            MAX_GREP_TOTAL_CHARS,
            last_lineno,
            &unshown_files,
            unshown_total,
            None,
            &canonical_root.to_string_lossy(),
        );
        shown.extend(summary);
    }
    Some((shown.join("\n"), false))
}

fn parse_colon_match(line: &str) -> Option<(&str, usize)> {
    let (path, rest) = line.split_once(':')?;
    let (line_num_str, _) = rest.split_once(':')?;
    let ln = line_num_str.parse::<usize>().ok()?;
    Some((path, ln))
}

fn clip_grep_line(line: &str) -> String {
    if line.chars().count() <= MAX_GREP_LINE_CHARS {
        return line.to_owned();
    }
    let prefix: String = line.chars().take(MAX_GREP_LINE_CHARS).collect();
    format!("{prefix} …(truncated)")
}

fn format_symbol_hit(hit: &SymbolSearchHit) -> String {
    let span = format!("{}:{}-{}", hit.rel, hit.start_line, hit.end_line);
    let mut line = format!("{span} [{}] {}", hit.kind, hit.qualified_name);
    if !hit.signature.is_empty() {
        line.push_str(" — ");
        line.push_str(&hit.signature);
    }
    if let Some(ref doc) = hit.doc_preview {
        if !doc.is_empty() {
            line.push_str(" | ");
            line.push_str(doc);
        }
    }
    clip_grep_line(&line)
}

fn run_symbol_search(
    canonical_root: &Path,
    search_target: &Path,
    query: &str,
    file_glob: Option<&str>,
    max_results: usize,
    count_only: bool,
) -> (String, bool) {
    let hits = match search_workspace_symbols(
        canonical_root,
        search_target,
        query,
        file_glob,
        max_results,
    ) {
        Ok(h) => h,
        Err(err) => return (format!("Error running symbol search: {err}"), true),
    };
    if hits.is_empty() {
        return ("(no matching symbols found)".into(), false);
    }
    if count_only {
        let mut by_file: BTreeMap<String, usize> = BTreeMap::new();
        for hit in &hits {
            *by_file.entry(hit.rel.clone()).or_insert(0) += 1;
        }
        let mut lines: Vec<String> = by_file
            .into_iter()
            .map(|(p, c)| format!("{p}:{c}"))
            .collect();
        lines.push(format!("total: {} symbols", hits.len()));
        return (lines.join("\n"), false);
    }
    let lines: Vec<String> = hits.iter().map(format_symbol_hit).collect();
    (lines.join("\n"), false)
}

/// Execute a ranked AST symbol / semantic codebase search directly.
pub fn tool_search_symbols(workspace: &Path, args: &Value) -> (String, bool) {
    let mut patched = args.clone();
    if let Some(obj) = patched.as_object_mut() {
        obj.entry("mode".to_owned())
            .or_insert_with(|| Value::String("symbol".to_owned()));
    }
    run_single_grep(workspace, &patched)
}

fn run_single_grep(workspace: &Path, args: &Value) -> (String, bool) {
    let Some(query) = args
        .get("query")
        .or_else(|| args.get("pattern"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return (
            "Error: grep_search requires query or pattern (pass a single query, or a searches array of {query: string, path?: string} objects)".into(),
            true,
        );
    };
    let mode = args
        .get("mode")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "regex".to_owned());
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(".");
    let file_glob = args
        .get("glob")
        .or_else(|| args.get("include"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let case_insensitive = args
        .get("case_insensitive")
        .or_else(|| args.get("ignore_case"))
        .or_else(|| args.get("caseInsensitive"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fixed_strings = args
        .get("fixed_strings")
        .or_else(|| args.get("literal"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let context_lines = args
        .get("context_lines")
        .or_else(|| args.get("context"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
        .min(20);
    let from_line = args
        .get("from_line")
        .or_else(|| args.get("fromLine"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n >= 1);
    let count_only = args
        .get("count_only")
        .or_else(|| args.get("countOnly"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_ignored = args
        .get("include_ignored")
        .or_else(|| args.get("includeIgnored"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let explicit_max_results = args
        .get("max_results")
        .or_else(|| args.get("maxResults"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());
    let max_results = explicit_max_results
        .unwrap_or(DEFAULT_MAX_GREP_RESULTS)
        .clamp(1, 2000);

    let canonical_root = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => {
            return (
                format!(
                    "Error: workspace root unavailable ({}): {err}",
                    workspace.display()
                ),
                true,
            )
        }
    };
    let search_target = match resolve_confined_path(workspace, raw_path) {
        Ok(p) => p,
        Err(err) => return (format!("Error searching {raw_path}: {err}"), true),
    };
    if !search_target.exists() {
        return (
            format!("Error searching {raw_path}: path does not exist"),
            true,
        );
    }

    match mode.as_str() {
        "symbol" | "semantic" | "symbols" => {
            let sym_limit = explicit_max_results
                .unwrap_or(DEFAULT_MAX_SYMBOL_RESULTS)
                .clamp(1, 2000);
            return run_symbol_search(
                &canonical_root,
                &search_target,
                query,
                file_glob,
                sym_limit,
                count_only,
            );
        }
        "regex" | "" => {}
        other => {
            return (
                format!(
                    "Error: unsupported search mode {other:?} (expected \"regex\", \"symbol\", or \"semantic\")"
                ),
                true,
            );
        }
    }

    // Prefer `rg` when installed on PATH for native SIMD speed, falling back
    // seamlessly to our pure-Rust regex + `.tfix` index engine.
    if let Some(res) = try_rg_search(
        &canonical_root,
        &search_target,
        query,
        file_glob,
        case_insensitive,
        fixed_strings,
        context_lines,
        from_line,
        count_only,
        include_ignored,
        max_results,
    ) {
        return res;
    }

    // Compile pure-Rust regex (or escaped literal regex when `fixed_strings=true`).
    let regex_pattern = if fixed_strings {
        regex::escape(query)
    } else {
        query.to_owned()
    };
    let matcher = match RegexBuilder::new(&regex_pattern)
        .case_insensitive(case_insensitive)
        .size_limit(10 * 1024 * 1024)
        .build()
    {
        Ok(re) => re,
        Err(err) => {
            return (
                tofu_project::read_tools_core::format_backend_rejection(&err.to_string(), "rg"),
                true,
            );
        }
    };

    let files_to_scan: Vec<PathBuf> = if search_target.is_file() {
        vec![search_target]
    } else if search_target.is_dir() {
        let explicitly_targets_ignored = [".git", "target", "node_modules", ".venv", "__pycache__"]
            .iter()
            .any(|d| file_glob.is_some_and(|g| g.contains(d)) || raw_path.contains(d));
        let indexed_candidates =
            if !include_ignored && !explicitly_targets_ignored && index_fastpath_enabled() {
                get_or_build_tree_index(&canonical_root)
                    .ok()
                    .and_then(|idx| {
                        let rel_prefix = search_target
                            .strip_prefix(&canonical_root)
                            .map(|p| p.to_string_lossy().replace('\\', "/"))
                            .unwrap_or_default();
                        tree_index_core::grep_candidates(
                            &canonical_root.to_string_lossy(),
                            &idx.paths,
                            &idx.sizes,
                            &rel_prefix,
                            file_glob,
                        )
                        .ok()
                        .map(|(paths, _)| {
                            paths
                                .into_iter()
                                .filter_map(|rel| {
                                    let full = canonical_root.join(&rel);
                                    let meta = fs::metadata(&full).ok()?;
                                    (meta.len() <= MAX_GREP_FILE_BYTES).then_some(full)
                                })
                                .collect::<Vec<_>>()
                        })
                    })
            } else {
                None
            };

        if let Some(candidates) = indexed_candidates {
            candidates
        } else {
            let mut walked = Vec::new();
            if let Err(err) = collect_walk_paths(
                &canonical_root,
                &search_target,
                true,
                include_ignored,
                file_glob,
                50_000,
                &mut walked,
            ) {
                return (format!("Error searching {raw_path}: {err}"), true);
            }
            walked
                .into_iter()
                .filter_map(|(path, is_dir, size)| {
                    if is_dir || size > MAX_GREP_FILE_BYTES {
                        return None;
                    }
                    if let Some(glob_pat) = file_glob {
                        let rel = workspace_relative_display(&canonical_root, &path);
                        if !glob_matches(glob_pat, &rel) {
                            return None;
                        }
                    }
                    Some(path)
                })
                .collect()
        }
    } else {
        return (
            format!("Error searching {raw_path}: path does not exist"),
            true,
        );
    };

    let mut results = Vec::new();
    let mut shown_matches = 0usize;
    let mut used_chars = 0usize;
    let mut last_lineno = 0usize;
    let mut truncated_reason: Option<&str> = None;
    let mut unshown_files: BTreeMap<String, [usize; 3]> = BTreeMap::new();
    let mut unshown_total = 0usize;
    let mut count_rows: Vec<(String, usize)> = Vec::new();
    let mut total_count = 0usize;
    let mut withheld_capped = false;

    for file_path in files_to_scan {
        let Ok(file) = File::open(&file_path) else {
            continue;
        };
        let mut bytes = Vec::new();
        if file
            .take(MAX_GREP_FILE_BYTES)
            .read_to_end(&mut bytes)
            .is_err()
        {
            continue;
        }
        if looks_binary(&bytes) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let rel = workspace_relative_display(&canonical_root, &file_path);
        let lines: Vec<&str> = text.lines().collect();
        let mut file_hits = 0usize;
        let mut emitted_in_file: usize = 0;
        let mut last_emitted_line: Option<usize> = None;

        for (idx, line) in lines.iter().enumerate() {
            let lineno = idx + 1;
            if let Some(fl) = from_line {
                if lineno < fl {
                    continue;
                }
            }
            if !matcher.is_match(line) {
                continue;
            }
            file_hits += 1;
            total_count += 1;
            if count_only {
                continue;
            }
            if truncated_reason.is_some() {
                unshown_total += 1;
                if unshown_files.len() < 500 || unshown_files.contains_key(&rel) {
                    let entry = unshown_files
                        .entry(rel.clone())
                        .or_insert([0, lineno, lineno]);
                    entry[0] += 1;
                    entry[1] = entry[1].min(lineno);
                    entry[2] = entry[2].max(lineno);
                } else {
                    withheld_capped = true;
                }
                continue;
            }
            if shown_matches >= max_results {
                truncated_reason = Some("cap");
                unshown_total += 1;
                let entry = unshown_files
                    .entry(rel.clone())
                    .or_insert([0, lineno, lineno]);
                entry[0] += 1;
                entry[1] = entry[1].min(lineno);
                entry[2] = entry[2].max(lineno);
                continue;
            }

            let mut chunk_lines = Vec::new();
            if context_lines > 0 {
                let start = idx.saturating_sub(context_lines);
                let end = (idx + context_lines + 1).min(lines.len());
                if let Some(prev) = last_emitted_line {
                    if start > prev + 1 && emitted_in_file > 0 {
                        chunk_lines.push("--".to_owned());
                    }
                }
                for (offset, context_line) in lines[start..end].iter().enumerate() {
                    let c_idx = start + offset;
                    let c_lineno = c_idx + 1;
                    if last_emitted_line.is_some_and(|p| c_lineno <= p) {
                        continue;
                    }
                    let sep = if c_idx == idx { ':' } else { '-' };
                    chunk_lines.push(clip_grep_line(&format!(
                        "{rel}{sep}{c_lineno}{sep}{context_line}"
                    )));
                    last_emitted_line = Some(c_lineno);
                }
            } else {
                chunk_lines.push(clip_grep_line(&format!("{rel}:{lineno}:{line}")));
                last_emitted_line = Some(lineno);
            }

            let chunk_bytes: usize = chunk_lines.iter().map(|l| l.len() + 1).sum();
            if used_chars + chunk_bytes > MAX_GREP_TOTAL_CHARS && !results.is_empty() {
                truncated_reason = Some("chars");
                unshown_total += 1;
                let entry = unshown_files
                    .entry(rel.clone())
                    .or_insert([0, lineno, lineno]);
                entry[0] += 1;
                entry[1] = entry[1].min(lineno);
                entry[2] = entry[2].max(lineno);
                continue;
            }
            used_chars += chunk_bytes;
            results.extend(chunk_lines);
            shown_matches += 1;
            emitted_in_file += 1;
            last_lineno = lineno;
        }

        if count_only && file_hits > 0 {
            count_rows.push((rel, file_hits));
        }
    }

    if count_only {
        if count_rows.is_empty() {
            return ("(no matches found)".into(), false);
        }
        let mut lines: Vec<String> = count_rows
            .into_iter()
            .map(|(p, c)| format!("{p}:{c}"))
            .collect();
        lines.push(format!("total: {total_count} matches"));
        return (lines.join("\n"), false);
    }

    if results.is_empty() {
        return ("(no matches found)".into(), false);
    }
    if let Some(fired) = truncated_reason {
        let withheld = withheld_capped.then(|| WithheldInfo {
            limit_hit: true,
            total: 0,
            files: Vec::new(),
            capped: true,
        });
        let summary = render_withheld(
            shown_matches,
            fired,
            MAX_GREP_TOTAL_CHARS,
            last_lineno,
            &unshown_files,
            unshown_total,
            withheld.as_ref(),
            &canonical_root.to_string_lossy(),
        );
        results.extend(summary);
    }
    (results.join("\n"), false)
}

/// Execute `grep_search` / `search_files` confined to workspace root.
/// Supports both single query and `searches[]` batch arrays.
pub fn tool_grep_search(workspace: &Path, args: &Value) -> (String, bool) {
    if let Some(batch) = args.get("searches").and_then(Value::as_array) {
        if batch.is_empty() {
            return ("Error: searches array must not be empty".into(), true);
        }
        let mut sections = Vec::with_capacity(batch.len().min(MAX_BATCH_SEARCHES));
        let mut any_error = false;
        let mut used_chars = 0usize;
        for (idx, item) in batch.iter().take(MAX_BATCH_SEARCHES).enumerate() {
            let q = item
                .get("query")
                .or_else(|| item.get("pattern"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let (out, is_err) = run_single_grep(workspace, item);
            if is_err {
                any_error = true;
            }
            let section = format!("=== search[{idx}] query={q:?} ===\n{out}");
            if used_chars + section.len() > MAX_BATCH_TOTAL_CHARS && !sections.is_empty() {
                sections.push(format!(
                    "[{} more searches skipped — batch budget exceeded]",
                    batch.len().saturating_sub(idx)
                ));
                break;
            }
            used_chars += section.len();
            sections.push(section);
        }
        return (sections.join("\n\n"), any_error);
    }
    run_single_grep(workspace, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tofu-search-test-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn search_files_supports_regex_gitignore_batching_and_withheld_distribution() {
        let ws = scratch_dir("regex_withheld");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(ws.join("ignored_dir")).unwrap();
        fs::write(ws.join(".gitignore"), "ignored_dir/\n*.log\n").unwrap();
        fs::write(ws.join("ignored_dir/secret.rs"), "fn alpha_123() {}\n").unwrap();
        fs::write(ws.join("debug.log"), "fn alpha_123() {}\n").unwrap();
        let mut big = String::new();
        for i in 1..=25 {
            big.push_str(&format!("fn alpha_{i:03}() {{ /* hit */ }}\n"));
        }
        fs::write(ws.join("src/many.rs"), &big).unwrap();
        fs::write(
            ws.join("src/other.rs"),
            "fn alpha_999() {}\nfn beta_42() {}\n",
        )
        .unwrap();

        // Regex + gitignore filtering + Top-8 withheld distribution
        let (out, err) =
            tool_grep_search(&ws, &json!({"query": r"fn\s+alpha_\d+", "max_results": 3}));
        assert!(!err, "{out}");
        assert!(out.contains("src/many.rs:1:"), "{out}");
        assert!(!out.contains("ignored_dir"), "{out}");
        assert!(!out.contains("debug.log"), "{out}");
        assert!(
            out.contains("more matches:"),
            "missing withheld distribution: {out}"
        );
        assert!(out.contains("src/many.rs"), "{out}");
        assert!(out.contains("src/other.rs"), "{out}");

        // Batch `searches[]` for both search_files and find_files
        let (batch_out, batch_err) = tool_grep_search(
            &ws,
            &json!({
                "searches": [
                    {"query": "beta_42"},
                    {"query": "alpha_025", "from_line": 20}
                ]
            }),
        );
        assert!(!batch_err, "{batch_out}");
        assert!(
            batch_out.contains("search[0]") && batch_out.contains("src/other.rs:2:"),
            "{batch_out}"
        );
        assert!(
            batch_out.contains("search[1]") && batch_out.contains("src/many.rs:25:"),
            "{batch_out}"
        );

        // Disk `.tfix` index persistence + fast-path find_files
        let bytes = persist_workspace_tree_index(&ws).unwrap();
        assert!(bytes > 22);
        let (find_out, find_err) = tool_find_files(
            &ws,
            &json!({"searches": [{"pattern": "**/*.rs"}, {"pattern": "*.log"}]}),
        );
        assert!(!find_err, "{find_out}");
        assert!(find_out.contains("src/many.rs"), "{find_out}");
        assert!(!find_out.contains("ignored_dir/secret.rs"), "{find_out}");
        assert!(!find_out.contains("debug.log"), "{find_out}");

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn glob_searches_batch_repaired_and_executed_end_to_end() {
        let ws = scratch_dir("glob_batch_neon_shape");
        fs::create_dir_all(ws.join("frontend/src/conversation")).unwrap();
        fs::create_dir_all(ws.join("frontend/src/styles")).unwrap();
        fs::create_dir_all(ws.join("docs")).unwrap();
        fs::write(ws.join("frontend/src/conversation/a.ts"), "export {};\n").unwrap();
        fs::write(ws.join("frontend/src/styles/tool-row.css"), ".a{}\n").unwrap();
        fs::write(ws.join("docs/FRONTEND_MAP.md"), "# map\n").unwrap();

        let schemas = crate::engine::tools::registry::builtin_tool_schemas();
        let raw = json!({
            "searches": [
                {"pattern": "**/*", "path": "frontend/src/conversation"},
                {"path": "frontend/src/styles", "pattern": "*tool*"},
                {"path": "docs", "pattern": "*FRONTEND*"}
            ]
        })
        .to_string();
        let repaired = crate::engine::tool_repair::parse_and_repair_tool_arguments(
            "glob",
            &raw,
            schemas.get("glob"),
        )
        .expect("glob searches[] batch must pass validation");
        let (out, err) = tool_glob(&ws, &repaired.args);
        assert!(!err, "{out}");
        assert!(out.contains("frontend/src/conversation/a.ts"), "{out}");
        assert!(out.contains("frontend/src/styles/tool-row.css"), "{out}");
        assert!(out.contains("docs/FRONTEND_MAP.md"), "{out}");

        // String-entry batch items + shared top-level `path` also execute cleanly.
        let (out2, err2) = tool_glob(
            &ws,
            &json!({"path": "frontend/src", "searches": ["**/*.ts", "*tool*"]}),
        );
        assert!(!err2, "{out2}");
        assert!(out2.contains("frontend/src/conversation/a.ts"), "{out2}");
        assert!(out2.contains("frontend/src/styles/tool-row.css"), "{out2}");

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn search_batch_queries_alias_repairs_to_runnable_searches() {
        let ws = scratch_dir("queries_alias");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::write(ws.join("src/a.rs"), "fn alpha_123() {}\n").unwrap();
        let schemas = crate::engine::tools::registry::builtin_tool_schemas();
        let raw = json!({
            "queries": "[{\"query\": \"alpha_123\", \"path\": \"src\", \"max_results\": 5}]"
        })
        .to_string();
        let repaired = crate::engine::tool_repair::parse_and_repair_tool_arguments(
            "grep_search",
            &raw,
            schemas.get("grep_search"),
        )
        .expect("queries batch alias repairs");
        let (out, err) = tool_grep_search(&ws, &repaired.args);
        assert!(!err, "{out}");
        assert!(out.contains("src/a.rs:1:"), "{out}");
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn search_files_symbol_and_semantic_modes_rank_exact_symbol_spans() {
        let ws = scratch_dir("symbol_semantic");
        fs::create_dir_all(ws.join("src/auth")).unwrap();
        fs::create_dir_all(ws.join("src/billing")).unwrap();
        fs::write(
            ws.join("src/auth/jwt.rs"),
            "/// Verify cryptographic JWT bearer signature and expiration claims.\npub fn verify_jwt_signature(token: &str) -> bool {\n    !token.is_empty()\n}\n",
        )
        .unwrap();
        fs::write(
            ws.join("src/auth/session.ts"),
            "/** Refresh OAuth bearer session token with PKCE rotation. */\nexport function refreshSessionToken(refreshCode: string): string {\n  return refreshCode;\n}\n",
        )
        .unwrap();
        fs::write(
            ws.join("src/billing/invoice.py"),
            "def calculate_monthly_invoice(seats: int) -> int:\n    \"\"\"Calculate prorated subscription invoice total for workspace seats.\"\"\"\n    return seats * 20\n",
        )
        .unwrap();

        let (sym_out, sym_err) = tool_grep_search(
            &ws,
            &json!({"query": "jwt signature verification", "mode": "semantic", "max_results": 3}),
        );
        assert!(!sym_err, "{sym_out}");
        let first_line = sym_out.lines().next().unwrap_or("");
        assert!(
            first_line.starts_with("src/auth/jwt.rs:2-4 [fn] verify_jwt_signature"),
            "expected top-1 exact span for verify_jwt_signature, got:\n{sym_out}"
        );

        // CamelCase query against TypeScript function
        let (ts_out, ts_err) = tool_grep_search(
            &ws,
            &json!({"query": "refresh session token pkce", "mode": "symbol", "glob": "*.ts"}),
        );
        assert!(!ts_err, "{ts_out}");
        assert!(
            ts_out.contains("src/auth/session.ts:2-4") && ts_out.contains("refreshSessionToken"),
            "{ts_out}"
        );
        assert!(
            !ts_out.contains("jwt.rs"),
            "glob filter must apply: {ts_out}"
        );

        // Python docstring semantic query
        let (py_out, py_err) = tool_grep_search(
            &ws,
            &json!({"query": "prorated subscription invoice seats", "mode": "semantic", "path": "src/billing"}),
        );
        assert!(!py_err, "{py_out}");
        assert!(
            py_out.contains("src/billing/invoice.py:1-3")
                && py_out.contains("calculate_monthly_invoice"),
            "{py_out}"
        );

        let _ = fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn run_rg_command_times_out_hanging_stub_and_caps_chatty_output() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("rg-hang.pid");
        let pid_for_thread = pid_file.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                r#"echo $$ > "$1"; exec sleep 30"#,
                "_",
                pid_for_thread.to_str().unwrap(),
            ]);
            let _ = tx.send(run_rg_command(&mut cmd, Duration::from_millis(150)));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(2));
        if outcome.is_err() {
            if let Ok(pid) = fs::read_to_string(&pid_file) {
                let _ = Command::new("kill").args(["-9", pid.trim()]).status();
            }
            let _ = handle.join();
            panic!("run_rg_command did not time out hanging stub promptly");
        }
        let _ = handle.join();
        assert!(outcome.unwrap().is_none());

        let cap = super::super::command_background::PIPE_CAPTURE_MAX_BYTES;
        let blocks = (cap / 4096) + 32;
        let mut chatty = Command::new("/bin/sh");
        chatty.args([
            "-c",
            &format!("dd if=/dev/zero bs=4096 count={blocks} 2>/dev/null | tr '\\0' 'x'"),
        ]);
        let out = run_rg_command(&mut chatty, Duration::from_secs(5))
            .expect("chatty rg stub must drain without deadlocking");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), cap);
    }

    #[cfg(unix)]
    #[test]
    fn persist_workspace_tree_index_refuses_symlinked_target_and_leaves_no_tmp() {
        use std::os::unix::fs::symlink;

        let ws = scratch_dir("tfix_symlink");
        fs::write(ws.join("note.txt"), "hello\n").unwrap();
        fs::create_dir_all(ws.join(".tofu")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("tree_index.tfix");
        fs::write(&victim, b"outside-original").unwrap();
        let target = ws.join(".tofu").join("tree_index.tfix");
        symlink(&victim, &target).unwrap();

        let err = persist_workspace_tree_index(&ws).unwrap_err();
        assert!(err.contains("symbolic link"), "{err}");
        assert!(fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&victim).unwrap(), b"outside-original");
        let leftovers = |dir: &Path| -> Vec<String> {
            fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(".tree_index") && name.ends_with(".tmp"))
                .collect()
        };
        assert!(
            leftovers(&ws.join(".tofu")).is_empty(),
            "leftover temp files after refusal"
        );

        fs::remove_file(&target).unwrap();
        let bytes = persist_workspace_tree_index(&ws).unwrap();
        assert!(bytes > 22);
        assert!(fs::symlink_metadata(&target).unwrap().file_type().is_file());
        assert!(
            leftovers(&ws.join(".tofu")).is_empty(),
            "leftover temp files after successful publish"
        );
        let _ = fs::remove_dir_all(&ws);
    }
}
