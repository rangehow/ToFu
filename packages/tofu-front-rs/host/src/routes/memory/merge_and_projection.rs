//! Frontmatter parsing, flat memory projection, secret scanning, serialization, and disk lookup helpers.

use super::*;

pub(crate) enum FrontmatterOutcome {
    Parsed(BTreeMap<String, Value>, String),
    Nested(BTreeMap<String, Value>, String),
}

impl FrontmatterOutcome {
    pub(crate) fn into_parts(self) -> (BTreeMap<String, Value>, String) {
        match self {
            Self::Parsed(meta, body) | Self::Nested(meta, body) => (meta, body),
        }
    }
}

pub(crate) fn parse_frontmatter(text: &str) -> FrontmatterOutcome {
    // Match `^---\s*\n(.*?)\n---\s*\n` (DOTALL).
    let Some(after_open) = text.strip_prefix("---") else {
        return FrontmatterOutcome::Parsed(BTreeMap::new(), text.to_owned());
    };
    let Some(first_nl) = after_open.find('\n') else {
        return FrontmatterOutcome::Parsed(BTreeMap::new(), text.to_owned());
    };
    if !after_open[..first_nl].trim().is_empty() {
        return FrontmatterOutcome::Parsed(BTreeMap::new(), text.to_owned());
    }
    let rest = &after_open[first_nl + 1..];
    let mut fm_end = None;
    let mut body_start = None;
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let stripped = line.trim_end_matches('\n').trim_end_matches('\r');
        if let Some(after_dashes) = stripped.strip_prefix("---") {
            if after_dashes.trim().is_empty() && line.ends_with('\n') {
                fm_end = Some(offset);
                body_start = Some(offset + line.len());
                break;
            }
        }
        offset += line.len();
    }
    let (Some(fm_end), Some(body_start)) = (fm_end, body_start) else {
        return FrontmatterOutcome::Parsed(BTreeMap::new(), text.to_owned());
    };
    let fm_text = rest[..fm_end].trim_end_matches('\n');
    let body = rest[body_start..].to_owned();

    let raw_lines: Vec<&str> = fm_text.split('\n').collect();
    let mut meta: BTreeMap<String, Value> = BTreeMap::new();
    let mut i = 0usize;
    while i < raw_lines.len() {
        let raw = raw_lines[i];
        let stripped = raw.trim();
        if stripped.is_empty() || stripped.starts_with('#') || !raw.contains(':') {
            i += 1;
            continue;
        }
        if raw.starts_with(' ') {
            i += 1;
            continue;
        }
        let Some((k, v)) = raw.split_once(':') else {
            i += 1;
            continue;
        };
        let key = k.trim();
        let val = v.trim();

        // Case A: folded / literal scalar (`>` or `|`).
        if val == ">" || val == "|" {
            let mut buf = Vec::new();
            let mut j = i + 1;
            while j < raw_lines.len() {
                let nxt = raw_lines[j];
                if nxt.trim().is_empty() {
                    j += 1;
                    continue;
                }
                if !nxt.starts_with(' ') && !nxt.starts_with('\t') {
                    break;
                }
                buf.push(nxt.trim());
                j += 1;
            }
            let joined = if val == ">" {
                buf.join(" ")
            } else {
                buf.join("\n")
            };
            meta.insert(key.to_owned(), Value::String(joined));
            i = j;
            continue;
        }

        // Nested YAML uses the package metadata parser.
        if val.is_empty() {
            let mut has_indented = false;
            let mut j = i + 1;
            while j < raw_lines.len() {
                let nxt = raw_lines[j];
                if !nxt.trim().is_empty() && !nxt.starts_with(' ') && !nxt.starts_with('\t') {
                    break;
                }
                if !nxt.trim().is_empty() {
                    has_indented = true;
                }
                j += 1;
            }
            if has_indented {
                let (meta, body) = tofu_memory::frontmatter::parse_frontmatter(text);
                return FrontmatterOutcome::Nested(meta.into_iter().collect(), body);
            }
            meta.insert(key.to_owned(), Value::String(String::new()));
            i = j;
            continue;
        }

        // Case B: JSON object (single- or multi-line).
        if val.starts_with('{') {
            let mut buf = vec![val.to_owned()];
            let mut depth = brace_delta(val);
            let mut j = i + 1;
            while depth > 0 && j < raw_lines.len() {
                let nxt = raw_lines[j].trim();
                buf.push(nxt.to_owned());
                depth += brace_delta(nxt);
                j += 1;
            }
            let joined = buf.join(" ");
            match serde_json::from_str::<Value>(&joined) {
                Ok(parsed) => {
                    meta.insert(key.to_owned(), parsed);
                }
                Err(_) => {
                    meta.insert(key.to_owned(), Value::String(joined));
                }
            }
            i = j;
            continue;
        }

        // Case C: scalar / list / boolean.
        let lower = val.to_ascii_lowercase();
        if lower == "true" || lower == "yes" {
            meta.insert(key.to_owned(), Value::Bool(true));
        } else if lower == "false" || lower == "no" {
            meta.insert(key.to_owned(), Value::Bool(false));
        } else if val.starts_with('[') && val.ends_with(']') {
            let inner = &val[1..val.len() - 1];
            let items: Vec<Value> = inner
                .split(',')
                .map(|part| part.trim().trim_matches(|c| c == '"' || c == '\''))
                .filter(|part| !part.is_empty())
                .map(|part| Value::String(part.to_owned()))
                .collect();
            meta.insert(key.to_owned(), Value::Array(items));
        } else if matches!(key, "tags" | "keywords") && val.contains(',') {
            let items: Vec<Value> = val
                .split(',')
                .map(|part| part.trim().trim_matches(|c| c == '"' || c == '\''))
                .filter(|part| !part.is_empty())
                .map(|part| Value::String(part.to_owned()))
                .collect();
            meta.insert(key.to_owned(), Value::Array(items));
        } else if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            meta.insert(
                key.to_owned(),
                Value::String(val[1..val.len() - 1].to_owned()),
            );
        } else {
            meta.insert(key.to_owned(), Value::String(val.to_owned()));
        }
        i += 1;
    }

    FrontmatterOutcome::Parsed(meta, body)
}

fn brace_delta(line: &str) -> isize {
    let opens = line.bytes().filter(|b| *b == b'{').count() as isize;
    let closes = line.bytes().filter(|b| *b == b'}').count() as isize;
    opens - closes
}

pub(crate) fn coerce_str_list(val: Option<&Value>) -> Vec<String> {
    match val {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) if s.is_empty() => Vec::new(),
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::Null => None,
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::String(_) => None,
                Value::Bool(true) => Some("True".to_owned()),
                Value::Bool(false) => None,
                Value::Number(n) if n.as_f64() != Some(0.0) => Some(n.to_string()),
                _ => None,
            })
            .collect(),
        Some(Value::Bool(true)) => vec!["True".to_owned()],
        Some(Value::Bool(false)) => Vec::new(),
        Some(Value::Number(n)) => vec![n.to_string()],
        Some(other) => vec![other.to_string()],
    }
}

pub(crate) fn value_as_py_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    }
}

pub(crate) fn py_title_case(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_cased = false;
    for ch in raw.chars() {
        if ch.is_alphabetic() {
            if prev_cased {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            } else {
                for uc in ch.to_uppercase() {
                    out.push(uc);
                }
            }
            prev_cased = true;
        } else {
            out.push(ch);
            prev_cased = false;
        }
    }
    out
}

pub(crate) fn which_binary(binary: &str) -> bool {
    if binary.is_empty() {
        return false;
    }
    let path = Path::new(binary);
    if path.components().count() > 1 {
        return is_executable_file(path);
    }
    let Some(path_env) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub(super) enum FlatFileOutcome {
    Ok {
        record: Value,
        retained_frontmatter: BTreeMap<String, Value>,
        unrecognized_nested_frontmatter: bool,
    },
    Skip,
}

pub(super) fn read_flat_memory_file(
    filepath: &Path,
    scope: &str,
    include_body: bool,
    include_filepath: bool,
) -> FlatFileOutcome {
    let Ok(link_meta) = std::fs::symlink_metadata(filepath) else {
        return FlatFileOutcome::Skip;
    };
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        return FlatFileOutcome::Skip;
    }
    let Ok(text) = std::fs::read_to_string(filepath) else {
        return FlatFileOutcome::Skip;
    };
    project_flat_memory_file(&text, filepath, scope, include_body, include_filepath)
}

pub(super) fn memory_source_revision_matches(expected: &Metadata, current: &Metadata) -> bool {
    let (Ok(expected_modified), Ok(current_modified)) = (expected.modified(), current.modified())
    else {
        return false;
    };
    if !current.is_file()
        || expected.len() != current.len()
        || expected_modified != current_modified
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        expected.dev() == current.dev()
            && expected.ino() == current.ino()
            && expected.ctime() == current.ctime()
            && expected.ctime_nsec() == current.ctime_nsec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return expected.creation_time() == current.creation_time();
    }
    #[cfg(not(any(unix, windows)))]
    true
}

pub(super) fn flat_memory_revision_is_current(path: &Path, revision: &Metadata) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|current| memory_source_revision_matches(revision, &current))
}

#[derive(Debug)]
pub(super) enum VersionedMemoryReadError {
    Unavailable,
    Changed,
}

pub(super) fn read_versioned_flat_memory_file(
    filepath: &Path,
    scope: &str,
) -> Result<(FlatFileOutcome, Metadata), VersionedMemoryReadError> {
    use VersionedMemoryReadError::{Changed, Unavailable};
    let entry = std::fs::symlink_metadata(filepath).map_err(|_| Unavailable)?;
    if !entry.is_file() {
        return Err(Unavailable);
    }
    #[cfg(unix)]
    let mut file = {
        use rustix::fs::{open, Mode, OFlags};
        File::from(
            open(
                filepath,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| Unavailable)?,
        )
    };
    #[cfg(not(unix))]
    let mut file = File::open(filepath).map_err(|_| Unavailable)?;
    let revision = file.metadata().map_err(|_| Unavailable)?;
    if !memory_source_revision_matches(&entry, &revision) {
        return Err(Changed);
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|_| Unavailable)?;
    if text.len() as u64 != revision.len() || !flat_memory_revision_is_current(filepath, &revision)
    {
        return Err(Changed);
    }
    Ok((
        project_flat_memory_file(&text, filepath, scope, true, false),
        revision,
    ))
}

pub(super) fn project_flat_memory_file(
    text: &str,
    filepath: &Path,
    scope: &str,
    include_body: bool,
    include_filepath: bool,
) -> FlatFileOutcome {
    if !include_body && text.starts_with("---") {
        // Mirror `_read_memory_source(..., include_body=False)` frontmatter bound.
        if text.chars().count() > MEMORY_FRONTMATTER_READ_MAX_CHARS {
            let prefix: String = text
                .chars()
                .take(MEMORY_FRONTMATTER_READ_MAX_CHARS)
                .collect();
            if !prefix[3..].contains("\n---") {
                return FlatFileOutcome::Skip;
            }
        }
    }
    let parsed = parse_frontmatter(text);
    let nested_frontmatter = matches!(&parsed, FrontmatterOutcome::Nested(..));
    let (mut meta, body) = parsed.into_parts();

    let memory_id = filepath
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_owned();
    let default_name = py_title_case(&memory_id.replace(['_', '-'], " "));
    let name = match meta.get("name") {
        Some(v) if !value_as_py_str(Some(v)).is_empty() => value_as_py_str(Some(v)),
        _ => default_name,
    };

    let md_block = meta
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|md| {
            md.get("openclaw")
                .or_else(|| md.get("clawdbot"))
                .and_then(Value::as_object)
        });
    let requires = md_block
        .and_then(|b| b.get("requires"))
        .and_then(Value::as_object);
    let pkg_bins = coerce_str_list(requires.and_then(|r| r.get("bins")));
    let pkg_any_bins = coerce_str_list(requires.and_then(|r| r.get("anyBins")));
    let pkg_env = coerce_str_list(requires.and_then(|r| r.get("env")));
    let pkg_tools = coerce_str_list(requires.and_then(|r| r.get("tools")));
    let pkg_os = coerce_str_list(md_block.and_then(|b| b.get("os")));
    let pkg_homepage = md_block
        .and_then(|b| b.get("homepage"))
        .or_else(|| meta.get("homepage"))
        .map(|v| value_as_py_str(Some(v)))
        .unwrap_or_default();
    let pkg_always = md_block
        .and_then(|b| b.get("always"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pkg_primary_env = md_block
        .and_then(|b| b.get("primaryEnv"))
        .map(|v| value_as_py_str(Some(v)))
        .unwrap_or_default();
    let pkg_install_specs = md_block
        .and_then(|b| b.get("install"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let legacy_bins = coerce_str_list(meta.get("requires_bins"));
    let legacy_env = coerce_str_list(meta.get("requires_env"));
    let legacy_tools = coerce_str_list(meta.get("requires_tools"));

    let requires_bins = if !legacy_bins.is_empty() {
        legacy_bins
    } else {
        pkg_bins
    };
    let requires_env = if !legacy_env.is_empty() {
        legacy_env
    } else {
        pkg_env
    };
    let requires_tools = if !legacy_tools.is_empty() {
        legacy_tools
    } else {
        pkg_tools
    };

    let allow_implicit = meta
        .get("allow_implicit_invocation")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let enabled = meta.get("enabled").cloned().unwrap_or(Value::Bool(true));

    // Lifecycle fields (`_lifecycle_from_meta`).
    let status_raw = value_as_py_str(meta.get("status"));
    let status = if status_raw.trim().is_empty() {
        "active".to_owned()
    } else {
        status_raw.trim().to_owned()
    };
    let status_reason = value_as_py_str(meta.get("status_reason"));
    let scalar_map = |val: Option<&Value>| -> Map<String, Value> {
        let Some(obj) = val.and_then(Value::as_object) else {
            return Map::new();
        };
        let mut out = Map::new();
        for (k, v) in obj {
            if matches!(
                v,
                Value::Null | Value::String(_) | Value::Number(_) | Value::Bool(_)
            ) {
                out.insert(k.clone(), v.clone());
            }
        }
        out
    };
    let superseded_by = scalar_map(meta.get("superseded_by"));
    let provenance = scalar_map(meta.get("provenance"));
    let sensitive = meta.get("sensitive") == Some(&Value::Bool(true));
    let recurrences: Map<String, Value> = meta
        .get("recurrences")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| (k.clone(), Value::String(value_as_py_str(Some(v)))))
                .collect()
        })
        .unwrap_or_default();

    // Eligibility check (`_check_memory_eligible`).
    let mut reasons: Vec<String> = Vec::new();
    if !pkg_always {
        for bin in &requires_bins {
            if !which_binary(bin) {
                reasons.push(format!("binary `{bin}` not found on PATH"));
            }
        }
        if !pkg_any_bins.is_empty() && !pkg_any_bins.iter().any(|bin| which_binary(bin)) {
            reasons.push(format!(
                "none of `{}` found on PATH",
                pkg_any_bins.join("`/`")
            ));
        }
        for var in &requires_env {
            let present = std::env::var(var).is_ok_and(|v| !v.is_empty());
            if !present {
                reasons.push(format!("env var `{var}` not set"));
            }
        }
        if !pkg_os.is_empty() {
            let cur_os = std::env::consts::OS;
            let py_os = if cur_os == "macos" {
                "darwin"
            } else if cur_os == "windows" {
                "win32"
            } else {
                cur_os
            };
            if !pkg_os.iter().any(|o| o == py_os) {
                reasons.push(format!(
                    "requires OS {} (current: {py_os})",
                    pkg_os.join("/")
                ));
            }
        }
    }
    let eligible = reasons.is_empty();

    let mut record = Map::new();
    record.insert("id".to_owned(), Value::String(memory_id));
    record.insert("name".to_owned(), Value::String(name));
    record.insert(
        "description".to_owned(),
        Value::String(value_as_py_str(meta.get("description"))),
    );
    record.insert(
        "trigger".to_owned(),
        Value::String(value_as_py_str(meta.get("trigger"))),
    );
    record.insert("enabled".to_owned(), enabled);
    record.insert(
        "tags".to_owned(),
        Value::Array(
            coerce_str_list(meta.get("tags"))
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    record.insert(
        "requires_bins".to_owned(),
        Value::Array(requires_bins.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_any_bins".to_owned(),
        Value::Array(pkg_any_bins.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_env".to_owned(),
        Value::Array(requires_env.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_tools".to_owned(),
        Value::Array(requires_tools.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "requires_os".to_owned(),
        Value::Array(pkg_os.into_iter().map(Value::String).collect()),
    );
    record.insert(
        "allow_implicit_invocation".to_owned(),
        Value::Bool(allow_implicit),
    );
    record.insert("always".to_owned(), Value::Bool(pkg_always));
    record.insert("homepage".to_owned(), Value::String(pkg_homepage));
    record.insert("primary_env".to_owned(), Value::String(pkg_primary_env));
    record.insert("install_specs".to_owned(), Value::Array(pkg_install_specs));
    record.insert(
        "created".to_owned(),
        meta.get("created")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    record.insert(
        "updated".to_owned(),
        meta.get("updated")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    record.insert("scope".to_owned(), Value::String(scope.to_owned()));
    if include_filepath {
        record.insert(
            "filepath".to_owned(),
            Value::String(filepath.to_string_lossy().into_owned()),
        );
    }
    if include_body {
        record.insert("body".to_owned(), Value::String(body.trim().to_owned()));
    }
    record.insert("is_package".to_owned(), Value::Bool(false));
    record.insert("package_dir".to_owned(), Value::String(String::new()));
    record.insert("catalog_id".to_owned(), Value::String(String::new()));
    record.insert("source_revision".to_owned(), Value::String(String::new()));
    record.insert("source_registry".to_owned(), Value::String(String::new()));
    record.insert("source_url".to_owned(), Value::String(String::new()));
    record.insert("content_sha256".to_owned(), Value::String(String::new()));
    record.insert("status".to_owned(), Value::String(status));
    record.insert("status_reason".to_owned(), Value::String(status_reason));
    record.insert("superseded_by".to_owned(), Value::Object(superseded_by));
    record.insert("provenance".to_owned(), Value::Object(provenance));
    record.insert("sensitive".to_owned(), Value::Bool(sensitive));
    record.insert("recurrences".to_owned(), Value::Object(recurrences));
    record.insert("eligible".to_owned(), Value::Bool(eligible));
    record.insert(
        "ineligible_reasons".to_owned(),
        Value::Array(reasons.into_iter().map(Value::String).collect()),
    );
    let unrecognized_nested_frontmatter = nested_frontmatter
        && (meta.is_empty()
            || meta.get("metadata").is_some_and(|value| !value.is_object())
            || meta.keys().any(|key| {
                !UPDATABLE_KEYS.contains(&key.as_str())
                    && !matches!(
                        key.as_str(),
                        "metadata"
                            | "allow_implicit_invocation"
                            | "requires_tools"
                            | "homepage"
                            | "created"
                            | "updated"
                            | "provenance"
                            | "recurrences"
                    )
            }));
    FlatFileOutcome::Ok {
        record: sort_json_value(&Value::Object(record)),
        retained_frontmatter: [
            "metadata",
            "allow_implicit_invocation",
            "requires_tools",
            "homepage",
        ]
        .into_iter()
        .filter_map(|key| meta.remove(key).map(|value| (key.to_owned(), value)))
        .collect(),
        unrecognized_nested_frontmatter,
    }
}

fn collect_package_ids(dir: &Path, seen_ids: &mut HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    for name in names {
        let p = dir.join(&name);
        if p.is_dir() && p.join("SKILL.md").is_file() {
            seen_ids.insert(name);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FlatFileStamp {
    exists: bool,
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

impl FlatFileStamp {
    fn of(path: &Path) -> Self {
        match std::fs::metadata(path) {
            Ok(meta) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    Self {
                        exists: true,
                        dev: meta.dev(),
                        ino: meta.ino(),
                        len: meta.len(),
                        mtime_sec: meta.mtime(),
                        mtime_nsec: meta.mtime_nsec(),
                    }
                }
                #[cfg(not(unix))]
                {
                    let (mtime_sec, mtime_nsec) = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| (d.as_secs() as i64, d.subsec_nanos() as i64))
                        .unwrap_or((0, 0));
                    Self {
                        exists: true,
                        dev: 0,
                        ino: 0,
                        len: meta.len(),
                        mtime_sec,
                        mtime_nsec,
                    }
                }
            }
            Err(_) => Self {
                exists: false,
                dev: 0,
                ino: 0,
                len: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FlatMemoryScanCacheKey {
    data_dir: PathBuf,
    project_path: PathBuf,
    scope_filter: String,
    summary: bool,
    include_filepath: bool,
}

#[derive(Clone)]
struct FlatMemoryScanCacheEntry {
    watched: Vec<(PathBuf, FlatFileStamp)>,
    memories: Vec<Value>,
}

fn flat_memory_scan_cache(
) -> &'static Mutex<HashMap<FlatMemoryScanCacheKey, FlatMemoryScanCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<FlatMemoryScanCacheKey, FlatMemoryScanCacheEntry>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn scan_flat_memories(
    data_dir: &Path,
    project_path: &Path,
    scope_filter: &str,
    summary: bool,
    include_filepath: bool,
) -> Option<Vec<Value>> {
    let cache_key = FlatMemoryScanCacheKey {
        data_dir: data_dir.to_path_buf(),
        project_path: project_path.to_path_buf(),
        scope_filter: scope_filter.to_owned(),
        summary,
        include_filepath,
    };
    if let Some(cached) = {
        let guard = flat_memory_scan_cache()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.get(&cache_key).cloned()
    } {
        if cached
            .watched
            .iter()
            .all(|(path, expected)| FlatFileStamp::of(path) == *expected)
        {
            return Some(cached.memories);
        }
    }

    run_storage_migrations(data_dir, project_path);
    let mut watched: Vec<(PathBuf, FlatFileStamp)> = Vec::new();
    let global_skills_dir = data_dir.join("skills").join("global");
    watched.push((
        global_skills_dir.clone(),
        FlatFileStamp::of(&global_skills_dir),
    ));

    let mut seen_ids: HashSet<String> = HashSet::new();
    // Precedence 1: server global skills packages claim their IDs first.
    collect_package_ids(&global_skills_dir, &mut seen_ids);

    let mut memories: Vec<Value> = Vec::new();
    let dirs: [(PathBuf, &str); 2] = [
        (data_dir.join("memories").join("global"), "global"),
        (project_path.join(".tofu").join("memories"), "project"),
    ];
    for (dir, store_scope) in dirs {
        watched.push((dir.clone(), FlatFileStamp::of(&dir)));
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort();
        for name in names {
            if !name.ends_with(".md") {
                continue;
            }
            let filepath = dir.join(&name);
            watched.push((filepath.clone(), FlatFileStamp::of(&filepath)));
            let id = name.trim_end_matches(".md");
            if seen_ids.contains(id) {
                continue;
            }
            match read_flat_memory_file(&filepath, store_scope, !summary, include_filepath) {
                FlatFileOutcome::Ok { record: mem, .. } => {
                    seen_ids.insert(id.to_owned());
                    let keep = match scope_filter {
                        "global" => store_scope == "global",
                        "project" => store_scope == "project",
                        _ => true,
                    };
                    if keep {
                        memories.push(mem);
                    }
                }
                FlatFileOutcome::Skip => {}
            }
        }
    }
    flat_memory_scan_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(
            cache_key,
            FlatMemoryScanCacheEntry {
                watched,
                memories: memories.clone(),
            },
        );
    Some(memories)
}

/// Load active, enabled flat memories (with bodies) for BM25 search routes
/// (`routes/agents.rs` and `GET /api/v4/owner-memory`). Returns `None` to fall
/// through when legacy migration is pending.
pub(crate) fn load_eligible_flat_memories(
    routes: &NativeRoutes,
    project_override: Option<&Path>,
) -> Option<Vec<Map<String, Value>>> {
    let data_dir = routes.data_dir();
    let project_path = project_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| routes.project_root());
    let rows = scan_flat_memories(&data_dir, &project_path, "all", false, true)?;
    let eligible = rows
        .into_iter()
        .filter_map(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .filter(|m| {
            m.get("enabled").and_then(Value::as_bool).unwrap_or(true)
                && m.get("status").and_then(Value::as_str).unwrap_or("active") == "active"
        })
        .collect();
    Some(eligible)
}

pub(crate) fn utc_iso_secs_now() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let dt = civil_from_unix_secs(dur.as_secs() as i64, 0);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second
    )
}

pub(crate) fn utc_iso_micros_now() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let dt = civil_from_unix_secs(dur.as_secs() as i64, dur.subsec_micros());
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
        dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second, dt.microsecond
    )
}

pub(crate) fn write_text_file_atomic(
    path: &Path,
    content: &str,
    mode_0600: bool,
) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    stage_memory_write(parent, content, mode_0600)?
        .persist(path)
        .map_err(|error| error.error)?;
    Ok(())
}

pub(super) fn stage_memory_write(
    dirpath: &Path,
    content: &str,
    mode_0600: bool,
) -> std::io::Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".memory-").suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if mode_0600 { 0o600 } else { 0o666 };
        builder.permissions(std::fs::Permissions::from_mode(mode));
    }
    let mut file = builder.tempfile_in(dirpath)?;
    #[cfg(unix)]
    if mode_0600 {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(content.as_bytes())?;
    file.as_file().sync_all()?;
    Ok(file)
}

pub(super) fn replace_flat_memory_if_current(
    path: &Path,
    revision: &Metadata,
    content: &str,
) -> std::io::Result<bool> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let staged = stage_memory_write(parent, content, false)?;
    persist_flat_memory_if_current(path, revision, staged)
}

pub(super) fn persist_flat_memory_if_current(
    path: &Path,
    revision: &Metadata,
    staged: tempfile::NamedTempFile,
) -> std::io::Result<bool> {
    if !flat_memory_revision_is_current(path, revision) {
        return Ok(false);
    }
    staged.persist(path).map_err(|error| error.error)?;
    Ok(true)
}

pub(super) fn memory_revision_conflict(
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    crate::routes::v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "memory_revision_conflict",
        "Memory changed while the request was processing. Reload it and retry.",
        path,
        request_id,
    )
}

pub(in crate::routes) fn memory_fs_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub(super) fn invalidate_memory_listing_snapshot(data_dir: &Path, directory: &Path, scope: &str) {
    flat_memory_scan_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    let canonical = std::fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    let material = format!("{}\0{}", canonical.to_string_lossy(), scope);
    let stem = &sha256_hex(material.as_bytes())[..32];
    let snap = data_dir
        .join("cache")
        .join("memory-listing")
        .join(format!("{stem}.json"));
    let _ = std::fs::remove_file(snap);
}

pub(super) fn format_commas(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        let rem = s.len() - idx;
        if idx > 0 && rem % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub(super) fn py_repr_str(value: &str) -> String {
    let use_double = value.contains('\'') && !value.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(value.len() + 2);
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub(super) fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

pub(super) fn json_is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn is_bearer_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

fn is_secret_key_name(lower: &str) -> bool {
    matches!(
        lower,
        "access_token"
            | "access-token"
            | "accesstoken"
            | "refresh_token"
            | "refresh-token"
            | "refreshtoken"
            | "authorization"
            | "password"
            | "passwd"
            | "secret"
            | "cookie"
            | "credential"
            | "session_id"
            | "session-id"
            | "sessionid"
            | "sso_id"
            | "sso-id"
            | "ssoid"
            | "ticket"
            | "api_key"
            | "api-key"
            | "apikey"
    ) || (lower.ends_with("token") && lower.len() <= 69)
}

fn scan_text_secret_shapes(text: &str) -> Vec<(String, usize)> {
    let bytes = text.as_bytes();
    let mut raw: Vec<(String, usize)> = Vec::new();

    // Pattern 1: `(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}`
    let mut i = 0usize;
    while i + 6 < bytes.len() {
        if bytes[i..i + 6].eq_ignore_ascii_case(b"bearer") {
            let word_start_ok =
                i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if word_start_ok {
                let mut j = i + 6;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j > i + 6 {
                    let tok_start = j;
                    while j < bytes.len() && is_bearer_token_byte(bytes[j]) {
                        j += 1;
                    }
                    if j - tok_start >= 8 {
                        raw.push(("bearer".to_owned(), i));
                        i = j;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }

    // Pattern 2: `(?ix)(["']?<secret-key>["']?\s*[:=]\s*["']?)([^"'\s,;}]+)`
    let mut k = 0usize;
    while k < bytes.len() {
        if bytes[k] == b':' || bytes[k] == b'=' {
            // Check RHS has at least one non-delimiter value char.
            let mut r = k + 1;
            while r < bytes.len() && bytes[r].is_ascii_whitespace() {
                r += 1;
            }
            if r < bytes.len() && (bytes[r] == b'"' || bytes[r] == b'\'') {
                r += 1;
            }
            let rhs_ok = r < bytes.len()
                && !bytes[r].is_ascii_whitespace()
                && !matches!(bytes[r], b'"' | b'\'' | b',' | b';' | b'}');
            if rhs_ok {
                // Walk left across optional whitespace and closing quote.
                let mut l = k;
                while l > 0 && bytes[l - 1].is_ascii_whitespace() {
                    l -= 1;
                }
                if l > 0 && (bytes[l - 1] == b'"' || bytes[l - 1] == b'\'') {
                    l -= 1;
                }
                let key_end = l;
                while l > 0
                    && (bytes[l - 1].is_ascii_alphanumeric()
                        || bytes[l - 1] == b'_'
                        || bytes[l - 1] == b'-')
                {
                    l -= 1;
                }
                if l < key_end {
                    let candidate = text[l..key_end].to_ascii_lowercase();
                    // Check exact key or suffix match (up to 64 prefix chars + "token").
                    let mut matched_key: Option<(String, usize)> = None;
                    if is_secret_key_name(&candidate) {
                        let start = if l > 0 && (bytes[l - 1] == b'"' || bytes[l - 1] == b'\'') {
                            l - 1
                        } else {
                            l
                        };
                        matched_key = Some((candidate, start));
                    } else if candidate.ends_with("token") {
                        let keep = candidate.len().min(69);
                        let sub_start = key_end - keep;
                        let sub = &candidate[candidate.len() - keep..];
                        if is_secret_key_name(sub) {
                            matched_key = Some((sub.to_owned(), sub_start));
                        }
                    } else {
                        for exact in [
                            "access_token",
                            "access-token",
                            "accesstoken",
                            "refresh_token",
                            "refresh-token",
                            "refreshtoken",
                            "authorization",
                            "password",
                            "passwd",
                            "secret",
                            "cookie",
                            "credential",
                            "session_id",
                            "session-id",
                            "sessionid",
                            "sso_id",
                            "sso-id",
                            "ssoid",
                            "ticket",
                            "api_key",
                            "api-key",
                            "apikey",
                        ] {
                            if candidate.ends_with(exact) {
                                matched_key = Some((exact.to_owned(), key_end - exact.len()));
                                break;
                            }
                        }
                    }
                    if let Some((key_name, match_start)) = matched_key {
                        raw.push((key_name, match_start));
                    }
                }
            }
        }
        k += 1;
    }

    raw.sort_by_key(|(_, byte_offset)| *byte_offset);
    raw
}

/// Mirror `packages/tofu-memory/src/redact.rs:secret_findings`.
pub(crate) fn secret_findings(fields: &Map<String, Value>) -> Vec<String> {
    let mut findings: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (field, value) in fields {
        let texts: Vec<&str> = match value {
            Value::String(s) => vec![s.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for text in texts {
            for (key, byte_offset) in scan_text_secret_shapes(text) {
                let line = text[..byte_offset].bytes().filter(|&b| b == b'\n').count() + 1;
                let label = format!("{field}: {key} (line {line})");
                if seen.insert(label.clone()) {
                    findings.push(label);
                }
            }
        }
    }
    findings
}

/// Mirror `packages/tofu-memory/src/redact.rs:refusal_message`.
pub(crate) fn secret_refusal_message(findings: &[String]) -> String {
    format!(
        "Refused: memory text must not contain credentials, and these look like \
         key/value credentials: {}. Remove the value and name where it lives instead, \
         for example \"the API key is the credential vault entry github_token\"; \
         a placeholder in key: value form is refused too.",
        findings.join("; ")
    )
}

fn write_py_json(value: &Value, sort_keys: bool, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_string(s) {
                out.push_str(&encoded);
            } else {
                out.push_str("\"\"");
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_py_json(item, sort_keys, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            if sort_keys {
                keys.sort_unstable();
            }
            for (idx, key) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                if let Ok(encoded) = serde_json::to_string(key) {
                    out.push_str(&encoded);
                }
                out.push_str(": ");
                write_py_json(&map[key], sort_keys, out);
            }
            out.push('}');
        }
    }
}

fn json_object_line(value: &Map<String, Value>) -> String {
    let mut parts = Vec::with_capacity(value.len());
    for (key, item) in value {
        let key_json = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned());
        let mut item_json = String::new();
        write_py_json(item, false, &mut item_json);
        let escaped = item_json.replace('{', "\\u007b").replace('}', "\\u007d");
        parts.push(format!("{key_json}: {escaped}"));
    }
    format!("{{{}}}", parts.join(", "))
}

fn is_active_lesson_map(mem: &Map<String, Value>) -> bool {
    match mem.get("status") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty() || s == "active",
        _ => false,
    }
}

pub(super) fn serialize_memory_markdown(
    mem: &Map<String, Value>,
    retained_frontmatter: Option<&BTreeMap<String, Value>>,
) -> (String, String) {
    let stamp = utc_iso_secs_now();
    let mut lines: Vec<String> = Vec::with_capacity(16);
    lines.push("---".to_owned());

    let push_entry = |lines: &mut Vec<String>, key: &str, val: &Value| match val {
        Value::Bool(b) => lines.push(format!("{key}: {}", if *b { "true" } else { "false" })),
        Value::Object(obj) => lines.push(format!("{key}: {}", json_object_line(obj))),
        Value::Array(arr) => {
            let inner: Vec<String> = arr.iter().map(|v| value_as_py_str(Some(v))).collect();
            lines.push(format!("{key}: [{}]", inner.join(", ")));
        }
        other => lines.push(format!("{key}: {}", value_as_py_str(Some(other)))),
    };

    push_entry(
        &mut lines,
        "name",
        mem.get("name")
            .unwrap_or(&Value::String("Untitled Memory".to_owned())),
    );
    push_entry(
        &mut lines,
        "description",
        mem.get("description")
            .unwrap_or(&Value::String(String::new())),
    );
    push_entry(
        &mut lines,
        "enabled",
        mem.get("enabled").unwrap_or(&Value::Bool(true)),
    );
    push_entry(
        &mut lines,
        "tags",
        mem.get("tags").unwrap_or(&Value::Array(Vec::new())),
    );
    push_entry(
        &mut lines,
        "created",
        mem.get("created").unwrap_or(&Value::String(stamp.clone())),
    );
    push_entry(&mut lines, "updated", &Value::String(stamp.clone()));

    for key in ["trigger", "requires_bins", "requires_env"] {
        if let Some(val) = mem.get(key).filter(|v| json_is_truthy(Some(v))) {
            push_entry(&mut lines, key, val);
        }
    }
    if json_is_truthy(mem.get("sensitive")) {
        push_entry(&mut lines, "sensitive", &Value::Bool(true));
    }
    if !is_active_lesson_map(mem) {
        if let Some(status) = mem.get("status") {
            push_entry(&mut lines, "status", status);
        }
        for key in ["status_reason", "superseded_by"] {
            if let Some(val) = mem.get(key).filter(|v| json_is_truthy(Some(v))) {
                push_entry(&mut lines, key, val);
            }
        }
    }
    for key in ["provenance", "recurrences"] {
        if let Some(val) = mem.get(key).filter(|v| json_is_truthy(Some(v))) {
            push_entry(&mut lines, key, val);
        }
    }
    if let Some(retained_frontmatter) = retained_frontmatter {
        for (key, value) in retained_frontmatter {
            match (key.as_str(), value) {
                ("allow_implicit_invocation", Value::Bool(_)) => {
                    push_entry(&mut lines, key, value);
                }
                ("homepage" | "requires_tools", Value::String(text))
                    if !text.contains(['\r', '\n', '"']) =>
                {
                    lines.push(format!(r#"{key}: "{text}""#));
                }
                ("requires_tools", Value::Array(tools))
                    if tools.iter().all(|tool| {
                        tool.as_str().is_some_and(|name| {
                            !name.is_empty()
                                && name.trim() == name
                                && !name.contains([',', '\r', '\n', '\'', '"'])
                        })
                    }) =>
                {
                    push_entry(&mut lines, key, value);
                }
                _ => {
                    // An indented JSON value is valid YAML and preserves the parsed type.
                    lines.push(format!("{key}:"));
                    lines.push(format!("  {value}"));
                }
            }
        }
    }
    lines.push("---".to_owned());
    let body = mem.get("body").and_then(Value::as_str).unwrap_or("");
    let content = format!("{}\n\n{}\n", lines.join("\n"), body);
    (content, stamp)
}

pub(super) fn build_write_provenance(
    headers: &HeaderMap,
    query: Option<&str>,
    peer_ip: Option<IpAddr>,
    ctx: &AuthContext,
    owner_id: i64,
) -> Map<String, Value> {
    let human =
        crate::routes::config_surface::is_human_ui_request(headers, query, peer_ip, ctx, owner_id);
    let mut prov = Map::new();
    prov.insert(
        "source_class".to_owned(),
        Value::String(
            if human {
                "owner_stated"
            } else {
                "agent_report"
            }
            .to_owned(),
        ),
    );
    prov.insert("via".to_owned(), Value::String("api".to_owned()));
    prov.insert("at".to_owned(), Value::String(utc_iso_secs_now()));
    prov
}

pub(super) fn edited_provenance(
    target: &Map<String, Value>,
    edit: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(Value::Object(prov)) = target.get("provenance") {
        for (k, v) in prov {
            if !k.starts_with("edited_") {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in edit {
        out.insert(format!("edited_{k}"), v.clone());
    }
    out
}

pub(super) fn package_guard_message(memory_id: &str, op: &str) -> String {
    format!(
        "Cannot {op} '{memory_id}': it is an installed skill package, not a memory. \
         Skill packages are managed by the user in the Settings → Skills tab; \
         use load_skill to load one."
    )
}

fn auto_derive_description(description: String, body: &str) -> String {
    if !description.trim().is_empty() {
        return description;
    }
    for raw_line in body.split('\n') {
        let line = raw_line.trim().trim_start_matches('#').trim();
        if !line.is_empty() && line.chars().count() >= 10 {
            return line.chars().take(120).collect();
        }
    }
    description
}

pub(super) fn prepare_new_memory_record(
    name: String,
    description: String,
    body: String,
    tags: Vec<String>,
    scope: String,
    provenance: Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let mut scan_fields = Map::new();
    scan_fields.insert("name".to_owned(), Value::String(name.clone()));
    scan_fields.insert("description".to_owned(), Value::String(description.clone()));
    scan_fields.insert("trigger".to_owned(), Value::String(String::new()));
    scan_fields.insert("body".to_owned(), Value::String(body.clone()));
    scan_fields.insert(
        "tags".to_owned(),
        Value::Array(tags.iter().cloned().map(Value::String).collect()),
    );
    let findings = secret_findings(&scan_fields);
    if !findings.is_empty() {
        return Err(secret_refusal_message(&findings));
    }

    let final_desc = auto_derive_description(description, &body);
    let now = utc_iso_secs_now();
    let mut mem = Map::new();
    mem.insert("id".to_owned(), Value::String(make_memory_id(&name)));
    mem.insert("name".to_owned(), Value::String(name));
    mem.insert("description".to_owned(), Value::String(final_desc));
    mem.insert("trigger".to_owned(), Value::String(String::new()));
    mem.insert("enabled".to_owned(), Value::Bool(true));
    mem.insert(
        "tags".to_owned(),
        Value::Array(tags.into_iter().map(Value::String).collect()),
    );
    mem.insert("requires_bins".to_owned(), Value::Array(Vec::new()));
    mem.insert("requires_env".to_owned(), Value::Array(Vec::new()));
    mem.insert("created".to_owned(), Value::String(now.clone()));
    mem.insert("updated".to_owned(), Value::String(now));
    mem.insert("body".to_owned(), Value::String(body));
    mem.insert("scope".to_owned(), Value::String(scope));
    mem.insert("status".to_owned(), Value::String("active".to_owned()));
    mem.insert("status_reason".to_owned(), Value::String(String::new()));
    mem.insert("superseded_by".to_owned(), Value::Object(Map::new()));
    mem.insert("provenance".to_owned(), Value::Object(provenance));
    mem.insert("sensitive".to_owned(), Value::Bool(false));
    mem.insert("recurrences".to_owned(), Value::Object(Map::new()));
    mem.insert("is_package".to_owned(), Value::Bool(false));
    mem.insert("package_dir".to_owned(), Value::String(String::new()));
    Ok(mem)
}

pub(super) fn target_memory_dir(data_dir: &Path, project_path: &Path, scope: &str) -> PathBuf {
    if scope == "global" {
        data_dir.join("memories").join("global")
    } else {
        project_path.join(".tofu").join("memories")
    }
}

pub(super) struct LocatedFlatMemory {
    pub(super) filepath: PathBuf,
    pub(super) scope: &'static str,
    pub(super) record: Map<String, Value>,
    pub(super) retained_frontmatter: BTreeMap<String, Value>,
    pub(super) revision: Metadata,
}

pub(super) enum LocatedMemory {
    Flat(Box<LocatedFlatMemory>),
    Package {
        directory: PathBuf,
        scope: &'static str,
    },
    NotFound,
    Fallback,
    RevisionConflict,
}

pub(super) struct FlatMemoryMergeSource {
    pub(super) id: String,
    pub(super) path: PathBuf,
    pub(super) scope: &'static str,
    pub(super) record: Map<String, Value>,
    pub(super) revision: Metadata,
}

impl FlatMemoryMergeSource {
    pub(super) fn remove_if_current(&self) -> bool {
        flat_memory_revision_is_current(&self.path, &self.revision)
            && std::fs::remove_file(&self.path).is_ok()
    }
}

pub(super) fn locate_flat_memory(
    data_dir: &Path,
    project_path: &Path,
    memory_id: &str,
) -> LocatedMemory {
    run_storage_migrations(data_dir, project_path);
    locate_flat_memory_on_disk(
        data_dir,
        project_path,
        memory_id,
        FlatMemoryLookup::Ordinary,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FlatMemoryLookup {
    Ordinary,
    MergeSource,
}

pub(super) fn locate_flat_memory_on_disk(
    data_dir: &Path,
    project_path: &Path,
    memory_id: &str,
    lookup: FlatMemoryLookup,
) -> LocatedMemory {
    let global_pkg = data_dir.join("skills").join("global").join(memory_id);
    if global_pkg.is_dir() && global_pkg.join("SKILL.md").is_file() {
        return LocatedMemory::Package {
            directory: global_pkg,
            scope: "global",
        };
    }
    let candidates = [
        (
            data_dir
                .join("memories")
                .join("global")
                .join(format!("{memory_id}.md")),
            "global",
        ),
        (
            project_path
                .join(".tofu")
                .join("memories")
                .join(format!("{memory_id}.md")),
            "project",
        ),
    ];
    for (filepath, scope) in candidates {
        let exists = match lookup {
            FlatMemoryLookup::Ordinary => filepath.exists(),
            FlatMemoryLookup::MergeSource => match std::fs::symlink_metadata(&filepath) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => return LocatedMemory::Fallback,
            },
        };
        if !exists {
            continue;
        }
        let (record, revision) = match read_versioned_flat_memory_file(&filepath, scope) {
            Ok(snapshot) => snapshot,
            Err(VersionedMemoryReadError::Changed) => return LocatedMemory::RevisionConflict,
            Err(VersionedMemoryReadError::Unavailable) => {
                return match lookup {
                    FlatMemoryLookup::Ordinary => LocatedMemory::NotFound,
                    FlatMemoryLookup::MergeSource => LocatedMemory::Fallback,
                };
            }
        };
        return match record {
            // The merge replaces its sources and cannot discard unrecognized fields.
            FlatFileOutcome::Ok {
                unrecognized_nested_frontmatter: true,
                ..
            } if lookup == FlatMemoryLookup::MergeSource => LocatedMemory::Fallback,
            FlatFileOutcome::Ok {
                record: Value::Object(record),
                retained_frontmatter,
                ..
            } => LocatedMemory::Flat(Box::new(LocatedFlatMemory {
                filepath,
                scope,
                record,
                retained_frontmatter,
                revision,
            })),
            FlatFileOutcome::Ok { .. } | FlatFileOutcome::Skip
                if lookup == FlatMemoryLookup::MergeSource =>
            {
                LocatedMemory::Fallback
            }
            FlatFileOutcome::Ok { .. } | FlatFileOutcome::Skip => LocatedMemory::NotFound,
        };
    }
    let proj_pkg = project_path.join(".tofu").join("skills").join(memory_id);
    if proj_pkg.is_dir() && proj_pkg.join("SKILL.md").is_file() {
        return LocatedMemory::Package {
            directory: proj_pkg,
            scope: "project",
        };
    }
    LocatedMemory::NotFound
}

/// Load all enabled, eligible flat lessons (including inactive/disproved/superseded
/// and sensitive lessons) for `GET /api/v4/owner-memory`. Returns `None` when
/// a legacy store migration is pending.
pub(crate) fn load_all_lesson_records(
    data_dir: &Path,
    project_path: &Path,
    body_char_limit: usize,
) -> Option<Vec<Map<String, Value>>> {
    let rows = scan_flat_memories(data_dir, project_path, "all", false, false)?;
    let mut lessons = Vec::new();
    for val in rows {
        let Value::Object(mut m) = val else {
            continue;
        };
        let enabled = m.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let eligible = m.get("eligible").and_then(Value::as_bool).unwrap_or(true);
        let is_pkg = m
            .get("is_package")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !enabled || !eligible || is_pkg {
            continue;
        }
        let sensitive = m.get("sensitive").and_then(Value::as_bool).unwrap_or(false);
        if sensitive {
            m.insert("body".to_owned(), Value::String(String::new()));
        } else if let Some(body) = m.get("body").and_then(Value::as_str) {
            if body.chars().count() > body_char_limit {
                let truncated: String = body.chars().take(body_char_limit).collect();
                m.insert("body".to_owned(), Value::String(truncated));
            }
        }
        lessons.push(m);
    }
    Some(lessons)
}

/// Find one flat lesson by id for `GET /api/v4/owner-memory/{item_id}`.
/// Returns `Ok(Some(map))` if found, `Ok(None)` if absent or package, or `Err(())`
/// when a legacy store migration is pending.
pub(crate) fn find_lesson_by_id(
    data_dir: &Path,
    project_path: &Path,
    memory_id: &str,
) -> Result<Option<Map<String, Value>>, ()> {
    if !validate_memory_id(memory_id) {
        return Ok(None);
    }
    match locate_flat_memory(data_dir, project_path, memory_id) {
        LocatedMemory::Flat(flat) => Ok(Some(flat.record)),
        LocatedMemory::Package { .. }
        | LocatedMemory::NotFound
        | LocatedMemory::RevisionConflict => Ok(None),
        LocatedMemory::Fallback => Err(()),
    }
}
