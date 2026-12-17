//! Pure-Rust workspace binding, managed repository discovery, worktree registry,
//! verification index, file receipts, delivery acceptance, and stale residue helpers
//! (`workspace_binding`, `managed_repository_discovery`, `worktree_registry`,
//!  `verification_index`, `receipts`, `delivery_acceptance`, `stale_residue`).

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::OnceLock;
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

use crate::error::{ProjectError, ProjectResult};
use crate::fs_compat::read_regular_nofollow_bounded;
use crate::shlex_compat;
use crate::worktree_prune::MAX_GIT_POINTER_BYTES;

fn read_regular_utf8_bounded(path: &Path, max_bytes: u64) -> Option<String> {
    let bytes = read_regular_nofollow_bounded(path, max_bytes).ok()?;
    String::from_utf8(bytes).ok()
}

// ═══════════════════════════════════════════════════════
//  Workspace Binding (`workspace_binding`)
// ═══════════════════════════════════════════════════════

const BINDING_SCHEMA_VERSION: i64 = 1;
const BINDING_RECORD_DIR: &str = "tofu-workspaces";
const BINDING_SUFFIX: &str = ".json";

fn expand_resolve(raw: &str, home: Option<&str>) -> String {
    let expanded = shlex_compat::expanduser_env(raw, home);
    shlex_compat::posix_realpath(&expanded)
}

pub fn binding_common_dir(canonical: &str, home: Option<&str>) -> Option<String> {
    let checkpoint = shlex_compat::expanduser_env(canonical, home);
    let marker = shlex_compat::posix_join(&checkpoint, ".git");
    let mp = Path::new(&marker);
    if mp.is_dir() {
        return Some(shlex_compat::posix_realpath(&marker));
    }
    let text = read_regular_utf8_bounded(mp, MAX_GIT_POINTER_BYTES)?;
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix("gitdir:")?.trim();
    let expanded_git = shlex_compat::expanduser_env(rest, home);
    let git_dir = if expanded_git.starts_with('/') {
        expanded_git
    } else {
        shlex_compat::posix_realpath(&shlex_compat::posix_join(&checkpoint, &expanded_git))
    };
    let common_file = shlex_compat::posix_join(&git_dir, "commondir");
    let common_txt =
        match read_regular_nofollow_bounded(Path::new(&common_file), MAX_GIT_POINTER_BYTES) {
            Ok(bytes) => String::from_utf8(bytes).ok()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(git_dir),
            Err(_) => return None,
        };
    let common = common_txt.trim();
    if common.starts_with('/') {
        Some(common.to_owned())
    } else {
        Some(shlex_compat::posix_realpath(&shlex_compat::posix_join(
            &git_dir, common,
        )))
    }
}

pub fn binding_record_path(
    canonical: &str,
    conversation: &str,
    home: Option<&str>,
) -> Option<String> {
    let common = binding_common_dir(canonical, home)?;
    if conversation.trim().is_empty() {
        return None;
    }
    let mut h = Sha256::new();
    h.update(conversation.as_bytes());
    let digest = &hex::encode(h.finalize())[..16];
    Some(shlex_compat::posix_join(
        &shlex_compat::posix_join(&common, BINDING_RECORD_DIR),
        &format!("{digest}{BINDING_SUFFIX}"),
    ))
}

/// Structural validation of one binding record.
///
/// Only damage is an error here: a record for another conversation or a
/// binding whose root disappeared is a *stale* binding, which the lookup below
/// rejects without quarantining anything.
fn binding_parse(bytes: &[u8]) -> Result<Value, String> {
    let payload: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let obj = payload
        .as_object()
        .ok_or("the workspace binding is not an object")?;
    let version = obj
        .get("version")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() });
    if version != Some(BINDING_SCHEMA_VERSION) {
        return Err(format!("unsupported workspace binding version {version:?}"));
    }
    for key in ["conversation", "canonical", "root"] {
        if obj.get(key).and_then(Value::as_str).is_none() {
            return Err(format!("the workspace binding has no {key}"));
        }
    }
    Ok(payload)
}

/// Read one binding record.
///
/// A damaged record is quarantined next to the bindings directory as
/// `<digest>.json.corrupt-<ts>` with one structured diagnostic, then served from
/// the last known good record. With no trustworthy copy the binding is absent,
/// which callers already handle by creating a fresh binding.
pub fn binding_read(canonical: &str, conversation: &str, home: Option<&str>) -> Option<Value> {
    let path = binding_record_path(canonical, conversation, home)?;
    let loaded = crate::state_file::load_document(
        Path::new(&path),
        "workspace-binding",
        binding_parse,
        || Value::Null,
    )
    .ok()?;
    if let Some(recovery) = loaded.recovery {
        eprintln!(
            "tofu: recovered the workspace binding from {} at {} ({})",
            recovery.restored.as_str(),
            recovery.store.display(),
            recovery.detail
        );
    }
    let payload = loaded.value;
    let obj = payload.as_object()?;
    if obj
        .get("conversation")
        .and_then(Value::as_str)
        .unwrap_or("")
        != conversation
    {
        return None;
    }
    let canonical_raw = obj.get("canonical")?.as_str()?;
    let root_raw = obj.get("root")?.as_str()?;
    let canonical_path = expand_resolve(canonical_raw, home);
    let root_path = expand_resolve(root_raw, home);
    if canonical_path != expand_resolve(canonical, home) {
        return None;
    }
    if !Path::new(&root_path).is_dir() {
        return None;
    }
    let user_id = obj
        .get("userId")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .filter(|&u| u > 0)
        .unwrap_or(0);
    let branch = obj.get("branch").and_then(Value::as_str).unwrap_or("");
    Some(json!({
        "conversation": conversation,
        "canonical": canonical_path,
        "root": root_path,
        "branch": branch,
        "user_id": user_id,
    }))
}

pub fn binding_write(
    canonical: &str,
    conversation: &str,
    root: &str,
    branch: &str,
    user_id: i64,
    now_s: i64,
    home: Option<&str>,
) -> ProjectResult<String> {
    let Some(path) = binding_record_path(canonical, conversation, home) else {
        return Err(ProjectError::Value(
            "workspace binding needs a canonical Git checkout and conversation".into(),
        ));
    };
    let canonical_path = expand_resolve(canonical, home);
    let root_path = expand_resolve(root, home);
    if !Path::new(&root_path).is_dir() {
        return Err(ProjectError::Value(format!(
            "workspace binding root is not a directory: {root_path}"
        )));
    }
    let mut payload = Map::new();
    payload.insert("branch".into(), Value::String(branch.to_owned()));
    payload.insert("canonical".into(), Value::String(canonical_path));
    payload.insert(
        "conversation".into(),
        Value::String(conversation.to_owned()),
    );
    payload.insert("root".into(), Value::String(root_path));
    payload.insert("updatedAt".into(), json!(now_s));
    payload.insert(
        "userId".into(),
        json!(if user_id > 0 { user_id } else { 0 }),
    );
    payload.insert("version".into(), json!(BINDING_SCHEMA_VERSION));

    let serialized = serde_json::to_vec(&Value::Object(payload))
        .map_err(|e| ProjectError::Value(e.to_string()))?;
    crate::state_file::write_document(Path::new(&path), "workspace-binding", &serialized)
        .map_err(ProjectError::from)?;
    Ok(path)
}

pub fn binding_clear(canonical: &str, conversation: &str, home: Option<&str>) -> bool {
    let Some(path) = binding_record_path(canonical, conversation, home) else {
        return false;
    };
    fs::remove_file(&path).is_ok()
}

fn binding_files(canonical: &str, home: Option<&str>) -> Vec<std::path::PathBuf> {
    let Some(common) = binding_common_dir(canonical, home) else {
        return Vec::new();
    };
    let dir = Path::new(&common).join(BINDING_RECORD_DIR);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(BINDING_SUFFIX))
        {
            out.push(p);
        }
    }
    out.sort();
    out
}

pub fn binding_for_root(canonical: &str, root: &str, home: Option<&str>) -> Option<Value> {
    let target = expand_resolve(root, home);
    for p in binding_files(canonical, home) {
        let Some(txt) = read_regular_utf8_bounded(&p, MAX_PAYLOAD_BYTES as u64) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&txt) else {
            continue;
        };
        let rec_root = val.get("root").and_then(Value::as_str).unwrap_or("");
        if expand_resolve(rec_root, home) != target {
            continue;
        }
        let conv = val
            .get("conversation")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !conv.is_empty() {
            return binding_read(canonical, conv, home);
        }
    }
    None
}

pub fn binding_bound_roots(canonical: &str, excluding: &str, home: Option<&str>) -> Vec<String> {
    let mut roots: BTreeSet<String> = BTreeSet::new();
    for p in binding_files(canonical, home) {
        let Some(txt) = read_regular_utf8_bounded(&p, MAX_PAYLOAD_BYTES as u64) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&txt) else {
            continue;
        };
        let conv = val
            .get("conversation")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !excluding.is_empty() && conv == excluding {
            continue;
        }
        let rec_root = val.get("root").and_then(Value::as_str).unwrap_or("");
        let resolved = expand_resolve(rec_root, home);
        if Path::new(&resolved).is_dir() {
            roots.insert(resolved);
        }
    }
    roots.into_iter().collect()
}

pub fn binding_clear_path_bindings(canonical: &str, root: &str, home: Option<&str>) -> usize {
    let target = expand_resolve(root, home);
    let mut removed = 0usize;
    for p in binding_files(canonical, home) {
        let Some(txt) = read_regular_utf8_bounded(&p, MAX_PAYLOAD_BYTES as u64) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&txt) else {
            continue;
        };
        let rec_root = val.get("root").and_then(Value::as_str).unwrap_or("");
        if expand_resolve(rec_root, home) != target {
            continue;
        }
        if fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    removed
}

// ═══════════════════════════════════════════════════════
//  Worktree Registry (`worktree_registry`)
// ═══════════════════════════════════════════════════════

const DOT_GIT: &str = "/.git";

pub fn wt_main_worktree(common_dir: &str) -> String {
    let common = shlex_compat::posix_realpath(common_dir);
    common.strip_suffix(DOT_GIT).unwrap_or(&common).to_owned()
}

pub fn wt_has_main_checkout(common_dir: &str) -> bool {
    shlex_compat::posix_realpath(common_dir).ends_with(DOT_GIT)
}

fn wt_admin_dirs(common_dir: &str) -> ProjectResult<Vec<std::path::PathBuf>> {
    let wt_dir = Path::new(common_dir).join("worktrees");
    match fs::read_dir(&wt_dir) {
        Ok(rd) => {
            let mut out = Vec::new();
            for entry in rd {
                out.push(entry?.path());
            }
            Ok(out)
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(Vec::new())
        }
        Err(e) => Err(ProjectError::from(e)),
    }
}

fn wt_recorded_checkout(admin: &Path) -> Option<String> {
    let bytes = read_regular_nofollow_bounded(&admin.join("gitdir"), MAX_GIT_POINTER_BYTES).ok()?;
    let mut recorded = String::from_utf8_lossy(&bytes).trim_end().to_owned();
    if let Some(stripped) = recorded.strip_suffix(DOT_GIT) {
        recorded = stripped.to_owned();
    }
    if recorded.is_empty() {
        return None;
    }
    if recorded.starts_with('/') {
        Some(recorded)
    } else {
        Some(shlex_compat::posix_realpath(&shlex_compat::posix_join(
            &admin.to_string_lossy(),
            &recorded,
        )))
    }
}

pub fn wt_registered_worktrees(common_dir: &str) -> ProjectResult<Vec<String>> {
    let mut linked: Vec<String> = wt_admin_dirs(common_dir)?
        .iter()
        .filter_map(|admin| wt_recorded_checkout(admin))
        .collect();
    linked.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    let mut out = Vec::with_capacity(1 + linked.len());
    out.push(wt_main_worktree(common_dir));
    out.extend(linked);
    Ok(out)
}

fn symlink_names(dir: &str) -> HashSet<String> {
    let Ok(rd) = fs::read_dir(dir) else {
        return HashSet::new();
    };
    let mut out = HashSet::new();
    for entry in rd.flatten() {
        if entry.file_type().is_ok_and(|ft| ft.is_symlink()) {
            out.insert(entry.file_name().to_string_lossy().into_owned());
        }
    }
    out
}

pub fn wt_is_registered(common_dir: &str, path: &str) -> ProjectResult<bool> {
    let target = shlex_compat::posix_realpath(path);
    let mut parents: HashMap<String, (String, HashSet<String>)> = HashMap::new();
    for recorded in wt_registered_worktrees(common_dir)? {
        let (parent, name) = match recorded.rfind('/') {
            Some(0) => ("/", &recorded[1..]),
            Some(pos) => (&recorded[..pos], &recorded[pos + 1..]),
            None => ("", recorded.as_str()),
        };
        let resolved = if parent.is_empty() || matches!(name, "" | "." | "..") {
            shlex_compat::posix_realpath(&recorded)
        } else {
            let (real_parent, links) = parents
                .entry(parent.to_owned())
                .or_insert_with(|| (shlex_compat::posix_realpath(parent), symlink_names(parent)));
            if links.contains(name) {
                shlex_compat::posix_realpath(&recorded)
            } else {
                shlex_compat::posix_join(real_parent, name)
            }
        };
        if resolved == target {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Check only HEADs in a primary checkout using Git's files backend.
/// Other layouts and incomplete records need Git's native inventory.
pub(crate) fn wt_branch_claimed(top: &Path, reference: &str) -> Option<bool> {
    let common = top.join(".git");
    if !fs::symlink_metadata(&common).ok()?.is_dir()
        || common.join("commondir").try_exists().ok()?
        || common.join("reftable").try_exists().ok()?
    {
        return None;
    }
    let claims = |admin: &Path| {
        let text = read_regular_utf8_bounded(&admin.join("HEAD"), MAX_GIT_POINTER_BYTES)?;
        let head = text.trim_end();
        if let Some(name) = head.strip_prefix("ref:") {
            return Some(name.trim_start() == reference);
        }
        (matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()))
            .then_some(false)
    };
    if claims(&common)? {
        return Some(true);
    }
    let registry = common.join("worktrees");
    match fs::symlink_metadata(&registry) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Ok(meta) if meta.is_dir() => (),
        _ => return None,
    }
    for entry in fs::read_dir(registry).ok()? {
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_dir() {
            return None;
        }
        if claims(&entry.path())? {
            return Some(true);
        }
    }
    Some(false)
}

fn wt_symbolic_ref(head: &Path) -> Option<String> {
    let bytes = read_regular_nofollow_bounded(head, MAX_GIT_POINTER_BYTES).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    text.strip_prefix("ref:").map(|rest| rest.trim().to_owned())
}

pub fn wt_worktree_with_branch(
    common_dir: &str,
    branch_ref: &str,
) -> ProjectResult<Option<String>> {
    if wt_has_main_checkout(common_dir)
        && wt_symbolic_ref(&Path::new(common_dir).join("HEAD")).as_deref() == Some(branch_ref)
    {
        return Ok(Some(wt_main_worktree(common_dir)));
    }
    let admins = wt_admin_dirs(common_dir)?;
    let mut matches: Vec<String> = if admins.len() <= 1 {
        admins
            .iter()
            .filter(|admin| wt_symbolic_ref(&admin.join("HEAD")).as_deref() == Some(branch_ref))
            .filter_map(|admin| wt_recorded_checkout(admin))
            .collect()
    } else {
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(admins.len());
        let chunk_size = admins.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = admins
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || -> Vec<String> {
                        chunk
                            .iter()
                            .filter(|admin| {
                                wt_symbolic_ref(&admin.join("HEAD")).as_deref() == Some(branch_ref)
                            })
                            .filter_map(|admin| wt_recorded_checkout(admin))
                            .collect()
                    })
                })
                .collect();
            let mut found = Vec::new();
            for handle in handles {
                if let Ok(part) = handle.join() {
                    found.extend(part);
                }
            }
            found
        })
    };
    matches.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    Ok(matches.into_iter().next())
}

// ═══════════════════════════════════════════════════════
//  Managed Repository Discovery (`managed_repository_discovery`)
// ═══════════════════════════════════════════════════════

const DISCOVERY_KINDS: &[&str] = &[
    "directory",
    "repository",
    "environment",
    "project",
    "unlisted",
];

pub fn disc_relative(path: &str) -> bool {
    !path.starts_with('/')
        && !path.contains('\0')
        && path.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

pub fn disc_valid_record(record: &Value) -> bool {
    let Some(obj) = record.as_object() else {
        return false;
    };
    let Some(k) = obj.get("k").and_then(Value::as_str) else {
        return false;
    };
    if !DISCOVERY_KINDS.contains(&k) {
        return false;
    }
    let Some(dir) = obj.get("d").and_then(Value::as_str) else {
        return false;
    };
    if !dir.is_empty() && !disc_relative(dir) {
        return false;
    }
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    match obj.get("c") {
        None => true,
        Some(v) => {
            let Some(arr) = v.as_array() else {
                return false;
            };
            arr.iter().all(|c| {
                c.as_str().is_some_and(|s| {
                    s.starts_with(&prefix) && disc_relative(s) && !s[prefix.len()..].contains('/')
                })
            })
        }
    }
}

pub fn disc_ancestors_in(path: &str, paths: &HashSet<String>) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').collect();
    let mut out = Vec::new();
    for i in 1..parts.len() {
        let anc = parts[..i].join("/");
        if paths.contains(&anc) {
            out.push(anc);
        }
    }
    out
}

/// Replay the append-only discovery journal and repair a damaged tail.
///
/// The journal is append-only, so its recovery source is its own valid prefix:
/// records before the first unparsable or invalid line stay authoritative, the
/// damaged bytes are preserved in `<journal>.corrupt-<ts>`, one structured
/// diagnostic is written, and the journal is truncated back to the last valid
/// record boundary. A journal whose header does not match this repository's
/// layout belongs to another layout: it is renamed aside (quarantined) instead
/// of deleted, and the load reports an empty journal.
pub fn disc_journal_load(path: &str, expected_header: &Value) -> ProjectResult<Value> {
    let data = match read_regular_nofollow_bounded(Path::new(path), MAX_PAYLOAD_BYTES as u64) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(ProjectError::from(e)),
    };
    // An empty journal is a fresh journal, not a damaged one.
    if data.is_empty() {
        return Ok(json!({}));
    }
    let mut records = Map::new();
    let mut offset = 0usize;
    let mut header: Option<Value> = None;
    let mut damage: Option<String> = None;
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(nl) = data[pos..].iter().position(|&b| b == b'\n') else {
            damage = Some(format!("truncated record at byte {pos}"));
            break;
        };
        let line = &data[pos..pos + nl + 1];
        pos += nl + 1;
        let Ok(val) = serde_json::from_slice::<Value>(line) else {
            damage = Some(format!("unparsable record at byte {offset}"));
            break;
        };
        if header.is_none() {
            let matches = val == *expected_header;
            header = Some(val);
            if !matches {
                damage = Some("the journal header belongs to another layout".into());
                break;
            }
        } else if disc_valid_record(&val) {
            if let Some(d) = val.get("d").and_then(Value::as_str) {
                records.insert(d.to_owned(), val);
            }
        } else {
            damage = Some(format!("invalid record at byte {offset}"));
            break;
        }
        offset += line.len();
    }
    let journal = Path::new(path);
    if header.as_ref() != Some(expected_header) {
        let quarantine = crate::state_file::quarantine_document(journal)?;
        if let Some(quarantine) = &quarantine {
            eprintln!(
                "tofu: quarantined the discovery journal {} as {} ({})",
                journal.display(),
                quarantine.display(),
                damage.as_deref().unwrap_or("unexpected header")
            );
        }
        crate::state_file::report(
            "discovery-journal",
            journal,
            quarantine,
            crate::state_file::Restored::Empty,
            damage.unwrap_or_else(|| "unexpected header".into()),
        );
        return Ok(json!({}));
    }
    if offset != data.len() {
        let detail = damage.unwrap_or_else(|| format!("trailing bytes after byte {offset}"));
        let quarantine = crate::state_file::quarantine_copy(
            journal,
            "discovery-journal",
            crate::state_file::Restored::ValidPrefix,
            &format!("{detail}; keeping {} valid records", records.len()),
        )?;
        // Trimming the damaged tail is a repair, not a precondition for serving
        // the records: a read-only or busy journal still reports its valid prefix.
        let repaired = OpenOptions::new()
            .write(true)
            .open(journal)
            .and_then(|file| file.set_len(offset as u64).and_then(|()| file.sync_all()));
        if let Err(error) = repaired {
            crate::state_file::report(
                "discovery-journal",
                journal,
                quarantine.clone(),
                crate::state_file::Restored::ValidPrefix,
                format!("{detail}; the damaged tail could not be trimmed: {error}"),
            );
        }
        eprintln!(
            "tofu: repaired the discovery journal {} at byte {offset} ({detail}); damaged bytes kept at {}",
            journal.display(),
            quarantine
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(unavailable)".into())
        );
    }
    Ok(Value::Object(records))
}

fn format_commas_usize(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn disc_summarize(order: &[String], records: &Map<String, Value>) -> Value {
    let mut units = Map::new();
    let mut projects_map: BTreeMap<String, usize> = BTreeMap::new();
    for dir in order {
        let Some(rec) = records.get(dir) else {
            continue;
        };
        match rec.get("k").and_then(Value::as_str) {
            Some("repository") => {
                units.insert(dir.clone(), Value::String("nested repository".into()));
            }
            Some("environment") => {
                units.insert(dir.clone(), Value::String("virtual environment".into()));
            }
            Some("project") => {
                projects_map.insert(dir.clone(), 1);
            }
            _ => {}
        }
    }
    let declared = records
        .get("")
        .and_then(|r| r.get("m"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let projects: Vec<String> = projects_map.keys().cloned().collect();
    let mut dir_paths: Vec<&String> = order
        .iter()
        .filter(|p| {
            !p.is_empty()
                && records
                    .get(*p)
                    .and_then(|r| r.get("k"))
                    .and_then(Value::as_str)
                    == Some("directory")
        })
        .collect();
    dir_paths.sort_by(|a, b| {
        let ca = a.matches('/').count();
        let cb = b.matches('/').count();
        cb.cmp(&ca)
    });
    let mut raw_folders: BTreeMap<String, usize> = BTreeMap::new();
    for dir in dir_paths {
        let Some(rec) = records.get(dir) else {
            continue;
        };
        let has_others = rec.get("x").and_then(Value::as_bool).unwrap_or(false);
        let children: Vec<&str> = rec
            .get("c")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !has_others
            && !children.is_empty()
            && children.iter().all(|c| projects_map.contains_key(*c))
        {
            let count: usize = children.iter().map(|c| projects_map[*c]).sum();
            projects_map.insert(dir.clone(), count);
            raw_folders.insert(dir.clone(), count);
        }
    }
    let folder_set: HashSet<String> = raw_folders.keys().cloned().collect();
    let mut project_folders = Map::new();
    for (p, c) in &raw_folders {
        if disc_ancestors_in(p, &folder_set).is_empty() {
            project_folders.insert(p.clone(), json!(c));
        }
    }
    json!({
        "declared": declared,
        "units": units,
        "projects": projects,
        "project_folders": project_folders,
    })
}

pub fn disc_project_shares(
    project_folders: &[(String, usize)],
    projects: &[String],
) -> Map<String, Value> {
    let mut shares = Map::new();
    let mut share_set = HashSet::new();
    for (path, count) in project_folders {
        shares.insert(
            path.clone(),
            Value::String(format!("{} nested projects", format_commas_usize(*count))),
        );
        share_set.insert(path.clone());
    }
    for path in projects {
        if disc_ancestors_in(path, &share_set).is_empty() {
            shares.insert(path.clone(), Value::String("nested project".into()));
        }
    }
    shares
}

// ═══════════════════════════════════════════════════════
//  Verification Index (`verification_index`)
// ═══════════════════════════════════════════════════════

const TEST_DIRECTORY: &str = "tests";

pub fn vi_is_test_root_path(path: &str) -> bool {
    let norm = shlex_compat::posix_normpath(path);
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 1 {
        return false;
    }
    parts[..parts.len() - 1].contains(&TEST_DIRECTORY)
}

pub fn vi_select_paths(inventory: &[String], paths: &[String]) -> ProjectResult<Vec<String>> {
    let mut wanted: Vec<String> = Vec::with_capacity(paths.len());
    for value in paths {
        let norm = shlex_compat::posix_normpath(value);
        if norm.starts_with('/') || norm.split('/').any(|p| p == "..") || norm.contains("::") {
            return Err(ProjectError::Value(format!("invalid test path: {value}")));
        }
        wanted.push(norm);
    }
    let matches_wanted = |test: &str, w: &str| -> bool {
        w == "." || test == w || test.starts_with(&format!("{w}/"))
    };
    let mut selected: Vec<String> = inventory
        .iter()
        .filter(|test| wanted.is_empty() || wanted.iter().any(|w| matches_wanted(test, w)))
        .cloned()
        .collect();
    selected.sort();
    let missing: Vec<String> = wanted
        .iter()
        .filter(|w| !selected.iter().any(|test| matches_wanted(test, w)))
        .cloned()
        .collect();
    if !missing.is_empty() || selected.is_empty() {
        let named = if !missing.is_empty() { missing } else { wanted };
        return Err(ProjectError::Value(format!(
            "no test files matched requested paths: {}",
            named.join(", ")
        )));
    }
    Ok(selected)
}

pub fn vi_parse_ls_tree_inventory(stdout_b64: &str) -> ProjectResult<Map<String, Value>> {
    let raw = BASE64
        .decode(stdout_b64.as_bytes())
        .map_err(|e| ProjectError::Value(format!("invalid base64: {e}")))?;
    let mut entries = Map::new();
    for record in raw.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(tab) = record.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = &record[..tab];
        let raw_path = &record[tab + 1..];
        let path = String::from_utf8_lossy(raw_path).into_owned();
        let name = shlex_compat::posix_basename(&path);
        if !(vi_is_test_root_path(&path) && name.starts_with("test_") && path.ends_with(".py")) {
            continue;
        }
        let meta_str = String::from_utf8_lossy(meta);
        let parts: Vec<&str> = meta_str.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let (mode, kind, blob) = (parts[0], parts[1], parts[2]);
        if kind != "blob" || (mode != "100644" && mode != "100755") {
            return Err(ProjectError::Value(format!(
                "UNSUPPORTED_INDEX:test path requires ordinary discovery: {path}"
            )));
        }
        entries.insert(path, Value::String(blob.to_owned()));
    }
    if entries.is_empty() {
        return Err(ProjectError::Value(
            "test census is empty; check the revision and tests directory".into(),
        ));
    }
    Ok(entries)
}

pub fn vi_parse_cat_file_batch(
    blobs: &[String],
    output_b64: &str,
) -> ProjectResult<Map<String, Value>> {
    let output = BASE64
        .decode(output_b64.as_bytes())
        .map_err(|e| ProjectError::Value(format!("invalid base64: {e}")))?;
    let mut sources = Map::new();
    let mut offset = 0usize;
    for blob in blobs {
        let Some(rel_nl) = output[offset..].iter().position(|&b| b == b'\n') else {
            return Err(ProjectError::Value(format!(
                "incomplete Git blob response: {blob}"
            )));
        };
        let end = offset + rel_nl;
        let header = std::str::from_utf8(&output[offset..end])
            .map_err(|_| ProjectError::Value(format!("incomplete Git blob response: {blob}")))?;
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() != 3 {
            return Err(ProjectError::Value(format!(
                "incomplete Git blob response: {blob}"
            )));
        }
        let size: usize = parts[2]
            .parse()
            .map_err(|_| ProjectError::Value(format!("incomplete Git blob response: {blob}")))?;
        let start = end + 1;
        let stop = start + size;
        if parts[0] != blob.as_str()
            || parts[1] != "blob"
            || stop >= output.len()
            || output[stop] != b'\n'
        {
            return Err(ProjectError::Value(format!(
                "incomplete Git blob response: {blob}"
            )));
        }
        let text = std::str::from_utf8(&output[start..stop])
            .map_err(|e| ProjectError::Value(format!("invalid UTF-8 in blob {blob}: {e}")))?;
        sources.insert(blob.clone(), Value::String(text.to_owned()));
        offset = stop + 1;
    }
    if offset != output.len() {
        return Err(ProjectError::Value(
            "unexpected trailing Git blob response".into(),
        ));
    }
    Ok(sources)
}

fn canonical_sorted_json(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                out.insert(k.clone(), canonical_sorted_json(&map[k]));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_sorted_json).collect()),
        other => other.clone(),
    }
}

pub fn vi_checksum(entries: &Value) -> String {
    let sorted = canonical_sorted_json(entries);
    let s = serde_json::to_string(&sorted).unwrap_or_default();
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    hex::encode(h.finalize())
}

fn vi_parse_cache(bytes: &[u8]) -> Result<Value, String> {
    let saved: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let obj = saved
        .as_object()
        .ok_or("the path-verification cache is not an object")?;
    let entries = obj
        .get("entries")
        .ok_or("the path-verification cache has no entries")?;
    if !entries.is_object() {
        return Err("the path-verification cache entries are not an object".into());
    }
    let checksum = obj
        .get("checksum")
        .and_then(Value::as_str)
        .ok_or("the path-verification cache has no checksum")?;
    if checksum != vi_checksum(entries) {
        return Err("the path-verification cache checksum does not match its entries".into());
    }
    Ok(saved)
}

/// Read the path-verification cache.
///
/// The cache is derived data, so a damaged file costs nothing to repair: it is
/// quarantined with one structured diagnostic and the *last known good* cache is
/// restored, otherwise the cache is reported empty and recomputed by the caller.
pub fn vi_read_cache(path: &str, extractor: &str) -> Map<String, Value> {
    let Ok(loaded) = crate::state_file::load_document(
        Path::new(path),
        "path-verification-cache",
        vi_parse_cache,
        || Value::Null,
    ) else {
        return Map::new();
    };
    if let Some(recovery) = loaded.recovery {
        eprintln!(
            "tofu: recovered the path-verification cache from {} at {} ({})",
            recovery.restored.as_str(),
            recovery.store.display(),
            recovery.detail
        );
    }
    let saved = loaded.value;
    let Some(obj) = saved.as_object() else {
        return Map::new();
    };
    if obj
        .get("version")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        != Some(1)
        || obj.get("extractor").and_then(Value::as_str) != Some(extractor)
    {
        return Map::new();
    }
    let Some(entries_val) = obj.get("entries") else {
        return Map::new();
    };
    let Some(entries_obj) = entries_val.as_object() else {
        return Map::new();
    };
    let mut out = Map::new();
    for (name, entry) in entries_obj {
        let Some(eo) = entry.as_object() else {
            continue;
        };
        let blob_ok = eo.get("blob").and_then(Value::as_str).is_some();
        let refs_ok = eo
            .get("refs")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().all(|r| r.is_string()));
        if blob_ok && refs_ok {
            out.insert(name.clone(), entry.clone());
        }
    }
    out
}

pub fn vi_publish_cache(path: &str, payload: &Value) -> String {
    let serialized = match serde_json::to_vec(payload) {
        Ok(serialized) => serialized,
        Err(e) => return e.to_string(),
    };
    match crate::state_file::write_document(Path::new(path), "path-verification-cache", &serialized)
    {
        Ok(()) => String::new(),
        Err(e) => e.to_string(),
    }
}

// ═══════════════════════════════════════════════════════
//  File Receipts (`receipts`)
// ═══════════════════════════════════════════════════════

fn drive_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^[a-z]:").expect("drive regex"))
}

fn hex32_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{32}$").expect("hex32"))
}

fn hex64_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{64}$").expect("hex64"))
}

fn hex40_or_64_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:[0-9a-f]{40}|[0-9a-f]{64})$").expect("hex40_64"))
}

pub fn receipt_relative_path(value: &Value) -> ProjectResult<String> {
    let Some(s) = value.as_str() else {
        return Err(ProjectError::FileReceipt(
            "Invalid project file receipt path".into(),
        ));
    };
    if s.is_empty() || s.len() > 1024 {
        return Err(ProjectError::FileReceipt(
            "Invalid project file receipt path".into(),
        ));
    }
    let replaced = s.replace('\\', "/");
    // PurePosixPath normalization: strip trailing '/', collapse '//', strip leading './'
    let norm = shlex_compat::posix_normpath(&replaced);
    if replaced.starts_with('/')
        || norm.starts_with('/')
        || replaced.split('/').any(|p| p == "..")
        || drive_re().is_match(&norm)
        || norm == "."
    {
        return Err(ProjectError::FileReceipt(
            "Project file receipt must be root-relative".into(),
        ));
    }
    Ok(norm)
}

fn valid_file_commit(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    for k in obj.keys() {
        if !matches!(k.as_str(), "changeId" | "path" | "action" | "sourceHash") {
            return false;
        }
    }
    let Some(cid) = obj.get("changeId").and_then(Value::as_str) else {
        return false;
    };
    if !hex32_re().is_match(cid) {
        return false;
    }
    let Some(p) = obj.get("path").and_then(Value::as_str) else {
        return false;
    };
    if p.is_empty() || p.len() > 1024 {
        return false;
    }
    let Some(action) = obj.get("action").and_then(Value::as_str) else {
        return false;
    };
    if !matches!(
        action,
        "created" | "written" | "patched" | "inserted" | "modified" | "deleted"
    ) {
        return false;
    }
    if let Some(sh) = obj.get("sourceHash") {
        let Some(shs) = sh.as_str() else {
            return false;
        };
        if !hex64_re().is_match(shs) {
            return false;
        }
    }
    true
}

pub fn receipt_decode_write(
    result: &Value,
    requested_paths: &[Value],
    max_files_per_command: usize,
) -> ProjectResult<Vec<Value>> {
    let Some(obj) = result.as_object() else {
        return Ok(Vec::new());
    };
    if !obj.contains_key("file_receipts_version") {
        return Ok(Vec::new());
    }
    let ver_ok =
        obj.get("file_receipts_version")
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
            == Some(1);
    let keys_ok = obj.len() == 3
        && obj.contains_key("file_receipts_version")
        && obj.contains_key("output")
        && obj.contains_key("file_changes");
    let Some(changes) = obj.get("file_changes").and_then(Value::as_array) else {
        return Err(ProjectError::FileReceipt(
            "Invalid project write receipt envelope".into(),
        ));
    };
    if !ver_ok
        || !keys_ok
        || changes.len() > max_files_per_command
        || !changes.iter().all(valid_file_commit)
    {
        return Err(ProjectError::FileReceipt(
            "Invalid project write receipt envelope".into(),
        ));
    }
    let mut requested: HashSet<String> = HashSet::new();
    for rp in requested_paths {
        requested.insert(receipt_relative_path(rp)?);
    }
    let mut files = Vec::new();
    for entry in changes {
        let Some(entry_obj) = entry.as_object() else {
            return Err(ProjectError::FileReceipt(
                "Invalid project write receipt envelope".into(),
            ));
        };
        let path = receipt_relative_path(&entry["path"])?;
        if !requested.contains(&path) {
            return Err(ProjectError::FileReceipt(
                "Project write receipt is outside the requested write set".into(),
            ));
        }
        let mut obj = entry_obj.clone();
        obj.insert("path".into(), Value::String(path));
        files.push(Value::Object(obj));
    }
    Ok(files)
}

pub fn receipt_file_change_identity(entry: &Value) -> Vec<Value> {
    let Some(obj) = entry.as_object() else {
        let s = match entry {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        return vec![Value::String("legacy".into()), Value::String(s)];
    };
    if obj.get("source").and_then(Value::as_str) == Some("overleaf") {
        return vec![
            Value::String("overleaf".into()),
            obj.get("mcpServer").cloned().unwrap_or(Value::Null),
            obj.get("projectId").cloned().unwrap_or(Value::Null),
            obj.get("path").cloned().unwrap_or(Value::Null),
        ];
    }
    let root = obj
        .get("rootPath")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .or_else(|| {
            obj.get("root")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        })
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let path = obj
        .get("path")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    vec![Value::String("local".into()), root, path]
}

pub fn receipt_is_host_file_change(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    let src_ok = match obj.get("source") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s == "local",
        _ => false,
    };
    let root_path = obj.get("rootPath").and_then(Value::as_str).unwrap_or("");
    src_ok && !root_path.starts_with("remote:")
}

pub fn receipt_merge_file_changes(groups: &[Vec<Value>]) -> Vec<Value> {
    let mut keys: Vec<String> = Vec::new();
    let mut map: HashMap<String, Value> = HashMap::new();
    for group in groups {
        for entry in group {
            let ident =
                serde_json::to_string(&receipt_file_change_identity(entry)).unwrap_or_default();
            if !map.contains_key(&ident) {
                keys.push(ident.clone());
            }
            map.insert(ident, entry.clone());
        }
    }
    keys.into_iter().filter_map(|k| map.remove(&k)).collect()
}

// ═══════════════════════════════════════════════════════
//  Delivery Acceptance (`delivery_acceptance`)
// ═══════════════════════════════════════════════════════

pub fn da_command_digest(command: &str) -> String {
    let mut h = Sha256::new();
    h.update(command.as_bytes());
    hex::encode(h.finalize())
}

pub fn da_valid_record(record: &Value) -> bool {
    let Some(obj) = record.as_object() else {
        return false;
    };
    let expected_keys = [
        "version",
        "baseRevision",
        "targetRevision",
        "targetTree",
        "checkpointRevision",
        "commandDigest",
        "observedAt",
        "scope",
        "outcome",
        "checks",
    ];
    if obj.len() != expected_keys.len() || !expected_keys.iter().all(|k| obj.contains_key(*k)) {
        return false;
    }
    if obj
        .get("version")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        != Some(1)
    {
        return false;
    }
    for f in [
        "baseRevision",
        "targetRevision",
        "targetTree",
        "checkpointRevision",
    ] {
        let Some(s) = obj.get(f).and_then(Value::as_str) else {
            return false;
        };
        if !hex40_or_64_re().is_match(s) {
            return false;
        }
    }
    if !obj
        .get("commandDigest")
        .and_then(Value::as_str)
        .is_some_and(|s| hex64_re().is_match(s))
    {
        return false;
    }
    let obs_ok = obj
        .get("observedAt")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .is_some_and(|n| n >= 0);
    if !obs_ok {
        return false;
    }
    if !matches!(
        obj.get("scope").and_then(Value::as_str),
        Some("configured_checks" | "builtin_checks")
    ) {
        return false;
    }
    if !matches!(
        obj.get("outcome").and_then(Value::as_str),
        Some("passed" | "failed")
    ) {
        return false;
    }
    let Some(checks) = obj.get("checks").and_then(Value::as_array) else {
        return false;
    };
    if checks.len() != 2 {
        return false;
    }
    let check_ok = |val: &Value, expected_id: &str| -> bool {
        let Some(co) = val.as_object() else {
            return false;
        };
        co.len() == 2
            && co.get("id").and_then(Value::as_str) == Some(expected_id)
            && matches!(
                co.get("outcome").and_then(Value::as_str),
                Some("passed" | "failed" | "unknown" | "not_run")
            )
    };
    check_ok(&checks[0], "builtin") && check_ok(&checks[1], "project_command")
}

pub fn da_gate_record(
    base: &str,
    target: &str,
    tree: &str,
    command: &str,
    passed: bool,
    observed_at: &Value,
    builtin_outcome: &str,
    project_command_outcome: &str,
) -> ProjectResult<Value> {
    let record = json!({
        "version": 1,
        "baseRevision": base,
        "targetRevision": target,
        "targetTree": tree,
        "checkpointRevision": target,
        "commandDigest": da_command_digest(command),
        "observedAt": observed_at,
        "scope": if command.is_empty() { "builtin_checks" } else { "configured_checks" },
        "outcome": if passed { "passed" } else { "failed" },
        "checks": [
            {"id": "builtin", "outcome": builtin_outcome},
            {"id": "project_command", "outcome": project_command_outcome},
        ],
    });
    if !da_valid_record(&record) {
        return Err(ProjectError::Value(
            "Invalid workspace acceptance gate record".into(),
        ));
    }
    Ok(record)
}

pub fn da_project_acceptance(row: &Value, current_command: Option<&str>) -> Value {
    let record = row
        .get("origin")
        .and_then(Value::as_object)
        .and_then(|o| o.get("acceptanceRecord"));
    let Some(rec) = record.filter(|r| da_valid_record(r)) else {
        return json!({
            "status": "unverified",
            "reason": "no_versioned_evidence",
            "record": null,
        });
    };
    let checkpoint_sha = row
        .get("checkpoint_sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (status, reason) = if rec["checkpointRevision"].as_str() != Some(checkpoint_sha) {
        ("stale", "checkpoint_changed")
    } else {
        match current_command {
            None => ("unverified", "current_policy_unavailable"),
            Some(cmd) if rec["commandDigest"].as_str() != Some(da_command_digest(cmd).as_str()) => {
                ("stale", "criteria_changed")
            }
            Some(_) if rec["outcome"].as_str() != Some("passed") => ("failed", "checks_failed"),
            Some(_)
                if rec["scope"].as_str() != Some("configured_checks")
                    || rec["checks"].as_array().is_some_and(|arr| {
                        arr.iter().any(|c| c["outcome"].as_str() != Some("passed"))
                    }) =>
            {
                ("unverified", "project_checks_missing")
            }
            Some(_) => ("verified", "exact_candidate_checked"),
        }
    };
    json!({
        "status": status,
        "reason": reason,
        "record": rec,
    })
}

// ═══════════════════════════════════════════════════════
//  Stale Residue Parsers (`stale_residue`)
// ═══════════════════════════════════════════════════════

pub fn sr_parse_head_entry(stdout: &str, path: &str) -> Option<Value> {
    for record in stdout.split('\0') {
        let Some((meta, listed)) = record.split_once('\t') else {
            continue;
        };
        if listed != path {
            continue;
        }
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() >= 3 && parts[1] == "blob" && (parts[0] == "100644" || parts[0] == "100755")
        {
            return Some(json!({"mode": parts[0], "oid": parts[2]}));
        }
        return None;
    }
    None
}

pub fn sr_is_staged(ls_files_stdout: &str, path: &str, head_entry: Option<&Value>) -> bool {
    for record in ls_files_stdout.split('\0') {
        let Some((meta, listed_path)) = record.split_once('\t') else {
            continue;
        };
        if listed_path != path {
            continue;
        }
        let parts: Vec<&str> = meta.split(' ').collect();
        if parts.len() < 3 {
            continue;
        }
        let (mode, oid, stage) = (parts[0], parts[1], parts[2]);
        if stage != "0" {
            return true;
        }
        let Some(entry) = head_entry else {
            return true;
        };
        return entry["mode"].as_str() != Some(mode) || entry["oid"].as_str() != Some(oid);
    }
    false
}

pub fn sr_match_superseded(
    revisions: &[String],
    cat_file_stdout: &str,
    oid: &str,
) -> Option<Value> {
    for (rev, line) in revisions.iter().zip(cat_file_stdout.lines()) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 2 && fields[1] == "blob" && fields[0] == oid {
            let oid_short: String = oid.chars().take(12).collect();
            let rev_short: String = rev.chars().take(12).collect();
            return Some(json!({
                "kind": "superseded",
                "evidence": format!("blob {oid_short} is committed at {rev_short}"),
            }));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipts_and_acceptance_validation() {
        assert_eq!(receipt_relative_path(&json!("a/b.py")).unwrap(), "a/b.py");
        assert_eq!(
            receipt_relative_path(&json!("../x")).unwrap_err(),
            ProjectError::FileReceipt("Project file receipt must be root-relative".into())
        );
        assert_eq!(
            receipt_relative_path(&json!("/etc/passwd")).unwrap_err(),
            ProjectError::FileReceipt("Project file receipt must be root-relative".into())
        );

        let rec = da_gate_record(
            &"a".repeat(40),
            &"b".repeat(40),
            &"c".repeat(40),
            "pytest",
            true,
            &json!(1700000000),
            "passed",
            "passed",
        )
        .unwrap();
        let proj = da_project_acceptance(
            &json!({"checkpoint_sha": "b".repeat(40), "origin": {"acceptanceRecord": rec}}),
            Some("pytest"),
        );
        assert_eq!(proj["status"], "verified");
    }

    #[test]
    fn workspace_bindings_discovery_verification_index_and_staging_helpers() {
        let dir = crate::tempdir_guard::TempDirGuard::new("ws-meta-").unwrap();
        let repo = dir.path().join("repo");
        let git_dir = repo.join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let wt = dir.path().join("wt-1");
        fs::create_dir_all(&wt).unwrap();

        let repo_s = repo.to_str().unwrap();
        let wt_s = wt.to_str().unwrap();
        let git_s = git_dir.to_str().unwrap();

        assert_eq!(wt_main_worktree(git_s), repo_s);
        assert!(wt_has_main_checkout(git_s));

        // Write, read, lookup by root, list bound roots, and clear bindings
        let written_path =
            binding_write(repo_s, "conv-a", wt_s, "feat/a", 1, 1_700_000_000, None).unwrap();
        assert!(Path::new(&written_path).exists());
        let read = binding_read(repo_s, "conv-a", None).expect("binding readable");
        assert_eq!(read["branch"], "feat/a");
        assert!(binding_for_root(repo_s, wt_s, None).is_some());
        assert_eq!(binding_bound_roots(repo_s, "conv-other", None).len(), 1);
        assert!(binding_bound_roots(repo_s, "conv-a", None).is_empty());
        assert_eq!(binding_clear_path_bindings(repo_s, wt_s, None), 1);
        assert!(binding_read(repo_s, "conv-a", None).is_none());

        // Discovery record validation & ancestors
        assert!(disc_relative("src/lib.rs"));
        assert!(!disc_relative("../escape"));
        assert!(!disc_relative("/abs"));
        let known: HashSet<String> = ["a".into(), "a/b".into()].into_iter().collect();
        assert_eq!(disc_ancestors_in("a/b/c/d.rs", &known), vec!["a", "a/b"]);

        // Verification index path selection & checksum determinism
        assert!(vi_is_test_root_path("tests/unit.rs"));
        assert!(!vi_is_test_root_path("src/lib.rs"));
        let inv = vec!["src/a.rs".into(), "src/b.rs".into(), "tests/t.rs".into()];
        assert_eq!(
            vi_select_paths(&inv, &["src/a.rs".into(), "src/a.rs".into()]).unwrap(),
            vec!["src/a.rs"]
        );
        let c1 = vi_checksum(&json!({"a": "1", "b": "2"}));
        let c2 = vi_checksum(&json!({"b": "2", "a": "1"}));
        assert_eq!(c1, c2);

        // Receipt write decoding accepts requested path and rejects unauthorized paths outside requested set
        let valid_change = json!({
            "path": "src/a.rs",
            "changeId": "a".repeat(32),
            "action": "written",
            "sourceHash": "b".repeat(64),
        });
        let envelope = json!({
            "file_receipts_version": 1,
            "output": "ok",
            "file_changes": [valid_change],
        });
        let decoded = receipt_decode_write(&envelope, &[json!("src/a.rs")], 10).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0]["path"], "src/a.rs");
        let outside_err =
            receipt_decode_write(&envelope, &[json!("src/other.rs")], 10).unwrap_err();
        assert_eq!(
            outside_err,
            ProjectError::FileReceipt(
                "Project write receipt is outside the requested write set".into()
            )
        );
        let bad_ver = json!({"file_receipts_version": 2, "output": "ok", "file_changes": []});
        assert_eq!(
            receipt_decode_write(&bad_ver, &[], 10).unwrap_err(),
            ProjectError::FileReceipt("Invalid project write receipt envelope".into())
        );

        // Staging / head entry parsing (NUL-terminated -z git output)
        let head = sr_parse_head_entry(
            "100644 blob deadbeefdeadbeefdeadbeefdeadbeefdeadbeef\tsrc/a.rs\0",
            "src/a.rs",
        )
        .expect("parses ls-tree -z head entry");
        assert_eq!(head["mode"], "100644");
        assert!(sr_is_staged(
            "100644 1111111111111111111111111111111111111111 0\tsrc/a.rs\0",
            "src/a.rs",
            Some(&head)
        ));
        assert!(!sr_is_staged(
            "100644 deadbeefdeadbeefdeadbeefdeadbeefdeadbeef 0\tsrc/a.rs\0",
            "src/a.rs",
            Some(&head)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_and_fifos_in_meta_and_journal_reads() {
        use crate::fs_compat::make_fifo;
        use crate::state_file::run_nonblocking_fifo;
        use crate::tempdir_guard::TempDirGuard;
        use std::os::unix::fs::symlink;

        let dir = TempDirGuard::new("ws-meta-nf-").unwrap();
        let common = dir.path().join("common");
        let gitdir = common.join("worktrees/w1");
        let standalone_gitdir = dir.path().join("standalone-git");
        fs::create_dir_all(&gitdir).unwrap();
        fs::create_dir_all(&standalone_gitdir).unwrap();

        let standalone_co = dir.path().join("standalone-co");
        fs::create_dir_all(&standalone_co).unwrap();
        fs::write(
            standalone_co.join(".git"),
            format!("gitdir: {}\n", standalone_gitdir.display()),
        )
        .unwrap();
        assert_eq!(
            binding_common_dir(&standalone_co.to_string_lossy(), None).as_deref(),
            Some(standalone_gitdir.to_string_lossy().as_ref())
        );

        let real_git_ptr = dir.path().join("real-git-ptr");
        fs::write(&real_git_ptr, format!("gitdir: {}\n", gitdir.display())).unwrap();
        let co_sym = dir.path().join("co-sym");
        fs::create_dir_all(&co_sym).unwrap();
        symlink(&real_git_ptr, co_sym.join(".git")).unwrap();
        assert_eq!(binding_common_dir(&co_sym.to_string_lossy(), None), None);

        let co_fifo = dir.path().join("co-fifo");
        fs::create_dir_all(&co_fifo).unwrap();
        let git_fifo = co_fifo.join(".git");
        make_fifo(&git_fifo);
        let cf = co_fifo.to_string_lossy().into_owned();
        assert_eq!(
            run_nonblocking_fifo(&git_fifo, "binding_common_dir .git", move || {
                binding_common_dir(&cf, None)
            }),
            None
        );

        let co_cd = dir.path().join("co-cd");
        fs::create_dir_all(&co_cd).unwrap();
        fs::write(
            co_cd.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        let real_cd = dir.path().join("real-cd");
        fs::write(&real_cd, format!("{}\n", common.display())).unwrap();
        symlink(&real_cd, gitdir.join("commondir")).unwrap();
        assert_eq!(binding_common_dir(&co_cd.to_string_lossy(), None), None);
        fs::remove_file(gitdir.join("commondir")).unwrap();
        let cd_fifo = gitdir.join("commondir");
        make_fifo(&cd_fifo);
        let ccd = co_cd.to_string_lossy().into_owned();
        assert_eq!(
            run_nonblocking_fifo(&cd_fifo, "binding_common_dir commondir", move || {
                binding_common_dir(&ccd, None)
            }),
            None
        );

        // Binding record symlink and FIFO
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join(".git/tofu-workspaces")).unwrap();
        let wt = dir.path().join("wt");
        fs::create_dir_all(&wt).unwrap();
        let repo_s = repo.to_string_lossy().into_owned();
        let wt_s = wt.to_string_lossy().into_owned();
        let real_bind = dir.path().join("real-bind.json");
        let rec_path = binding_record_path(&repo_s, "conv-x", None).unwrap();
        fs::write(
            &real_bind,
            json!({
                "version": 1,
                "conversation": "conv-x",
                "canonical": repo_s,
                "root": wt_s,
                "branch": "feat/x"
            })
            .to_string(),
        )
        .unwrap();
        symlink(&real_bind, &rec_path).unwrap();
        assert_eq!(binding_for_root(&repo_s, &wt_s, None), None);
        assert!(binding_bound_roots(&repo_s, "", None).is_empty());
        assert_eq!(binding_clear_path_bindings(&repo_s, &wt_s, None), 0);
        assert!(fs::symlink_metadata(&rec_path).is_ok());
        fs::remove_file(&rec_path).unwrap();

        let bind_fifo = Path::new(&rec_path).to_path_buf();
        make_fifo(&bind_fifo);
        let (r1, w1) = (repo_s.clone(), wt_s.clone());
        assert_eq!(
            run_nonblocking_fifo(&bind_fifo, "binding_for_root", move || {
                binding_for_root(&r1, &w1, None)
            }),
            None
        );
        let r2 = repo_s.clone();
        assert!(
            run_nonblocking_fifo(&bind_fifo, "binding_bound_roots", move || {
                binding_bound_roots(&r2, "", None)
            })
            .is_empty()
        );
        let (r3, w3) = (repo_s.clone(), wt_s.clone());
        assert_eq!(
            run_nonblocking_fifo(&bind_fifo, "binding_clear_path_bindings", move || {
                binding_clear_path_bindings(&r3, &w3, None)
            }),
            0
        );

        // Worktree registry gitdir & HEAD symlink/FIFO
        let wt_admin = repo.join(".git/worktrees/w1");
        fs::create_dir_all(&wt_admin).unwrap();
        let real_gd = dir.path().join("real-gd");
        fs::write(&real_gd, format!("{wt_s}/.git\n")).unwrap();
        let real_head = dir.path().join("real-head");
        fs::write(&real_head, "ref: refs/heads/feat\n").unwrap();
        symlink(&real_gd, wt_admin.join("gitdir")).unwrap();
        let git_s = repo.join(".git").to_string_lossy().into_owned();
        assert_eq!(
            wt_registered_worktrees(&git_s).unwrap(),
            vec![repo_s.clone()]
        );
        fs::remove_file(wt_admin.join("gitdir")).unwrap();
        let gd_fifo = wt_admin.join("gitdir");
        make_fifo(&gd_fifo);
        let g1 = git_s.clone();
        assert_eq!(
            run_nonblocking_fifo(&gd_fifo, "wt_registered_worktrees", move || {
                wt_registered_worktrees(&g1).unwrap()
            }),
            vec![repo_s.clone()]
        );
        fs::remove_file(&gd_fifo).unwrap();
        fs::write(wt_admin.join("gitdir"), format!("{wt_s}/.git\n")).unwrap();
        symlink(&real_head, wt_admin.join("HEAD")).unwrap();
        assert_eq!(
            wt_worktree_with_branch(&git_s, "refs/heads/feat").unwrap(),
            None
        );
        fs::remove_file(wt_admin.join("HEAD")).unwrap();
        let head_fifo = wt_admin.join("HEAD");
        make_fifo(&head_fifo);
        let g2 = git_s.clone();
        assert_eq!(
            run_nonblocking_fifo(&head_fifo, "wt_worktree_with_branch", move || {
                wt_worktree_with_branch(&g2, "refs/heads/feat").unwrap()
            }),
            None
        );

        // Discovery journal symlink and FIFO
        let header = json!({"v": 1});
        let real_j = dir.path().join("real.jsonl");
        fs::write(&real_j, format!("{header}\n")).unwrap();
        let sym_j = dir.path().join("sym.jsonl");
        symlink(&real_j, &sym_j).unwrap();
        assert!(disc_journal_load(&sym_j.to_string_lossy(), &header).is_err());
        let fifo_j = dir.path().join("fifo.jsonl");
        make_fifo(&fifo_j);
        let fj = fifo_j.to_string_lossy().into_owned();
        assert!(run_nonblocking_fifo(&fifo_j, "disc_journal_load", move || {
            disc_journal_load(&fj, &json!({"v": 1}))
        })
        .is_err());
    }

    #[test]
    fn rejects_oversized_meta_and_journal_files() {
        use crate::tempdir_guard::TempDirGuard;
        use crate::worktree_prune::MAX_GIT_POINTER_BYTES;
        use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

        let dir = TempDirGuard::new("ws-meta-sz-").unwrap();
        let ptr_over = MAX_GIT_POINTER_BYTES as usize + 1;
        let pay_over = MAX_PAYLOAD_BYTES + 1;

        let common = dir.path().join("common");
        let gitdir = common.join("worktrees/w1");
        fs::create_dir_all(&gitdir).unwrap();
        let co = dir.path().join("co");
        fs::create_dir_all(&co).unwrap();

        let mut ptr = format!("gitdir: {}", gitdir.display()).into_bytes();
        ptr.resize(ptr_over, b' ');
        fs::write(co.join(".git"), &ptr).unwrap();
        assert_eq!(binding_common_dir(&co.to_string_lossy(), None), None);

        fs::write(co.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let mut cd = common.to_string_lossy().as_bytes().to_vec();
        cd.resize(ptr_over, b' ');
        fs::write(gitdir.join("commondir"), &cd).unwrap();
        assert_eq!(binding_common_dir(&co.to_string_lossy(), None), None);

        let repo = dir.path().join("repo");
        let wt_admin = repo.join(".git/worktrees/w1");
        fs::create_dir_all(&wt_admin).unwrap();
        fs::create_dir_all(repo.join(".git/tofu-workspaces")).unwrap();
        let wt = dir.path().join("wt");
        fs::create_dir_all(&wt).unwrap();
        let repo_s = repo.to_string_lossy().into_owned();
        let wt_s = wt.to_string_lossy().into_owned();
        let git_s = repo.join(".git").to_string_lossy().into_owned();

        let mut gd = format!("{wt_s}/.git").into_bytes();
        gd.resize(ptr_over, b' ');
        fs::write(wt_admin.join("gitdir"), &gd).unwrap();
        assert_eq!(
            wt_registered_worktrees(&git_s).unwrap(),
            vec![repo_s.clone()]
        );

        fs::write(wt_admin.join("gitdir"), format!("{wt_s}/.git\n")).unwrap();
        let mut head = b"ref: refs/heads/feat".to_vec();
        head.resize(ptr_over, b' ');
        fs::write(wt_admin.join("HEAD"), &head).unwrap();
        assert_eq!(
            wt_worktree_with_branch(&git_s, "refs/heads/feat").unwrap(),
            None
        );

        let rec_path = binding_record_path(&repo_s, "conv-big", None).unwrap();
        let mut big = json!({
            "version": 1,
            "conversation": "conv-big",
            "canonical": repo_s,
            "root": wt_s,
            "branch": "feat/big"
        })
        .to_string()
        .into_bytes();
        big.resize(pay_over, b' ');
        fs::write(&rec_path, &big).unwrap();
        assert_eq!(binding_for_root(&repo_s, &wt_s, None), None);
        assert!(binding_bound_roots(&repo_s, "", None).is_empty());
        assert_eq!(binding_clear_path_bindings(&repo_s, &wt_s, None), 0);

        let header = json!({"v": 1});
        let journal = dir.path().join("big.jsonl");
        big.clear();
        big.extend_from_slice(header.to_string().as_bytes());
        big.resize(pay_over - 1, b' ');
        big.push(b'\n');
        fs::write(&journal, &big).unwrap();
        assert!(disc_journal_load(&journal.to_string_lossy(), &header)
            .unwrap_err()
            .to_string()
            .contains("exceeds maximum size"));
    }
}
