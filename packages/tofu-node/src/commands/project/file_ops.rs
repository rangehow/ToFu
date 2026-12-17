use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use super::ignore_globs::*;
use super::roots::*;
use super::semantics::*;

pub(super) const MAX_READ_CHARS: usize = 400_000;
pub(super) const MAX_BINARY_BYTES: usize = 8_000_000;
pub(super) const BINARY_EXTS: &[&str] = &[".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".pdf"];
// `read_tools._scan_directory_entries` bounds.
pub(super) const LIST_DIR_SCAN_LIMIT: usize = 10_000;
pub(super) const LIST_DIR_ENTRY_LIMIT: usize = 1_000;
// `cmd_project_edit_file` processes at most this many edits of one batch.
pub(super) const EDIT_BATCH_LIMIT: usize = 30;

// ── Freshness gate, snapshots, atomic writes ────────────────────────

pub(super) type Stamp = (i128, u64);

pub(super) fn freshness() -> &'static Mutex<HashMap<PathBuf, Stamp>> {
    static TOKENS: OnceLock<Mutex<HashMap<PathBuf, Stamp>>> = OnceLock::new();
    TOKENS.get_or_init(Default::default)
}

pub(super) fn system_ns(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

pub(super) fn stamp_of(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().map(system_ns).unwrap_or(0), meta.len()))
}

pub(super) fn stamp_read(path: &Path) {
    if let Some(stamp) = stamp_of(path) {
        freshness()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_path_buf(), stamp);
    }
}

/// Freshness gate + read-before-edit: an existing file needs a valid stamp.
pub(super) fn check_write_allowed(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    let token = freshness()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .copied();
    let Some(token) = token else {
        return Err("read-before-write: read the file with project_read_files first (this agent session has no record of it)".into());
    };
    let current = stamp_of(path).ok_or_else(|| format!("cannot stat {}", path.display()))?;
    if current != token {
        return Err("file changed on disk since last read — re-read it with project_read_files to re-arm the freshness token".into());
    }
    Ok(())
}

/// Copy an existing regular file into the root's file-history before mutating it.
pub(super) fn snapshot(root: &Path, path: &Path) -> std::io::Result<Option<PathBuf>> {
    let max_bytes = crate::contract::limit("result_bytes_floor") as u64;
    let bytes = match crate::util::read_regular_nofollow_bounded(path, max_bytes) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let digest = md5_hex(path.to_string_lossy().as_bytes());
    let dest_dir = root.join(".tofu").join("file-history").join(digest);
    fs::create_dir_all(&dest_dir)?;
    let dest = dest_dir.join(system_ns(SystemTime::now()).to_string());
    atomic_write_bytes(&dest, &bytes)?;
    crate::log::info(&format!(
        "[Project] snapshot {} → {}",
        path.display(),
        dest.display()
    ));
    Ok(Some(dest))
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".tofu-tmp-{}", uuid::Uuid::new_v4().simple()));
    let temp = PathBuf::from(temp);
    let mut options = fs::OpenOptions::new();
    // Preserve the process's default umask for user project files.
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options.open(&temp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Same-directory temp file + rename (`_project._atomic_write`).
pub(super) fn atomic_write(path: &Path, content: &str) -> std::io::Result<()> {
    atomic_write_bytes(path, content.as_bytes())
}

fn read_editable_file(
    target: &Path,
    tool: &str,
    raw_path: Option<&Value>,
) -> Result<Vec<u8>, String> {
    let mut file = crate::util::open_regular_nofollow(target).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "{tool} edits an existing file — not found: {}",
                py_repr_value(raw_path)
            )
        } else {
            io_error(e)
        }
    })?;
    check_write_allowed(target)?;
    crate::util::read_file_bounded(
        &mut file,
        crate::contract::limit("result_bytes_floor") as u64,
    )
    .map_err(io_error)
}

pub(super) fn io_error(error: std::io::Error) -> String {
    error.to_string()
}

// ── Optional write receipts (`packages/tofu-project/src`) ─────────

pub(super) fn wants_receipts(params: &Value) -> bool {
    params
        .get("file_receipts_version")
        .is_some_and(|v| (v.is_i64() || v.is_u64()) && v.as_i64() == Some(1))
}

pub(super) fn receipt_path(value: Option<&Value>) -> Result<String, String> {
    let text = value
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty() && t.chars().count() <= 1024);
    let Some(text) = text else {
        return Err("Invalid project file receipt path".into());
    };
    let unified = text.replace('\\', "/");
    let absolute = unified.starts_with('/');
    let parts: Vec<&str> = unified
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let path = if absolute {
        format!("/{}", parts.join("/"))
    } else if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    };
    let drive =
        path.len() >= 2 && path.as_bytes()[0].is_ascii_alphabetic() && path.as_bytes()[1] == b':';
    if absolute || parts.contains(&"..") || drive || path == "." {
        return Err("Project file receipt must be root-relative".into());
    }
    Ok(path)
}

pub(super) fn committed_file(path: &str, action: &str) -> Value {
    json!({"changeId": uuid::Uuid::new_v4().simple().to_string(), "path": path, "action": action})
}

pub(super) fn write_result(params: &Value, output: Value, files: Vec<Value>) -> Value {
    if wants_receipts(params) {
        json!({"file_receipts_version": 1, "output": output, "file_changes": files})
    } else {
        output
    }
}

// ── Commands ────────────────────────────────────────────────────────

pub(super) struct DirRow {
    pub(super) name: String,
    pub(super) is_dir: bool,
    pub(super) is_file: bool,
    pub(super) is_symlink: bool,
    pub(super) size: Option<u64>,
    pub(super) modified: Option<i64>,
}

pub(super) fn mtime_secs(meta: &fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .map(|t| system_ns(t).div_euclid(1_000_000_000) as i64)
}

/// `read_tools._scan_directory_entries`: a bounded, sorted directory snapshot.
pub(super) fn scan_directory_entries(
    target: &Path,
    show_hidden: bool,
    include_directory_stat: bool,
    respect_project_ignores: bool,
    include_non_regular: bool,
) -> std::io::Result<(Vec<DirRow>, bool, usize)> {
    let mut rows = Vec::new();
    let mut scanned = 0;
    let mut truncated = false;
    for entry in fs::read_dir(target)? {
        if scanned >= LIST_DIR_SCAN_LIMIT {
            truncated = true;
            break;
        }
        scanned += 1;
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let (is_symlink, is_dir, is_file) = (kind.is_symlink(), kind.is_dir(), kind.is_file());
        if respect_project_ignores && is_dir && IGNORE_DIRS.contains(&name.as_str()) {
            continue;
        }
        if !is_dir && !is_file && !include_non_regular {
            continue;
        }
        let (mut size, mut modified) = (None, None);
        if is_file || include_directory_stat || include_non_regular {
            match fs::symlink_metadata(entry.path()) {
                Ok(meta) => {
                    size = (!is_dir).then_some(meta.len());
                    modified = mtime_secs(&meta);
                }
                Err(_) if is_file => continue,
                Err(_) => {}
            }
        }
        rows.push(DirRow {
            name,
            is_dir,
            is_file,
            is_symlink,
            size,
            modified,
        });
    }
    rows.sort_by(|a, b| {
        (!a.is_dir, a.name.to_lowercase(), &a.name).cmp(&(
            !b.is_dir,
            b.name.to_lowercase(),
            &b.name,
        ))
    });
    if rows.len() > LIST_DIR_ENTRY_LIMIT {
        rows.truncate(LIST_DIR_ENTRY_LIMIT);
        truncated = true;
    }
    Ok((rows, truncated, scanned))
}

pub(super) fn param_or_dot(params: &Value, key: &str) -> Value {
    params
        .get(key)
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!("."))
}

pub fn list_dir(params: &Value) -> Value {
    guarded((|| {
        let (_, target) = resolve(params, params.get("path"))?;
        if !target.is_dir() {
            return Err(format!(
                "not a directory: {}",
                py_repr_value(params.get("path"))
            ));
        }
        let shell = truthy(params.get("shell_compatible"));
        let (rows, truncated, scanned) = scan_directory_entries(
            &target,
            truthy(params.get("show_hidden")),
            !shell,
            !shell,
            shell,
        )
        .map_err(|e| {
            format!(
                "unable to list directory {}: {e}",
                py_repr_value(params.get("path"))
            )
        })?;
        let entries: Vec<Value> = rows
            .iter()
            .map(|row| {
                let kind = if row.is_dir {
                    "dir"
                } else if row.is_file {
                    "file"
                } else if row.is_symlink {
                    "symlink"
                } else {
                    "special"
                };
                json!({
                    "name": row.name,
                    "type": kind,
                    "size": row.size,
                    "modified": row.modified.map(|secs| {
                        let t = local_time(secs);
                        format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", t.0, t.1, t.2, t.3, t.4, t.5)
                    }),
                })
            })
            .collect();
        Ok(
            json!({"path": param_or_dot(params, "path"), "entries": entries, "truncated": truncated, "scanned": scanned}),
        )
    })())
}

/// Python text-mode decoding: UTF-8 with replacement, universal newlines.
pub(crate) fn decode_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

pub(super) fn extension_lower(path: &Path) -> String {
    path.extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

pub fn read_files(params: &Value) -> Value {
    guarded((|| {
        let (_, target) = resolve(params, params.get("path"))?;
        if !target.is_file() {
            return Err(format!("not a file: {}", py_repr_value(params.get("path"))));
        }
        let path = params.get("path").cloned().unwrap_or(Value::Null);
        let ext = extension_lower(&target);
        let file = fs::File::open(&target).map_err(io_error)?;
        let size = file.metadata().map_err(io_error)?.len();
        if BINARY_EXTS.contains(&ext.as_str()) {
            let mut data = Vec::new();
            file.take(MAX_BINARY_BYTES as u64 + 1)
                .read_to_end(&mut data)
                .map_err(io_error)?;
            stamp_read(&target);
            let truncated = data.len() > MAX_BINARY_BYTES;
            data.truncate(MAX_BINARY_BYTES);
            return Ok(
                json!({"path": path, "media": ext, "bytes": size, "truncated": truncated, "base64": base64_encode(&data)}),
            );
        }
        // Enough bytes for MAX_READ_CHARS + 1 decoded characters.
        let mut data = Vec::new();
        file.take(4 * (MAX_READ_CHARS as u64 + 2))
            .read_to_end(&mut data)
            .map_err(io_error)?;
        let text = decode_text(&data);
        let mut chars = text.char_indices();
        let truncated = text.chars().nth(MAX_READ_CHARS).is_some();
        let content = match chars.nth(MAX_READ_CHARS) {
            Some((cut, _)) => &text[..cut],
            None => &text[..],
        };
        stamp_read(&target);
        Ok(json!({"path": path, "content": content, "truncated": truncated, "size": size}))
    })())
}

pub fn write_file(params: &Value) -> Value {
    guarded((|| {
        let (root, target) = resolve(params, params.get("path"))?;
        let receipt = if wants_receipts(params) {
            Some(receipt_path(params.get("path"))?)
        } else {
            None
        };
        let Some(content) = params.get("content").and_then(Value::as_str) else {
            return Err("content must be a string".into());
        };
        check_write_allowed(&target)?;
        let snap = snapshot(&root, &target).map_err(io_error)?;
        atomic_write(&target, content).map_err(io_error)?;
        stamp_read(&target);
        let mut out = json!({"path": params.get("path").cloned().unwrap_or(Value::Null), "bytes": content.len()});
        if let Some(snap) = &snap {
            out["snapshot"] = json!(snap.display().to_string());
        }
        let action = if snap.is_some() { "written" } else { "created" };
        Ok(write_result(
            params,
            out,
            receipt
                .map(|p| vec![committed_file(&p, action)])
                .unwrap_or_default(),
        ))
    })())
}

pub fn apply_diff(params: &Value) -> Value {
    guarded((|| {
        let (root, target) = resolve(params, params.get("path"))?;
        let receipt = if wants_receipts(params) {
            Some(receipt_path(params.get("path"))?)
        } else {
            None
        };
        let search = params
            .get("search")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(search) = search else {
            return Err("search must be a non-empty string".into());
        };
        let Some(replace) = params.get("replace").map_or(Some(""), Value::as_str) else {
            return Err("replace must be a string".into());
        };
        let text = decode_text(&read_editable_file(
            &target,
            "apply_diff",
            params.get("path"),
        )?);
        let count = text.matches(search).count();
        if count == 0 {
            return Err("search text not found".into());
        }
        let replace_all = truthy(params.get("replace_all"));
        if count > 1 && !replace_all {
            return Err(format!(
                "search text matches {count} locations — narrow it or set replace_all=true"
            ));
        }
        let snap = snapshot(&root, &target).map_err(io_error)?;
        let new = if replace_all {
            text.replace(search, replace)
        } else {
            text.replacen(search, replace, 1)
        };
        atomic_write(&target, &new).map_err(io_error)?;
        stamp_read(&target);
        let mut out = json!({"path": params.get("path").cloned().unwrap_or(Value::Null), "replacements": if replace_all { count } else { 1 }});
        if let Some(snap) = snap {
            out["snapshot"] = json!(snap.display().to_string());
        }
        Ok(write_result(
            params,
            out,
            receipt
                .map(|p| vec![committed_file(&p, "patched")])
                .unwrap_or_default(),
        ))
    })())
}

/// `packages/tofu-core-rs/src/tools_catalog/project.retired_edit_operation_error`.
pub(super) fn retired_edit_operation_error(operation: Option<&Value>) -> Option<String> {
    let operation = match operation {
        None | Some(Value::Null) => return None,
        Some(Value::String(s)) if s == "replace" => return None,
        Some(other) => other,
    };
    let retired = "`operation` is retired: edit_file only replaces. Omit it.";
    Some(match operation.as_str() {
        Some("insert_after") => format!(
            "{retired} To insert after anchor A, put A in `anchor` and A followed by the new text in `content`: {{\"anchor\":\"A\",\"content\":\"A\\nNEW\"}}."
        ),
        Some("insert_before") => format!(
            "{retired} To insert before anchor A, put A in `anchor` and the new text followed by A in `content`: {{\"anchor\":\"A\",\"content\":\"NEW\\nA\"}}."
        ),
        Some("replace_all") => format!("{retired} To replace every match, set \"replace_all\": true on the edit."),
        _ => format!("{retired} Each edit is {{anchor, content}}, plus optional path and replace_all."),
    })
}

pub(super) fn edit_one(
    params: &Value,
    edit: &Value,
    committed: &mut Vec<Value>,
) -> Result<String, String> {
    let Some(edit) = edit.as_object() else {
        return Err("edit must be an object".into());
    };
    if let Some(retired) = retired_edit_operation_error(edit.get("operation")) {
        return Err(retired);
    }
    let Some(anchor) = edit
        .get("anchor")
        .and_then(Value::as_str)
        .filter(|a| !a.is_empty())
    else {
        return Err("anchor must be a non-empty string".into());
    };
    let Some(content) = edit.get("content").and_then(Value::as_str) else {
        return Err("content must be a string".into());
    };
    let batch_path = params.get("path").and_then(Value::as_str).unwrap_or("");
    let edit_path = match edit.get("path") {
        Some(p) if truthy(Some(p)) => p.clone(),
        _ => json!(batch_path),
    };
    if !truthy(Some(&edit_path)) {
        return Err("no file named — set the batch `path` or this edit's `path`".into());
    }
    let (root, target) = resolve(params, Some(&edit_path))?;
    let receipt = if wants_receipts(params) {
        Some(receipt_path(Some(&edit_path))?)
    } else {
        None
    };
    let mut text =
        String::from_utf8_lossy(&read_editable_file(&target, "edit_file", Some(&edit_path))?)
            .into_owned();
    let mut anchor = anchor.to_string();
    let mut matches = text.matches(anchor.as_str()).count();
    if matches == 0 {
        // Read tools expose universal newlines: try that spelling only after
        // exact matching, never before it.
        text = text.replace("\r\n", "\n").replace('\r', "\n");
        anchor = anchor.replace("\r\n", "\n").replace('\r', "\n");
        matches = text.matches(anchor.as_str()).count();
    }
    let replace_all = truthy(edit.get("replace_all"));
    if matches == 0 {
        return Err("anchor text not found".into());
    }
    if matches > 1 && !replace_all {
        return Err(format!(
            "anchor text matches {matches} locations — narrow it"
        ));
    }
    let new_text = if replace_all {
        text.replace(&anchor, content)
    } else {
        text.replacen(&anchor, content, 1)
    };
    snapshot(&root, &target).map_err(io_error)?;
    atomic_write(&target, &new_text).map_err(io_error)?;
    stamp_read(&target);
    if let Some(receipt) = receipt {
        committed.push(committed_file(&receipt, "patched"));
    }
    Ok(py_str(&edit_path))
}

/// Apply the unified replacement batch inside a declared root. The result is
/// the Python node's text report (`Applied N/M edits ...`).
pub fn edit_file(params: &Value) -> Value {
    let Some(edits) = params
        .get("edits")
        .and_then(Value::as_array)
        .filter(|e| !e.is_empty())
    else {
        return json!({"error": "edits must be a non-empty array"});
    };
    let mut lines = Vec::new();
    let mut committed = Vec::new();
    let (mut ok, mut failed) = (0, 0);
    for (i, edit) in edits.iter().take(EDIT_BATCH_LIMIT).enumerate() {
        let i = i + 1;
        match edit_one(params, edit, &mut committed) {
            Ok(path) => {
                ok += 1;
                lines.push(format!("[{i}] OK {path} [replace]"));
            }
            Err(error) => {
                failed += 1;
                let path = if edit.is_object() {
                    [edit.get("path"), params.get("path")]
                        .into_iter()
                        .flatten()
                        .find(|p| truthy(Some(p)))
                        .map(py_str)
                        .unwrap_or_else(|| "?".into())
                } else {
                    "?".into()
                };
                lines.push(format!("[{i}] FAIL {path}: {error}"));
            }
        }
    }
    let mut header = format!("Applied {ok}/{} edits", ok + failed);
    if failed > 0 {
        header.push_str(&format!(" ({failed} failed)"));
    }
    write_result(
        params,
        json!(format!("{header}\n{}", lines.join("\n"))),
        committed,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn atomic_write_ignores_preplanted_pid_tmp_symlink_and_preserves_umask() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        let outside = dir.path().join("sentinel.txt");
        fs::write(&outside, "untouched").unwrap();
        let mut predictable = target.as_os_str().to_owned();
        predictable.push(format!(".tofu-tmp-{}", std::process::id()));
        std::os::unix::fs::symlink(&outside, PathBuf::from(&predictable)).unwrap();

        atomic_write(&target, "fresh").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "fresh");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");

        let sibling = dir.path().join("default_umask.txt");
        fs::write(&sibling, "fresh").unwrap();
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            fs::metadata(&sibling).unwrap().permissions().mode() & 0o777,
            "atomic_write should preserve default umask"
        );
    }

    #[test]
    fn atomic_write_concurrent_writers_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let target = std::sync::Arc::new(dir.path().join("shared.txt"));
        let mut handles = Vec::new();
        for t in 0..8 {
            let target = target.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..20 {
                    atomic_write(&target, &format!("writer-{t}-iter-{i}")).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let final_text = fs::read_to_string(&*target).unwrap();
        assert!(final_text.starts_with("writer-"), "{final_text}");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tofu-tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let real = dir.path().join("outside.txt");
        fs::write(&real, "secret").unwrap();
        let link = root.join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(snapshot(&root, &link).is_err());
        assert!(read_editable_file(&link, "apply_diff", Some(&json!("link.txt"))).is_err());
        assert!(snapshot(&root, &root.join("missing.txt"))
            .unwrap()
            .is_none());

        let ceiling = crate::contract::limit("result_bytes_floor") as u64;
        let huge = root.join("huge.bin");
        let f = fs::File::create(&huge).unwrap();
        f.set_len(ceiling + 1).unwrap();
        drop(f);
        stamp_read(&huge);
        assert!(snapshot(&root, &huge).is_err());
        assert!(read_editable_file(&huge, "edit_file", Some(&json!("huge.bin"))).is_err());
    }
}
