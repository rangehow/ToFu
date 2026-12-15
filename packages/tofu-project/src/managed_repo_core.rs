//! Pure-Rust content classification, exclude rendering, manifest validation,
//! shared-path linking, and policy helpers for `packages/tofu-project/src`.
//!
//! Zero `unsafe`, zero new crates.

#[cfg(unix)]
use rustix::fd::OwnedFd;
#[cfg(unix)]
use rustix::fs::{fstat, open, openat, statat, AtFlags, Mode, OFlags};
#[cfg(unix)]
use rustix::io::Errno;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{ProjectError, ProjectResult};

const SECTION_BEGIN: &str = "# BEGIN Tofu managed repository (generated; edits here are replaced)";
const SECTION_END: &str = "# END Tofu managed repository";
const NESTED_PROJECT_DECISIONS: [&str; 2] = ["shared", "versioned"];
const PREPARE_SCRIPT: &str = "tofu-project-cli prepare-folder";

const SOURCE_SUFFIXES: &[&str] = &[
    ".py",
    ".pyi",
    ".ipynb",
    ".r",
    ".jl",
    ".m",
    ".mm",
    ".c",
    ".cc",
    ".cpp",
    ".cxx",
    ".h",
    ".hh",
    ".hpp",
    ".cs",
    ".fs",
    ".java",
    ".kt",
    ".kts",
    ".scala",
    ".groovy",
    ".gradle",
    ".go",
    ".rs",
    ".swift",
    ".rb",
    ".php",
    ".pl",
    ".pm",
    ".lua",
    ".sh",
    ".bash",
    ".zsh",
    ".ps1",
    ".sql",
    ".js",
    ".mjs",
    ".cjs",
    ".ts",
    ".tsx",
    ".jsx",
    ".vue",
    ".svelte",
    ".html",
    ".htm",
    ".css",
    ".scss",
    ".less",
    ".md",
    ".markdown",
    ".rst",
    ".adoc",
    ".tex",
    ".bib",
    ".toml",
    ".ini",
    ".cfg",
    ".conf",
    ".yaml",
    ".yml",
    ".proto",
    ".graphql",
    ".cmake",
    ".mk",
];

const SOURCE_NAMES: &[&str] = &[
    "makefile",
    "gnumakefile",
    "dockerfile",
    "cmakelists.txt",
    "readme",
    "license",
    "notice",
    "changelog",
];

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_suffix() -> String {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{pid}-{seq}-{nanos}")
}

fn format_u64_commas(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn format_mib(bytes: u64) -> String {
    let mib = (bytes as f64) / (1024.0 * 1024.0);
    let raw = format!("{mib:.1}");
    if let Some((int_part, frac_part)) = raw.split_once('.') {
        let int_commas = int_part
            .parse::<u64>()
            .map(format_u64_commas)
            .unwrap_or_else(|_| int_part.to_owned());
        format!("{int_commas}.{frac_part} MiB")
    } else {
        format!("{raw} MiB")
    }
}

fn ancestor_slices(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(idx, _)| &path[..idx])
}

pub fn ancestors(path: &str) -> Vec<String> {
    ancestor_slices(path).map(str::to_owned).collect()
}

pub fn outermost(paths: &[String]) -> Vec<String> {
    let mut unique: Vec<String> = paths
        .iter()
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    unique.sort_by(|a, b| {
        a.matches('/')
            .count()
            .cmp(&b.matches('/').count())
            .then_with(|| a.cmp(b))
    });
    let mut kept: HashSet<String> = HashSet::new();
    for path in unique {
        if !ancestor_slices(&path).any(|a| kept.contains(a)) {
            kept.insert(path);
        }
    }
    let mut out: Vec<String> = kept.into_iter().collect();
    out.sort();
    out
}

pub fn anchored_pattern(path: &str) -> Option<String> {
    if path.is_empty() || path.contains('\n') || path.contains('\r') {
        return None;
    }
    let mut escaped = String::with_capacity(path.len() + 8);
    for ch in path.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    let stripped = escaped.trim_end_matches(' ');
    let trailing = escaped.len() - stripped.len();
    let mut out = String::with_capacity(1 + stripped.len() + trailing * 2);
    out.push('/');
    out.push_str(stripped);
    for _ in 0..trailing {
        out.push_str("\\ ");
    }
    Some(out)
}

pub fn runtime_patterns(
    artifact_prefix: &str,
    gitignore_pattern: &str,
    forbidden_parts: &[String],
    forbidden_roots: &[String],
) -> Vec<String> {
    let mut patterns = vec![gitignore_pattern.to_owned()];
    let mut parts: Vec<String> = forbidden_parts
        .iter()
        .filter(|p| p.as_str() != ".git" && !p.starts_with(artifact_prefix))
        .cloned()
        .collect();
    parts.sort();
    parts.dedup();
    patterns.extend(parts);
    patterns.push("*.pyc".to_owned());
    patterns.push("*.pyo".to_owned());
    patterns.push("/.venv".to_owned());
    let mut roots: Vec<String> = forbidden_roots.to_vec();
    roots.sort();
    roots.dedup();
    for r in roots {
        patterns.push(format!("/{r}"));
    }
    patterns
}

pub fn runtime_path(
    path: &str,
    artifact_prefix: &str,
    forbidden_parts: &HashSet<String>,
    forbidden_roots: &HashSet<String>,
) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    if parts[0] == ".venv" || forbidden_roots.contains(parts[0]) {
        return true;
    }
    if path.ends_with(".pyc") || path.ends_with(".pyo") {
        return true;
    }
    parts
        .iter()
        .any(|p| p.starts_with(artifact_prefix) || forbidden_parts.contains(*p))
}

pub fn source_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    if SOURCE_NAMES.contains(&name.as_str()) {
        return true;
    }
    if let Some(dot) = name.rfind('.') {
        if dot > 0 {
            let ext = &name[dot..];
            return SOURCE_SUFFIXES.contains(&ext);
        }
    }
    false
}

pub fn safe_relative(val: &Value) -> bool {
    let Some(path) = val.as_str() else {
        return false;
    };
    safe_relative_str(path)
}

pub fn safe_relative_str(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\0')
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

pub fn plan_content(
    root: &str,
    untracked: &[String],
    tracked: &[String],
    large_file_bytes: u64,
    bulk_directory_files: usize,
    nested_projects: Option<&str>,
    project_manifests: &HashSet<String>,
) -> Value {
    let tracked_files: HashSet<&str> = tracked.iter().map(String::as_str).collect();
    let mut occupied: HashSet<&str> = HashSet::new();
    for path in tracked {
        for anc in ancestor_slices(path) {
            occupied.insert(anc);
        }
    }
    let eligible = |dir: &str| -> bool {
        !occupied.contains(dir) && !tracked_files.contains(dir) && anchored_pattern(dir).is_some()
    };

    let mut shared: Map<String, Value> = Map::new();
    let mut files: Vec<&str> = Vec::new();
    for entry in untracked {
        if let Some(stripped) = entry.strip_suffix('/') {
            let clean = stripped.trim_end_matches('/');
            if eligible(clean) {
                shared.insert(
                    clean.to_owned(),
                    Value::String("nested repository".to_owned()),
                );
            }
            continue;
        }
        files.push(entry.as_str());
    }

    for &path in &files {
        let env_dir: Option<&str> = if let Some(parent) = path.strip_suffix("/pyvenv.cfg") {
            (!parent.is_empty()).then_some(parent)
        } else if let Some(pos) = path.find("/conda-meta/") {
            (pos > 0).then_some(&path[..pos])
        } else {
            None
        };
        if let Some(env) = env_dir {
            if eligible(env) && !shared.contains_key(env) {
                shared.insert(
                    env.to_owned(),
                    Value::String("virtual environment".to_owned()),
                );
            }
        }
    }

    let is_covered = |shared_map: &Map<String, Value>, path: &str| -> bool {
        shared_map.contains_key(path) || ancestor_slices(path).any(|a| shared_map.contains_key(a))
    };

    if nested_projects == Some("shared") {
        let mut projects: Vec<String> = Vec::new();
        for &path in &files {
            if let Some((parent, base)) = path.rsplit_once('/') {
                if project_manifests.contains(base) && eligible(parent) {
                    projects.push(parent.to_owned());
                }
            }
        }
        for dir in outermost(&projects) {
            if !is_covered(&shared, &dir) {
                shared.insert(dir, Value::String("nested project".to_owned()));
            }
        }
    }

    let remaining: Vec<&str> = files
        .into_iter()
        .filter(|p| !is_covered(&shared, p))
        .collect();

    let mut totals: HashMap<&str, usize> = HashMap::new();
    let mut sources: HashMap<&str, usize> = HashMap::new();
    let mut dir_set: HashSet<&str> = HashSet::new();
    for &path in &remaining {
        let parent = path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        *totals.entry(parent).or_insert(0) += 1;
        if source_file(path) {
            *sources.entry(parent).or_insert(0) += 1;
        }
        for anc in ancestor_slices(path) {
            dir_set.insert(anc);
        }
    }
    let mut directories: Vec<&str> = dir_set.into_iter().collect();
    directories.sort_by(|a, b| {
        b.matches('/')
            .count()
            .cmp(&a.matches('/').count())
            .then_with(|| a.cmp(b))
    });
    for directory in directories {
        let total = totals.get(directory).copied().unwrap_or(0);
        let source = sources.get(directory).copied().unwrap_or(0);
        if eligible(directory) && total >= bulk_directory_files && 2 * source < total {
            shared.insert(
                directory.to_owned(),
                Value::String(format!("{} data files", format_u64_commas(total as u64))),
            );
            continue;
        }
        let parent = directory.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        *totals.entry(parent).or_insert(0) += total;
        *sources.entry(parent).or_insert(0) += source;
    }

    let root_p = Path::new(root);
    let uncovered: Vec<&str> = remaining
        .into_iter()
        .filter(|path| !is_covered(&shared, path))
        .collect();

    enum FileOutcome<'a> {
        Missing,
        Skipped(&'a str),
        SharedLarge(&'a str, u64),
        Versioned(&'a str, u64),
    }

    fn inspect_file_fallback<'a>(
        root_p: &Path,
        large_file_bytes: u64,
        path: &'a str,
    ) -> FileOutcome<'a> {
        let target = root_p.join(path);
        let info = match fs::symlink_metadata(&target) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return FileOutcome::Missing,
            Err(_) => return FileOutcome::Skipped(path),
        };
        let mode = crate::fs_compat::meta_mode(&info);
        let is_lnk = (mode & 0o170000) == 0o120000;
        let is_reg = (mode & 0o170000) == 0o100000;
        let size = info.len();
        if is_lnk {
            FileOutcome::Versioned(path, size)
        } else if !is_reg || File::open(&target).is_err() {
            FileOutcome::Skipped(path)
        } else if size >= large_file_bytes && anchored_pattern(path).is_some() {
            FileOutcome::SharedLarge(path, size)
        } else {
            FileOutcome::Versioned(path, size)
        }
    }

    #[cfg(unix)]
    fn inspect_at<'a>(
        dir_fd: &OwnedFd,
        rel: &str,
        large_file_bytes: u64,
        full_path: &'a str,
    ) -> FileOutcome<'a> {
        // Combine readability check and stat into one `openat(O_NOFOLLOW | O_NONBLOCK)`
        // + `fstat(fd)`, avoiding a second full-path walk/FUSE lookup for every regular file.
        match openat(
            dir_fd,
            rel,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => {
                let Ok(st) = fstat(&fd) else {
                    return FileOutcome::Skipped(full_path);
                };
                let is_reg = (st.st_mode & 0o170000) == 0o100000;
                if !is_reg {
                    FileOutcome::Skipped(full_path)
                } else {
                    let size = u64::try_from(st.st_size).unwrap_or(0);
                    if size >= large_file_bytes && anchored_pattern(full_path).is_some() {
                        FileOutcome::SharedLarge(full_path, size)
                    } else {
                        FileOutcome::Versioned(full_path, size)
                    }
                }
            }
            Err(Errno::NOENT) => FileOutcome::Missing,
            Err(Errno::LOOP) => match statat(dir_fd, rel, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) if (st.st_mode & 0o170000) == 0o120000 => {
                    FileOutcome::Versioned(full_path, u64::try_from(st.st_size).unwrap_or(0))
                }
                Ok(_) => FileOutcome::Skipped(full_path),
                Err(Errno::NOENT) => FileOutcome::Missing,
                Err(_) => FileOutcome::Skipped(full_path),
            },
            Err(_) => FileOutcome::Skipped(full_path),
        }
    }

    #[cfg(unix)]
    let root_fd = open(
        root_p,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok();
    #[cfg(unix)]
    let mut last_dir: Option<(&str, OwnedFd)> = None;
    let mut skipped: Vec<String> = Vec::new();
    let mut versioned: Vec<String> = Vec::with_capacity(uncovered.len());
    let mut versioned_bytes: u64 = 0;

    for path in uncovered {
        #[cfg(unix)]
        let outcome = if let Some(ref rfd) = root_fd {
            if let Some((parent, base)) = path.rsplit_once('/') {
                if !parent.is_empty() && !base.is_empty() && base != "." && base != ".." {
                    let cached_hit = last_dir
                        .as_ref()
                        .is_some_and(|(cached_parent, _)| *cached_parent == parent);
                    if !cached_hit {
                        last_dir = openat(
                            rfd,
                            parent,
                            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                            Mode::empty(),
                        )
                        .ok()
                        .map(|fd| (parent, fd));
                    }
                    if let Some((_, ref dfd)) = last_dir {
                        inspect_at(dfd, base, large_file_bytes, path)
                    } else {
                        inspect_at(rfd, path, large_file_bytes, path)
                    }
                } else {
                    inspect_at(rfd, path, large_file_bytes, path)
                }
            } else {
                inspect_at(rfd, path, large_file_bytes, path)
            }
        } else {
            inspect_file_fallback(root_p, large_file_bytes, path)
        };
        #[cfg(not(unix))]
        let outcome = inspect_file_fallback(root_p, large_file_bytes, path);
        match outcome {
            FileOutcome::Missing => {}
            FileOutcome::Skipped(p) => {
                if anchored_pattern(p).is_some() {
                    skipped.push(p.to_owned());
                }
            }
            FileOutcome::SharedLarge(p, size) => {
                shared.insert(p.to_owned(), Value::String(format_mib(size)));
            }
            FileOutcome::Versioned(p, size) => {
                versioned.push(p.to_owned());
                versioned_bytes += size;
            }
        }
    }

    json!({
        "shared": shared,
        "skipped": skipped,
        "versioned": versioned,
        "versioned_bytes": versioned_bytes,
    })
}

fn atomic_write_bytes(path: &Path, payload: &[u8]) -> ProjectResult<()> {
    if let Ok(existing) = fs::read(path) {
        if existing == payload {
            return Ok(());
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| ProjectError::os(format!("missing parent for {}", path.display())))?;
    fs::create_dir_all(parent)
        .map_err(|e| ProjectError::os(format!("cannot create {}: {e}", parent.display())))?;
    let tmp = parent.join(format!(".tofu-write-{}", unique_suffix()));
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(payload)?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.map_err(|e| ProjectError::os(format!("atomic write {} failed: {e}", path.display())))
}

pub fn write_exclude(
    git_dir: &str,
    shared: &[String],
    skipped: &[String],
    artifact_prefix: &str,
    gitignore_pattern: &str,
    forbidden_parts: &[String],
    forbidden_roots: &[String],
) -> ProjectResult<()> {
    let path = Path::new(git_dir).join("info").join("exclude");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| ProjectError::os(format!("mkdir {}: {e}", parent.display())))?;
    }
    let current = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(ProjectError::os(format!("read exclude: {e}"))),
    };
    let bytes = managed_exclude_bytes(
        &current,
        shared,
        skipped,
        artifact_prefix,
        gitignore_pattern,
        forbidden_parts,
        forbidden_roots,
    );
    atomic_write_bytes(&path, &bytes)
}

pub(crate) fn managed_exclude_bytes(
    current: &[u8],
    shared: &[String],
    skipped: &[String],
    artifact_prefix: &str,
    gitignore_pattern: &str,
    forbidden_parts: &[String],
    forbidden_roots: &[String],
) -> Vec<u8> {
    let begin_b = SECTION_BEGIN.as_bytes();
    let end_b = SECTION_END.as_bytes();
    let mut kept: Vec<u8> = Vec::new();
    let mut inside = false;
    let mut start = 0usize;
    while start < current.len() {
        let end = match current[start..].iter().position(|&b| b == b'\n') {
            Some(pos) => start + pos + 1,
            None => current.len(),
        };
        let line = &current[start..end];
        let mut text = line;
        if text.ends_with(b"\n") {
            text = &text[..text.len() - 1];
        }
        if text.ends_with(b"\r") {
            text = &text[..text.len() - 1];
        }
        if text == begin_b {
            inside = true;
        } else if text == end_b {
            inside = false;
        } else if !inside {
            kept.extend_from_slice(line);
        }
        start = end;
    }
    if !kept.is_empty() && !kept.ends_with(b"\n") {
        kept.push(b'\n');
    }

    let mut lines: Vec<String> = Vec::new();
    lines.push(SECTION_BEGIN.to_owned());
    lines.push("# Never versioned: runtime, dependency and cache trees.".to_owned());
    lines.extend(runtime_patterns(
        artifact_prefix,
        gitignore_pattern,
        forbidden_parts,
        forbidden_roots,
    ));
    lines.push("# Shared with workers through links; never versioned.".to_owned());
    for s in shared {
        if let Some(pat) = anchored_pattern(s) {
            lines.push(pat);
        }
    }
    lines.push("# Unreadable or special files.".to_owned());
    for s in skipped {
        if let Some(pat) = anchored_pattern(s) {
            lines.push(pat);
        }
    }
    lines.push(SECTION_END.to_owned());

    for line in lines {
        kept.extend_from_slice(line.as_bytes());
        kept.push(b'\n');
    }
    kept
}

pub fn validate_manifest(data: &Value) -> bool {
    let Some(obj) = data.as_object() else {
        return false;
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1) {
        return false;
    }
    for key in ["shared", "skipped"] {
        let Some(arr) = obj.get(key).and_then(Value::as_array) else {
            return false;
        };
        if !arr.iter().all(safe_relative) {
            return false;
        }
    }
    if let Some(np) = obj.get("nestedProjects") {
        match np.as_str() {
            Some(s) if NESTED_PROJECT_DECISIONS.contains(&s) => {}
            _ => return false,
        }
    }
    if let Some(sf) = obj.get("sharedFolders") {
        let Some(arr) = sf.as_array() else {
            return false;
        };
        if !arr.iter().all(safe_relative) {
            return false;
        }
    }
    true
}

pub fn holds_managed_path(
    root: &str,
    directory: &str,
    known: &HashSet<String>,
    artifact_prefix: &str,
    forbidden_parts: &HashSet<String>,
    forbidden_roots: &HashSet<String>,
) -> bool {
    let root_p = Path::new(root);
    let mut stack: Vec<(PathBuf, String)> = vec![(root_p.join(directory), directory.to_owned())];
    while let Some((cur, rel)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            let path = format!("{rel}/{name}");
            if runtime_path(&path, artifact_prefix, forbidden_parts, forbidden_roots)
                || known.contains(&path)
            {
                return true;
            }
            if let Ok(ft) = item.file_type() {
                if ft.is_dir() && !ft.is_symlink() {
                    stack.push((item.path(), path));
                }
            }
        }
    }
    false
}

pub fn hidden_candidates(
    entries: &[String],
    known: &HashSet<String>,
    artifact_prefix: &str,
    forbidden_parts: &HashSet<String>,
    forbidden_roots: &HashSet<String>,
) -> Vec<String> {
    let unique: BTreeSet<String> = entries
        .iter()
        .map(|e| e.trim_end_matches('/').to_owned())
        .collect();
    unique
        .into_iter()
        .filter(|path| {
            safe_relative_str(path)
                && !runtime_path(path, artifact_prefix, forbidden_parts, forbidden_roots)
                && anchored_pattern(path).is_some()
                && !known.contains(path)
                && !ancestor_slices(path).any(|a| known.contains(a))
        })
        .collect()
}

pub fn hidden_finalize(
    root: &str,
    candidates: &[String],
    matched: &HashSet<String>,
    known: &HashSet<String>,
    artifact_prefix: &str,
    forbidden_parts: &HashSet<String>,
    forbidden_roots: &HashSet<String>,
) -> Map<String, Value> {
    let root_p = Path::new(root);
    let mut combined: Vec<String> = matched.iter().cloned().collect();
    for path in candidates {
        if matched.contains(path) {
            continue;
        }
        let full = root_p.join(path);
        let is_real_dir = fs::symlink_metadata(&full)
            .map(|m| (crate::fs_compat::meta_mode(&m) & 0o170000) == 0o040000)
            .unwrap_or(false);
        if is_real_dir
            && !holds_managed_path(
                root,
                path,
                known,
                artifact_prefix,
                forbidden_parts,
                forbidden_roots,
            )
        {
            combined.push(path.clone());
        }
    }
    let mut out = Map::new();
    for path in outermost(&combined) {
        out.insert(
            path,
            Value::String("ignored by an ignore file in the folder".to_owned()),
        );
    }
    out
}

pub fn ambiguous_payload(root: &str, projects: &[String]) -> Value {
    let mut groups: BTreeMap<String, u64> = BTreeMap::new();
    let proj_set: HashSet<&str> = projects.iter().map(String::as_str).collect();
    for p in projects {
        let top = p.split('/').next().unwrap_or(p).to_owned();
        *groups.entry(top).or_insert(0) += 1;
    }
    let listing = groups
        .iter()
        .map(|(name, &count)| {
            if proj_set.contains(name.as_str()) {
                format!("{name}/ (itself a project)")
            } else {
                format!("{name}/ ({} inside)", format_u64_commas(count))
            }
        })
        .collect::<Vec<_>>()
        .join("; ");
    let question = "Are these folders copies and reference data that workers only read, or part \
                    of this project that workers change?";
    let reason = format!(
        "{root} has no project manifest at its root (pyproject.toml, package.json and the like) \
         but holds {} other projects, folders with a manifest of their own: {listing}. \
         Tofu does not guess whether they belong to this project, so it prepared nothing and \
         created no worker.",
        format_u64_commas(projects.len() as u64)
    );
    let remedy = format!(
        "Ask the owner: {question} Recommended: copies and reference data; Tofu then shares them \
         in place, never versioned, and versions the rest of the folder. As part of the project \
         Tofu versions all of them. Tofu applies the answer when it prepares the folder; opening \
         one of these projects itself as the project also works."
    );
    let remedy_zh = "请向负责人确认：这些文件夹是工作者只读的副本和参考数据，还是本项目中工作者要修改的部分？\
                     推荐视为副本和参考数据：Tofu 会原地共享它们、不纳入版本，并把文件夹其余内容纳入版本；\
                     若属于本项目，Tofu 会把它们全部纳入版本。Tofu 在准备该文件夹时采用这个答复；\
                     也可以直接把其中某个项目文件夹作为项目打开。";
    let candidates: Map<String, Value> = groups
        .into_iter()
        .map(|(k, v)| (k, Value::from(v)))
        .collect();
    json!({
        "reason": reason,
        "remedy": remedy,
        "remedy_zh": remedy_zh,
        "code": "ambiguous_project_root",
        "details": {
            "candidates": candidates,
            "nestedProjects": projects.len(),
            "question": question,
            "options": NESTED_PROJECT_DECISIONS,
            "recommended": "shared",
            "prepareScript": PREPARE_SCRIPT,
            "sharedFoldersHint": "Whole run/reference folders can also be shared by name (--shared-folder work --shared-folder reference), instead of versioning their non-project artifacts.",
        }
    })
}

pub fn validate_shared_folders(root: &str, folders: &[String]) -> ProjectResult<Value> {
    let root_p = Path::new(root);
    let mut named: Vec<String> = Vec::new();
    for raw in folders {
        let relative = raw.trim_matches('/').replace('\\', "/");
        if !safe_relative_str(&relative) {
            return Err(ProjectError::value(format!(
                "shared folder must be a relative path inside the project: {raw:?}"
            )));
        }
        if !root_p.join(&relative).is_dir() {
            return Ok(json!({
                "ok": false,
                "reason": format!("The owner named {relative} as shared data, but it is not a directory in {root}."),
                "remedy": "Name only folders that exist in the project.",
                "remedy_zh": "请只填写项目中存在的文件夹。",
                "code": "shared_folder_missing",
            }));
        }
        named.push(relative);
    }
    Ok(json!({
        "ok": true,
        "folders": outermost(&named),
    }))
}

fn normalize_lex(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn realpath_best_effort(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let lex = normalize_lex(path);
    let mut cur = lex.as_path();
    let mut tail = Vec::new();
    loop {
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut r = canon;
            for part in tail.into_iter().rev() {
                r.push(part);
            }
            return r;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return lex,
        }
    }
}

pub fn link_shared_paths(
    canonical_root: &str,
    workspace: &str,
    shared: &[String],
    forbidden_roots: &[String],
) -> Value {
    let root = Path::new(canonical_root);
    let checkout = Path::new(workspace);
    let boundary = realpath_best_effort(checkout);
    let boundary_s = boundary.to_string_lossy().into_owned();
    let boundary_prefix = format!("{}/", boundary_s.trim_end_matches('/'));

    let mut sorted_roots = forbidden_roots.to_vec();
    sorted_roots.sort();

    let mut linked: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    for relative in shared.iter().chain(sorted_roots.iter()) {
        let source = root.join(relative);
        let dest = checkout.join(relative);
        if fs::symlink_metadata(&source).is_err() || fs::symlink_metadata(&dest).is_ok() {
            continue;
        }
        let mut anchor = match dest.parent() {
            Some(p) => p.to_path_buf(),
            None => continue,
        };
        while fs::symlink_metadata(&anchor).is_err() {
            match anchor.parent() {
                Some(p) if p != anchor => anchor = p.to_path_buf(),
                _ => break,
            }
        }
        let resolved = realpath_best_effort(&anchor);
        let resolved_s = resolved.to_string_lossy();
        if resolved_s != boundary_s && !resolved_s.starts_with(&boundary_prefix) {
            continue;
        }
        if let Some(parent) = dest.parent() {
            if let Err(err) = fs::create_dir_all(parent) {
                warnings.push(format!("{relative}: {err}"));
                continue;
            }
        }
        if let Err(err) = crate::fs_compat::symlink_auto(&source, &dest) {
            warnings.push(format!("{relative}: {err}"));
            continue;
        }
        linked.push(relative.clone());
    }
    json!({"linked": linked, "warnings": warnings})
}

pub fn excludes_file_text(paths: &[String], patterns: &[String]) -> Option<String> {
    let rules: Vec<&str> = patterns
        .iter()
        .map(String::as_str)
        .filter(|r| !r.is_empty() && !r.contains('\n') && !r.contains('\r'))
        .collect();
    if paths.is_empty() && rules.is_empty() {
        return None;
    }
    let mut out = String::new();
    for item in paths {
        if let Some(pat) = anchored_pattern(item) {
            out.push_str(&pat);
            out.push('\n');
        }
    }
    for rule in rules {
        out.push_str(rule);
        out.push('\n');
    }
    Some(out)
}

pub fn checkpoint_credential_patterns(
    head_paths: &[String],
    base_patterns: &[String],
    artifact_prefix: &str,
) -> Vec<String> {
    let mut patterns = base_patterns.to_vec();
    for path in head_paths {
        let parts: Vec<&str> = path.split('/').collect();
        let is_harness = parts.iter().any(|p| p.starts_with(artifact_prefix));
        if is_harness {
            continue;
        }
        let base = parts.last().copied().unwrap_or("");
        let is_cred = base == ".env" || base.starts_with(".env.");
        if is_cred {
            if let Some(anchored) = anchored_pattern(path) {
                patterns.push(format!("!{anchored}"));
            }
        }
    }
    patterns
}

pub fn mr_validate_repo_layout(
    root: &str,
    toplevel: &str,
    common: &str,
    has_staged_without_commits: bool,
) -> Value {
    if toplevel != root {
        return json!({
            "ok": false,
            "reason": format!(
                "Project root {root} is a subdirectory of the Git repository {toplevel}; Tofu \
                 prepares only whole folders and never changes an enclosing repository."
            ),
            "remedy": format!("Open {toplevel} as the project, or move this folder outside {toplevel}."),
            "remedy_zh": format!("\u{8bf7}\u{5c06} {toplevel} \u{4f5c}\u{4e3a}\u{9879}\u{76ee}\u{6253}\u{5f00}\u{ff0c}\u{6216}\u{628a}\u{8be5}\u{6587}\u{4ef6}\u{5939}\u{79fb}\u{5230} {toplevel} \u{4e4b}\u{5916}\u{3002}"),
            "code": "inside_other_repository",
        });
    }
    let git_dir = Path::new(root).join(".git");
    let common_path = Path::new(common);
    if common_path != git_dir {
        if common_path.file_name().and_then(|s| s.to_str()) == Some(".git") {
            let parent = common_path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            return json!({
                "ok": false,
                "reason": format!("Project root {root} is a linked Git worktree of {parent}."),
                "remedy": format!("Open {parent} as the project."),
                "remedy_zh": format!("\u{8bf7}\u{5c06} {parent} \u{4f5c}\u{4e3a}\u{9879}\u{76ee}\u{6253}\u{5f00}\u{3002}"),
                "code": "linked_worktree",
            });
        }
        return json!({
            "ok": false,
            "reason": format!("Project root {root} keeps its Git data outside the folder ({common})."),
            "remedy": "Open a folder that keeps its own Git data as the project.",
            "remedy_zh": "\u{8bf7}\u{5c06}\u{81ea}\u{5e26} Git \u{6570}\u{636e}\u{7684}\u{6587}\u{4ef6}\u{5939}\u{4f5c}\u{4e3a}\u{9879}\u{76ee}\u{6253}\u{5f00}\u{3002}",
            "code": "external_git_data",
        });
    }
    if has_staged_without_commits {
        return json!({
            "ok": false,
            "reason": format!(
                "The Git repository {root} has staged files but no commits; Tofu does not \
                 commit what someone else staged."
            ),
            "remedy": "Commit the staged files with your Git tool, or ask the person who staged them to, then delegate the work again.",
            "remedy_zh": "\u{8be5}\u{4ed3}\u{5e93}\u{5df2}\u{6709}\u{6682}\u{5b58}\u{7684}\u{6587}\u{4ef6}\u{4f46}\u{8fd8}\u{6ca1}\u{6709}\u{63d0}\u{4ea4}\u{ff1b}Tofu \u{4e0d}\u{4f1a}\u{66ff}\u{4ed6}\u{4eba}\u{63d0}\u{4ea4}\u{6682}\u{5b58}\u{5185}\u{5bb9}\u{3002}\u{8bf7}\u{5148}\u{63d0}\u{4ea4}\u{8fd9}\u{4e9b}\u{6682}\u{5b58}\u{6587}\u{4ef6}\u{ff0c}\u{7136}\u{540e}\u{91cd}\u{65b0}\u{59d4}\u{6d3e}\u{3002}",
            "code": "staged_without_commits",
        });
    }
    json!({"ok": true})
}

pub fn mr_build_manifest(
    shared: &[String],
    skipped: &[String],
    baseline: &str,
    large_file_bytes: i64,
    bulk_directory_files: i64,
    nested_projects: Option<&str>,
    shared_folders: &[String],
) -> Value {
    let mut data = Map::new();
    data.insert("version".into(), json!(1));
    data.insert("baseline".into(), json!(baseline));
    data.insert("shared".into(), json!(shared));
    data.insert("skipped".into(), json!(skipped));
    data.insert(
        "policy".into(),
        json!({
            "largeFileBytes": large_file_bytes,
            "bulkDirectoryFiles": bulk_directory_files,
        }),
    );
    if let Some(np) = nested_projects {
        data.insert("nestedProjects".into(), json!(np));
    }
    if !shared_folders.is_empty() {
        data.insert("sharedFolders".into(), json!(shared_folders));
    }
    Value::Object(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempdir_guard::TempDirGuard;

    #[test]
    fn path_classification_ancestors_outermost_and_credential_patterns() {
        assert_eq!(ancestors("a/b/c.rs"), vec!["a", "a/b"]);
        assert!(ancestors("root.rs").is_empty());

        let out = outermost(&[
            "data/sub/x".into(),
            "data".into(),
            "data-2/file".into(),
            "build/a".into(),
        ]);
        assert_eq!(out, vec!["build/a", "data", "data-2/file"]);

        assert_eq!(anchored_pattern("a/b"), Some("/a/b".into()));
        assert_eq!(anchored_pattern("a/*.rs "), Some("/a/\\*.rs\\ ".into()));
        assert_eq!(anchored_pattern("a\nb"), None);
        assert_eq!(anchored_pattern(""), None);
        assert!(source_file("src/lib.rs"));
        assert!(source_file("dir/Makefile"));
        assert!(!source_file("weights/model.bin"));

        assert!(safe_relative_str("a/b/c.txt"));
        assert!(!safe_relative_str(""));
        assert!(!safe_relative_str("/abs/path"));
        assert!(!safe_relative_str("a/../b"));
        assert!(!safe_relative_str("a/\0b"));

        let forbidden_parts: HashSet<String> = ["node_modules".into()].into_iter().collect();
        let forbidden_roots: HashSet<String> = ["logs".into()].into_iter().collect();
        assert!(runtime_path(
            "logs/app.log",
            ".tofu",
            &forbidden_parts,
            &forbidden_roots
        ));
        assert!(runtime_path(
            "web/node_modules/x",
            ".tofu",
            &forbidden_parts,
            &forbidden_roots
        ));
        assert!(runtime_path(
            "src/a.pyc",
            ".tofu",
            &forbidden_parts,
            &forbidden_roots
        ));
        assert!(!runtime_path(
            "src/main.rs",
            ".tofu",
            &forbidden_parts,
            &forbidden_roots
        ));

        let creds = checkpoint_credential_patterns(
            &[
                ".env".into(),
                "config/.env.local".into(),
                ".tofu-work/.env".into(),
                "README.md".into(),
            ],
            &["*.log".into()],
            ".tofu",
        );
        assert_eq!(creds, vec!["*.log", "!/.env", "!/config/.env.local"]);
    }

    #[test]
    fn manifest_repo_layout_exclude_and_shared_folder_validation_enforced() {
        let manifest = mr_build_manifest(
            &["datasets".into()],
            &["big.bin".into()],
            "deadbeef",
            10_000_000,
            500,
            Some("shared"),
            &["datasets".into()],
        );
        assert!(validate_manifest(&manifest));
        let mut bad_ver = manifest.clone();
        bad_ver["version"] = json!(2);
        assert!(!validate_manifest(&bad_ver));
        let mut bad_np = manifest.clone();
        bad_np["nestedProjects"] = json!("bogus");
        assert!(!validate_manifest(&bad_np));
        let mut bad_path = manifest;
        bad_path["shared"] = json!(["../escape"]);
        assert!(!validate_manifest(&bad_path));

        assert_eq!(
            mr_validate_repo_layout("/repo/sub", "/repo", "/repo/.git", false)["code"],
            "inside_other_repository"
        );
        assert_eq!(
            mr_validate_repo_layout("/wt", "/wt", "/main/.git", false)["code"],
            "linked_worktree"
        );
        assert_eq!(
            mr_validate_repo_layout("/repo", "/repo", "/external/gitdir", false)["code"],
            "external_git_data"
        );
        assert_eq!(
            mr_validate_repo_layout("/repo", "/repo", "/repo/.git", true)["code"],
            "staged_without_commits"
        );
        assert_eq!(
            mr_validate_repo_layout("/repo", "/repo", "/repo/.git", false)["ok"],
            true
        );

        // write_exclude replaces only the managed section and preserves user lines
        let dir = TempDirGuard::new("managed-repo-").unwrap();
        let git_dir = dir.path().join(".git");
        let exclude = git_dir.join("info/exclude");
        fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        fs::write(&exclude, "# user keep\n*.tmp\n").unwrap();
        write_exclude(
            git_dir.to_str().unwrap(),
            &["datasets".into()],
            &["big.bin".into()],
            ".tofu",
            ".tofu*",
            &["node_modules".into()],
            &["logs".into()],
        )
        .unwrap();
        let first = fs::read_to_string(&exclude).unwrap();
        assert!(first.contains("# user keep"));
        assert!(first.contains("/datasets"));
        assert!(first.contains("/big.bin"));
        // Updating replaces the generated section cleanly without duplicating markers
        write_exclude(
            git_dir.to_str().unwrap(),
            &["models".into()],
            &[],
            ".tofu",
            ".tofu*",
            &[],
            &[],
        )
        .unwrap();
        let second = fs::read_to_string(&exclude).unwrap();
        assert!(second.contains("# user keep"));
        assert!(!second.contains("/datasets"));
        assert!(second.contains("/models"));
        assert_eq!(second.matches(SECTION_BEGIN).count(), 1);

        // validate_shared_folders rejects traversal and accepts real subdirectories
        fs::create_dir_all(dir.path().join("shared_data")).unwrap();
        let ok_sf =
            validate_shared_folders(dir.path().to_str().unwrap(), &["shared_data".into()]).unwrap();
        assert_eq!(
            ok_sf,
            json!({"ok": true, "folders": ["shared_data"]}),
            "{ok_sf}"
        );
        let bad_sf = validate_shared_folders(dir.path().to_str().unwrap(), &["../outside".into()])
            .unwrap_err();
        assert!(
            matches!(bad_sf, ProjectError::Value(ref msg) if msg.contains("relative path inside the project")),
            "unexpected error for traversal shared folder: {bad_sf:?}"
        );
    }
}
