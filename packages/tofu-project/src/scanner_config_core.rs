//! Pure-Rust scanner heuristics, safe path resolution, and multi-root config
//! policy helpers (`lib/project_mod/scanner.py`, `lib/project_mod/config.py`).

use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::Path;

use crate::error::{ProjectError, ProjectResult};
use crate::shlex_compat;

pub fn find_git_root(abs_path: &str) -> Option<String> {
    if !Path::new(abs_path).is_dir() {
        return None;
    }
    let mut cur = abs_path.to_owned();
    loop {
        if Path::new(&shlex_compat::posix_join(&cur, ".git")).exists() {
            return Some(cur);
        }
        let parent = shlex_compat::posix_dirname(&cur).to_owned();
        if parent == cur {
            return None;
        }
        cur = parent;
    }
}

fn splitext_lower(filename: &str) -> String {
    let base = shlex_compat::posix_basename(filename);
    let stripped = base.trim_start_matches('.');
    if let Some(dot) = stripped.rfind('.') {
        format!(".{}", stripped[dot + 1..].to_ascii_lowercase())
    } else {
        String::new()
    }
}

pub fn should_ignore(
    filename: &str,
    ignore_files: &HashSet<String>,
    binary_exts: &HashSet<String>,
) -> bool {
    if ignore_files.contains(filename) || filename.starts_with('.') {
        return true;
    }
    binary_exts.contains(&splitext_lower(filename))
}

pub fn is_data_file(filename: &str, size: i64, data_exts: &HashSet<String>) -> bool {
    let ext = splitext_lower(filename);
    if data_exts.contains(&ext) {
        return true;
    }
    ext == ".json" && size > 50_000
}

pub fn is_likely_data_content(text: &str, threshold: f64) -> bool {
    let lines: Vec<&str> = text.splitn(31, '\n').take(30).collect();
    if lines.len() < 5 {
        return false;
    }
    let json_lines = lines
        .iter()
        .filter(|l| {
            let t = l.trim();
            t.starts_with('{') || t.starts_with('[')
        })
        .count();
    if (json_lines as f64) / (lines.len() as f64) > threshold {
        return true;
    }
    for delim in [',', '\t', '|'] {
        let counts: Vec<usize> = lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.matches(delim).count())
            .collect();
        if counts.len() >= 3 && counts[0] >= 2 {
            let lim = counts.len().min(5);
            if counts[1..lim].iter().all(|&c| c == counts[0]) {
                return true;
            }
        }
    }
    false
}

pub fn fmt_size(n: i64) -> String {
    if n < 1024 {
        return format!("{n}B");
    }
    if n < 1024 * 1024 {
        return format!("{:.1}KB", (n as f64) / 1024.0);
    }
    format!("{:.1}MB", (n as f64) / 1024.0 / 1024.0)
}

pub fn estimate_lines(size: i64, ext: &str) -> i64 {
    if size <= 0 {
        return 0;
    }
    let bpl: i64 = match ext {
        ".py" | ".rs" => 32,
        ".js" | ".tsx" | ".jsx" | ".scala" => 38,
        ".ts" | ".vue" | ".svelte" => 36,
        ".java" | ".json" | ".sql" => 35,
        ".go" | ".c" | ".css" | ".scss" | ".less" | ".toml" | ".r" | ".pl" => 30,
        ".cpp" | ".cs" | ".php" | ".swift" | ".kt" => 34,
        ".h" | ".rb" | ".yaml" | ".yml" | ".lua" => 28,
        ".html" => 40,
        ".xml" | ".md" => 45,
        ".txt" => 50,
        ".sh" => 25,
        _ => 35,
    };
    (size / bpl).max(1)
}

pub fn safe_path_resolve(base: &str, rel: &str, home: Option<&str>) -> ProjectResult<String> {
    if base.is_empty() {
        return Err(ProjectError::Value("No project base path".into()));
    }
    let abs_base = shlex_compat::posix_normpath(base);
    if rel.is_empty() || rel == "." || rel == "/" {
        return Ok(abs_base);
    }
    let expanded = shlex_compat::expanduser_env(rel, home);
    if expanded.starts_with('/') {
        return Ok(shlex_compat::posix_normpath(&expanded));
    }
    let resolved = shlex_compat::posix_normpath(&shlex_compat::posix_join(&abs_base, rel));
    let base_prefix = if abs_base == "/" {
        "/".to_owned()
    } else {
        format!("{abs_base}/")
    };
    if resolved != abs_base && !resolved.starts_with(&base_prefix) {
        return Err(ProjectError::Value(format!(
            "Path traversal blocked: {rel}"
        )));
    }
    Ok(resolved)
}

pub fn build_root_policy_entries(
    primary: &str,
    extras: &[String],
    readonly_paths: &[String],
    cwd: &str,
    home: Option<&str>,
) -> Value {
    let abs_expand = |raw: &str| -> String {
        let exp = shlex_compat::expanduser_env(raw, home);
        if exp.starts_with('/') {
            shlex_compat::posix_normpath(&exp)
        } else {
            shlex_compat::posix_normpath(&shlex_compat::posix_join(cwd, &exp))
        }
    };
    let mut declared: Vec<String> = Vec::with_capacity(1 + extras.len());
    declared.push(abs_expand(primary));
    for ep in extras {
        declared.push(abs_expand(ep));
    }
    let norm_primary = declared[0].clone();
    let readonly: HashSet<String> = readonly_paths
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| shlex_compat::posix_realpath(&abs_expand(p)))
        .collect();
    let declared_real: HashSet<String> = declared
        .iter()
        .map(|p| shlex_compat::posix_realpath(p))
        .collect();

    let mut entries: Vec<(String, String, String)> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut seen_names_lower: HashSet<String> = HashSet::new();
    for path in declared {
        if !seen_paths.insert(path.clone()) {
            continue;
        }
        let base = shlex_compat::posix_basename(&path);
        let original = if base.is_empty() { "root" } else { base };
        let mut name = original.to_owned();
        let mut suffix = 2usize;
        while seen_names_lower.contains(&name.to_lowercase()) {
            name = format!("{original}_{suffix}");
            suffix += 1;
        }
        seen_names_lower.insert(name.to_lowercase());
        let real = shlex_compat::posix_realpath(&path);
        let protected = readonly.contains(&real)
            || readonly.iter().any(|fence| {
                let fp = fence.trim_end_matches('/');
                let starts = if fp.is_empty() {
                    fence == "/" && real.starts_with('/')
                } else {
                    real.starts_with(&format!("{fp}/"))
                };
                starts && !declared_real.contains(fence)
            });
        entries.push((
            name,
            path,
            if protected { "ro".into() } else { "rw".into() },
        ));
    }
    let rows: Vec<Value> = entries
        .into_iter()
        .map(|(n, p, a)| json!([n, p, a]))
        .collect();
    json!({
        "primaryPath": norm_primary,
        "entries": rows,
    })
}

pub fn readonly_in_roots(abs_target: &str, roots: &[(String, String)]) -> bool {
    let target = shlex_compat::posix_realpath(abs_target);
    let mut best: Option<(usize, bool)> = None;
    for (rpath, access) in roots {
        let rp = shlex_compat::posix_realpath(rpath);
        let trimmed = rp.trim_end_matches('/');
        let matches = target == rp
            || (!trimmed.is_empty() && target.starts_with(&format!("{trimmed}/")))
            || (trimmed.is_empty() && rp == "/" && target.starts_with('/'));
        if matches && best.map(|(len, _)| rp.len() > len).unwrap_or(true) {
            best = Some((rp.len(), access == "ro"));
        }
    }
    best.map(|(_, ro)| ro).unwrap_or(false)
}

pub fn resolve_namespaced_in_map(
    rel_path: &str,
    roots_map: &Map<String, Value>,
    primary: Option<&str>,
    scoped_view: bool,
    conv_id_without_registry: bool,
) -> ProjectResult<(String, String)> {
    let has_ns = rel_path
        .split_once(':')
        .is_some_and(|(prefix, _)| !prefix.starts_with('/'));
    if has_ns {
        if !scoped_view && conv_id_without_registry {
            return Err(ProjectError::Value(
                "UNKNOWN_ROOT:No roots registered for this conversation".into(),
            ));
        }
        let (name, rest) = rel_path.split_once(':').unwrap();
        let target_rel = if rest.is_empty() { "." } else { rest };
        if let Some(path) = roots_map.get(name).and_then(Value::as_str) {
            return Ok((path.to_owned(), target_rel.to_owned()));
        }
        let lower = name.to_lowercase();
        for (rn, rv) in roots_map {
            if rn.to_lowercase() == lower {
                if let Some(path) = rv.as_str() {
                    return Ok((path.to_owned(), target_rel.to_owned()));
                }
            }
        }
        let keys: Vec<&str> = roots_map.keys().map(String::as_str).collect();
        let avail = if keys.is_empty() {
            if scoped_view {
                String::new()
            } else {
                "none".to_owned()
            }
        } else {
            keys.join(", ")
        };
        let sep = if scoped_view { " " } else { "  " };
        return Err(ProjectError::Value(format!(
            "UNKNOWN_ROOT:Unknown workspace root: {name}{sep}(available: {avail})"
        )));
    }
    match primary.filter(|s| !s.is_empty()) {
        Some(p) => Ok((p.to_owned(), rel_path.to_owned())),
        None => Err(ProjectError::Value(if scoped_view {
            "No project path set for this task".into()
        } else {
            "No project path set".into()
        })),
    }
}
