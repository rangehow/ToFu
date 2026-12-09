//! VS Code machine-settings hardening, applied by `tofu install source`.
//!
//! Root cause of the 2026-12-09 dev-host lag incident: VS Code's fileWatcher
//! recursively watches the workspace root. When the opened folder is the
//! user's home directory instead of the Tofu checkout, the watcher registers
//! an inotify watch per directory under home — measured ~171k watches and
//! ~7.4 GB RSS, and every cargo/frontend build churned it, which made each
//! interactive terminal (tmux/OpenCode) feel laggy. The committed workspace
//! `.vscode/settings.json` cannot help in that setup: it only applies when
//! Tofu itself is the opened folder.
//!
//! So the installer merges category-based watcher/search/Python-analysis
//! exclusions into the *machine-level* settings
//! (`~/.vscode-server/data/Machine/settings.json`), which apply to whatever
//! folder is opened on this host. Patterns are categories (build outputs,
//! tool state, scratch/temp trees) plus the installed project's own
//! `data`/`logs` trees expressed relative to `$HOME` when the project lives
//! under it — new scratch trees are covered without per-instance edits.
//!
//! Merge semantics mirror `tofu_core_utils::jsonc_compute_merge` (in
//! `vault_api_utils`): add absent entries only; existing values — including
//! an explicit `false` — are never overwritten. Unlike a re-serialization,
//! edits here are surgical text insertions, so user comments and unrelated
//! keys survive byte-for-byte, and an unchanged file is not rewritten.
//! Callers treat failures as non-fatal: editor settings are dev-host
//! hardening, not server correctness.

use serde_json::{Map, Value};
use std::cmp::Reverse;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const WATCHER_KEY: &str = "files.watcherExclude";
const SEARCH_KEY: &str = "search.exclude";
const PYTHON_KEY: &str = "python.analysis.exclude";

const HEADER: &str = "\
// Managed in part by `tofu install source` (VS Code watcher hardening).\n\
// Existing keys are merged, never overwritten; safe to edit.\n";

/// Build-output and tool-state directories that must never be watched,
/// wherever the workspace root happens to be.
const GENERIC_WATCHER_PATTERNS: &[&str] = &[
    "**/.git/objects/**",
    "**/.git/subtree-cache/**",
    "**/.git/logs/**",
    "**/node_modules/**",
    "**/target/**",
    "**/*-target/**",
    "**/target-*/**",
    "**/tmp.*/**",
    ".vscode-server/**",
    ".cache/**",
    ".cargo/**",
    ".rustup/**",
    ".gemini/**",
    ".codex/**",
    ".local/share/opencode/**",
    "miniconda3/**",
    "scratch/**",
    "tmp/**",
    "tofu-*/**",
];

const GENERIC_SEARCH_PATTERNS: &[&str] = &[
    "**/.git",
    "**/node_modules",
    "**/target",
    "**/*-target",
    "**/tmp.*",
    ".vscode-server",
    ".cache",
];

const GENERIC_PYTHON_PATTERNS: &[&str] = &[
    "**/.vscode-server/**",
    "**/.cache/**",
    "**/.gemini/**",
    "**/.codex/**",
    "**/target/**",
    "**/*-target/**",
    "**/node_modules/**",
    "**/tmp.*/**",
    "**/.local/share/opencode/**",
    "**/.git/**",
    "tofu-*/**",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Created,
    Updated { added: usize },
    Unchanged,
    Skipped,
}

/// `<project-relative-to-home>/` prefix for project patterns, or `None`
/// when the project is not under `$HOME` (generic patterns still apply).
fn project_prefix(home: &Path, project: &Path) -> Option<String> {
    let home = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let rel = project.strip_prefix(&home).ok()?;
    if rel.as_os_str().is_empty() {
        return Some(String::new());
    }
    Some(format!("{}/", rel.to_str()?))
}

fn canonical_settings(project_prefix: Option<&str>) -> Map<String, Value> {
    let mut watcher = Map::new();
    for pattern in GENERIC_WATCHER_PATTERNS {
        watcher.insert((*pattern).to_owned(), Value::Bool(true));
    }
    let mut search = Map::new();
    for pattern in GENERIC_SEARCH_PATTERNS {
        search.insert((*pattern).to_owned(), Value::Bool(true));
    }
    let mut python: Vec<Value> = GENERIC_PYTHON_PATTERNS
        .iter()
        .map(|pattern| Value::String((*pattern).to_owned()))
        .collect();
    if let Some(prefix) = project_prefix {
        for suffix in ["data", "logs"] {
            watcher.insert(format!("{prefix}{suffix}/**"), Value::Bool(true));
            search.insert(format!("{prefix}{suffix}"), Value::Bool(true));
            python.push(Value::String(format!("{prefix}{suffix}/**")));
        }
    }
    let mut root = Map::new();
    root.insert(WATCHER_KEY.to_owned(), Value::Object(watcher));
    root.insert(SEARCH_KEY.to_owned(), Value::Object(search));
    root.insert(PYTHON_KEY.to_owned(), Value::Array(python));
    root
}

/// Replace comments with spaces (string-aware), preserving byte offsets so
/// positions computed on the result apply to the original text.
fn blank_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let byte = bytes[i];
        if in_string {
            if byte == b'\\' {
                i += 2;
                continue;
            }
            if byte == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match byte {
            b'"' => {
                in_string = true;
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    out[i] = b' ';
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                out[i] = b' ';
                out[i + 1] = b' ';
                i += 2;
                while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                    if bytes[i] != b'\n' {
                        out[i] = b' ';
                    }
                    i += 1;
                }
                if i + 1 < bytes.len() {
                    out[i] = b' ';
                    out[i + 1] = b' ';
                    i += 2;
                }
            }
            _ => i += 1,
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// Blank commas that directly precede `}`/`]` (outside strings), again
/// preserving offsets, so plain `serde_json` accepts JSONC trailing commas.
fn blank_trailing_commas(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let byte = bytes[i];
        if in_string {
            if byte == b'\\' {
                i += 2;
                continue;
            }
            if byte == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match byte {
            b'"' => {
                in_string = true;
                i += 1;
            }
            b',' => {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if matches!(bytes.get(j), Some(b'}') | Some(b']')) {
                    out[i] = b' ';
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

fn parse_jsonc(text: &str) -> Result<Value, String> {
    let cleaned = blank_trailing_commas(&blank_comments(text));
    serde_json::from_str(&cleaned).map_err(|error| error.to_string())
}

/// Read a JSON string starting at `start` (which must be `"`); returns the
/// decoded value and the index just past the closing quote.
fn read_string(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                let escaped = *bytes.get(i + 1)?;
                match escaped {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{8}'),
                    b'f' => out.push('\u{c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = text.get(i + 2..i + 6)?;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                        i += 4;
                    }
                    _ => return None,
                }
                i += 2;
            }
            b'"' => return Some((out, i + 1)),
            _ => {
                let ch = text.get(i..)?.chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

/// Index of the `{`/`[` that opens the value of the top-level `key` in
/// comment-blanked `cleaned` text (same offsets as the original).
fn find_top_level_open(cleaned: &str, key: &str) -> Option<usize> {
    let bytes = cleaned.as_bytes();
    let mut depth = 0_i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let (token, end) = read_string(cleaned, i)?;
                if depth == 1 && token == key {
                    let mut j = end;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if bytes.get(j) != Some(&b':') {
                        return None;
                    }
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    return Some(j);
                }
                i = end;
            }
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Index of the closing `}` of the root object in comment-blanked text.
fn root_close_index(cleaned: &str) -> Option<usize> {
    let bytes = cleaned.as_bytes();
    let mut depth = 0_i32;
    let mut i = 0;
    let mut close = None;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i = read_string(cleaned, i)?.1;
            }
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                }
                i += 1;
            }
            b']' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    close
}

/// Insertion `(position, text)` adding whole absent top-level keys as one
/// block before the root object's closing brace.
fn whole_keys_insertion(
    cleaned: &str,
    entries: &[(&str, &Value)],
) -> Result<(usize, String), String> {
    let close = root_close_index(cleaned)
        .ok_or_else(|| "cannot locate the settings object end".to_owned())?;
    let previous = cleaned[..close]
        .bytes()
        .rev()
        .find(|byte| !byte.is_ascii_whitespace());
    let mut text = String::new();
    if matches!(previous, Some(b',') | Some(b'{')) {
        text.push('\n');
    } else {
        text.push_str(",\n");
    }
    for (key, value) in entries {
        let value = serde_json::to_string(value)
            .map_err(|error| format!("cannot serialize {key}: {error}"))?;
        text.push_str(&format!("    \"{key}\": {value},\n"));
    }
    Ok((close, text))
}

fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| format!("settings path {} has no parent", path.display()))?;
    fs::create_dir_all(dir).map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let tmp = dir.join(format!(".settings.json.tofu-tmp-{}", std::process::id()));
    fs::write(&tmp, text).map_err(|error| format!("cannot write {}: {error}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|error| {
        let _ = fs::remove_file(&tmp);
        format!("cannot install {}: {error}", path.display())
    })
}

/// Merge the canonical watcher-hardening entries into
/// `$HOME/.vscode-server/data/Machine/settings.json`.
///
/// Returns `Err` (leaving the file untouched) when the existing file cannot
/// be parsed as a JSONC object or a synced key has an unexpected type.
pub(crate) fn ensure_machine_settings(
    home: Option<&Path>,
    project: &Path,
) -> Result<Outcome, String> {
    let Some(home) = home.filter(|path| !path.as_os_str().is_empty()) else {
        return Ok(Outcome::Skipped);
    };
    let canonical = canonical_settings(project_prefix(home, project).as_deref());
    let path: PathBuf = home.join(".vscode-server/data/Machine/settings.json");
    let existing = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!("cannot read {}: {error}", path.display()));
        }
    };

    if existing.trim().is_empty() {
        let body = serde_json::to_string_pretty(&Value::Object(canonical))
            .map_err(|error| format!("cannot serialize settings: {error}"))?;
        write_atomic(&path, &format!("{HEADER}{body}\n"))?;
        return Ok(Outcome::Created);
    }

    let cleaned = blank_trailing_commas(&blank_comments(&existing));
    let parsed: Value = serde_json::from_str(&cleaned).map_err(|error| {
        format!(
            "{} is not valid JSONC ({error}); refusing to modify it",
            path.display()
        )
    })?;
    let Some(current) = parsed.as_object() else {
        return Err(format!(
            "{} is not a JSON object; refusing to modify it",
            path.display()
        ));
    };

    let mut insertions: Vec<(usize, String)> = Vec::new();
    let mut whole_keys: Vec<(&'static str, Value)> = Vec::new();
    let mut added = 0_usize;
    for key in [WATCHER_KEY, SEARCH_KEY] {
        let canon = canonical[key]
            .as_object()
            .ok_or_else(|| format!("internal: {key} canonical value is not an object"))?;
        match current.get(key) {
            None => {
                whole_keys.push((key, Value::Object(canon.clone())));
                added += canon.len();
            }
            Some(Value::Object(existing)) => {
                let missing: Vec<&String> = canon
                    .keys()
                    .filter(|pattern| !existing.contains_key(*pattern))
                    .collect();
                if !missing.is_empty() {
                    let open = find_top_level_open(&cleaned, key).ok_or_else(|| {
                        format!(
                            "cannot locate {key} in {}; refusing to modify it",
                            path.display()
                        )
                    })?;
                    let text: String = missing
                        .iter()
                        .map(|pattern| format!("\n        {pattern:?}: true,"))
                        .collect();
                    insertions.push((open + 1, text));
                    added += missing.len();
                }
            }
            Some(_) => {
                return Err(format!(
                    "{key} in {} is not an object; refusing to modify it",
                    path.display()
                ));
            }
        }
    }
    {
        let canon = canonical[PYTHON_KEY]
            .as_array()
            .ok_or_else(|| format!("internal: {PYTHON_KEY} canonical value is not an array"))?;
        match current.get(PYTHON_KEY) {
            None => {
                whole_keys.push((PYTHON_KEY, Value::Array(canon.clone())));
                added += canon.len();
            }
            Some(Value::Array(existing)) => {
                let missing: Vec<&Value> = canon
                    .iter()
                    .filter(|item| !existing.contains(item))
                    .collect();
                if !missing.is_empty() {
                    let open = find_top_level_open(&cleaned, PYTHON_KEY).ok_or_else(|| {
                        format!(
                            "cannot locate {PYTHON_KEY} in {}; refusing to modify it",
                            path.display()
                        )
                    })?;
                    let text: String = missing
                        .iter()
                        .map(|item| {
                            format!(
                                "\n        {},",
                                serde_json::to_string(item).unwrap_or_default()
                            )
                        })
                        .collect();
                    insertions.push((open + 1, text));
                    added += missing.len();
                }
            }
            Some(_) => {
                return Err(format!(
                    "{PYTHON_KEY} in {} is not an array; refusing to modify it",
                    path.display()
                ));
            }
        }
    }

    if !whole_keys.is_empty() {
        let entries: Vec<(&str, &Value)> = whole_keys
            .iter()
            .map(|(key, value)| (*key, value))
            .collect();
        insertions.push(whole_keys_insertion(&cleaned, &entries)?);
    }

    if added == 0 {
        return Ok(Outcome::Unchanged);
    }

    // Apply from the end so earlier offsets stay valid.
    insertions.sort_by_key(|(position, _)| Reverse(*position));
    let mut updated = existing;
    for (position, text) in insertions {
        updated.insert_str(position, &text);
    }

    // Self-check before touching the file: the result must still parse and
    // carry every canonical entry the previous content did not already have
    // under a different value.
    let checked = parse_jsonc(&updated)
        .map_err(|error| format!("internal: merged settings do not parse: {error}"))?;
    let checked = checked
        .as_object()
        .ok_or_else(|| "internal: merged settings are not an object".to_owned())?;
    for key in [WATCHER_KEY, SEARCH_KEY] {
        let want = canonical[key].as_object().expect("canonical object");
        let got = checked[key]
            .as_object()
            .ok_or_else(|| format!("internal: merged {key} is not an object"))?;
        for (pattern, value) in want {
            if let Some(previous) = current.get(key).and_then(Value::as_object) {
                if let Some(old) = previous.get(pattern) {
                    if got.get(pattern) != Some(old) {
                        return Err(format!(
                            "internal: merge changed existing {key} entry {pattern}"
                        ));
                    }
                    continue;
                }
            }
            if got.get(pattern) != Some(value) {
                return Err(format!("internal: merged {key} is missing entry {pattern}"));
            }
        }
    }

    write_atomic(&path, &updated)?;
    Ok(Outcome::Updated { added })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tofu-cli-vscode-settings-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn settings_path(home: &Path) -> PathBuf {
        home.join(".vscode-server/data/Machine/settings.json")
    }

    fn read_settings(home: &Path) -> Value {
        let text = fs::read_to_string(settings_path(home)).unwrap();
        parse_jsonc(&text).unwrap()
    }

    #[test]
    fn creates_fresh_settings_then_is_unchanged() {
        let home = temp_home("fresh");
        let project = home.join("github-recovery-2026-11/ToFu");
        let first = ensure_machine_settings(Some(&home), &project).unwrap();
        assert_eq!(first, Outcome::Created);
        let text = fs::read_to_string(settings_path(&home)).unwrap();
        let parsed = read_settings(&home);
        let watcher = parsed[WATCHER_KEY].as_object().unwrap();
        assert_eq!(watcher["**/target/**"], Value::Bool(true));
        assert_eq!(watcher["tofu-*/**"], Value::Bool(true));
        assert_eq!(
            watcher["github-recovery-2026-11/ToFu/data/**"],
            Value::Bool(true)
        );
        assert_eq!(
            watcher["github-recovery-2026-11/ToFu/logs/**"],
            Value::Bool(true)
        );
        let python = parsed[PYTHON_KEY].as_array().unwrap();
        assert!(python.contains(&Value::String("tofu-*/**".to_owned())));

        let second = ensure_machine_settings(Some(&home), &project).unwrap();
        assert_eq!(second, Outcome::Unchanged);
        assert_eq!(fs::read_to_string(settings_path(&home)).unwrap(), text);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn preserves_comments_keys_and_explicit_false() {
        let home = temp_home("preserve");
        let path = settings_path(&home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "{\n    // my terminal profile\n    \"terminal.integrated.defaultProfile.linux\": \"tmux\",\n    \"files.watcherExclude\": {\n        \"**/target/**\": false\n    }\n}\n",
        )
        .unwrap();
        let project = home.join("checkout/ToFu");
        let outcome = ensure_machine_settings(Some(&home), &project).unwrap();
        assert!(
            matches!(outcome, Outcome::Updated { .. }),
            "outcome={outcome:?}"
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("// my terminal profile"), "text={text}");
        assert!(text.contains("\"terminal.integrated.defaultProfile.linux\": \"tmux\""));
        let parsed = parse_jsonc(&text).unwrap();
        let watcher = parsed[WATCHER_KEY].as_object().unwrap();
        // Explicit user opt-out is respected; absent patterns are added.
        assert_eq!(watcher["**/target/**"], Value::Bool(false));
        assert_eq!(watcher["**/node_modules/**"], Value::Bool(true));
        assert_eq!(watcher["checkout/ToFu/data/**"], Value::Bool(true));
        assert!(parsed[SEARCH_KEY].as_object().is_some());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn appends_missing_python_entries_only() {
        let home = temp_home("append");
        let path = settings_path(&home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{ \"python.analysis.exclude\": [\"custom/**\"] }\n").unwrap();
        let project = home.join("ToFu");
        ensure_machine_settings(Some(&home), &project).unwrap();
        let parsed = read_settings(&home);
        let python = parsed[PYTHON_KEY].as_array().unwrap();
        assert!(python.contains(&Value::String("custom/**".to_owned())));
        assert!(python.contains(&Value::String("**/target/**".to_owned())));
        assert!(python.contains(&Value::String("ToFu/logs/**".to_owned())));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn empty_object_file_gets_whole_keys() {
        let home = temp_home("empty-object");
        let path = settings_path(&home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{\n}\n").unwrap();
        let outcome = ensure_machine_settings(Some(&home), Path::new("/elsewhere/ToFu")).unwrap();
        assert!(
            matches!(outcome, Outcome::Updated { .. }),
            "outcome={outcome:?}"
        );
        let parsed = read_settings(&home);
        assert!(parsed[WATCHER_KEY]
            .as_object()
            .unwrap()
            .contains_key("**/target/**"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn malformed_file_is_refused_and_untouched() {
        let home = temp_home("malformed");
        let path = settings_path(&home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "{ not json at all\n";
        fs::write(&path, original).unwrap();
        let error = ensure_machine_settings(Some(&home), &home.join("ToFu")).unwrap_err();
        assert!(error.contains("refusing to modify"), "error={error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn project_outside_home_omits_project_patterns() {
        let home = temp_home("outside");
        ensure_machine_settings(Some(&home), Path::new("/srv/checkouts/ToFu")).unwrap();
        let parsed = read_settings(&home);
        let watcher = parsed[WATCHER_KEY].as_object().unwrap();
        assert!(watcher.keys().all(|key| !key.contains("data/**")));
        assert_eq!(watcher["**/target/**"], Value::Bool(true));
        assert_eq!(
            ensure_machine_settings(None, Path::new("/srv/checkouts/ToFu")).unwrap(),
            Outcome::Skipped
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn blanking_preserves_offsets_and_string_contents() {
        let text = "{\"url\": \"http://example.com/a/*b*/\", /* block */ \"x\": 1, } // tail\n";
        let blanked = blank_comments(text);
        assert_eq!(blanked.len(), text.len());
        assert!(blanked.contains("http://example.com/a/*b*/"));
        assert!(!blanked.contains("block"));
        let parsed = parse_jsonc(text).unwrap();
        assert_eq!(
            parsed["url"],
            Value::String("http://example.com/a/*b*/".to_owned())
        );
        assert_eq!(parsed["x"], Value::Number(1.into()));
    }
}
