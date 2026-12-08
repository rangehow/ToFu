//! Workspace-confined directory listing, glob matching, and grep search tools
//! (`list_dir`, `list_files`, `glob`, `grep_search`, `search_files`).
//!
//! All tools are `EffectClass::ReadOnly` (zero `tool_effect` intent overhead),
//! enforce canonical workspace confinement, skip binary files on content grep,
//! and ignore VCS/build directories (`.git`, `target`, `node_modules`, `.venv`,
//! `__pycache__`) by default unless explicitly entered or `include_ignored=true`.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tofu_resource_fabric::{
    workspace::{encode_path, WORKSPACE_URI_PREFIX},
    workspace_directory::{
        ignored_directory, DirectoryListing, DirectoryOptions, DEFAULT_DIRECTORY_ENTRIES,
        MAX_DIRECTORY_ENTRIES,
    },
};

use super::fs_ops::{looks_binary, resolve_confined_path, workspace_relative_display};

const DEFAULT_MAX_GREP_RESULTS: usize = 200;
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;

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
        if out.len() >= limit {
            return Ok(true);
        }
        out.push((path.clone(), is_dir, meta.len()));
        if recursive
            && is_dir
            && !is_symlink
            && collect_walk_paths(
                canonical_root,
                &path,
                true,
                include_ignored,
                pattern_hint,
                limit,
                out,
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
        Err(err) => return (format!("Error: workspace root unavailable: {err}"), true),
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

/// Execute `glob` tool confined to workspace root.
pub fn tool_glob(workspace: &Path, args: &Value) -> (String, bool) {
    let Some(pattern) = args
        .get("pattern")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return ("Error: glob requires pattern".into(), true);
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
    let max_results = args
        .get("max_results")
        .or_else(|| args.get("maxResults"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_DIRECTORY_ENTRIES)
        .clamp(1, 5000);

    let canonical_root = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => return (format!("Error: workspace root unavailable: {err}"), true),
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
        if glob_matches(pattern, &rel_to_search) {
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

// ── Workspace-confined grep_search / search_files ────────────────────────────

/// Execute `grep_search` / `search_files` confined to workspace root.
pub fn tool_grep_search(workspace: &Path, args: &Value) -> (String, bool) {
    let Some(query) = args
        .get("query")
        .or_else(|| args.get("pattern"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return ("Error: grep_search requires query or pattern".into(), true);
    };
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
    let include_ignored = args
        .get("include_ignored")
        .or_else(|| args.get("includeIgnored"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_results = args
        .get("max_results")
        .or_else(|| args.get("maxResults"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(DEFAULT_MAX_GREP_RESULTS)
        .clamp(1, 2000);

    let canonical_root = match fs::canonicalize(workspace) {
        Ok(r) => r,
        Err(err) => return (format!("Error: workspace root unavailable: {err}"), true),
    };
    let search_target = match resolve_confined_path(workspace, raw_path) {
        Ok(p) => p,
        Err(err) => return (format!("Error searching {raw_path}: {err}"), true),
    };

    let files_to_scan: Vec<PathBuf> = if search_target.is_file() {
        vec![search_target]
    } else if search_target.is_dir() {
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
    } else {
        return (
            format!("Error searching {raw_path}: path does not exist"),
            true,
        );
    };

    let needle_lower = case_insensitive.then(|| query.to_lowercase());
    let mut results = Vec::new();
    let mut truncated = false;

    'outer: for file_path in files_to_scan {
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
        for (idx, line) in text.lines().enumerate() {
            let matched = match &needle_lower {
                Some(low) => line.to_lowercase().contains(low.as_str()),
                None => line.contains(query),
            };
            if matched {
                if results.len() >= max_results {
                    truncated = true;
                    break 'outer;
                }
                results.push(format!("{rel}:{}:{line}", idx + 1));
            }
        }
    }

    if results.is_empty() {
        return ("(no matches found)".into(), false);
    }
    if truncated {
        results.push(format!("[truncated at {max_results} matches]"));
    }
    (results.join("\n"), false)
}
