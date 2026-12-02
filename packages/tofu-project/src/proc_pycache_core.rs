//! Pure-Rust `/proc` inspection, foreground command records, and Python
//! bytecode cache filesystem helpers for `process_group.py`,
//! `foreground_command_records.py`, and `python_bytecode_cache.py`.
//!
//! Zero `unsafe`, zero new crates.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use crate::error::{ProjectError, ProjectResult};

// ═══════════════════════════════════════════════════════════════════════════
//  process_group
// ═══════════════════════════════════════════════════════════════════════════

pub fn pg_read_process_fields(pid: i64) -> ProjectResult<Option<Vec<String>>> {
    let path = format!("/proc/{pid}/stat");
    let raw = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ProjectError::os(format!("{path}: {e}"))),
    };
    let Some(pos) = raw.iter().rposition(|&b| b == b')') else {
        return Err(ProjectError::runtime("Cannot parse process identity"));
    };
    let tail = String::from_utf8_lossy(&raw[pos + 1..]);
    let fields: Vec<String> = tail.split_whitespace().map(str::to_owned).collect();
    if fields.len() <= 19 {
        return Err(ProjectError::runtime("Incomplete process identity"));
    }
    Ok(Some(fields))
}

pub fn pg_descendant_pids(root_pid: i64, use_children_files: bool) -> Vec<i64> {
    if use_children_files {
        let mut found: Vec<i64> = Vec::new();
        let mut seen: HashSet<i64> = HashSet::new();
        seen.insert(root_pid);
        let mut pending: Vec<i64> = vec![root_pid];
        while let Some(parent) = pending.pop() {
            let Ok(rd) = fs::read_dir(format!("/proc/{parent}/task")) else {
                continue;
            };
            for entry in rd.flatten() {
                let tid = entry.file_name().to_string_lossy().into_owned();
                if !tid.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                let Ok(raw) = fs::read(format!("/proc/{parent}/task/{tid}/children")) else {
                    continue;
                };
                let text = String::from_utf8_lossy(&raw);
                for tok in text.split_whitespace() {
                    if let Ok(pid) = tok.parse::<i64>() {
                        if pid > 1 && seen.insert(pid) {
                            found.push(pid);
                            pending.push(pid);
                        }
                    }
                }
            }
        }
        return found;
    }

    // Fallback: single /proc/<pid>/stat parent-link pass.
    let Ok(rd) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name.parse::<i64>() else {
            continue;
        };
        let Ok(raw) = fs::read(format!("/proc/{name}/stat")) else {
            continue;
        };
        let Some(pos) = raw.iter().rposition(|&b| b == b')') else {
            continue;
        };
        let tail = String::from_utf8_lossy(&raw[pos + 1..]);
        let mut parts = tail.split_whitespace();
        let _state = parts.next();
        if let Some(ppid_s) = parts.next() {
            if let Ok(ppid) = ppid_s.parse::<i64>() {
                children.entry(ppid).or_default().push(pid);
            }
        }
    }
    let mut found: Vec<i64> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    seen.insert(root_pid);
    let mut pending: Vec<i64> = vec![root_pid];
    while let Some(cur) = pending.pop() {
        if let Some(kids) = children.get(&cur) {
            for &pid in kids {
                if seen.insert(pid) {
                    found.push(pid);
                    pending.push(pid);
                }
            }
        }
    }
    found
}

/// Scan `/proc` for live members of `pgid` (Linux).
/// Returns `{"live": bool, "permission_error": bool}`.
pub fn pg_scan_group_live_members(pgid: i64, proc_root: &str) -> Value {
    let root = if proc_root.is_empty() {
        "/proc"
    } else {
        proc_root
    };
    let Ok(rd) = fs::read_dir(root) else {
        return json!({"live": false, "permission_error": false});
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let raw = match fs::read(format!("{root}/{name}/stat")) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return json!({"live": false, "permission_error": true});
            }
            Err(_) => continue,
        };
        let Some(pos) = raw.iter().rposition(|&b| b == b')') else {
            continue;
        };
        let tail = String::from_utf8_lossy(&raw[pos + 1..]);
        let fields: Vec<&str> = tail.split_whitespace().collect();
        if fields.len() <= 19 {
            continue;
        }
        let pgrp: i64 = fields[2].parse().unwrap_or(-1);
        if pgrp != pgid {
            continue;
        }
        let state = fields[0];
        let num_threads: i64 = fields[17].parse().unwrap_or(1);
        if (state != "Z" && state != "X") || num_threads > 1 {
            return json!({"live": true, "permission_error": false});
        }
    }
    json!({"live": false, "permission_error": false})
}

/// Discover groups escaped by descendants of `leader_pid` (pure `/proc` stat).
pub fn pg_escaped_descendant_groups(
    leader_pid: i64,
    pgid: i64,
    current_pgrp: i64,
    birth: Option<&str>,
    use_children_files: bool,
) -> Vec<i64> {
    let Ok(Some(leader_fields)) = pg_read_process_fields(leader_pid) else {
        return Vec::new();
    };
    let observed = leader_fields[19].as_str();
    let session: i64 = leader_fields[3].parse().unwrap_or(-1);
    let expected = birth.unwrap_or(observed);
    if observed != expected {
        return Vec::new();
    }
    let descendants = pg_descendant_pids(leader_pid, use_children_files);
    let led: HashSet<i64> = descendants.iter().copied().collect();
    let mut groups: Vec<i64> = Vec::new();
    for pid in descendants {
        let Ok(Some(fields)) = pg_read_process_fields(pid) else {
            continue;
        };
        let group: i64 = fields[2].parse().unwrap_or(-1);
        let pid_session: i64 = fields[3].parse().unwrap_or(-1);
        let in_session = session == leader_pid && pid_session == session;
        if group != pgid
            && group != current_pgrp
            && group > 1
            && !groups.contains(&group)
            && (led.contains(&group) || in_session)
        {
            groups.push(group);
        }
    }
    let Ok(Some(after_fields)) = pg_read_process_fields(leader_pid) else {
        return Vec::new();
    };
    if after_fields[19] != expected {
        return Vec::new();
    }
    groups
}

// ═══════════════════════════════════════════════════════════════════════════
//  foreground_command_records
// ═══════════════════════════════════════════════════════════════════════════

pub fn fcr_write_record(root: &str, path: &str, record: &Value) -> ProjectResult<()> {
    fs::create_dir_all(root).map_err(|e| ProjectError::os(format!("mkdir {root}: {e}")))?;
    let tmp = format!("{path}.tmp");
    let bytes = serde_json::to_vec(record).map_err(|e| ProjectError::value(e.to_string()))?;
    fs::write(&tmp, &bytes).map_err(|e| ProjectError::os(format!("write {tmp}: {e}")))?;
    fs::rename(&tmp, path).map_err(|e| ProjectError::os(format!("rename {tmp} -> {path}: {e}")))?;
    Ok(())
}

pub fn fcr_list_records(root: &str) -> ProjectResult<Vec<Value>> {
    let rd = match fs::read_dir(root) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(ProjectError::os(format!("readdir {root}: {e}"))),
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".json") || n.ends_with(".json.tmp"))
        .collect();
    names.sort();
    let root_p = Path::new(root);
    let mut out = Vec::new();
    for name in names {
        let full = root_p.join(&name);
        let full_s = full.to_string_lossy().into_owned();
        let rec = fs::read_to_string(&full)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(|v| v.is_object() && v.get("owner").is_some_and(Value::is_object))
            .unwrap_or(Value::Null);
        out.push(json!({"path": full_s, "name": name, "record": rec}));
    }
    Ok(out)
}

pub fn fcr_classify_owner(owner: &Value, current: &Value) -> &'static str {
    if owner.get("host") != current.get("host")
        || owner.get("pid_namespace") != current.get("pid_namespace")
    {
        return "foreign";
    }
    if owner.get("boot") != current.get("boot") {
        return "previous_boot";
    }
    if owner.get("pid") == current.get("pid") && owner.get("started") == current.get("started") {
        return "dead";
    }
    "probe"
}

pub fn fcr_leader_state(pid: i64, token: &str) -> &'static str {
    let path = format!("/proc/{pid}/stat");
    let raw = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return "gone",
        Err(_) => return "unknown",
    };
    let Some(pos) = raw.iter().rposition(|&b| b == b')') else {
        return "unknown";
    };
    let tail = String::from_utf8_lossy(&raw[pos + 1..]);
    let fields: Vec<&str> = tail.split_whitespace().collect();
    if fields.len() <= 19 {
        return "unknown";
    }
    if fields[19] == token {
        "same"
    } else {
        "other"
    }
}

pub fn fcr_surviving(
    root: &str,
    conv_id: &str,
    tool_call_ids: &[String],
) -> ProjectResult<Vec<Value>> {
    let wanted: HashSet<&str> = tool_call_ids
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let items = fcr_list_records(root)?;
    let mut found = Vec::new();
    for item in items {
        let Some(rec) = item.get("record").filter(|v| v.is_object()) else {
            continue;
        };
        let call_id = rec
            .get("tool_call_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !wanted.contains(call_id) {
            continue;
        }
        let rec_conv = rec.get("conv_id").and_then(Value::as_str).unwrap_or("");
        if !conv_id.is_empty() && !rec_conv.is_empty() && rec_conv != conv_id {
            continue;
        }
        found.push(rec.clone());
    }
    Ok(found)
}

// ═══════════════════════════════════════════════════════════════════════════
//  python_bytecode_cache
// ═══════════════════════════════════════════════════════════════════════════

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
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    let lex = normalize_lex(path);
    let mut cur = lex.as_path();
    let mut tail = Vec::new();
    loop {
        if let Ok(c) = fs::canonicalize(cur) {
            let mut r = c;
            for part in tail.into_iter().rev() {
                r.push(part);
            }
            return r;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(p), Some(n)) => {
                tail.push(n.to_os_string());
                cur = p;
            }
            _ => return lex,
        }
    }
}

fn is_executable_file(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(m) => (m.mode() & 0o170000) == 0o100000 && (m.mode() & 0o111) != 0,
        Err(_) => false,
    }
}

pub fn pyc_resolve_interpreter(executable: &str, cwd: &str, path_env: &str) -> Option<String> {
    if executable.contains('/') {
        let p = Path::new(executable);
        let cand = if p.is_absolute() {
            p.to_path_buf()
        } else {
            Path::new(cwd).join(p)
        };
        let resolved = fs::canonicalize(&cand).ok()?;
        return if is_executable_file(&resolved) {
            Some(resolved.to_string_lossy().into_owned())
        } else {
            None
        };
    }
    for dir in path_env.split(':') {
        if dir.is_empty() {
            continue;
        }
        let cand = Path::new(dir).join(executable);
        if is_executable_file(&cand) {
            let resolved = fs::canonicalize(&cand).unwrap_or(cand);
            return Some(resolved.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn pyc_validate_cache_root(
    cache_root: &str,
    tempdir: &str,
    home: &str,
    cwd: &str,
) -> Option<String> {
    let p = Path::new(cache_root);
    if !p.is_absolute() {
        return None;
    }
    if let Ok(meta) = fs::symlink_metadata(p) {
        if (meta.mode() & 0o170000) == 0o120000 {
            return None;
        }
    }
    let resolved = realpath_best_effort(p);
    if resolved.parent().is_none() || resolved.parent() == Some(resolved.as_path()) {
        return None;
    }
    let broad = [
        PathBuf::from("/"),
        realpath_best_effort(Path::new(tempdir)),
        realpath_best_effort(Path::new(home)),
        realpath_best_effort(Path::new(cwd)),
    ];
    if broad.iter().any(|b| b == &resolved) {
        return None;
    }
    Some(resolved.to_string_lossy().into_owned())
}

pub fn pyc_ensure_private_dir(path: &str, uid: u32) -> ProjectResult<()> {
    let p = Path::new(path);
    let existed = fs::symlink_metadata(p).is_ok();
    fs::create_dir_all(p).map_err(|e| ProjectError::os(format!("mkdir {path}: {e}")))?;
    let meta =
        fs::symlink_metadata(p).map_err(|e| ProjectError::os(format!("lstat {path}: {e}")))?;
    let ft = meta.mode() & 0o170000;
    if ft != 0o040000 || meta.uid() != uid || (existed && (meta.mode() & 0o077) != 0) {
        return Err(ProjectError::value(
            "python bytecode cache directory is not privately owned",
        ));
    }
    if !existed {
        fs::set_permissions(p, fs::Permissions::from_mode(0o700))
            .map_err(|e| ProjectError::os(format!("chmod {path}: {e}")))?;
    }
    Ok(())
}

pub fn pyc_contains_bytecode(prefix: &str, max_entries: usize) -> bool {
    let mut stack = vec![PathBuf::from(prefix)];
    let mut scanned = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            scanned += 1;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Ok(ft) = entry.file_type() {
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    stack.push(entry.path());
                } else if name.ends_with(".pyc") {
                    return true;
                }
            }
            if scanned >= max_entries {
                return false;
            }
        }
    }
    false
}

pub fn pyc_has_seeded_marker(namespace: &str) -> bool {
    let p = Path::new(namespace).join(".seeded");
    fs::symlink_metadata(&p)
        .map(|m| (m.mode() & 0o170000) == 0o100000)
        .unwrap_or(false)
}

pub fn pyc_touch_marker(path: &str) -> ProjectResult<()> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(|e| ProjectError::os(format!("touch {path}: {e}")))?;
    let now = std::time::SystemTime::now();
    let _ = file.set_times(fs::FileTimes::new().set_accessed(now).set_modified(now));
    Ok(())
}
