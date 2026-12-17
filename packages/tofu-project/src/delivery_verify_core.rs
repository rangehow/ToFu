//! Pure-Rust domain & filesystem helpers for:
//! - `portable_sandbox`
//! - `git_object_maintenance`
//! - `git_inspection_execution`
//! - `task_spares`
//! - `delivery`
//! - `task_delta_delivery`
//! - `landing_verification`
//! - `verification`
//! - `integration_radar`
//!
//! Zero `unsafe`, zero new crates.

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

use crate::error::{ProjectError, ProjectResult};
use crate::fs_compat::read_regular_nofollow_bounded;
use crate::worktree_prune::MAX_GIT_POINTER_BYTES;

fn read_regular_utf8_bounded(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let bytes = read_regular_nofollow_bounded(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

// ═══════════════════════════════════════════════════════════════════════════
//  Shared small utilities (POSIX shlex.quote, path norm/realpath)
// ═══════════════════════════════════════════════════════════════════════════

fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_owned();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

fn shlex_join(words: &[String]) -> String {
    words
        .iter()
        .map(|w| shlex_quote(w))
        .collect::<Vec<_>>()
        .join(" ")
}

fn lexical_normpath(path: &str) -> String {
    let is_abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(&last) = parts.last() {
                    if last != ".." {
                        parts.pop();
                    } else if !is_abs {
                        parts.push("..");
                    }
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if is_abs {
        if parts.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", parts.join("/"))
        }
    } else if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

/// Best-effort Python `os.path.realpath` equivalent (resolves longest existing prefix).
fn realpath_like(p: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(p) {
        return c;
    }
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    };
    let mut cur = abs.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    let mut base = fs::canonicalize(cur)
        .unwrap_or_else(|_| PathBuf::from(lexical_normpath(&cur.to_string_lossy())));
    for part in suffix.into_iter().rev() {
        base.push(part);
    }
    PathBuf::from(lexical_normpath(&base.to_string_lossy()))
}

fn is_executable_file(p: &Path) -> bool {
    crate::fs_compat::is_executable_file(p)
}

use tofu_bytes_util::sha256_hex_str as sha256_hex;

// ═══════════════════════════════════════════════════════════════════════════
//  1. portable_sandbox
// ═══════════════════════════════════════════════════════════════════════════

pub fn ps_which(binary: &str, path_env: &str) -> Option<String> {
    for dir in path_env.split(':') {
        let p = if dir.is_empty() {
            PathBuf::from(binary)
        } else {
            Path::new(dir).join(binary)
        };
        if is_executable_file(&p) {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn ps_real_binary(name: &str, path_env: &str) -> Option<String> {
    let suffix = ".tofu_sandbox/bin";
    for dir in path_env.split(':') {
        if dir.ends_with(suffix) {
            continue;
        }
        let p = if dir.is_empty() {
            PathBuf::from(name)
        } else {
            Path::new(dir).join(name)
        };
        if is_executable_file(&p) {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    [format!("/bin/{name}"), format!("/usr/bin/{name}")]
        .into_iter()
        .find(|fallback| Path::new(fallback).is_file())
}

fn render_shim(verb: &str, real: &str) -> String {
    format!(
        "#!/bin/sh\n\
# Auto-generated portable sandbox shim for restricted agent runs. Refuses to\n\
# {verb} absolute paths outside the workspace ($TOFU_WS). Do not edit.\n\
ws=\"${{TOFU_WS:-}}\"\n\
real=\"{real}\"\n\
if [ -z \"$ws\" ] || [ -z \"$real\" ]; then exec \"$real\" \"$@\"; fi\n\
for a in \"$@\"; do\n\
  case \"$a\" in\n\
    -*) continue ;;          # flags\n\
    /*|~*) ;;                 # absolute / home — must check\n\
    *) continue ;;            # relative — inside cwd, allowed\n\
  esac\n\
  # strip wildcard tail; resolve symlinks best-effort\n\
  t=$(readlink -f \"$a\" 2>/dev/null || printf '%s' \"$a\")\n\
  case \"$t/\" in\n\
    \"$ws\"/*) ;;               # inside workspace → ok\n\
    *) echo \"tofu-sandbox: refused to {verb} path outside workspace: $a\" >&2\n\
       exit 13 ;;\n\
  esac\n\
done\n\
exec \"$real\" \"$@\"\n"
    )
}

pub fn ps_ensure_shim_dir(workspace: &str, path_env: &str) -> Value {
    let shim_dir = Path::new(workspace).join(".tofu_sandbox").join("bin");
    if let Err(e) = fs::create_dir_all(&shim_dir) {
        return json!({"shim_dir": Value::Null, "error": e.to_string()});
    }
    const SHIMMED: [(&str, &str); 4] = [
        ("rm", "remove"),
        ("rmdir", "remove"),
        ("unlink", "remove"),
        ("mv", "move"),
    ];
    for (name, verb) in SHIMMED {
        let Some(real) = ps_real_binary(name, path_env) else {
            continue;
        };
        let path = shim_dir.join(name);
        let body = render_shim(verb, &real);
        let existing = read_regular_utf8_bounded(&path, MAX_PAYLOAD_BYTES as u64).ok();
        if existing.as_deref() != Some(body.as_str()) {
            if let Err(e) = crate::state_file::write_atomic_mode(&path, body.as_bytes(), 0o755) {
                return json!({"shim_dir": Value::Null, "error": e.to_string()});
            }
        }
    }
    json!({"shim_dir": shim_dir.to_string_lossy().into_owned(), "error": Value::Null})
}

pub fn ps_prepare_env(existing_path: &str, workspace: &str, host_path: &str) -> Value {
    let ws = realpath_like(Path::new(workspace))
        .to_string_lossy()
        .into_owned();
    let mut updates = Map::new();
    updates.insert("TOFU_WS".to_owned(), Value::String(ws.clone()));
    updates.insert("HOME".to_owned(), Value::String(ws.clone()));
    let tmp = Path::new(&ws).join(".tmp");
    let mut tmp_err: Option<String> = None;
    match fs::create_dir_all(&tmp) {
        Ok(()) => {
            let tmp_s = tmp.to_string_lossy().into_owned();
            updates.insert("TMPDIR".to_owned(), Value::String(tmp_s.clone()));
            updates.insert("TMP".to_owned(), Value::String(tmp_s.clone()));
            updates.insert("TEMP".to_owned(), Value::String(tmp_s));
        }
        Err(e) => tmp_err = Some(e.to_string()),
    }
    let shim_res = ps_ensure_shim_dir(&ws, host_path);
    let shim_err = shim_res
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(shim_dir) = shim_res.get("shim_dir").and_then(Value::as_str) {
        updates.insert(
            "PATH".to_owned(),
            Value::String(format!("{shim_dir}:{existing_path}")),
        );
    }
    json!({
        "updates": updates,
        "tmp_error": tmp_err,
        "shim_error": shim_err,
    })
}

pub fn ps_wrap_bwrap(
    full_command: &str,
    workspace: &str,
    writable_cache_dir: Option<&str>,
    current_uid: u32,
) -> Value {
    let ws = realpath_like(Path::new(workspace))
        .to_string_lossy()
        .into_owned();
    let mut inner: Vec<String> = vec![
        "bwrap".to_owned(),
        "--ro-bind".to_owned(),
        "/".to_owned(),
        "/".to_owned(),
        "--dev".to_owned(),
        "/dev".to_owned(),
        "--bind".to_owned(),
        ws.clone(),
        ws.clone(),
    ];
    let mut unsafe_cache = false;
    if let Some(raw_cache) = writable_cache_dir {
        if !raw_cache.is_empty() {
            let cache_p = realpath_like(Path::new(raw_cache));
            let private = fs::symlink_metadata(&cache_p)
                .map(|m| {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::{MetadataExt, PermissionsExt};
                        cache_p.is_absolute()
                            && m.file_type().is_dir()
                            && !m.file_type().is_symlink()
                            && m.uid() == current_uid
                            && (m.permissions().mode() & 0o077) == 0
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = current_uid;
                        cache_p.is_absolute()
                            && m.file_type().is_dir()
                            && !m.file_type().is_symlink()
                    }
                })
                .unwrap_or(false);
            if private {
                let cs = cache_p.to_string_lossy().into_owned();
                inner.push("--bind".to_owned());
                inner.push(cs.clone());
                inner.push(cs);
            } else {
                unsafe_cache = true;
            }
        }
    }
    inner.extend([
        "--chdir".to_owned(),
        ws,
        "--unshare-all".to_owned(),
        "--share-net".to_owned(),
        "sh".to_owned(),
        "-c".to_owned(),
        full_command.to_owned(),
    ]);
    json!({
        "command": shlex_join(&inner),
        "unsafe_cache_dir": unsafe_cache,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
//  2. git_object_maintenance
// ═══════════════════════════════════════════════════════════════════════════

pub fn gom_parse_object_counts(stdout: &str) -> Map<String, Value> {
    let mut counts = Map::new();
    for line in stdout.lines() {
        if let Some((key, val)) = line.split_once(':') {
            let trimmed = val.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = trimmed.parse::<i64>() {
                    counts.insert(key.to_owned(), json!(n));
                }
            }
        }
    }
    counts
}

pub fn gom_format_counts(label: &str, counts: &Value) -> String {
    let g = |k: &str| counts.get(k).and_then(Value::as_i64).unwrap_or(0);
    format!(
        "{label}: loose={} loose_kib={} packs={} pack_kib={} garbage={}",
        g("count"),
        g("size"),
        g("packs"),
        g("size-pack"),
        g("garbage")
    )
}

fn split_graph_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:commit-graph-chain|graph-[0-9a-f]{40,64}\.graph)$").expect("valid regex")
    })
}

pub fn gom_remove_unused_commit_graph(common_dir: &str) -> ProjectResult<Vec<String>> {
    let common = Path::new(common_dir);
    let info = common.join("objects").join("info");
    let split = info.join("commit-graphs");
    let mut files = vec![info.join("commit-graph")];
    if split.is_dir() {
        if let Ok(rd) = fs::read_dir(&split) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if split_graph_re().is_match(&name) {
                    files.push(entry.path());
                }
            }
        }
    }
    let mut removed = Vec::new();
    for path in files {
        if path.is_file() {
            fs::remove_file(&path)
                .map_err(|e| ProjectError::os(format!("unlink {}: {e}", path.display())))?;
            let rel = path
                .strip_prefix(common)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            removed.push(rel);
        }
    }
    if split.is_dir() {
        let empty = fs::read_dir(&split)
            .map(|mut rd| rd.next().is_none())
            .unwrap_or(false);
        if empty {
            let _ = fs::remove_dir(&split);
        }
    }
    Ok(removed)
}

pub fn gom_format_report(
    counts: &Value,
    worktrees_stdout: &str,
    prune_stdout: &str,
    expiry: &str,
    graph_status: &str,
    shallow: bool,
) -> Vec<String> {
    let mut lines = Vec::with_capacity(4);
    lines.push(gom_format_counts("objects", counts));
    let worktrees: Vec<&str> = worktrees_stdout
        .split("\n\n")
        .filter(|entry| entry.starts_with("worktree "))
        .collect();
    let missing = worktrees
        .iter()
        .filter(|entry| entry.contains("\nprunable "))
        .count();
    lines.push(format!(
        "worktrees: {} (directory missing, still kept as roots: {})",
        worktrees.len(),
        missing
    ));
    let candidates: Vec<&str> = prune_stdout.split_whitespace().collect();
    let mut kinds: Vec<(String, usize)> = Vec::new();
    for kind in candidates.iter().skip(1).step_by(2) {
        if let Some(slot) = kinds.iter_mut().find(|(k, _)| k == kind) {
            slot.1 += 1;
        } else {
            kinds.push(((*kind).to_owned(), 1));
        }
    }
    let kinds_repr = format!(
        "{{{}}}",
        kinds
            .iter()
            .map(|(k, v)| format!("'{k}': {v}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    lines.push(format!(
        "prune --expire={expiry} would remove {} loose objects {kinds_repr}",
        candidates.len() / 2
    ));
    let shallow_note = if shallow {
        " (shallow repository: --apply removes it, Git cannot use it)"
    } else {
        ""
    };
    lines.push(format!("commit-graph: {graph_status}{shallow_note}"));
    lines
}

pub fn gom_read_record(common_dir: &str) -> Value {
    let p = Path::new(common_dir).join("tofu-maintenance.json");
    match read_regular_utf8_bounded(&p, MAX_PAYLOAD_BYTES as u64)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    {
        Some(v) => v,
        None => Value::Null,
    }
}

pub fn gom_record_pass(
    common_dir: &str,
    after: &Value,
    expire_days: i64,
    now_s: f64,
    pid: u32,
) -> ProjectResult<()> {
    let common = Path::new(common_dir);
    let record = json!({
        "finishedAt": now_s,
        "looseAfter": after.get("count").and_then(Value::as_i64).unwrap_or(0),
        "packsAfter": after.get("packs").and_then(Value::as_i64).unwrap_or(0),
        "expireDays": expire_days,
    });
    let _ = pid;
    let target = common.join("tofu-maintenance.json");
    let body = format!(
        "{}\n",
        serde_json::to_string(&record)
            .map_err(|e| ProjectError::value(format!("json encode failed: {e}")))?
    );
    crate::state_file::write_atomic(&target, body.as_bytes())
        .map_err(|e| ProjectError::os(format!("write {}: {e}", target.display())))?;
    Ok(())
}

pub fn gom_due_reason(
    counts: &Value,
    record: Option<&Value>,
    loose_limit: i64,
    pack_limit: i64,
    now_s: f64,
    min_expire_days: i64,
) -> String {
    let loose = counts.get("count").and_then(Value::as_i64).unwrap_or(0);
    let packs = counts.get("packs").and_then(Value::as_i64).unwrap_or(0);
    if pack_limit > 0 && packs > pack_limit {
        return format!("{packs} packs > gc.autoPackLimit {pack_limit}");
    }
    if loose_limit <= 0 {
        return String::new();
    }
    let rec_obj = record.and_then(Value::as_object);
    let residue = rec_obj
        .and_then(|m| m.get("looseAfter"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if loose - residue > loose_limit {
        return format!(
            "{} loose objects since the last pass > gc.auto {loose_limit}",
            loose - residue
        );
    }
    if let Some(m) = rec_obj {
        if !m.is_empty() && residue > loose_limit && loose > loose_limit {
            let finished = m.get("finishedAt").and_then(Value::as_f64).unwrap_or(0.0);
            let exp_days = m
                .get("expireDays")
                .and_then(Value::as_i64)
                .unwrap_or(min_expire_days);
            let expires = finished + 86400.0 * (exp_days as f64);
            if now_s >= expires {
                return format!(
                    "the last pass left {residue} loose objects and their expiry has passed"
                );
            }
        }
    }
    String::new()
}

// ═══════════════════════════════════════════════════════════════════════════
//  3. git_inspection_execution
// ═══════════════════════════════════════════════════════════════════════════

pub fn gie_in_command_text(
    command: &str,
    start: usize,
    end: usize,
    ranges: &[(usize, usize)],
) -> bool {
    let chars: Vec<char> = command.chars().collect();
    if start > end || end > chars.len() {
        return false;
    }
    let seg: String = chars[start..end].iter().collect();
    let seg_len = seg.chars().count();
    let ltrimmed = seg.trim_start().chars().count();
    let rtrimmed = seg.trim_end().chars().count();
    let s = start + (seg_len - ltrimmed);
    let e = start + rtrimmed;
    ranges.iter().any(|&(first, last)| first <= s && e <= last)
}

pub fn gie_observes_index(subcommand: &str, words: &[String]) -> bool {
    if matches!(subcommand, "status" | "diff" | "ls-files" | "blame") {
        return true;
    }
    subcommand == "describe"
        && words.iter().any(|w| {
            let head = w.split_once('=').map_or(w.as_str(), |(k, _)| k);
            matches!(head, "--dirty" | "--broken")
        })
}

pub fn gie_refreshes_despite_optional_locks(subcommand: &str, words: &[String]) -> bool {
    subcommand == "diff" || (subcommand == "describe" && gie_observes_index(subcommand, words))
}

pub fn gie_resolve_index_path(
    cwd: &str,
    git_index_file: Option<&str>,
    git_dir: Option<&str>,
    checkout_root: Option<&str>,
) -> ProjectResult<Option<String>> {
    if let Some(gif) = git_index_file.filter(|s| !s.is_empty()) {
        let joined = if Path::new(gif).is_absolute() {
            gif.to_owned()
        } else {
            Path::new(cwd).join(gif).to_string_lossy().into_owned()
        };
        return Ok(Some(lexical_normpath(&joined)));
    }
    if let Some(gd) = git_dir.filter(|s| !s.is_empty()) {
        let joined = if Path::new(gd).is_absolute() {
            gd.to_owned()
        } else {
            Path::new(cwd).join(gd).to_string_lossy().into_owned()
        };
        return Ok(Some(
            Path::new(&lexical_normpath(&joined))
                .join("index")
                .to_string_lossy()
                .into_owned(),
        ));
    }
    let Some(root) = checkout_root.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let marker = Path::new(root).join(".git");
    if marker.is_dir() {
        return Ok(Some(marker.join("index").to_string_lossy().into_owned()));
    }
    let pointer = read_regular_utf8_bounded(&marker, MAX_GIT_POINTER_BYTES)
        .map_err(|e| ProjectError::os(format!("Cannot resolve private Git index source: {e}")))?;
    let trimmed = pointer.trim();
    let Some(rest) = trimmed.strip_prefix("gitdir: ") else {
        return Err(ProjectError::value(
            "Invalid readonly Git directory pointer",
        ));
    };
    let target = Path::new(root).join(rest);
    let resolved = realpath_like(&target);
    Ok(Some(resolved.join("index").to_string_lossy().into_owned()))
}

pub fn gie_rewrite_segments(command: &str, plans: &[Value]) -> String {
    if plans.is_empty() {
        return command.to_owned();
    }
    let mut chars: Vec<char> = command.chars().collect();
    let mut replacements: Vec<(usize, usize, String)> = Vec::with_capacity(plans.len());
    for plan in plans {
        let start = plan.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
        let end = plan.get("end").and_then(Value::as_u64).unwrap_or(0) as usize;
        let mut words: Vec<String> = plan
            .get("words")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let remove_opt = plan
            .get("remove_optional_locks")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if remove_opt {
            if let Some(pos) = words.iter().position(|w| w == "--no-optional-locks") {
                words.remove(pos);
            }
        }
        let mut source = shlex_join(&words);
        if let Some(priv_idx) = plan.get("private_index").and_then(Value::as_str) {
            let snap = plan
                .get("snapshot_at_execution")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !snap {
                source = format!("GIT_INDEX_FILE={} {source}", shlex_quote(priv_idx));
            } else {
                let mut cmd_argv = vec![
                    plan.get("python_executable")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    "-I".to_owned(),
                    "-S".to_owned(),
                    plan.get("snapshot_child_path")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    plan.get("directory_steps_json")
                        .and_then(Value::as_str)
                        .unwrap_or("[]")
                        .to_owned(),
                    priv_idx.to_owned(),
                    "--".to_owned(),
                ];
                cmd_argv.extend(words);
                source = shlex_join(&cmd_argv);
            }
        }
        replacements.push((start, end, source));
    }
    for (start, end, source) in replacements.into_iter().rev() {
        let s = start.min(chars.len());
        let e = end.min(chars.len());
        let mut spliced: Vec<char> = Vec::with_capacity(chars.len() + source.len() + 2);
        spliced.extend_from_slice(&chars[..s]);
        spliced.push(' ');
        spliced.extend(source.chars());
        spliced.push(' ');
        spliced.extend_from_slice(&chars[e..]);
        chars = spliced;
    }
    chars.into_iter().collect::<String>().trim().to_owned()
}

// ═══════════════════════════════════════════════════════════════════════════
//  4. task_spares
// ═══════════════════════════════════════════════════════════════════════════

pub fn ts_scratch_path(
    checkout: &str,
    workspace_roots: &[String],
    scratch_root: &str,
) -> Option<String> {
    let co = Path::new(checkout);
    let owner = co.parent()?;
    let owner_name = owner.file_name()?.to_str()?;
    if !owner_name.starts_with('u')
        || owner_name.len() < 2
        || !owner_name[1..].bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let grand = owner.parent()?.parent()?;
    let reciprocal = realpath_like(grand);
    let matches_root = workspace_roots
        .iter()
        .any(|r| realpath_like(Path::new(r)) == reciprocal);
    if !matches_root {
        return None;
    }
    let co_name = co.file_name()?.to_str()?;
    let identity = realpath_like(owner).join(co_name);
    let digest = &sha256_hex(&identity.to_string_lossy())[..12];
    Some(
        Path::new(scratch_root)
            .join(digest)
            .to_string_lossy()
            .into_owned(),
    )
}

pub fn ts_list_spares(directory: &str, prefix: &str) -> Vec<String> {
    let Ok(rd) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut items: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
        .map(|e| e.path().to_string_lossy().into_owned())
        .collect();
    items.sort();
    items
}

pub fn ts_admin_dir(checkout: &str) -> Option<String> {
    let co = Path::new(checkout);
    let marker = read_regular_utf8_bounded(&co.join(".git"), MAX_GIT_POINTER_BYTES).ok()?;
    let trimmed = marker.trim();
    let rest = trimmed.strip_prefix("gitdir:")?.trim();
    let p = Path::new(rest);
    let resolved = if p.is_absolute() {
        p.to_path_buf()
    } else {
        realpath_like(&co.join(p))
    };
    if resolved.is_dir() {
        Some(resolved.to_string_lossy().into_owned())
    } else {
        None
    }
}

pub fn ts_spare_head(spare: &str) -> String {
    let Some(admin) = ts_admin_dir(spare) else {
        return String::new();
    };
    let Ok(raw) = read_regular_utf8_bounded(&Path::new(&admin).join("HEAD"), MAX_GIT_POINTER_BYTES)
    else {
        return String::new();
    };
    let val = raw.trim();
    if val.is_ascii()
        && val
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        val.to_owned()
    } else {
        String::new()
    }
}

pub fn ts_sorted_spares_for_take(directory: &str, prefix: &str, revision: &str) -> Vec<String> {
    let mut spares = ts_list_spares(directory, prefix);
    spares.sort_by(|a, b| {
        let a_match = ts_spare_head(a) == revision;
        let b_match = ts_spare_head(b) == revision;
        let a_name = Path::new(a)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let b_name = Path::new(b)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        (b_match, b_name).cmp(&(a_match, a_name))
    });
    spares
}

pub fn ts_name_repository(directory: &str, root: &str, suffix: &str) -> ProjectResult<()> {
    let _ = suffix;
    let dir = Path::new(directory);
    let marker = dir.join(".repository");
    if let Ok(existing) = read_regular_utf8_bounded(&marker, MAX_GIT_POINTER_BYTES) {
        if existing == root {
            return Ok(());
        }
    }
    crate::state_file::write_atomic(&marker, root.as_bytes())
        .map_err(|e| ProjectError::os(format!("write {}: {e}", marker.display())))?;
    Ok(())
}

pub fn ts_discover_warm_roots(local_root: &str, marker_name: &str) -> Vec<Value> {
    let Ok(rd) = fs::read_dir(local_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let Ok(root_s) = read_regular_utf8_bounded(&p.join(marker_name), MAX_GIT_POINTER_BYTES)
        else {
            continue;
        };
        if Path::new(&root_s).is_dir() {
            out.push(json!({
                "dir_name": entry.file_name().to_string_lossy().into_owned(),
                "root": root_s,
            }));
        }
    }
    out
}

pub fn ts_canonical_root(spare: &str) -> Option<String> {
    let admin_s = ts_admin_dir(spare)?;
    let admin = Path::new(&admin_s);
    let p1 = admin.parent()?;
    if p1.file_name()?.to_str()? != "worktrees" {
        return None;
    }
    let p2 = p1.parent()?;
    if p2.file_name()?.to_str()? != ".git" {
        return None;
    }
    Some(p2.parent()?.to_string_lossy().into_owned())
}

pub fn ts_has_unfinished_op(checkout: &str, markers: &[String]) -> Value {
    let Some(admin_s) = ts_admin_dir(checkout) else {
        return json!({"has_admin": false, "unfinished": false});
    };
    let admin = Path::new(&admin_s);
    let unfinished = markers.iter().any(|m| admin.join(m).exists());
    json!({"has_admin": true, "unfinished": unfinished})
}

pub fn ts_all_spares_oldest_first(local_root: &str, prefix: &str) -> Value {
    let Ok(rd) = fs::read_dir(local_root) else {
        return json!({"exists": false, "spares": []});
    };
    let mut spares: Vec<(String, String)> = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        for sp in ts_list_spares(&p.to_string_lossy(), prefix) {
            let name = Path::new(&sp)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            spares.push((name, sp));
        }
    }
    spares.sort_by(|a, b| a.0.cmp(&b.0));
    let paths: Vec<String> = spares.into_iter().map(|(_, p)| p).collect();
    json!({"exists": true, "spares": paths})
}

// ═══════════════════════════════════════════════════════════════════════════
//  5. delivery
// ═══════════════════════════════════════════════════════════════════════════

fn receipt_of(row: &Value) -> Option<&Map<String, Value>> {
    row.get("origin")
        .and_then(Value::as_object)
        .and_then(|o| o.get("delivery"))
        .and_then(Value::as_object)
}

fn str_field(obj: &Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_owned(),
        _ => String::new(),
    }
}

pub fn del_disposable_evidence(rows: &[Value]) -> Vec<Value> {
    let mut found = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for row in rows {
        let Some(row_obj) = row.as_object() else {
            continue;
        };
        let rec = receipt_of(row);
        let outcome = rec.map(|r| str_field(r, "taskOutcome")).unwrap_or_default();
        let row_state = row_obj.get("state").and_then(Value::as_str).unwrap_or("");
        let rec_state = rec
            .and_then(|r| r.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !(row_state == "discarded"
            || rec_state == "closed"
            || matches!(outcome.as_str(), "cancelled" | "failed" | "stopped"))
        {
            continue;
        }
        let origin = row_obj.get("origin").and_then(Value::as_object);
        let cp_row = row_obj
            .get("checkpoint_sha")
            .and_then(Value::as_str)
            .unwrap_or("");
        let cp_rec = rec
            .and_then(|r| r.get("checkpointSha"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let checkpoint = if !cp_row.is_empty() { cp_row } else { cp_rec };
        if checkpoint.is_empty() || !seen.insert(checkpoint.to_owned()) {
            continue;
        }
        let task_id_s = match row_obj.get("task_id") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => "None".to_owned(),
            Some(v) => v.to_string(),
        };
        let label_status = if !outcome.is_empty() {
            outcome.clone()
        } else {
            match row_obj.get("state") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => "None".to_owned(),
                Some(v) => v.to_string(),
            }
        };
        let source_head = origin
            .map(|o| str_field(o, "sourceHead"))
            .unwrap_or_default();
        let source_snap = origin
            .map(|o| str_field(o, "sourceSnapshot"))
            .unwrap_or_default();
        found.push(json!({
            "label": format!("work {task_id_s} ({label_status})"),
            "checkpoint": checkpoint,
            "source_head": source_head,
            "source_snapshot": source_snap,
        }));
    }
    found
}

pub fn del_generation_ops(receipt: &Value, executor_task_id: &str) -> Value {
    let empty_rec = receipt.as_object().is_none_or(Map::is_empty);
    let generation = receipt
        .get("executorTaskId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let state = receipt.get("state").and_then(Value::as_str).unwrap_or("");
    let opens = if empty_rec {
        true
    } else {
        !executor_task_id.is_empty() && generation != executor_task_id && state != "delivered"
    };
    let superseded =
        !executor_task_id.is_empty() && !generation.is_empty() && generation != executor_task_id;
    json!({
        "generation": generation,
        "opens": opens,
        "superseded": superseded,
    })
}

pub fn del_canonical_delivery(origin: &Value) -> bool {
    let Some(rec) = origin.get("delivery").and_then(Value::as_object) else {
        return false;
    };
    if rec.get("state").and_then(Value::as_str) != Some("delivered") {
        return false;
    }
    if rec.get("publicationMode").and_then(Value::as_str) != Some("working_tree")
        || rec.get("phase").and_then(Value::as_str) == Some("no_changes")
    {
        return true;
    }
    let Some(ack) = origin.get("deliveryCheckpoint").and_then(Value::as_object) else {
        return false;
    };
    if ack.contains_key("schema") {
        return false;
    }
    let status = ack.get("status").and_then(Value::as_str).unwrap_or("");
    matches!(status, "no_changes" | "disabled")
        || (status == "committed"
            && ack
                .get("commitSha")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()))
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

pub fn del_legacy_receipt_flags(receipt: &Value) -> Value {
    let state = receipt.get("state").and_then(Value::as_str).unwrap_or("");
    let has_retry = is_truthy(receipt.get("retry"));
    let reason = receipt
        .as_object()
        .map(|m| str_field(m, "reason"))
        .unwrap_or_default();
    let blocked_git = state == "blocked" && !has_retry && reason.starts_with("git ");
    let legacy_deadline = blocked_git
        && (reason.contains("timed out after") || reason.contains("made no progress for"));
    let legacy_transient = blocked_git
        && (reason.contains("[Errno 11]")
            || reason.contains("[Errno 4]")
            || reason.contains("[Errno 12]"));
    json!({
        "legacy_deadline": legacy_deadline,
        "legacy_transient": legacy_transient,
    })
}

pub fn del_retained_under_earlier_rule(row: &Value, reclamation_rule: &str) -> bool {
    let Some(origin) = row.get("origin").and_then(Value::as_object) else {
        return false;
    };
    let rec = origin.get("delivery").and_then(Value::as_object);
    let owes_commit = !origin.contains_key("deliveryCheckpoint")
        && rec
            .and_then(|r| r.get("taskOutcome"))
            .and_then(Value::as_str)
            == Some("completed")
        && rec
            .and_then(|r| r.get("publicationMode"))
            .and_then(Value::as_str)
            == Some("working_tree");
    rec.and_then(|r| r.get("state")).and_then(Value::as_str) == Some("delivered")
        && !owes_commit
        && origin.get("sourceRetirement").and_then(Value::as_str) == Some("retained")
        && origin.get("sourceRetirementRule").and_then(Value::as_str) != Some(reclamation_rule)
}

pub fn del_record_terminal_decision(
    receipt: &Value,
    outcome: &str,
    executor_task_id: &str,
    restart_interrupted: &str,
) -> Value {
    let gen = del_generation_ops(receipt, executor_task_id);
    if gen
        .get("superseded")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json!({"action": "superseded"});
    }
    let state = receipt.get("state").and_then(Value::as_str).unwrap_or("");
    if matches!(state, "delivered" | "preserved" | "closed") {
        return json!({
            "action": if state == "delivered" { "final_delivered" } else { "final" },
        });
    }
    let previous = receipt
        .get("taskOutcome")
        .and_then(Value::as_str)
        .unwrap_or("");
    let original_outcome = if matches!(previous, "failed" | "cancelled" | "stopped") {
        previous
    } else {
        outcome
    };
    if original_outcome == restart_interrupted {
        let needs_save = state != "working" || previous != restart_interrupted;
        return json!({
            "action": if needs_save { "pause_save" } else { "pause_noop" },
            "original_outcome": original_outcome,
        });
    }
    let needs_save = previous != original_outcome || state == "working";
    json!({
        "action": if needs_save { "pending_save" } else { "noop" },
        "original_outcome": original_outcome,
    })
}

pub fn del_settle_precheck(row: &Value, receipt: &Value) -> Value {
    let state = receipt.get("state").and_then(Value::as_str).unwrap_or("");
    let phase = receipt.get("phase").and_then(Value::as_str).unwrap_or("");
    let outcome = receipt
        .get("taskOutcome")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_retry = is_truthy(receipt.get("retry"));
    let reason = receipt
        .as_object()
        .map(|m| str_field(m, "reason"))
        .unwrap_or_default();
    let flags = del_legacy_receipt_flags(receipt);
    let legacy_deadline = flags["legacy_deadline"].as_bool().unwrap_or(false);
    let retry_legacy_capture = flags["legacy_transient"].as_bool().unwrap_or(false);
    let failed_capture = state == "blocked"
        && phase == "checkpoint"
        && outcome == "completed"
        && !has_retry
        && !reason.starts_with("project_publication_")
        && !legacy_deadline
        && !matches!(
            reason.as_str(),
            "task_background_commands_running"
                | "task_child_agents_running"
                | "workspace_busy"
                | "project_root_missing"
        );
    let recapture_transient =
        (state == "pending" && phase == "checkpoint_spawn_retry") || retry_legacy_capture;
    let origin = row.get("origin").and_then(Value::as_object);
    let exec_mode = origin
        .and_then(|o| o.get("executionMode"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let row_state = row.get("state").and_then(Value::as_str).unwrap_or("");
    let cp = row.get("checkpoint_sha").and_then(Value::as_str);
    let rec_cp = receipt.get("checkpointSha").and_then(Value::as_str);
    let has_cp = cp.is_some_and(|s| !s.is_empty());
    let frozen = !recapture_transient
        && !failed_capture
        && exec_mode == "isolated-task"
        && row_state == "checkpointed"
        && outcome == "completed"
        && rec_cp == cp
        && has_cp;
    json!({
        "failed_capture": failed_capture,
        "retry_legacy_capture": retry_legacy_capture,
        "recapture_transient": recapture_transient,
        "frozen": frozen,
    })
}

pub fn del_delivered_commit_fields(row: &Value) -> Value {
    let origin = row.get("origin").cloned().unwrap_or_else(|| json!({}));
    let Some(rec) = origin.get("delivery").and_then(Value::as_object) else {
        return json!({"eligible": false});
    };
    if rec.get("taskOutcome").and_then(Value::as_str) != Some("completed")
        || !del_canonical_delivery(&origin)
    {
        return json!({"eligible": false});
    }
    let (branch, commit) = if rec.get("publicationMode").and_then(Value::as_str)
        != Some("working_tree")
        || rec.get("phase").and_then(Value::as_str) == Some("no_changes")
    {
        (
            rec.get("targetRef")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            rec.get("targetSha")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        )
    } else {
        let ack = origin.get("deliveryCheckpoint").and_then(Value::as_object);
        let b = ack
            .and_then(|a| a.get("branchRef"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let c_sha = ack
            .and_then(|a| a.get("commitSha"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let c = if !c_sha.is_empty() {
            c_sha.to_owned()
        } else if ack.and_then(|a| a.get("status")).and_then(Value::as_str) == Some("no_changes") {
            ack.and_then(|a| a.get("headSha"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        } else {
            String::new()
        };
        (b, c)
    };
    json!({
        "eligible": true,
        "branch": branch,
        "commit": commit,
        "needs_head_branch": branch.is_empty(),
    })
}

pub fn del_turn_outcome(
    attempt: &Value,
    turn: &Value,
    restart_interrupted: &str,
    abort_reasons: &[String],
) -> String {
    if turn.get("currentAttemptId") != attempt.get("attemptId") {
        return String::new();
    }
    let cause = turn
        .get("settlement")
        .and_then(Value::as_object)
        .and_then(|s| s.get("cause"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let status = attempt.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "interrupted" {
        return if cause == "server_restart" {
            restart_interrupted.to_owned()
        } else {
            "cancelled".to_owned()
        };
    }
    if status == "failed" && abort_reasons.iter().any(|r| r == cause) {
        return "cancelled".to_owned();
    }
    "failed".to_owned()
}

pub fn del_classify_exception(exc_str: &str, receipt_phase: Option<&str>) -> Value {
    let lower = exc_str.to_lowercase();
    let permanent = lower.contains("forbidden")
        || lower.contains("prohibited")
        || lower.contains("not allowed");
    let reason: String = exc_str.chars().take(900).collect();
    let phase = receipt_phase
        .filter(|s| !s.is_empty())
        .unwrap_or("checkpoint");
    json!({
        "state": if permanent { "failed" } else { "blocked" },
        "phase": phase,
        "reason": reason,
    })
}

pub fn del_resume_row_plan(row: &Value, before: &Value) -> &'static str {
    let state = before.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "delivered" {
        return "delivered";
    }
    if state == "working" {
        return "working";
    }
    if !matches!(state, "pending" | "blocked") {
        let retry_cond = before
            .get("retry")
            .and_then(Value::as_object)
            .and_then(|r| r.get("condition"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if state != "failed" || retry_cond != "validation_inputs_changed" {
            return "skip";
        }
    }
    let phase = before.get("phase").and_then(Value::as_str).unwrap_or("");
    let row_state = row.get("state").and_then(Value::as_str).unwrap_or("");
    if phase == "checkpoint" || matches!(row_state, "running" | "checkpointed") {
        "settle"
    } else {
        "deliver"
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  6. task_delta_delivery
// ═══════════════════════════════════════════════════════════════════════════

pub fn tdd_retired_placeholder_walk(
    workspace: &str,
    allowed_paths: &[String],
) -> ProjectResult<bool> {
    let allowed: HashSet<PathBuf> = allowed_paths.iter().map(PathBuf::from).collect();
    let mut pending = vec![PathBuf::from(workspace)];
    while let Some(dir) = pending.pop() {
        let rd = fs::read_dir(&dir)
            .map_err(|e| ProjectError::os(format!("scandir {}: {e}", dir.display())))?;
        for entry_res in rd {
            let entry = entry_res
                .map_err(|e| ProjectError::os(format!("scandir entry {}: {e}", dir.display())))?;
            let ft = entry
                .file_type()
                .map_err(|e| ProjectError::os(format!("file_type: {e}")))?;
            if ft.is_symlink() {
                return Ok(false);
            }
            let p = entry.path();
            if ft.is_dir() {
                pending.push(p);
            } else if !ft.is_file() || !allowed.contains(&p) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

pub fn tdd_parse_tree_entries(ls_tree_stdout: &str) -> Map<String, Value> {
    let mut out = Map::new();
    for entry in ls_tree_stdout.split('\0') {
        if let Some((meta, path)) = entry.split_once('\t') {
            let mut parts = meta.split(' ');
            if let (Some(mode), Some(_kind), Some(blob)) =
                (parts.next(), parts.next(), parts.next())
            {
                out.insert(path.to_owned(), json!([mode, blob]));
            }
        }
    }
    out
}

pub fn tdd_parse_canonical_path_entries(
    ls_files_stdout: &str,
    wanted_paths: &[String],
) -> Option<String> {
    let wanted: HashSet<&str> = wanted_paths.iter().map(String::as_str).collect();
    let mut out = String::new();
    for entry in ls_files_stdout.split('\0') {
        if entry.is_empty() {
            continue;
        }
        let (meta, path) = entry.split_once('\t')?;
        if !wanted.contains(path) {
            return None;
        }
        let mut parts = meta.split(' ');
        let mode = parts.next()?;
        let blob = parts.next()?;
        let _stage = parts.next()?;
        let kind = if mode == "160000" { "commit" } else { "blob" };
        out.push_str(&format!("{mode} {kind} {blob}\t{path}\0"));
    }
    Some(out)
}

pub fn tdd_parse_held_since(log_stdout: &str) -> Map<String, Value> {
    let mut held: HashMap<String, BTreeSet<String>> = HashMap::new();
    for line in log_stdout.lines() {
        if !line.starts_with(':') {
            continue;
        }
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        let parts: Vec<&str> = meta[1..].split(' ').collect();
        if parts.len() >= 5 {
            let set = held.entry(path.to_owned()).or_default();
            set.insert(parts[2].to_owned());
            set.insert(parts[3].to_owned());
        }
    }
    held.into_iter()
        .map(|(k, v)| (k, json!(v.into_iter().collect::<Vec<_>>())))
        .collect()
}

pub fn tdd_stageless_conflict_detail(
    pending: &[String],
    before: &Value,
    current: &Value,
    wanted: &Value,
    numstat_stdout: &str,
) -> Value {
    let mut binary: HashSet<&str> = HashSet::new();
    for rec in numstat_stdout.split('\0') {
        if rec.starts_with("-\t-\t") {
            if let Some((_, p)) = rec.rsplit_once('\t') {
                binary.insert(p);
            }
        }
    }
    let b_map = before.as_object();
    let c_map = current.as_object();
    let w_map = wanted.as_object();
    let mut detail: Vec<(String, String)> = Vec::new();
    for path in pending {
        let in_b = b_map.and_then(|m| m.get(path));
        let in_c = c_map.and_then(|m| m.get(path));
        let in_w = w_map.and_then(|m| m.get(path));
        let is_bin = binary.contains(path.as_str());
        if in_b.is_some() && in_w.is_some() && in_c.is_none() {
            let pref = if is_bin { "binary " } else { "" };
            detail.push((path.clone(), format!("{pref}modify/delete: {path}")));
        } else if is_bin && in_c.is_some() && in_c != in_b {
            detail.push((path.clone(), format!("binary patch conflict: {path}")));
        }
    }
    if detail.is_empty() {
        for path in pending {
            detail.push((path.clone(), format!("unclassified patch failure: {path}")));
        }
    }
    let joined = detail
        .iter()
        .map(|(_, v)| v.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    let mut keys: Vec<String> = detail.into_iter().map(|(k, _)| k).collect();
    keys.sort();
    json!({"detail": joined, "paths": keys})
}

pub fn tdd_format_merge_conflict(
    paths: &[String],
    causes: &Value,
    output_family_paths: &[String],
) -> String {
    let gen_set: HashSet<&str> = output_family_paths.iter().map(String::as_str).collect();
    let non_gen: Vec<&String> = paths
        .iter()
        .filter(|p| !gen_set.contains(p.as_str()))
        .collect();
    let sources: Vec<&String> = if non_gen.is_empty() {
        paths.iter().collect()
    } else {
        non_gen
    };
    let regenerable = paths.len().saturating_sub(sources.len());
    let named: Vec<String> = sources
        .iter()
        .take(20)
        .map(|p| {
            let cause = causes
                .get(p.as_str())
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            match cause {
                Some(c) => format!("{p} ({c})"),
                None => (*p).clone(),
            }
        })
        .collect();
    let mut msg = format!("three-way merge conflicts at: {}", named.join(", "));
    if sources.len() > 20 {
        msg.push_str(&format!(" (+{} more)", sources.len() - 20));
    }
    if regenerable > 0 && !sources.is_empty() {
        msg.push_str(&format!(
            "; {regenerable} generated outputs rebuild from the merged sources once these resolve"
        ));
    }
    msg
}

pub fn tdd_delivered_without_publication(
    row_checkpoint: Option<&str>,
    receipt: &Value,
    head: &str,
    has_changed: bool,
    checkpoint: &str,
    reaches_checkpoint: bool,
    reaches_target: bool,
) -> Value {
    if !has_changed || (!head.is_empty() && reaches_checkpoint) {
        return json!({
            "state": "delivered",
            "phase": "no_changes",
            "reason": "",
            "checkpointSha": row_checkpoint,
            "deltaCheckpointSha": checkpoint,
            "headSha": head,
            "targetSha": head,
            "publicationMode": "committed",
        });
    }
    let target = receipt
        .get("targetSha")
        .and_then(Value::as_str)
        .unwrap_or("");
    if receipt.get("phase").and_then(Value::as_str) == Some("commit_adoption")
        && !target.is_empty()
        && !head.is_empty()
        && receipt.get("checkpointSha").and_then(Value::as_str) == row_checkpoint
        && receipt.get("deltaCheckpointSha").and_then(Value::as_str) == Some(checkpoint)
        && reaches_target
    {
        return json!({
            "state": "delivered",
            "reason": "",
            "headSha": head,
            "publicationMode": "committed",
        });
    }
    Value::Null
}

pub fn tdd_held_conflict(receipt: &Value, landing: bool) -> bool {
    let cond = receipt
        .get("retry")
        .and_then(Value::as_object)
        .and_then(|r| r.get("condition"))
        .and_then(Value::as_str);
    if cond != Some("conflict_inputs_changed") {
        return false;
    }
    let state = receipt.get("state").and_then(Value::as_str).unwrap_or("");
    let phase = receipt.get("phase").and_then(Value::as_str).unwrap_or("");
    if landing {
        state == "blocked" && phase == "commit_adoption"
    } else {
        matches!(state, "blocked" | "failed") && phase == "workspace_adoption"
    }
}

pub fn tdd_hold_identity(row: &Value, receipt: &Value) -> String {
    let mut rec_clean = BTreeMap::new();
    if let Some(m) = receipt.as_object() {
        for (k, v) in m {
            if k != "updatedAt" {
                rec_clean.insert(k.clone(), v.clone());
            }
        }
    }
    let rec_val = Value::Object(rec_clean.into_iter().collect());
    let payload = json!([
        rec_val,
        row.get("checkpoint_sha").cloned().unwrap_or(Value::Null),
        row.get("origin")
            .and_then(Value::as_object)
            .and_then(|o| o.get("sourceSnapshot"))
            .cloned()
            .unwrap_or(Value::Null),
        row.get("state").cloned().unwrap_or(Value::Null),
    ]);
    serde_json::to_string(&payload).unwrap_or_default()
}

pub fn tdd_hold_observation_stats(
    root: &str,
    paths: &[String],
    extra_files: &[String],
    racy_from_ns: i64,
) -> ProjectResult<Value> {
    let root_p = Path::new(root);
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    dirs.insert(String::new());
    for p in paths {
        let parts: Vec<&str> = p.split('/').collect();
        if parts.len() > 1 {
            for depth in 1..parts.len() {
                dirs.insert(parts[..depth].join("/"));
            }
        }
    }
    let mut files: Vec<PathBuf> = paths.iter().map(|p| root_p.join(p)).collect();
    for d in dirs {
        if d.is_empty() {
            files.push(root_p.join(".gitignore"));
        } else {
            files.push(root_p.join(d).join(".gitignore"));
        }
    }
    for ef in extra_files {
        files.push(PathBuf::from(ef));
    }
    let mut identities: Vec<Value> = Vec::with_capacity(files.len());
    for file in files {
        match fs::symlink_metadata(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(20) => {
                identities.push(Value::Null);
            }
            Err(e) => {
                return Err(ProjectError::os(format!("lstat {}: {e}", file.display())));
            }
            Ok(meta) => {
                let mtime_ns = crate::fs_compat::meta_mtime_ns(&meta);
                let ctime_ns = crate::fs_compat::meta_ctime_ns(&meta);
                if mtime_ns.max(ctime_ns) >= racy_from_ns {
                    return Ok(Value::Null);
                }
                identities.push(json!([
                    crate::fs_compat::meta_mode(&meta),
                    meta.len(),
                    mtime_ns,
                    ctime_ns,
                    crate::fs_compat::meta_ino(&meta),
                    crate::fs_compat::meta_dev(&meta),
                ]));
            }
        }
    }
    Ok(Value::Array(identities))
}

pub fn tdd_delivered_delta(row: &Value) -> Value {
    let origin = row.get("origin").and_then(Value::as_object);
    let repair = origin
        .and_then(|o| o.get("delivery"))
        .and_then(Value::as_object)
        .and_then(|d| d.get("repair"))
        .and_then(Value::as_object);
    if let Some(rep) = repair.filter(|r| !r.is_empty()) {
        return json!([
            rep.get("baselineSha").cloned().unwrap_or(Value::Null),
            rep.get("checkpointSha").cloned().unwrap_or(Value::Null),
        ]);
    }
    json!([
        origin
            .and_then(|o| o.get("sourceSnapshot"))
            .cloned()
            .unwrap_or(Value::Null),
        row.get("checkpoint_sha").cloned().unwrap_or(Value::Null),
    ])
}

pub fn tdd_delivery_commit_message(
    row: &Value,
    log_stdout: &str,
    checkpoint: &str,
    assignment_key: &str,
) -> String {
    let subjects: Vec<&str> = log_stdout
        .lines()
        .rev()
        .filter(|s| !s.is_empty() && !s.starts_with("Tofu checkpoint: "))
        .collect();
    let task_id = row.get("task_id").and_then(Value::as_str).unwrap_or("");
    let mut lines: Vec<String> = if subjects.len() == 1 {
        vec![subjects[0].to_owned()]
    } else {
        let mut l = vec![format!("Deliver reviewed project work {task_id}")];
        if !subjects.is_empty() {
            l.push(String::new());
            for s in subjects {
                l.push(format!("- {s}"));
            }
        }
        l
    };
    let origin = row.get("origin").and_then(Value::as_object);
    let binding = origin
        .and_then(|o| o.get(assignment_key))
        .and_then(Value::as_object);
    let assignment = binding
        .and_then(|b| b.get("assignmentId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    lines.push(String::new());
    lines.push(format!("Tofu-Task: {task_id}"));
    lines.push(format!("Tofu-Checkpoint: {checkpoint}"));
    if !assignment.is_empty() {
        lines.push(format!("Tofu-Assignment: {assignment}"));
    }
    let owner_conv = [
        row.get("conversation_id").and_then(Value::as_str),
        origin
            .and_then(|o| o.get("conversationId"))
            .and_then(Value::as_str),
        binding
            .and_then(|b| b.get("leadConversationId"))
            .and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .find(|s| !s.is_empty())
    .unwrap_or("")
    .trim();
    if !owner_conv.is_empty() {
        lines.push(format!("Tofu-Lane-Owner: {owner_conv}"));
    }
    let owner_uid = row
        .get("user_id")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    if owner_uid > 0 {
        lines.push(format!("Tofu-Lane-User-Id: {owner_uid}"));
    }
    format!("{}\n", lines.join("\n"))
}

// ═══════════════════════════════════════════════════════════════════════════
//  7. landing_verification
// ═══════════════════════════════════════════════════════════════════════════

pub fn lv_bridge_deps(top: &str, root: &str) -> ProjectResult<()> {
    let top_p = Path::new(top);
    let root_p = Path::new(root);
    for name in ["node_modules", ".venv"] {
        let source = top_p.join(name);
        let target = root_p.join(name);
        if !source.exists() {
            continue;
        }
        let target_meta = fs::symlink_metadata(&target);
        if let Ok(m) = &target_meta {
            if m.file_type().is_symlink() {
                let link_val = fs::read_link(&target)
                    .map_err(|e| ProjectError::os(format!("readlink {}: {e}", target.display())))?;
                if link_val != source {
                    fs::remove_file(&target).map_err(|e| {
                        ProjectError::os(format!("unlink {}: {e}", target.display()))
                    })?;
                }
            }
        }
        if fs::symlink_metadata(&target).is_err() {
            crate::fs_compat::symlink_auto(&source, &target).map_err(|e| {
                ProjectError::os(format!(
                    "symlink {} -> {}: {e}",
                    target.display(),
                    source.display()
                ))
            })?;
        }
    }
    Ok(())
}

pub fn lv_execution_coverage(observations: &[Value]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut collected = BTreeSet::new();
    let mut executed = BTreeSet::new();
    for line in observations {
        let kind = line.get("kind").and_then(Value::as_str).unwrap_or("");
        if matches!(kind, "file" | "selection") {
            if let Some(arr) = line.get("collected").and_then(Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        collected.insert(s.to_owned());
                    }
                }
            }
            if let Some(arr) = line.get("executed").and_then(Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        executed.insert(s.to_owned());
                    }
                }
            }
        }
    }
    (collected, executed)
}

fn summary_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^=+ short test summary info =+$").expect("valid regex"))
}

fn summary_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:FAILED|ERROR) (\S.*)$").expect("valid regex"))
}

pub fn lv_failed_ids(output: &str, observations: &[Value]) -> Vec<String> {
    let mut failed = Vec::new();
    let mut in_summary = false;
    for line in output.lines() {
        if summary_header_re().is_match(line) {
            in_summary = true;
            continue;
        }
        if in_summary {
            if let Some(caps) = summary_line_re().captures(line) {
                let raw = caps.get(1).map_or("", |m| m.as_str());
                let id = raw.split_once(" - ").map_or(raw, |(a, _)| a).trim();
                failed.push(id.to_owned());
            }
        }
    }
    let mut recorded = BTreeSet::new();
    for line in observations {
        let kind = line.get("kind").and_then(Value::as_str).unwrap_or("");
        if matches!(kind, "file" | "selection") {
            if let Some(arr) = line.get("failed").and_then(Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        recorded.insert(s.to_owned());
                    }
                }
            }
        }
    }
    let (collected, executed) = lv_execution_coverage(observations);
    let has_known = !recorded.is_empty() || !collected.is_empty() || !executed.is_empty();
    if has_known {
        failed.retain(|c| recorded.contains(c) || collected.contains(c) || executed.contains(c));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for c in recorded.into_iter().chain(failed) {
        if seen.insert(c.clone()) {
            out.push(c);
        }
    }
    out
}

pub fn lv_read_observations(directory: &str) -> Vec<Value> {
    let dir = Path::new(directory);
    if !dir.is_dir() {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    files.sort();
    let mut lines = Vec::new();
    for path in files {
        let Ok(text) = read_regular_utf8_bounded(&path, MAX_PAYLOAD_BYTES as u64) else {
            continue;
        };
        for line in text.lines() {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                lines.push(v);
            }
        }
    }
    lines
}

pub fn lv_tail(output: &str, max_lines: usize) -> String {
    let all: Vec<&str> = output.lines().collect();
    let start = all.len().saturating_sub(max_lines);
    all[start..].join("\n")
}

pub fn lv_invalidate_bytecode(root: &str, py_paths: &[String]) {
    let root_p = Path::new(root);
    for name in py_paths {
        let source = root_p.join(name);
        if let (Some(parent), Some(stem)) = (source.parent(), source.file_stem()) {
            let prefix = format!("{}.", stem.to_string_lossy());
            let pycache = parent.join("__pycache__");
            if let Ok(rd) = fs::read_dir(&pycache) {
                for entry in rd.flatten() {
                    let fname = entry.file_name().to_string_lossy().into_owned();
                    if fname.ends_with(".pyc") && fname.starts_with(&prefix) {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
        let pyc = source.with_extension("pyc");
        let _ = fs::remove_file(&pyc);
    }
}

const NATIVE_ENGINE_SKIP_REASONS: &[&str] = &[
    "set tofudb_bin to a source-matched native engine",
    "set tofudb_bin to a source-matched engine",
    "set tofudb_bin to the source-matched pair",
    "set tofudb_bin to a matched native artifact",
    "set tofudb_bin to the matched native artifact for backup verification",
    "set tofudb_bin to the tested native binary for this contract lane",
    "explicit native test engine unavailable",
    "native engine unavailable",
    "native engine binary unavailable",
    "native tofu-db binary is unavailable",
    "tofu-db engine binary not built (packages/tofu-db)",
    "no tofu-db engine binary resolvable",
    "no tofu-db binary available (set tofudb_differential_bin)",
    "no tofu-db binary available (set tofudb_differential_bin or install cargo)",
    "no tofu-db binary available",
    "native tofudb cli required",
    "native binary not supplied; no native build is allowed here",
    "requires an explicitly source-certified tofu_test_tofudb_bin",
];

const NATIVE_ENGINE_SKIP_PREFIXES: &[&str] = &[
    "inherited native storage engine cannot serve this checkout:",
    "explicit native test engine unavailable:",
    "explicit matching native test engine unavailable:",
];

pub fn lv_native_engine_skip(reason: &str) -> bool {
    let lower = reason.trim().to_lowercase();
    NATIVE_ENGINE_SKIP_REASONS.contains(&lower.as_str())
        || NATIVE_ENGINE_SKIP_PREFIXES
            .iter()
            .any(|p| lower.starts_with(p))
}

pub fn lv_native_engine_gap(
    unavailable: &str,
    observations: &[Value],
    missing: &[String],
) -> Value {
    if unavailable.is_empty() {
        return Value::Null;
    }
    let missing_set: HashSet<&str> = missing.iter().map(String::as_str).collect();
    let mut cases: BTreeSet<String> = BTreeSet::new();
    for line in observations {
        if line.get("kind").and_then(Value::as_str) != Some("file") {
            continue;
        }
        let test = line.get("test").and_then(Value::as_str).unwrap_or("");
        if !missing_set.contains(test) {
            continue;
        }
        if let Some(skip_reasons) = line.get("skip_reasons").and_then(Value::as_object) {
            for (case, reasons_val) in skip_reasons {
                if let Some(arr) = reasons_val.as_array() {
                    if arr
                        .iter()
                        .filter_map(Value::as_str)
                        .any(lv_native_engine_skip)
                    {
                        cases.insert(case.clone());
                    }
                }
            }
        }
    }
    if cases.is_empty() {
        Value::Null
    } else {
        json!({
            "fingerprint": unavailable,
            "cases": cases.into_iter().collect::<Vec<_>>(),
        })
    }
}

pub fn lv_missing_evidence(
    missing: &[String],
    native_gap: Option<&Value>,
    observations: &[Value],
) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut collections: BTreeSet<String> = BTreeSet::new();
    let mut native_cases: HashSet<String> = HashSet::new();
    if let Some(gap) = native_gap.and_then(Value::as_object) {
        if let Some(arr) = gap.get("cases").and_then(Value::as_array) {
            for c in arr.iter().filter_map(Value::as_str) {
                native_cases.insert(c.to_owned());
                if let Some((test, _)) = c.split_once("::") {
                    *counts.entry(test.to_owned()).or_insert(0) += 1;
                } else {
                    collections.insert(c.to_owned());
                }
            }
        }
    }
    let mut native_files: BTreeSet<String> = counts.keys().cloned().collect();
    native_files.extend(collections.iter().cloned());
    let mut reasons: Vec<String> = Vec::new();
    if !native_files.is_empty() {
        let mut descriptions = Vec::new();
        for test in &native_files {
            let mut details = Vec::new();
            if let Some(&count) = counts.get(test) {
                let s = if count == 1 { "" } else { "s" };
                details.push(format!("{count} case{s}"));
            }
            if collections.contains(test) {
                details.push("collection skipped".to_owned());
            }
            descriptions.push(format!("{test} ({})", details.join(", ")));
        }
        let fp = native_gap
            .and_then(|g| g.get("fingerprint"))
            .and_then(Value::as_str)
            .unwrap_or("");
        reasons.push(format!(
            "native engine unavailable for {fp}: {}",
            descriptions.join(", ")
        ));
    }
    let mut other_skipped: HashSet<String> = HashSet::new();
    for line in observations {
        if line.get("kind").and_then(Value::as_str) != Some("file") {
            continue;
        }
        let Some(test) = line.get("test").and_then(Value::as_str) else {
            continue;
        };
        let has_extra_skip = line
            .get("skipped")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .any(|s| !native_cases.contains(s))
            });
        let has_non_native_reason = line
            .get("skip_reasons")
            .and_then(Value::as_object)
            .is_some_and(|obj| {
                obj.values().any(|v| {
                    v.as_array().is_some_and(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .any(|r| !lv_native_engine_skip(r))
                    })
                })
            });
        if has_extra_skip || has_non_native_reason {
            other_skipped.insert(test.to_owned());
        }
    }
    let other: Vec<&str> = missing
        .iter()
        .filter(|t| !native_files.contains(t.as_str()) || other_skipped.contains(t.as_str()))
        .map(String::as_str)
        .collect();
    if !other.is_empty() {
        reasons.push(format!(
            "some selected files lack complete non-skipped evidence: {}",
            other.join(", ")
        ));
    }
    reasons.join("; ")
}

pub fn lv_record_batch_summary(
    chosen: &[String],
    recorded_tests: &[String],
    failed_recorded_tests: &[String],
    run_usable: bool,
    run_failed: &[String],
    run_output: &str,
    observations: &[Value],
    native_unavailable: &str,
    record_error: &str,
) -> Value {
    let rec_set: HashSet<&str> = recorded_tests.iter().map(String::as_str).collect();
    let missing: Vec<String> = chosen
        .iter()
        .filter(|t| !rec_set.contains(t.as_str()))
        .cloned()
        .collect();
    let native_gap = if run_usable {
        lv_native_engine_gap(native_unavailable, observations, &missing)
    } else {
        Value::Null
    };
    let mut err = record_error.to_owned();
    let (_, executed) = lv_execution_coverage(observations);
    if !run_usable {
        if err.is_empty() {
            err = format!(
                "the test runner did not complete:\n{}",
                lv_tail(run_output, 60)
            );
        }
    } else if executed.is_empty() {
        if err.is_empty() {
            err = "no selected test cases executed".to_owned();
        }
        if !native_gap.is_null() {
            err.push_str("; ");
            err.push_str(&lv_missing_evidence(
                &missing,
                Some(&native_gap),
                observations,
            ));
        }
    } else if !missing.is_empty() && err.is_empty() {
        let gap_opt = if native_gap.is_null() {
            None
        } else {
            Some(&native_gap)
        };
        err = lv_missing_evidence(&missing, gap_opt, observations);
    }
    let mut failed_files: HashSet<String> = run_failed
        .iter()
        .map(|t| t.split_once("::").map_or(t.as_str(), |(a, _)| a).to_owned())
        .collect();
    for t in failed_recorded_tests {
        failed_files.insert(t.clone());
    }
    json!({
        "tests": chosen.len(),
        "recorded": recorded_tests.len(),
        "failed": failed_files.len(),
        "error": err,
        "native_engine_unavailable": native_gap,
    })
}

pub fn lv_record_pending_finalize(error_groups: &[String], native_gap: Option<&Value>) -> String {
    let base = error_groups.join("; ");
    let Some(gap) = native_gap.and_then(Value::as_object) else {
        return base;
    };
    let cases_arr: Vec<&str> = gap
        .get("cases")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let files: HashSet<&str> = cases_arr
        .iter()
        .map(|c| c.split_once("::").map_or(*c, |(a, _)| a))
        .collect();
    let cases = cases_arr.iter().filter(|c| c.contains("::")).count();
    let collections = cases_arr.len() - cases;
    let mut counts = Vec::new();
    if cases > 0 {
        counts.push(format!("{cases} case{}", if cases == 1 { "" } else { "s" }));
    }
    if collections > 0 {
        counts.push(format!(
            "{collections} collection skip{}",
            if collections == 1 { "" } else { "s" }
        ));
    }
    let fp = gap.get("fingerprint").and_then(Value::as_str).unwrap_or("");
    format!(
        "native engine unavailable for {fp}: {} in {} file{}; {base}",
        counts.join(" and "),
        files.len(),
        if files.len() == 1 { "" } else { "s" }
    )
}

pub fn lv_group_pending_tests(pending: &[String]) -> Vec<Value> {
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for test in pending {
        let key = if let Some((_, rest)) = test.split_once('/') {
            rest.split('/').next().unwrap_or("").to_owned()
        } else {
            String::new()
        };
        groups.entry(key).or_default().push(test.clone());
    }
    groups.into_iter().map(|(k, v)| json!([k, v])).collect()
}

pub fn lv_build_base_test_env(environ_map: &Value, target_python: &str) -> Value {
    const INHERITED: &[&str] = &[
        "HOME",
        "USER",
        "LOGNAME",
        "HOSTNAME",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "TOFU_STORAGE_TEST_POSTGRES",
        "TOFU_STORAGE_TEST_POSTGRES_DSN_FILE",
        "TOFU_PERSONAL_STORAGE_BACKEND",
        "TOFU_CHECKPOINT_SQL_TEST_LIBRARY",
        "TOFU_CHECKPOINT_SQL_TEST_SHA256",
        "TOFU_NATIVE_TERMINAL_TEST_ARCHIVE",
        "TOFU_BLACKBOX_URL",
        "TOFU_BLACKBOX_REFERENCE_URL",
    ];
    const SCENARIO_PREFIXES: &[&str] = &["LANDING_", "EXERCISE_", "TOFU_TEST_SCENARIO_"];
    let target_abs = if Path::new(target_python).is_absolute() {
        lexical_normpath(target_python)
    } else {
        let joined = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(target_python);
        lexical_normpath(&joined.to_string_lossy())
    };
    let interpreter = realpath_like(Path::new(target_python));
    let bin0 = Path::new(&target_abs)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let bin1 = interpreter
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut bins = vec![bin0.clone()];
    if bin1 != bin0 {
        bins.push(bin1);
    }
    let mut env = Map::new();
    if let Some(src) = environ_map.as_object() {
        for &name in INHERITED {
            if let Some(v) = src.get(name).and_then(Value::as_str) {
                env.insert(name.to_owned(), Value::String(v.to_owned()));
            }
        }
        for (name, v) in src {
            if SCENARIO_PREFIXES.iter().any(|p| name.starts_with(p)) {
                if let Some(s) = v.as_str() {
                    env.insert(name.clone(), Value::String(s.to_owned()));
                }
            }
        }
    }
    let mut path_parts = bins.clone();
    path_parts.extend([
        "/usr/local/sbin".to_owned(),
        "/usr/local/bin".to_owned(),
        "/usr/sbin".to_owned(),
        "/usr/bin".to_owned(),
        "/sbin".to_owned(),
        "/bin".to_owned(),
    ]);
    env.insert("PATH".to_owned(), Value::String(path_parts.join(":")));
    let venv = Path::new(&bins[0])
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    json!({"env": env, "virtual_env": venv})
}

// ═══════════════════════════════════════════════════════════════════════════
//  8. verification
// ═══════════════════════════════════════════════════════════════════════════

pub fn ver_plan_select(selected: &[String], entries: &Value) -> Value {
    let mut reused = Vec::new();
    let mut chosen = Vec::new();
    let mut reasons = Map::new();
    for test in selected {
        let entry = entries.get(test);
        let reason = match entry.and_then(Value::as_object) {
            None => "no complete recorded evidence".to_owned(),
            Some(m) => {
                if !m
                    .get("has_policy")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    "record lacks execution-policy evidence".to_owned()
                } else if m.get("outcome").and_then(Value::as_str) != Some("passed") {
                    "previous failure requires current execution".to_owned()
                } else if m.get("opaque").and_then(Value::as_bool).unwrap_or(false) {
                    "unobserved external inputs require execution".to_owned()
                } else if let Some(ch) = m
                    .get("affected")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    format!("recorded input changed: {ch}")
                } else {
                    String::new()
                }
            }
        };
        if reason.is_empty() {
            reasons.insert(
                test.clone(),
                Value::String("complete passing evidence; recorded inputs unchanged".to_owned()),
            );
            reused.push(test.clone());
        } else {
            reasons.insert(test.clone(), Value::String(reason));
            chosen.push(test.clone());
        }
    }
    json!({"reused": reused, "chosen": chosen, "reasons": reasons})
}

pub fn ver_format_cli_output(result: &Value, command: &str) -> Value {
    let status = result.get("status").and_then(Value::as_str).unwrap_or("");
    let executed = result
        .get("executed")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let reused = result
        .get("reused")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let unverified = result
        .get("unverified")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let tree = result.get("tree").and_then(Value::as_str).unwrap_or("");
    let tree12: String = tree.chars().take(12).collect();
    let seconds = result.get("seconds").and_then(Value::as_object);
    let total_s = seconds
        .and_then(|m| m.get("total"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mut stdout_lines = Vec::new();
    let mut stderr_lines = Vec::new();
    stdout_lines.push(format!(
        "Verification {status}: {executed} files executed, {reused} reused, {unverified} incomplete; tree {tree12} in {total_s:.2}s"
    ));
    let phases: Vec<String> = seconds
        .map(|m| {
            m.iter()
                .map(|(k, v)| format!("{k}={:.3}s", v.as_f64().unwrap_or(0.0)))
                .collect()
        })
        .unwrap_or_default();
    stdout_lines.push(format!("Phases: {}", phases.join(", ")));
    if command == "plan" {
        if let Some(reasons) = result.get("reasons").and_then(Value::as_object) {
            let sel_reasons = result.get("selection_reasons").and_then(Value::as_object);
            for (test, reason) in reasons {
                let r = reason.as_str().unwrap_or("");
                let scope = sel_reasons
                    .and_then(|m| m.get(test))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !scope.is_empty() {
                    stdout_lines.push(format!("  {test}: {scope}; {r}"));
                } else {
                    stdout_lines.push(format!("  {test}: {r}"));
                }
            }
        }
    }
    if result.get("scope").and_then(Value::as_str) == Some("changed") {
        let changed = result
            .get("changed")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let base = result.get("base").and_then(Value::as_str).unwrap_or("");
        let base12: String = base.chars().take(12).collect();
        stdout_lines.push(format!(
            "Affected scope: {changed} changed paths against {base12}; domain and release gates remain required"
        ));
    }
    if let Some(cases) = result.get("failed_cases").and_then(Value::as_array) {
        for c in cases.iter().filter_map(Value::as_str) {
            stderr_lines.push(format!("Failing case: {c}"));
        }
    }
    if let Some(ce) = result
        .get("cache_error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        stderr_lines.push(format!("Evidence cache: {ce}"));
    }
    if let Some(ev) = result
        .get("evidence")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        stderr_lines.push(ev.to_owned());
    }
    let exit_code = if matches!(status, "passed" | "planned" | "unchanged" | "unselected") {
        0
    } else {
        1
    };
    json!({
        "stdout_lines": stdout_lines,
        "stderr_lines": stderr_lines,
        "exit_code": exit_code,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
//  9. integration_radar
// ═══════════════════════════════════════════════════════════════════════════

fn path_within(path: &str, directory: &str) -> bool {
    if path == directory {
        return true;
    }
    let trimmed = directory.trim_end_matches('/');
    path.starts_with(trimmed) && path.as_bytes().get(trimmed.len()) == Some(&b'/')
}

fn beyond_git_ceiling(start: &Path, root: &Path, ceiling_env: &str) -> bool {
    if ceiling_env.is_empty() {
        return false;
    }
    let start_s = realpath_like(start).to_string_lossy().into_owned();
    let root_s = realpath_like(root).to_string_lossy().into_owned();
    let mut resolve = true;
    for entry in ceiling_env.split(':') {
        if entry.is_empty() {
            resolve = false;
        } else if entry.starts_with('/') {
            let ceiling = if resolve {
                realpath_like(Path::new(entry))
                    .to_string_lossy()
                    .into_owned()
            } else {
                lexical_normpath(entry)
            };
            if start_s != ceiling
                && path_within(&start_s, &ceiling)
                && path_within(&ceiling, &root_s)
            {
                return true;
            }
        }
    }
    false
}

pub fn radar_find_checkout(directory: &str, ceiling_env: &str) -> Value {
    let start = PathBuf::from(lexical_normpath(directory));
    let mut cur: Option<&Path> = Some(start.as_path());
    while let Some(candidate) = cur {
        let marker = candidate.join(".git");
        let git_dir_raw = if marker.is_dir() {
            Some(marker)
        } else {
            match read_regular_nofollow_bounded(&marker, MAX_GIT_POINTER_BYTES) {
                Ok(bytes) => {
                    let text = String::from_utf8_lossy(&bytes);
                    let trimmed = text.trim();
                    let Some(rest) = trimmed.strip_prefix("gitdir:") else {
                        return Value::Null;
                    };
                    let p = PathBuf::from(rest.trim());
                    Some(if p.is_absolute() {
                        p
                    } else {
                        candidate.join(p)
                    })
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    None
                }
                Err(_) => return Value::Null,
            }
        };
        if let Some(gd_raw) = git_dir_raw {
            let git_dir = realpath_like(&gd_raw);
            let mut common_dir = git_dir.clone();
            let commondir_file = git_dir.join("commondir");
            match read_regular_utf8_bounded(&commondir_file, MAX_GIT_POINTER_BYTES) {
                Ok(val_raw) => {
                    let val = val_raw.trim();
                    let cd_raw = if Path::new(val).is_absolute() {
                        PathBuf::from(val)
                    } else {
                        git_dir.join(val)
                    };
                    common_dir = realpath_like(&cd_raw);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Value::Null,
            }
            let root = realpath_like(candidate);
            if beyond_git_ceiling(&start, &root, ceiling_env) {
                return Value::Null;
            }
            return json!({
                "root": root.to_string_lossy().into_owned(),
                "git_dir": git_dir.to_string_lossy().into_owned(),
                "common_dir": common_dir.to_string_lossy().into_owned(),
            });
        }
        cur = candidate.parent();
    }
    Value::Null
}

pub fn radar_known_paths_parse(data: &Value, checkout_root: &str, schema_version: i64) -> Value {
    let Some(obj) = data.as_object() else {
        return json!({"paths": {}, "title": ""});
    };
    if obj.get("version").and_then(Value::as_i64) != Some(schema_version)
        || obj.get("checkout").and_then(Value::as_str) != Some(checkout_root)
    {
        return json!({"paths": {}, "title": ""});
    }
    let Some(paths_obj) = obj.get("paths").and_then(Value::as_object) else {
        return json!({"paths": {}, "title": ""});
    };
    let mut out = Map::new();
    for (k, v) in paths_obj {
        if let Some(n) = v.as_i64() {
            out.insert(k.clone(), json!(n));
        } else if let Some(f) = v.as_f64() {
            out.insert(k.clone(), json!(f as i64));
        }
    }
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    json!({"paths": out, "title": title})
}

pub fn radar_write_json_atomic(path_str: &str, value: &Value, nonce: &str) -> ProjectResult<()> {
    let _ = nonce;
    let target = Path::new(path_str);
    let _parent = target
        .parent()
        .ok_or_else(|| ProjectError::os("radar write path has no parent"))?;
    // Sort keys recursively to match Python `json.dump(..., sort_keys=True, ensure_ascii=False)`.
    let sorted = sort_json_value(value);
    let body = serde_json::to_string(&sorted)
        .map_err(|e| ProjectError::value(format!("json encode: {e}")))?;
    crate::state_file::write_atomic(target, body.as_bytes())
        .map_err(|e| ProjectError::os(format!("write {}: {e}", target.display())))?;
    Ok(())
}

fn sort_json_value(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let mut out = Map::with_capacity(m.len());
            for k in keys {
                out.insert(k.clone(), sort_json_value(&m[k]));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(sort_json_value).collect()),
        other => other.clone(),
    }
}

pub fn radar_format_landing_notice(
    branch: &str,
    trunk: &str,
    commit: &str,
    subject: &str,
    live: &[String],
    is_shared_checkout: bool,
) -> String {
    let name = trunk.strip_prefix("refs/heads/").unwrap_or(trunk);
    let commit10: String = commit.chars().take(10).collect();
    let advice = if is_shared_checkout {
        "Your uncommitted edits in the shared checkout were merged on top of it; re-read these files before editing them again.".to_owned()
    } else {
        format!("Merge {name} into your branch before you verify or land; git_land runs no tests on the merged result.")
    };
    format!(
        "[Concurrent change] {branch} landed on {name} (merge {commit10}: \"{subject}\"). It changes files your unlanded work also changes: {}.\n{advice}",
        live.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gom_due_reason_pack_and_loose_expiry() {
        let c = json!({"count": 7000, "packs": 60});
        assert!(gom_due_reason(&c, None, 6700, 50, 1000.0, 1).contains("gc.autoPackLimit 50"));
        let rec = json!({"finishedAt": 0.0, "looseAfter": 7000, "expireDays": 1});
        let c2 = json!({"count": 7000, "packs": 1});
        assert_eq!(gom_due_reason(&c2, Some(&rec), 6700, 50, 100.0, 1), "");
        assert!(gom_due_reason(&c2, Some(&rec), 6700, 50, 90000.0, 1).contains("expiry has passed"));
    }

    #[test]
    fn test_lv_failed_ids_filters_by_known() {
        let out = "=== short test summary info ===\nFAILED tests/a.py::test_x - boom\nFAILED noise::bogus\n";
        let obs = vec![
            json!({"kind": "file", "collected": ["tests/a.py::test_x"], "executed": ["tests/a.py::test_x"], "failed": []}),
        ];
        assert_eq!(lv_failed_ids(out, &obs), vec!["tests/a.py::test_x"]);
    }

    #[test]
    fn test_shlex_quote_matches_posix() {
        assert_eq!(shlex_quote(""), "''");
        assert_eq!(shlex_quote("a/b-c_1.txt"), "a/b-c_1.txt");
        assert_eq!(shlex_quote("hello world"), "'hello world'");
        assert_eq!(shlex_quote("it's"), "'it'\"'\"'s'");
    }

    #[test]
    fn gom_counts_record_and_gie_index_rules_work_end_to_end() {
        let counts = gom_parse_object_counts(
            "count: 120\nsize: 480\nin-pack: 5000\npacks: 3\nsize-pack: 12000\n",
        );
        assert_eq!(counts["count"], 120);
        assert_eq!(counts["packs"], 3);
        let formatted = gom_format_counts("before", &Value::Object(counts.clone()));
        assert_eq!(
            formatted,
            "before: loose=120 loose_kib=480 packs=3 pack_kib=12000 garbage=0"
        );

        let dir = crate::tempdir_guard::TempDirGuard::new("gom-rec-").unwrap();
        let common_str = dir.path().to_str().unwrap();
        assert_eq!(gom_read_record(common_str), Value::Null);
        gom_record_pass(
            common_str,
            &json!({"count": 0, "packs": 1, "in-pack": 5120}),
            14,
            1005.0,
            1000,
        )
        .unwrap();
        let rec = gom_read_record(common_str);
        assert_eq!(rec["looseAfter"], 0);
        assert_eq!(rec["packsAfter"], 1);
        assert_eq!(rec["expireDays"], 14);

        assert!(gie_observes_index("status", &[]));
        assert!(gie_observes_index("diff", &["--cached".into()]));
        assert!(!gie_observes_index("log", &["-n".into(), "5".into()]));
        assert!(!gie_refreshes_despite_optional_locks("status", &[]));
        assert!(gie_refreshes_despite_optional_locks("diff", &[]));
        assert!(gie_refreshes_despite_optional_locks(
            "describe",
            &["--dirty".into()]
        ));
    }

    #[test]
    fn delivery_state_transitions_conflict_formatting_and_landing_notices() {
        assert_eq!(
            del_turn_outcome(
                &json!({"attemptId": "a1", "status": "interrupted"}),
                &json!({"currentAttemptId": "a1", "settlement": {"cause": "server_restart"}}),
                "retry_after_restart",
                &["user_abort".into()],
            ),
            "retry_after_restart"
        );
        assert_eq!(
            del_turn_outcome(
                &json!({"attemptId": "a1", "status": "failed"}),
                &json!({"currentAttemptId": "a1", "settlement": {"cause": "user_abort"}}),
                "retry_after_restart",
                &["user_abort".into()],
            ),
            "cancelled"
        );
        assert_eq!(
            del_turn_outcome(
                &json!({"attemptId": "old", "status": "failed"}),
                &json!({"currentAttemptId": "new"}),
                "retry_after_restart",
                &[],
            ),
            ""
        );

        let perm = del_classify_exception("Operation is forbidden by policy", Some("publish"));
        assert_eq!(perm["state"], "failed");
        assert_eq!(perm["phase"], "publish");
        let transient = del_classify_exception("transient lock timeout", None);
        assert_eq!(transient["state"], "blocked");
        assert_eq!(transient["phase"], "checkpoint");

        assert_eq!(
            del_resume_row_plan(
                &json!({"state": "completed"}),
                &json!({"state": "delivered"})
            ),
            "delivered"
        );
        assert_eq!(
            del_resume_row_plan(
                &json!({"state": "running"}),
                &json!({"state": "pending", "phase": "checkpoint"})
            ),
            "settle"
        );
        assert_eq!(
            del_resume_row_plan(
                &json!({"state": "completed"}),
                &json!({"state": "blocked", "phase": "publish"})
            ),
            "deliver"
        );
        assert_eq!(
            del_resume_row_plan(&json!({"state": "completed"}), &json!({"state": "failed"})),
            "skip"
        );

        let msg = tdd_format_merge_conflict(
            &["src/a.rs".into(), "static/app-runtime.js".into()],
            &json!({"src/a.rs": "both modified"}),
            &["static/app-runtime.js".into()],
        );
        assert!(msg.contains("src/a.rs (both modified)"), "{msg}");
        assert!(msg.contains("1 generated outputs rebuild"), "{msg}");

        let no_chg = tdd_delivered_without_publication(
            Some("cp1"),
            &json!({}),
            "head1",
            false,
            "cp1",
            false,
            false,
        );
        assert_eq!(no_chg["state"], "delivered");
        assert_eq!(no_chg["phase"], "no_changes");

        let shared_notice = radar_format_landing_notice(
            "feat/x",
            "refs/heads/main",
            "abcdef1234567890",
            "Add feature",
            &["src/lib.rs".into()],
            true,
        );
        assert!(shared_notice.contains("feat/x landed on main (merge abcdef1234"));
        assert!(shared_notice.contains("shared checkout"));

        let branch_notice = radar_format_landing_notice(
            "feat/x",
            "refs/heads/main",
            "abcdef1234567890",
            "Add feature",
            &["src/lib.rs".into()],
            false,
        );
        assert!(branch_notice.contains("Merge main into your branch"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_and_fifos_and_writes_atomically() {
        use crate::fs_compat::make_fifo;
        use crate::state_file::run_nonblocking_fifo;
        use crate::tempdir_guard::TempDirGuard;
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = TempDirGuard::new("del-ver-nf-").unwrap();
        let fake_bin = dir.path().join("bin");
        fs::create_dir_all(&fake_bin).unwrap();
        let fake_rm = fake_bin.join("rm");
        fs::write(&fake_rm, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fake_rm, fs::Permissions::from_mode(0o755)).unwrap();

        let ws = dir.path().join("ws");
        let shim_dir = ws.join(".tofu_sandbox/bin");
        fs::create_dir_all(&shim_dir).unwrap();
        let shim_rm = shim_dir.join("rm");

        let victim = dir.path().join("victim-rm");
        fs::write(&victim, b"keep-me").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&victim, &shim_rm).unwrap();
        let res = ps_ensure_shim_dir(&ws.to_string_lossy(), &fake_bin.to_string_lossy());
        assert_eq!(res["error"], Value::Null, "{res}");
        assert_eq!(fs::read(&victim).unwrap(), b"keep-me");
        assert_eq!(
            fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let shim_meta = fs::symlink_metadata(&shim_rm).unwrap();
        assert!(shim_meta.file_type().is_file());
        assert_eq!(shim_meta.permissions().mode() & 0o777, 0o755);

        let exact_body = fs::read(&shim_rm).unwrap();
        let victim_same = dir.path().join("victim-rm-same");
        fs::write(&victim_same, &exact_body).unwrap();
        fs::remove_file(&shim_rm).unwrap();
        symlink(&victim_same, &shim_rm).unwrap();
        let res2 = ps_ensure_shim_dir(&ws.to_string_lossy(), &fake_bin.to_string_lossy());
        assert_eq!(res2["error"], Value::Null, "{res2}");
        assert!(fs::symlink_metadata(&shim_rm)
            .unwrap()
            .file_type()
            .is_file());

        fs::remove_file(&shim_rm).unwrap();
        make_fifo(&shim_rm);
        let (ws_s, fb_s) = (
            ws.to_string_lossy().into_owned(),
            fake_bin.to_string_lossy().into_owned(),
        );
        let res3 = run_nonblocking_fifo(&shim_rm, "ps_ensure_shim_dir", move || {
            ps_ensure_shim_dir(&ws_s, &fb_s)
        });
        assert_eq!(res3["error"], Value::Null, "{res3}");
        let shim_meta3 = fs::symlink_metadata(&shim_rm).unwrap();
        assert!(shim_meta3.file_type().is_file());
        assert_eq!(shim_meta3.permissions().mode() & 0o777, 0o755);

        // gom_record_pass & gom_read_record
        let gom_dir = dir.path().join("gom");
        fs::create_dir_all(&gom_dir).unwrap();
        let gom_s = gom_dir.to_string_lossy().into_owned();
        let gom_vt = dir.path().join("gom-vt");
        let gom_vs = dir.path().join("gom-vs");
        fs::write(&gom_vt, b"keep-t").unwrap();
        fs::write(&gom_vs, b"keep-s").unwrap();
        symlink(&gom_vt, gom_dir.join("tofu-maintenance.json")).unwrap();
        symlink(&gom_vs, gom_dir.join(".tofu-maintenance.json.4242")).unwrap();
        gom_record_pass(&gom_s, &json!({"count": 1, "packs": 2}), 7, 10.0, 4242).unwrap();
        assert_eq!(fs::read(&gom_vt).unwrap(), b"keep-t");
        assert_eq!(fs::read(&gom_vs).unwrap(), b"keep-s");
        assert!(fs::symlink_metadata(gom_dir.join("tofu-maintenance.json"))
            .unwrap()
            .file_type()
            .is_file());

        let valid_gom = dir.path().join("valid-gom.json");
        fs::write(&valid_gom, r#"{"looseAfter":1}"#).unwrap();
        fs::remove_file(gom_dir.join("tofu-maintenance.json")).unwrap();
        symlink(&valid_gom, gom_dir.join("tofu-maintenance.json")).unwrap();
        assert_eq!(gom_read_record(&gom_s), Value::Null);
        fs::remove_file(gom_dir.join("tofu-maintenance.json")).unwrap();
        let gom_fifo = gom_dir.join("tofu-maintenance.json");
        make_fifo(&gom_fifo);
        let gs = gom_s.clone();
        assert_eq!(
            run_nonblocking_fifo(&gom_fifo, "gom_read_record", move || gom_read_record(&gs)),
            Value::Null
        );

        // gie_resolve_index_path, ts_admin_dir, ts_spare_head, radar_find_checkout
        let admin = dir.path().join("admin");
        let common = dir.path().join("common");
        fs::create_dir_all(&admin).unwrap();
        fs::create_dir_all(&common).unwrap();
        let co = dir.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let co_s = co.to_string_lossy().into_owned();
        let real_ptr = dir.path().join("real-ptr");
        fs::write(&real_ptr, format!("gitdir: {}\n", admin.display())).unwrap();
        symlink(&real_ptr, co.join(".git")).unwrap();
        assert!(gie_resolve_index_path(&co_s, None, None, Some(&co_s)).is_err());
        assert_eq!(ts_admin_dir(&co_s), None);
        assert_eq!(radar_find_checkout(&co_s, ""), Value::Null);
        fs::remove_file(co.join(".git")).unwrap();

        let git_fifo = co.join(".git");
        make_fifo(&git_fifo);
        let c1 = co_s.clone();
        assert!(
            run_nonblocking_fifo(&git_fifo, "gie_resolve_index_path", move || {
                gie_resolve_index_path(&c1, None, None, Some(&c1))
            })
            .is_err()
        );
        let c2 = co_s.clone();
        assert_eq!(
            run_nonblocking_fifo(&git_fifo, "ts_admin_dir", move || ts_admin_dir(&c2)),
            None
        );
        let c3 = co_s.clone();
        assert_eq!(
            run_nonblocking_fifo(&git_fifo, "radar_find_checkout .git", move || {
                radar_find_checkout(&c3, "")
            }),
            Value::Null
        );

        fs::remove_file(&git_fifo).unwrap();
        fs::write(co.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        let real_head = dir.path().join("real-head");
        fs::write(&real_head, format!("{}\n", "a".repeat(40))).unwrap();
        symlink(&real_head, admin.join("HEAD")).unwrap();
        assert_eq!(ts_spare_head(&co_s), "");
        fs::remove_file(admin.join("HEAD")).unwrap();
        let head_fifo = admin.join("HEAD");
        make_fifo(&head_fifo);
        let c4 = co_s.clone();
        assert_eq!(
            run_nonblocking_fifo(&head_fifo, "ts_spare_head", move || ts_spare_head(&c4)),
            ""
        );

        let real_cd = dir.path().join("real-cd");
        fs::write(&real_cd, format!("{}\n", common.display())).unwrap();
        symlink(&real_cd, admin.join("commondir")).unwrap();
        assert_eq!(radar_find_checkout(&co_s, ""), Value::Null);
        fs::remove_file(admin.join("commondir")).unwrap();
        let cd_fifo = admin.join("commondir");
        make_fifo(&cd_fifo);
        let c5 = co_s.clone();
        assert_eq!(
            run_nonblocking_fifo(&cd_fifo, "radar_find_checkout commondir", move || {
                radar_find_checkout(&c5, "")
            }),
            Value::Null
        );

        // ts_name_repository & ts_discover_warm_roots
        let warm_root = dir.path().join("warm-root");
        let warm_entry = warm_root.join("slot-1");
        let real_repo = dir.path().join("real-repo");
        fs::create_dir_all(&warm_entry).unwrap();
        fs::create_dir_all(&real_repo).unwrap();
        let repo_s = real_repo.to_string_lossy().into_owned();
        let repo_vt = dir.path().join("repo-vt");
        let repo_vs = dir.path().join("repo-vs");
        fs::write(&repo_vt, &repo_s).unwrap();
        fs::write(&repo_vs, b"keep-s").unwrap();
        symlink(&repo_vt, warm_entry.join(".repository")).unwrap();
        symlink(&repo_vs, warm_entry.join(".repository.sfx")).unwrap();
        assert!(ts_discover_warm_roots(&warm_root.to_string_lossy(), ".repository").is_empty());
        ts_name_repository(&warm_entry.to_string_lossy(), &repo_s, "sfx").unwrap();
        assert_eq!(fs::read(&repo_vs).unwrap(), b"keep-s");
        assert!(fs::symlink_metadata(warm_entry.join(".repository"))
            .unwrap()
            .file_type()
            .is_file());
        fs::remove_file(warm_entry.join(".repository")).unwrap();
        let rep_fifo = warm_entry.join(".repository");
        make_fifo(&rep_fifo);
        let wr_s = warm_root.to_string_lossy().into_owned();
        assert!(
            run_nonblocking_fifo(&rep_fifo, "ts_discover_warm_roots", move || {
                ts_discover_warm_roots(&wr_s, ".repository")
            })
            .is_empty()
        );
        let we_s = warm_entry.to_string_lossy().into_owned();
        let rs_clone = repo_s.clone();
        run_nonblocking_fifo(&rep_fifo, "ts_name_repository", move || {
            ts_name_repository(&we_s, &rs_clone, "sfx").unwrap()
        });
        assert!(fs::symlink_metadata(warm_entry.join(".repository"))
            .unwrap()
            .file_type()
            .is_file());

        // lv_read_observations
        let obs_dir = dir.path().join("obs");
        fs::create_dir_all(&obs_dir).unwrap();
        let real_obs = dir.path().join("real-obs.jsonl");
        fs::write(&real_obs, "{\"kind\":\"file\"}\n").unwrap();
        symlink(&real_obs, obs_dir.join("a.jsonl")).unwrap();
        assert!(lv_read_observations(&obs_dir.to_string_lossy()).is_empty());
        fs::remove_file(obs_dir.join("a.jsonl")).unwrap();
        let obs_fifo = obs_dir.join("a.jsonl");
        make_fifo(&obs_fifo);
        let od_s = obs_dir.to_string_lossy().into_owned();
        assert!(
            run_nonblocking_fifo(&obs_fifo, "lv_read_observations", move || {
                lv_read_observations(&od_s)
            })
            .is_empty()
        );

        // radar_write_json_atomic
        let rw_dir = dir.path().join("rw");
        fs::create_dir_all(&rw_dir).unwrap();
        let rw_vt = dir.path().join("rw-vt");
        let rw_vs = dir.path().join("rw-vs");
        fs::write(&rw_vt, b"keep-t").unwrap();
        fs::write(&rw_vs, b"keep-s").unwrap();
        let rw_target = rw_dir.join("writer.json");
        symlink(&rw_vt, &rw_target).unwrap();
        symlink(&rw_vs, rw_dir.join(".tmp-nonce1")).unwrap();
        radar_write_json_atomic(
            &rw_target.to_string_lossy(),
            &json!({"b": 1, "a": 2}),
            "nonce1",
        )
        .unwrap();
        assert_eq!(fs::read(&rw_vt).unwrap(), b"keep-t");
        assert_eq!(fs::read(&rw_vs).unwrap(), b"keep-s");
        assert!(fs::symlink_metadata(&rw_target)
            .unwrap()
            .file_type()
            .is_file());
        assert_eq!(fs::read_to_string(&rw_target).unwrap(), r#"{"a":2,"b":1}"#);
    }

    #[test]
    fn rejects_oversized_delivery_verify_files() {
        use crate::tempdir_guard::TempDirGuard;
        use crate::worktree_prune::MAX_GIT_POINTER_BYTES;
        use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

        let dir = TempDirGuard::new("del-ver-sz-").unwrap();
        let ptr_over = MAX_GIT_POINTER_BYTES as usize + 1;
        let pay_over = MAX_PAYLOAD_BYTES + 1;

        let gom_dir = dir.path().join("gom");
        fs::create_dir_all(&gom_dir).unwrap();
        let mut big = br#"{"looseAfter":1}"#.to_vec();
        big.resize(pay_over, b' ');
        fs::write(gom_dir.join("tofu-maintenance.json"), &big).unwrap();
        assert_eq!(gom_read_record(&gom_dir.to_string_lossy()), Value::Null);

        let obs_dir = dir.path().join("obs");
        fs::create_dir_all(&obs_dir).unwrap();
        big.clear();
        big.extend_from_slice(br#"{"kind":"file"}"#);
        big.resize(pay_over - 1, b' ');
        big.push(b'\n');
        fs::write(obs_dir.join("a.jsonl"), &big).unwrap();
        assert!(lv_read_observations(&obs_dir.to_string_lossy()).is_empty());

        let admin = dir.path().join("admin");
        let common = dir.path().join("common");
        let co = dir.path().join("co");
        fs::create_dir_all(&admin).unwrap();
        fs::create_dir_all(&common).unwrap();
        fs::create_dir_all(&co).unwrap();
        let co_s = co.to_string_lossy().into_owned();

        let mut ptr = format!("gitdir: {}", admin.display()).into_bytes();
        ptr.resize(ptr_over, b' ');
        fs::write(co.join(".git"), &ptr).unwrap();
        assert!(gie_resolve_index_path(&co_s, None, None, Some(&co_s)).is_err());
        assert_eq!(ts_admin_dir(&co_s), None);
        assert_eq!(radar_find_checkout(&co_s, ""), Value::Null);

        fs::write(co.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        let mut head = "a".repeat(40).into_bytes();
        head.resize(ptr_over, b' ');
        fs::write(admin.join("HEAD"), &head).unwrap();
        assert_eq!(ts_spare_head(&co_s), "");

        let mut cd = common.to_string_lossy().as_bytes().to_vec();
        cd.resize(ptr_over, b' ');
        fs::write(admin.join("commondir"), &cd).unwrap();
        assert_eq!(radar_find_checkout(&co_s, ""), Value::Null);
    }
}
