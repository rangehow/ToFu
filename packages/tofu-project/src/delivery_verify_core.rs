//! Pure-Rust Git object maintenance, canonical delivery receipt predicates, and
//! delivery commit-message formatting helpers.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

use crate::error::{ProjectError, ProjectResult};
use crate::fs_compat::read_regular_nofollow_bounded;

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
    let real_quoted = shlex_quote(real);
    format!(
        "#!/bin/sh\n\
# Auto-generated portable sandbox shim for restricted agent runs. Refuses to\n\
# {verb} any path resolving outside the workspace ($TOFU_WS). Do not edit.\n\
ws=\"${{TOFU_WS:-}}\"\n\
real={real_quoted}\n\
if [ -z \"$ws\" ] || [ -z \"$real\" ]; then exec \"$real\" \"$@\"; fi\n\
ws_real=$(readlink -f -- \"$ws\" 2>/dev/null || printf '%s' \"$ws\")\n\
while [ \"${{ws_real%/}}\" != \"$ws_real\" ] && [ -n \"${{ws_real%/}}\" ]; do ws_real=${{ws_real%/}}; done\n\
end_opts=0\n\
for a in \"$@\"; do\n\
  if [ \"$end_opts\" -eq 0 ]; then\n\
    case \"$a\" in\n\
      --) end_opts=1; continue ;;\n\
      -*) continue ;;\n\
    esac\n\
  fi\n\
  case \"$a\" in\n\
    \"~\") cand=\"${{HOME:-}}\" ;;\n\
    \"~\"/*) cand=\"${{HOME:-}}/${{a#~/}}\" ;;\n\
    /*) cand=\"$a\" ;;\n\
    *) cand=\"${{PWD:-$ws_real}}/$a\" ;;\n\
  esac\n\
  t=$(readlink -m -- \"$cand\" 2>/dev/null || readlink -f -- \"$cand\" 2>/dev/null || printf '')\n\
  case \"$t/\" in\n\
    \"$ws_real\"/*) ;;          # inside workspace -> ok\n\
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

// ═══════════════════════════════════════════════════════════════════════════
//  Canonical delivery predicate & commit message formatting
// ═══════════════════════════════════════════════════════════════════════════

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gom_counts_and_report_format_correctly() {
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
        let report = gom_format_report(
            &Value::Object(counts),
            "worktree /a\nHEAD abc\n\nworktree /b\nprunable missing\n",
            "abc123 blob\ndef456 commit\n",
            "14.days.ago",
            "present",
            true,
        );
        assert_eq!(report.len(), 4);
        assert!(report[1].contains("worktrees: 2"));
        assert!(report[2].contains("would remove 2 loose objects"));
        assert!(report[3].contains("shallow repository"));
    }

    #[test]
    fn canonical_delivery_and_commit_message_format_correctly() {
        assert!(!del_canonical_delivery(&json!({})));
        assert!(del_canonical_delivery(&json!({
            "delivery": {"state": "delivered", "publicationMode": "committed"}
        })));
        assert!(!del_canonical_delivery(&json!({
            "delivery": {"state": "delivered", "publicationMode": "working_tree"}
        })));
        assert!(del_canonical_delivery(&json!({
            "delivery": {"state": "delivered", "publicationMode": "working_tree"},
            "deliveryCheckpoint": {"status": "committed", "commitSha": "deadbeef"}
        })));

        let msg = tdd_delivery_commit_message(
            &json!({
                "task_id": "t1",
                "conversation_id": "conv-1",
                "user_id": 7,
                "origin": {"asgn": {"assignmentId": "asgn-1"}}
            }),
            "Fix bug\nTofu checkpoint: tmp\n",
            "abc123",
            "asgn",
        );
        assert!(msg.starts_with("Fix bug\n\nTofu-Task: t1\n"));
        assert!(msg.contains("Tofu-Assignment: asgn-1"));
        assert!(msg.contains("Tofu-Lane-Owner: conv-1"));
        assert!(msg.contains("Tofu-Lane-User-Id: 7"));
    }
}
