//! Outline scanning, source reading, identifier extraction, and file discovery
//! operations for `repo_map`.

use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::repo_map::catalog::{
    classify_extension, is_ascii_ident, is_catalog_code_path, is_generated, is_stop_word,
    is_test_path, SKIP_EXTENSIONS, STOP_WORDS,
};
use crate::repo_map::python_tags::extract_python_tags;
use crate::repo_map::wire::{py_splitlines, py_strip, truncate_chars, PyStr};

const DEFAULT_MAX_SOURCE_BYTES: u64 = 512 * 1024;
const DEFAULT_MAX_REF_CHARS: usize = 64 * 1024;
const DEFAULT_FILE_DISCOVERY_LIMIT: usize = 100_000;
const DEFAULT_WALK_DEPTH_LIMIT: usize = 8;

fn word_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b[a-zA-Z_][a-zA-Z0-9_]{2,}\b").expect("valid word regex"))
}

fn pystr_to_pathbuf(s: &PyStr) -> PathBuf {
    #[cfg(unix)]
    {
        PathBuf::from(OsString::from_vec(s.to_os_bytes()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(&s.to_os_bytes()).into_owned())
    }
}

fn pystr_to_os_string(s: &PyStr) -> OsString {
    #[cfg(unix)]
    {
        OsString::from_vec(s.to_os_bytes())
    }
    #[cfg(not(unix))]
    {
        OsString::from(String::from_utf8_lossy(&s.to_os_bytes()).into_owned())
    }
}

fn os_str_to_bytes(s: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        s.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        s.to_string_lossy().as_bytes().to_vec()
    }
}

pub fn op_constants(_payload: &Value) -> CoreUtilsResult<Value> {
    Ok(json!({
        "skip_extensions": SKIP_EXTENSIONS,
        "stop_words": STOP_WORDS,
    }))
}

pub fn op_is_generated(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = payload
        .get("rel_path")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("rel_path must be a string"))?;
    let p = PyStr::from_wire(raw)?;
    Ok(Value::Bool(is_generated(&p)))
}

pub fn op_is_test_path(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = payload
        .get("rel_path")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("rel_path must be a string"))?;
    let p = PyStr::from_wire(raw)?;
    Ok(Value::Bool(is_test_path(&p)))
}

pub fn op_classify_extension(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = payload
        .get("rel_path")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("rel_path must be a string"))?;
    let p = PyStr::from_wire(raw)?;
    Ok(Value::String(classify_extension(&p)))
}

pub fn op_is_code_path(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = payload
        .get("rel_path")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("rel_path must be a string"))?;
    let p = PyStr::from_wire(raw)?;
    Ok(Value::Bool(is_catalog_code_path(&p)))
}

pub fn op_extract_python_tags(payload: &Value) -> CoreUtilsResult<Value> {
    let source_wire = payload
        .get("source")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("source must be a string"))?;
    let Some(source) = PyStr::from_wire(source_wire)?.to_utf8_string() else {
        return Ok(Value::Array(Vec::new()));
    };
    let tags = extract_python_tags(&source);
    serde_json::to_value(tags)
        .map_err(|e| CoreUtilsError::runtime_error(format!("serialize tags failed: {e}")))
}

pub fn op_finalize_treesitter_tags(payload: &Value) -> CoreUtilsResult<Value> {
    let source = payload
        .get("source")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("source must be a string"))?;
    let candidates = payload
        .get("candidates")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::value_error("candidates must be a list"))?;

    let lines = py_splitlines(source);
    let mut tags: Vec<(usize, Value)> = Vec::with_capacity(candidates.len());
    for entry in candidates {
        let Some(arr) = entry.as_array() else {
            continue;
        };
        if arr.len() < 4 {
            continue;
        }
        let Some(name) = arr[0].as_str() else {
            continue;
        };
        if name.is_empty() || !is_ascii_ident(name) {
            continue;
        }
        let start_line = arr[1].as_u64().unwrap_or(0) as usize;
        let kind = arr[2].as_str().unwrap_or("");
        let depth = arr[3].as_u64().unwrap_or(0) as usize;
        let signature = if lines.is_empty() {
            String::new()
        } else {
            let line_idx = start_line.min(lines.len() - 1);
            truncate_chars(py_strip(lines[line_idx]), 160)
        };
        let line_1based = start_line + 1;
        tags.push((
            line_1based,
            json!({
                "name": name,
                "line": line_1based,
                "kind": kind,
                "signature": signature,
                "indent": depth,
            }),
        ));
    }
    // Stable sort by 1-based line (preserves preorder within the same line).
    tags.sort_by_key(|(line, _)| *line);
    Ok(Value::Array(tags.into_iter().map(|(_, v)| v).collect()))
}

pub fn op_extract_identifiers(payload: &Value) -> CoreUtilsResult<Value> {
    let source = payload
        .get("source")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("source must be a string"))?;
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out: Vec<Value> = Vec::new();
    for m in word_regex().find_iter(source) {
        let s = m.as_str();
        if seen.insert(s) {
            out.push(Value::String(s.to_string()));
        }
    }
    Ok(Value::Array(out))
}

pub fn op_filter_identifiers(payload: &Value) -> CoreUtilsResult<Value> {
    let idents = payload
        .get("identifiers")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::value_error("identifiers must be a list"))?;
    let mut out = Vec::with_capacity(idents.len());
    for item in idents {
        if let Some(s) = item.as_str() {
            if !is_stop_word(s) && is_ascii_ident(s) {
                out.push(Value::String(s.to_string()));
            }
        }
    }
    Ok(Value::Array(out))
}

/// Read a file with exact Python `open(..., 'r', encoding='utf-8', errors='replace')`
/// semantics (WHATWG maximal-subpart replacement + universal newline translation),
/// bounded to `max_ref_chars` Unicode characters when the file exceeds `max_source_bytes`.
fn read_text_universal(
    file: &mut File,
    admitted: bool,
    max_ref_chars: usize,
) -> std::io::Result<String> {
    if admitted {
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;
        let decoded = String::from_utf8_lossy(&raw);
        return Ok(translate_universal_newlines(&decoded));
    }
    if max_ref_chars == 0 {
        return Ok(String::new());
    }

    let mut out = String::with_capacity(max_ref_chars.min(65536));
    let mut char_count = 0usize;
    let mut pending: Vec<u8> = Vec::new();
    let mut pending_cr = false;
    let mut buf = [0u8; 8192];

    let push_char =
        |ch: char, out: &mut String, char_count: &mut usize, pending_cr: &mut bool| -> bool {
            if *pending_cr {
                out.push('\n');
                *char_count += 1;
                *pending_cr = false;
                if *char_count >= max_ref_chars {
                    return true;
                }
                if ch == '\n' {
                    return false;
                }
            }
            if ch == '\r' {
                *pending_cr = true;
                return false;
            }
            out.push(ch);
            *char_count += 1;
            *char_count >= max_ref_chars
        };

    'outer: loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            if !pending.is_empty() {
                let tail = String::from_utf8_lossy(&pending);
                for ch in tail.chars() {
                    if push_char(ch, &mut out, &mut char_count, &mut pending_cr) {
                        break 'outer;
                    }
                }
            }
            if pending_cr && char_count < max_ref_chars {
                out.push('\n');
            }
            break;
        }
        pending.extend_from_slice(&buf[..n]);
        let mut i = 0usize;
        while i < pending.len() {
            match std::str::from_utf8(&pending[i..]) {
                Ok(valid) => {
                    for ch in valid.chars() {
                        if push_char(ch, &mut out, &mut char_count, &mut pending_cr) {
                            break 'outer;
                        }
                    }
                    i = pending.len();
                    break;
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        if let Ok(valid) = std::str::from_utf8(&pending[i..i + valid_len]) {
                            for ch in valid.chars() {
                                if push_char(ch, &mut out, &mut char_count, &mut pending_cr) {
                                    break 'outer;
                                }
                            }
                        }
                        i += valid_len;
                    }
                    if let Some(bad_len) = err.error_len() {
                        if push_char('\u{FFFD}', &mut out, &mut char_count, &mut pending_cr) {
                            break 'outer;
                        }
                        i += bad_len;
                    } else {
                        // Incomplete multi-byte UTF-8 sequence at end of chunk: wait for more bytes.
                        break;
                    }
                }
            }
        }
        pending.drain(..i);
    }

    Ok(out)
}

fn translate_universal_newlines(s: &str) -> String {
    if !s.contains('\r') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn op_read_code_source(payload: &Value) -> CoreUtilsResult<Value> {
    let root_wire = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("root must be a string"))?;
    let rel_wire = payload
        .get("rel_path")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("rel_path must be a string"))?;
    let max_source_bytes = payload
        .get("max_source_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MAX_SOURCE_BYTES);
    let max_ref_chars = payload
        .get("max_ref_chars")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_MAX_REF_CHARS);

    let root = pystr_to_pathbuf(&PyStr::from_wire(root_wire)?);
    let rel = pystr_to_pathbuf(&PyStr::from_wire(rel_wire)?);
    let abs_path = root.join(rel);

    let Ok(meta) = fs::metadata(&abs_path) else {
        return Ok(Value::Null);
    };
    let admitted = meta.len() <= max_source_bytes;
    let Ok(mut file) = File::open(&abs_path) else {
        return Ok(Value::Null);
    };
    let Ok(text) = read_text_universal(&mut file, admitted, max_ref_chars) else {
        return Ok(Value::Null);
    };
    Ok(json!({
        "text": text,
        "admitted": admitted,
    }))
}

fn parse_ignore_dirs(payload: &Value) -> HashSet<Vec<u8>> {
    let mut out = HashSet::new();
    if let Some(arr) = payload.get("ignore_dirs").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                if let Ok(ps) = PyStr::from_wire(s) {
                    out.insert(ps.to_os_bytes());
                }
            }
        }
    }
    out
}

/// Pruned filesystem walk matching `outline._walk_files` (Python `os.walk` semantics).
pub fn walk_files_impl(
    root: &Path,
    limit: usize,
    walk_depth_limit: usize,
    ignore_dirs: &HashSet<Vec<u8>>,
) -> Vec<PyStr> {
    if limit == 0 {
        return Vec::new();
    }
    let mut out: Vec<PyStr> = Vec::new();
    let mut stack: Vec<(PathBuf, Vec<u8>, usize)> = vec![(root.to_path_buf(), Vec::new(), 0)];

    while let Some((dir_path, rel_prefix, depth)) = stack.pop() {
        if depth > walk_depth_limit {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir_path) else {
            continue;
        };
        let mut subdirs: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        let mut files: Vec<Vec<u8>> = Vec::new();

        for entry_res in rd {
            let Ok(entry) = entry_res else {
                continue;
            };
            let entry_path = entry.path();
            let name_bytes = os_str_to_bytes(&entry.file_name());
            // Match Python `os.walk(followlinks=False)`:
            // `entry.is_dir()` follows symlinks to classify dir vs file, but
            // `os.walk` never recurses into symlinks pointing to directories.
            let target_is_dir = fs::metadata(&entry_path)
                .map(|m| m.is_dir())
                .unwrap_or(false);
            if target_is_dir {
                let is_symlink = fs::symlink_metadata(&entry_path)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if !is_symlink
                    && !name_bytes.starts_with(b".")
                    && !ignore_dirs.contains(&name_bytes)
                {
                    let mut child_rel = rel_prefix.clone();
                    if !child_rel.is_empty() {
                        child_rel.push(b'/');
                    }
                    child_rel.extend_from_slice(&name_bytes);
                    subdirs.push((entry_path, child_rel));
                }
            } else if !name_bytes.starts_with(b".") {
                let mut file_rel = rel_prefix.clone();
                if !file_rel.is_empty() {
                    file_rel.push(b'/');
                }
                file_rel.extend_from_slice(&name_bytes);
                files.push(file_rel);
            }
        }

        for file_rel in files {
            out.push(PyStr::from_os_bytes(&file_rel));
            if out.len() >= limit {
                out.sort();
                return out;
            }
        }

        // Push in reverse for predictable DFS order.
        for (sub_path, sub_rel) in subdirs.into_iter().rev() {
            stack.push((sub_path, sub_rel, depth + 1));
        }
    }

    out.sort();
    out
}

pub fn op_walk_files(payload: &Value) -> CoreUtilsResult<Value> {
    let root_wire = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("root must be a string"))?;
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_FILE_DISCOVERY_LIMIT);
    let walk_depth_limit = payload
        .get("walk_depth_limit")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_WALK_DEPTH_LIMIT);
    let ignore_dirs = parse_ignore_dirs(payload);
    let root = pystr_to_pathbuf(&PyStr::from_wire(root_wire)?);
    let files = walk_files_impl(&root, limit, walk_depth_limit, &ignore_dirs);
    Ok(Value::Array(
        files
            .into_iter()
            .map(|p| Value::String(p.to_wire()))
            .collect(),
    ))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_on_path(program: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let paths = path_env?;
    for dir in std::env::split_paths(paths) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let cand = dir.join(program);
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

fn run_command_with_timeout(mut cmd: Command, timeout: Duration) -> Option<(Option<i32>, Vec<u8>)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    };
    let output = reader.join().unwrap_or_default();
    Some((status.code(), output))
}

fn parse_env(payload: &Value) -> CoreUtilsResult<Option<HashMap<OsString, OsString>>> {
    let Some(env_obj) = payload.get("env").and_then(Value::as_object) else {
        return Ok(None);
    };
    let mut map = HashMap::with_capacity(env_obj.len());
    for (k, v) in env_obj {
        if let Some(vs) = v.as_str() {
            let ks = PyStr::from_wire(k)?;
            let ps = PyStr::from_wire(vs)?;
            map.insert(pystr_to_os_string(&ks), pystr_to_os_string(&ps));
        }
    }
    Ok(Some(map))
}

pub fn op_list_files(payload: &Value) -> CoreUtilsResult<Value> {
    let root_wire = payload
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("root must be a string"))?;
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_FILE_DISCOVERY_LIMIT);
    let walk_depth_limit = payload
        .get("walk_depth_limit")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(DEFAULT_WALK_DEPTH_LIMIT);
    let ignore_dirs = parse_ignore_dirs(payload);
    let caller_env = parse_env(payload)?;
    let root = pystr_to_pathbuf(&PyStr::from_wire(root_wire)?);

    let path_val: Option<OsString> = match &caller_env {
        Some(env) => env.get(OsStr::new("PATH")).cloned(),
        None => std::env::var_os("PATH"),
    };
    let timeout = Duration::from_secs(60);

    // 1. Try `git -C <root> ls-files -z --cached --others --exclude-standard`.
    if let Some(git_bin) = resolve_on_path("git", path_val.as_deref()) {
        let mut cmd = Command::new(git_bin);
        cmd.arg("-C").arg(&root).args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ]);
        if let Some(ref env) = caller_env {
            cmd.env_clear().envs(env);
        }
        if let Some((Some(0), stdout)) = run_command_with_timeout(cmd, timeout) {
            let mut seen: HashSet<PyStr> = HashSet::new();
            let mut files: Vec<PyStr> = Vec::new();
            for raw in stdout.split(|&b| b == 0) {
                if raw.is_empty() {
                    continue;
                }
                let p = PyStr::from_utf8_replace(raw);
                if seen.insert(p.clone()) {
                    files.push(p);
                }
            }
            files.sort();
            return Ok(Value::Array(
                files
                    .into_iter()
                    .map(|p| Value::String(p.to_wire()))
                    .collect(),
            ));
        }
    }

    // 2. Try `rg --files -0 --no-messages` with cwd=<root>.
    if let Some(rg_bin) = resolve_on_path("rg", path_val.as_deref()) {
        let mut cmd = Command::new(rg_bin);
        cmd.args(["--files", "-0", "--no-messages"])
            .current_dir(&root);
        if let Some(ref env) = caller_env {
            cmd.env_clear().envs(env);
        }
        if let Some((Some(0 | 1), stdout)) = run_command_with_timeout(cmd, timeout) {
            let mut files: Vec<PyStr> = stdout
                .split(|&b| b == 0)
                .filter(|raw| !raw.is_empty())
                .map(PyStr::from_utf8_replace)
                .collect();
            files.sort();
            return Ok(Value::Array(
                files
                    .into_iter()
                    .map(|p| Value::String(p.to_wire()))
                    .collect(),
            ));
        }
    }

    // 3. Fallback to pruned filesystem walk.
    let files = walk_files_impl(&root, limit, walk_depth_limit, &ignore_dirs);
    Ok(Value::Array(
        files
            .into_iter()
            .map(|p| Value::String(p.to_wire()))
            .collect(),
    ))
}

/// Filter discovered files by `path` prefix and `focus` substring, and pre-classify
/// admissible candidate files (`!is_generated`, `include_tests || !is_test_path`,
/// extension not empty and not in `SKIP_EXTENSIONS`).
pub fn op_filter_scan_files(payload: &Value) -> CoreUtilsResult<Value> {
    let files_arr = payload
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::value_error("files must be a list"))?;
    let path_wire = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let focus_wire = payload.get("focus").and_then(Value::as_str).unwrap_or("");
    let include_tests = payload
        .get("include_tests")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut files: Vec<PyStr> = Vec::with_capacity(files_arr.len());
    for item in files_arr {
        if let Some(s) = item.as_str() {
            files.push(PyStr::from_wire(s)?);
        }
    }

    let path_str = PyStr::from_wire(path_wire)?;
    if !path_str.is_empty() {
        let (prefix, exact) = path_str.strip_slashes_prefix();
        files.retain(|f| f.starts_with(&prefix) || f == &exact);
    }

    let focus_str = PyStr::from_wire(focus_wire)?;
    if !focus_str.is_empty() {
        let needle = focus_str.to_lowercase();
        files.retain(|f| f.to_lowercase().contains_subseq(&needle));
    }

    let mut wire_files = Vec::with_capacity(files.len());
    let mut candidates = Vec::new();
    for f in &files {
        let w = f.to_wire();
        wire_files.push(Value::String(w.clone()));
        let ext_class = classify_extension(f);
        if ext_class == "skip" {
            continue;
        }
        if is_generated(f) {
            continue;
        }
        if !include_tests && is_test_path(f) {
            continue;
        }
        candidates.push(json!({
            "path": w,
            "is_py": ext_class == "py",
            "ext": ext_class,
        }));
    }

    Ok(json!({
        "files": wire_files,
        "candidates": candidates,
    }))
}
