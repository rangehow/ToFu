//! Node-local config: node ID per host, joined servers, share roots.
//!
//! Port of `packages/tofu-node/src` on the same file
//! (`TOFU_DESKTOP_CONFIG`, else `~/.tofu/desktop_agent.json`) with the same
//! locking (`flock` on `<path>.lock`, as `lib/json_store.update_json_atomic`)
//! and the same per-host slots, so Python and Rust nodes can share one file
//! (twins on one network home) without ever sharing a node ID or credential.

use crate::host_identity;
use crate::pairing;
use serde_json::{json, Map, Value};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

pub type Config = Map<String, Value>;

fn defaults() -> Config {
    let mut map = Map::new();
    map.insert("agent_id".into(), json!(""));
    map.insert("agent_ids".into(), json!({}));
    map.insert("host_facts".into(), json!({}));
    map.insert("predecessors".into(), json!({}));
    map.insert("host_attachments".into(), json!({}));
    map.insert("share_roots".into(), json!([]));
    map.insert("attachments".into(), json!([]));
    map.insert("remote_server".into(), json!({}));
    map.insert("computer_control".into(), json!({}));
    map
}

pub fn config_path() -> PathBuf {
    if let Some(path) = std::env::var_os("TOFU_DESKTOP_CONFIG").filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    home_dir().join(".tofu").join("desktop_agent.json")
}

pub fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `~` expansion of a user-supplied path (Python `os.path.expanduser`).
pub fn expand_user(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    PathBuf::from(path)
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

#[cfg(unix)]
fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

#[cfg(not(unix))]
fn private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)
}

#[cfg(unix)]
pub(crate) fn create_private(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

#[cfg(not(unix))]
pub(crate) fn create_private(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Write `bytes` to `path` atomically with private permissions.
/// Refuses to recreate a missing parent directory so fail-closed callers such
/// as `CallJournal` never silently rebuild an unmounted/deleted directory.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !fs::symlink_metadata(parent).is_ok_and(|meta| meta.file_type().is_dir()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("parent directory unavailable: {}", parent.display()),
        ));
    }
    let opts = tofu_bytes_util::fs_safe::AtomicWriteOptions {
        create_parents: false,
        reject_symlink_target: false,
        ..tofu_bytes_util::fs_safe::AtomicWriteOptions::private()
    };
    tofu_bytes_util::fs_safe::write_file_atomic_with_options(path, bytes, opts)
}

/// One locked read-modify-write transaction on the config file. `mutate`
/// returns whether it changed the config; nothing is written otherwise.
pub fn update<T>(
    mutate: impl FnOnce(&mut Config) -> T,
    changed: impl Fn(&T) -> bool,
) -> Result<T, String> {
    update_at(absolute(&config_path()), mutate, changed)
}

fn update_at<T>(
    path: PathBuf,
    mutate: impl FnOnce(&mut Config) -> T,
    changed: impl Fn(&T) -> bool,
) -> Result<T, String> {
    if let Some(parent) = path.parent() {
        private_dir(parent).map_err(|e| format!("config directory {}: {e}", parent.display()))?;
    }
    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    let mut lock_options = OpenOptions::new();
    lock_options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        lock_options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    {
        if fs::symlink_metadata(&lock_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(format!(
                "config lock {}: refusing to follow symlink",
                lock_path.display()
            ));
        }
    }
    let lock = lock_options
        .open(&lock_path)
        .map_err(|e| format!("config lock {}: {e}", lock_path.display()))?;
    // An unsupported lock (some network filesystems) leaves the transaction
    // unlocked, as json_store does.
    let locked = lock.lock().is_ok();
    let outcome = (|| {
        let mut cfg = defaults();
        match crate::util::read_regular_nofollow_bounded(
            &path,
            crate::contract::limit("stream_bytes_floor") as u64,
        ) {
            Ok(bytes) if !bytes.iter().all(u8::is_ascii_whitespace) => {
                let current: Value = serde_json::from_slice(&bytes).map_err(|e| {
                    format!(
                        "desktop agent config is not valid JSON: {}: {e}",
                        path.display()
                    )
                })?;
                let Value::Object(current) = current else {
                    return Err(format!(
                        "desktop agent config is not a JSON object: {}",
                        path.display()
                    ));
                };
                cfg.extend(current);
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "desktop agent config unreadable: {}: {e}",
                    path.display()
                ))
            }
        }
        let result = mutate(&mut cfg);
        if changed(&result) {
            let mut text =
                serde_json::to_string_pretty(&Value::Object(cfg)).map_err(|e| e.to_string())?;
            text.push('\n');
            write_atomic(&path, text.as_bytes())
                .map_err(|e| format!("config write {}: {e}", path.display()))?;
        }
        Ok(result)
    })();
    if locked {
        let _ = lock.unlock();
    }
    outcome
}

/// Read the config merged over defaults. Never fails.
pub fn load() -> Config {
    load_at(&config_path())
}

fn load_at(path: &Path) -> Config {
    let mut cfg = defaults();
    let Ok(mut file) = crate::util::open_regular_nofollow(path) else {
        return cfg;
    };
    if !file.metadata().is_ok_and(|meta| meta.file_type().is_file()) {
        return cfg;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    let max_bytes = crate::contract::limit("stream_bytes_floor") as u64;
    if let Ok(bytes) = crate::util::read_file_bounded(&mut file, max_bytes) {
        if let Ok(Value::Object(current)) = serde_json::from_slice::<Value>(&bytes) {
            cfg.extend(current);
        }
    }
    cfg
}

fn object(cfg: &Config, key: &str) -> Map<String, Value> {
    cfg.get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn text(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

struct Host {
    key: String,
    facts: Map<String, Value>,
    phase0: String,
}

fn this_host() -> Host {
    Host {
        key: host_identity::host_key(),
        facts: host_identity::host_facts(),
        phase0: host_identity::phase0_host_key(),
    }
}

/// Resolve this host's node ID inside one config transaction (the same order
/// as `config._resolve_identity`). Returns `(node_id, changed)`.
fn resolve_identity(cfg: &mut Config, host: &Host) -> (String, bool) {
    let mut ids = object(cfg, "agent_ids");
    let mut known = object(cfg, "host_facts");
    let mut slots = object(cfg, "host_attachments");
    let mut predecessors = object(cfg, "predecessors");
    let legacy = text(cfg.get("agent_id"));
    let mut changed = false;
    let key = host.key.clone();
    let has_id = |ids: &Map<String, Value>, k: &str| {
        ids.get(k)
            .map(|v| !text(Some(v)).is_empty())
            .unwrap_or(false)
    };

    let move_slot = |old: &str,
                     ids: &mut Map<String, Value>,
                     slots: &mut Map<String, Value>,
                     known: &mut Map<String, Value>| {
        if let Some(id) = ids.shift_remove(old) {
            ids.insert(key.clone(), id);
        }
        if let Some(slot) = slots.shift_remove(old) {
            slots.insert(key.clone(), slot);
        }
        known.shift_remove(old);
    };

    let node_id;
    if has_id(&ids, &key) {
        node_id = text(ids.get(&key));
    } else if host.phase0 != key && has_id(&ids, &host.phase0) && !known.contains_key(&host.phase0)
    {
        move_slot(&host.phase0, &mut ids, &mut slots, &mut known);
        node_id = text(ids.get(&key));
        changed = true;
    } else if !legacy.is_empty() && !ids.values().any(|v| text(Some(v)) == legacy) {
        ids.insert(key.clone(), legacy.clone().into());
        node_id = legacy.clone();
        changed = true;
    } else {
        let container = text(host.facts.get("container"));
        let machine = text(host.facts.get("machine"));
        let renamed: Vec<String> = known
            .iter()
            .filter(|(k, f)| {
                !container.is_empty()
                    && ids.contains_key(k.as_str())
                    && text(f.get("container")) == container
                    && text(f.get("machine")) == machine
            })
            .map(|(k, _)| k.clone())
            .collect();
        if let Some(old) = renamed.first() {
            move_slot(old, &mut ids, &mut slots, &mut known);
            node_id = text(ids.get(&key));
        } else {
            let hostname = text(host.facts.get("hostname"));
            let mut similar: Vec<String> = known
                .iter()
                .filter(|(k, f)| {
                    ids.contains_key(k.as_str())
                        && !machine.is_empty()
                        && text(f.get("machine")) == machine
                })
                .map(|(k, _)| k.clone())
                .collect();
            similar.sort_by_key(|k| text(known[k].get("hostname")) != hostname);
            node_id = uuid::Uuid::new_v4().simple().to_string();
            ids.insert(key.clone(), node_id.clone().into());
            if let Some(first) = similar.first() {
                predecessors.insert(key.clone(), ids[first].clone());
            }
        }
        changed = true;
    }
    if known.get(&key).and_then(Value::as_object) != Some(&host.facts) {
        known.insert(key.clone(), Value::Object(host.facts.clone()));
        changed = true;
    }
    if legacy.is_empty() {
        cfg.insert("agent_id".into(), node_id.clone().into());
        changed = true;
    }
    if changed {
        cfg.insert("agent_ids".into(), Value::Object(ids));
        cfg.insert("host_facts".into(), Value::Object(known));
        cfg.insert("host_attachments".into(), Value::Object(slots));
        cfg.insert("predecessors".into(), Value::Object(predecessors));
    }
    (node_id, changed)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub node_id: String,
    pub predecessor: Option<String>,
}

/// This host's node ID (and the node it replaced), resolved and persisted atomically.
pub fn node_identity() -> Result<Identity, String> {
    let host = this_host();
    update(
        |cfg| {
            let (node_id, changed) = resolve_identity(cfg, &host);
            let predecessor = cfg
                .get("predecessors")
                .and_then(|p| p.get(&host.key))
                .map(|v| text(Some(v)))
                .filter(|v| !v.is_empty());
            (
                Identity {
                    node_id,
                    predecessor,
                },
                changed,
            )
        },
        |(_, changed)| *changed,
    )
    .map(|(identity, _)| identity)
}

/// The Home recorded the re-pair; later pairings of this host name no predecessor.
pub fn clear_predecessor() -> Result<(), String> {
    let key = host_identity::host_key();
    update(
        |cfg| {
            let mut predecessors = object(cfg, "predecessors");
            let removed = predecessors.shift_remove(&key).is_some();
            if removed {
                cfg.insert("predecessors".into(), Value::Object(predecessors));
            }
            removed
        },
        |removed| *removed,
    )
    .map(|_| ())
}

fn ensure_array_mut(val: &mut Value) -> &mut Vec<Value> {
    match val {
        Value::Array(arr) => arr,
        other => {
            *other = Value::Array(Vec::new());
            ensure_array_mut(other)
        }
    }
}

fn ensure_object_mut(val: &mut Value) -> &mut Map<String, Value> {
    match val {
        Value::Object(map) => map,
        other => {
            *other = Value::Object(Map::new());
            ensure_object_mut(other)
        }
    }
}

/// This host's attachment list (created when absent). The host owning the
/// legacy `agent_id` keeps the top-level list older builds read.
fn host_rows<'a>(cfg: &'a mut Config, key: &str) -> &'a mut Vec<Value> {
    let legacy_owner = cfg.get("agent_ids").and_then(|ids| ids.get(key)) == cfg.get("agent_id");
    if legacy_owner {
        return ensure_array_mut(
            cfg.entry("attachments".to_owned())
                .or_insert_with(|| json!([])),
        );
    }
    let slots = ensure_object_mut(
        cfg.entry("host_attachments".to_owned())
            .or_insert_with(|| json!({})),
    );
    ensure_array_mut(slots.entry(key.to_owned()).or_insert_with(|| json!([])))
}

/// Run `change(rows) -> changed` on this host's attachments in one transaction.
fn attachment_transaction<T>(
    change: impl FnOnce(&mut Vec<Value>) -> (T, bool),
) -> Result<T, String> {
    let host = this_host();
    update(
        |cfg| {
            let (_, mut changed) = resolve_identity(cfg, &host);
            let legacy_owner =
                cfg.get("agent_ids").and_then(|ids| ids.get(&host.key)) == cfg.get("agent_id");
            if legacy_owner {
                changed = pairing::migrate_attachments(cfg) || changed;
            }
            let (out, rows_changed) = change(host_rows(cfg, &host.key));
            (out, changed || rows_changed)
        },
        |(_, changed)| *changed,
    )
    .map(|(out, _)| out)
}

/// This host's joined servers.
pub fn attachments() -> Result<Vec<Map<String, Value>>, String> {
    attachment_transaction(|rows| {
        (
            rows.iter().filter_map(|r| r.as_object().cloned()).collect(),
            false,
        )
    })
}

/// Insert or replace one attachment of this host by `id`.
pub fn save_attachment(record: Map<String, Value>) -> Result<(), String> {
    save_attachment_renew(record, false).map(|_| ())
}

fn route_list(row: &Map<String, Value>) -> Vec<String> {
    let mut routes = Vec::new();
    if let Some(url) = row
        .get("url")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
    {
        routes.push(url.to_string());
    }
    if let Some(candidates) = row.get("candidates").and_then(Value::as_array) {
        for cand in candidates {
            if let Some(url) = cand.as_str().filter(|u| !u.is_empty()) {
                routes.push(url.to_string());
            }
        }
    }
    routes
}

const PUBLIC_WEB_DELEGATION: &str = "public_web_delegation";

/// Consent belongs to this node's exact saved Home credential. Routes within
/// that pairing may change while a different pairing receives no authority.
pub(crate) fn delegates_public_web(cfg: &Config, node: &str, base: &str, credential: &str) -> bool {
    let rows = if cfg.get("agent_id").and_then(Value::as_str) == Some(node) {
        cfg.get("attachments")
    } else {
        let key = host_identity::host_key();
        if cfg
            .get("agent_ids")
            .and_then(|ids| ids.get(&key))
            .and_then(Value::as_str)
            != Some(node)
        {
            return false;
        }
        cfg.get("host_attachments")
            .and_then(|slots| slots.get(&key))
    };
    if credential.is_empty() {
        return false;
    }
    rows.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .any(|row| {
            row.get("state").and_then(Value::as_str) == Some("active")
                && row.get("secret").and_then(Value::as_str) == Some(credential)
                && row.get(PUBLIC_WEB_DELEGATION).and_then(Value::as_bool) == Some(true)
                && route_list(row)
                    .iter()
                    .any(|route| route.trim_end_matches('/') == base)
        })
}

pub(crate) fn set_public_web_delegation(
    attachment_id: &str,
    allowed: bool,
) -> Result<bool, String> {
    attachment_transaction(|rows| {
        let row = rows
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .find(|row| {
                row.get("id").and_then(Value::as_str) == Some(attachment_id)
                    && row.get("state").and_then(Value::as_str) == Some("active")
                    && row
                        .get("secret")
                        .and_then(Value::as_str)
                        .is_some_and(|secret| !secret.is_empty())
            });
        let Some(row) = row else {
            return (
                Err("Choose an active paired Home's attachment ID.".into()),
                false,
            );
        };
        let previous = row.get(PUBLIC_WEB_DELEGATION).and_then(Value::as_bool) == Some(true);
        if allowed {
            row.insert(PUBLIC_WEB_DELEGATION.into(), true.into());
        } else {
            row.remove(PUBLIC_WEB_DELEGATION);
        }
        (Ok(allowed != previous), allowed != previous)
    })?
}

/// Insert or replace one attachment, optionally renewing an existing attachment
/// that already owns `record["url"]` (matching `packages/tofu-node/src`).
pub fn save_attachment_renew(
    mut record: Map<String, Value>,
    renew_route: bool,
) -> Result<Map<String, Value>, String> {
    let outcome = attachment_transaction(move |rows| {
        if renew_route {
            let target_url = record
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let matches: Vec<Map<String, Value>> = rows
                .iter()
                .filter_map(Value::as_object)
                .filter(|row| route_list(row).iter().any(|r| r == &target_url))
                .cloned()
                .collect();
            if matches.len() > 1 {
                return (
                    Err("Pairing route belongs to multiple saved attachments".to_string()),
                    false,
                );
            }
            if let Some(previous) = matches.first() {
                if let Some(prev_id) = previous.get("id").cloned() {
                    record.insert("id".into(), prev_id);
                }
                let mut merged: Vec<String> = Vec::new();
                for route in route_list(previous).into_iter().chain(route_list(&record)) {
                    if route != target_url && !merged.contains(&route) {
                        merged.push(route);
                    }
                }
                record.insert("candidates".into(), json!(merged));
            }
        }
        let id = record.get("id").cloned();
        rows.retain(|r| r.is_object() && r.get("id") != id.as_ref());
        rows.push(Value::Object(record.clone()));
        (Ok(record), true)
    })?;
    outcome
}

/// Change fields of one attachment; returns it, or None when absent.
pub fn update_attachment(
    attachment_id: &str,
    fields: Map<String, Value>,
) -> Result<Option<Map<String, Value>>, String> {
    update_attachment_checked(attachment_id, None, fields)
}

/// Atomically change one attachment, optionally verifying `expected_secret`
/// and promoting the previous `url` into `candidates` when `url` changes.
pub fn update_attachment_checked(
    attachment_id: &str,
    expected_secret: Option<&str>,
    fields: Map<String, Value>,
) -> Result<Option<Map<String, Value>>, String> {
    attachment_transaction(|rows| {
        for row in rows.iter_mut() {
            if let Some(obj) = row.as_object_mut() {
                if obj.get("id").and_then(Value::as_str) == Some(attachment_id) {
                    if let Some(expected) = expected_secret {
                        if obj.get("secret").and_then(Value::as_str) != Some(expected) {
                            return (None, false);
                        }
                    }
                    if let Some(new_url) = fields.get("url").and_then(Value::as_str) {
                        let old_url = obj.get("url").and_then(Value::as_str).unwrap_or("");
                        if new_url != old_url {
                            let mut merged: Vec<String> = Vec::new();
                            for route in route_list(obj) {
                                if route != new_url && !merged.contains(&route) {
                                    merged.push(route);
                                }
                            }
                            obj.insert("candidates".into(), json!(merged));
                        }
                    }
                    if fields
                        .get("secret")
                        .is_some_and(|secret| obj.get("secret") != Some(secret))
                    {
                        obj.remove(PUBLIC_WEB_DELEGATION);
                    }
                    obj.extend(fields);
                    return (Some(obj.clone()), true);
                }
            }
        }
        (None, false)
    })
}

/// Atomically replace the agent config with an explicit full snapshot.
pub fn save_snapshot(snapshot: Config) -> Result<Config, String> {
    update(
        |cfg| {
            *cfg = snapshot.clone();
            snapshot
        },
        |_| true,
    )
}

/// Read `(enabled, perms)` for tray computer-control state, keeping only canonical
/// `allow_*` permission keys from `contracts/desktop_node_v1.schema.json`.
pub fn load_computer_control_from(cfg: &Config) -> (bool, Map<String, Value>) {
    let Some(cc) = cfg.get("computer_control").and_then(Value::as_object) else {
        return (false, Map::new());
    };
    let enabled = cc.get("enabled").is_some_and(json_truthy);
    let mut perms = Map::new();
    if let Some(raw) = cc.get("perms").and_then(Value::as_object) {
        let key_map = crate::contract::permission_keys();
        let canonical: Vec<&str> = key_map.values().filter_map(Value::as_str).collect();
        for key in canonical {
            if let Some(val) = raw.get(key) {
                perms.insert(key.to_string(), Value::Bool(json_truthy(val)));
            }
        }
    }
    (enabled, perms)
}

/// Persist tray computer-control state with values coerced to plain booleans.
pub fn save_computer_control_raw(
    enabled: bool,
    perms: &Map<String, Value>,
) -> Result<Value, String> {
    let mut coerced = Map::new();
    for (k, v) in perms {
        coerced.insert(k.clone(), Value::Bool(json_truthy(v)));
    }
    let state = json!({
        "enabled": enabled,
        "perms": Value::Object(coerced),
    });
    update(
        |cfg| {
            cfg.insert("computer_control".into(), state.clone());
            state
        },
        |_| true,
    )
}

fn json_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Leave one joined server: drop its attachment; returns whether it existed.
pub fn remove_attachment(attachment_id: &str) -> Result<bool, String> {
    attachment_transaction(|rows| {
        let before = rows.len();
        rows.retain(|r| r.get("id").and_then(Value::as_str) != Some(attachment_id));
        let removed = rows.len() != before;
        (removed, removed)
    })
}

/// Merge `--root NAME=PATH` specs into the share roots (CLI wins on a name).
pub fn merge_cli_roots(existing: &Value, specs: &[String]) -> Result<Vec<Value>, String> {
    let mut order: Vec<String> = Vec::new();
    let mut by_name: Map<String, Value> = Map::new();
    for root in existing.as_array().into_iter().flatten() {
        if let Some(name) = root
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        {
            if !by_name.contains_key(name) {
                order.push(name.to_string());
            }
            by_name.insert(name.to_string(), root.clone());
        }
    }
    for spec in specs {
        let Some((name, path)) = spec.split_once('=') else {
            return Err(format!("--root must be NAME=PATH, got {spec:?}"));
        };
        let (name, path) = (name.trim(), path.trim());
        if name.is_empty() || path.is_empty() {
            return Err(format!("--root must be NAME=PATH, got {spec:?}"));
        }
        let path = expand_user(path).to_string_lossy().into_owned();
        match by_name.get_mut(name) {
            Some(root) => {
                root["path"] = path.into();
            }
            None => {
                by_name.insert(name.into(), json!({"name": name, "path": path}));
                order.push(name.into());
            }
        }
    }
    Ok(order.iter().map(|n| by_name[n].clone()).collect())
}

pub fn share_roots() -> Vec<Value> {
    share_roots_from(&load())
}

pub(crate) fn share_roots_from(cfg: &Config) -> Vec<Value> {
    cfg.get("share_roots")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Stat fingerprint `(mtime, byte_len)` of `desktop_agent.json` for external hot-reload checks.
pub fn config_file_stamp() -> Option<(std::time::SystemTime, u64)> {
    std::fs::metadata(config_path())
        .ok()
        .and_then(|meta| meta.modified().ok().map(|mtime| (mtime, meta.len())))
}

/// Validate a user-supplied share-root alias name (rejects empty, traversal, separators, control chars).
pub fn validate_share_root_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("share root name must not be empty".into());
    }
    if name.chars().count() > 128 {
        return Err("share root name exceeds 128 characters".into());
    }
    if name == "."
        || name == ".."
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.chars().any(char::is_control)
    {
        return Err(format!("invalid share root name: {name:?}"));
    }
    Ok(name.to_owned())
}

/// Atomically add one validated directory to `share_roots`, refusing missing/non-dir
/// paths, unsafe names, and duplicate names or canonical paths.
pub fn add_share_root(raw_name: &str, raw_path: &str) -> Result<Vec<Value>, String> {
    let name = validate_share_root_name(raw_name)?;
    let trimmed_path = raw_path.trim();
    if trimmed_path.is_empty() || trimmed_path.chars().any(char::is_control) {
        return Err("share root path must be a non-empty valid directory path".into());
    }
    let expanded = expand_user(trimmed_path);
    let meta = fs::metadata(&expanded).map_err(|err| {
        format!(
            "share root directory unavailable ({}): {err}",
            expanded.display()
        )
    })?;
    if !meta.is_dir() {
        return Err(format!(
            "share root path is not a directory: {}",
            expanded.display()
        ));
    }
    let canonical = fs::canonicalize(&expanded).unwrap_or(expanded);
    let canonical_str = canonical.to_string_lossy().into_owned();

    update(
        |cfg| -> Result<Vec<Value>, String> {
            let mut roots = share_roots_from(cfg);
            for existing in &roots {
                let Some(existing_name) = existing.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if existing_name == name {
                    return Err(format!("share root {name:?} already exists"));
                }
                if let Some(existing_path) = existing.get("path").and_then(Value::as_str) {
                    let existing_canon = fs::canonicalize(expand_user(existing_path))
                        .unwrap_or_else(|_| expand_user(existing_path));
                    if existing_canon == canonical {
                        return Err(format!(
                            "directory {} is already shared as {existing_name:?}",
                            canonical.display()
                        ));
                    }
                }
            }
            roots.push(json!({"name": name, "path": canonical_str}));
            cfg.insert("share_roots".into(), Value::Array(roots.clone()));
            Ok(roots)
        },
        Result::is_ok,
    )?
}

/// Atomically remove a share root by `name`; returns `(removed, remaining_roots)`.
pub fn remove_share_root(raw_name: &str) -> Result<(bool, Vec<Value>), String> {
    let name = validate_share_root_name(raw_name)?;
    update(
        |cfg| {
            let mut roots = share_roots_from(cfg);
            let before = roots.len();
            roots.retain(|entry| entry.get("name").and_then(Value::as_str) != Some(name.as_str()));
            let removed = roots.len() != before;
            if removed {
                cfg.insert("share_roots".into(), Value::Array(roots.clone()));
            }
            (removed, roots)
        },
        |(removed, _)| *removed,
    )
}

/// Change one public web export without changing the node's egress ceiling.
pub(crate) fn set_public_web_shared(
    share: &tofu_resource_fabric::network::public_page::PublicWebShare,
    shared: bool,
) -> Result<bool, String> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(share.target().as_bytes());
    set_network_export(
        &format!("page-{digest:x}"),
        share.target(),
        share.page().protocol(),
        shared,
    )
}

pub(crate) fn set_http_service_shared(
    service: &tofu_resource_fabric::network::http_service::HttpService,
    shared: bool,
) -> Result<bool, String> {
    set_network_export(
        service.id().as_str(),
        service.target(),
        service.protocol(),
        shared,
    )
}

pub(crate) fn set_network_export(
    id: &str,
    target: &str,
    protocol: &str,
    shared: bool,
) -> Result<bool, String> {
    update(
        |cfg| {
            let fabric = cfg
                .entry("resource_fabric".to_owned())
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or("Invalid local resource_fabric configuration")?;
            let exports = fabric
                .entry("exported_services".to_owned())
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or("Invalid local exported_services configuration")?;
            let matches_share = |row: &Value| {
                row["target"] == target
                    && row["protocol"].as_str().unwrap_or("https") == protocol
                    && row["bridge_kind"].as_str().unwrap_or("service_relay") == "service_relay"
            };
            if shared {
                if exports.iter().any(matches_share) {
                    return Ok(false);
                }
                exports.push(json!({
                    "service_id": id,
                    "target": target, "protocol": protocol, "bridge_kind": "service_relay",
                }));
                return Ok(true);
            }
            let before = exports.len();
            exports.retain(|row| !matches_share(row));
            Ok(before != exports.len())
        },
        |result| matches!(result, Ok(true)),
    )?
    .map_err(str::to_owned)
}

#[cfg(test)]
pub(crate) static TEST_CONFIG_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_web_delegation_is_bound_to_the_saved_pairing() {
        let config = json!({
            "agent_id": "node",
            "attachments": [
                {"url":"https://first.example/", "candidates":["https://alternate.example"],
                    "secret":"first-secret", "state":"active", "public_web_delegation":true},
                {"url":"https://second.example", "secret":"second-secret", "state":"active"}
            ]
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(delegates_public_web(
            &config,
            "node",
            "https://first.example",
            "first-secret"
        ));
        assert!(delegates_public_web(
            &config,
            "node",
            "https://alternate.example",
            "first-secret"
        ));
        assert!(!delegates_public_web(
            &config,
            "node",
            "https://second.example",
            "second-secret"
        ));
        assert!(!delegates_public_web(
            &config,
            "node",
            "https://first.example",
            "second-secret"
        ));
        assert!(!delegates_public_web(
            &config,
            "other-node",
            "https://first.example",
            "first-secret"
        ));
    }

    fn host(key: &str, machine: &str, hostname: &str, container: &str) -> Host {
        let mut facts = Map::new();
        facts.insert("machine".into(), machine.into());
        facts.insert("hostname".into(), hostname.into());
        facts.insert("container".into(), container.into());
        Host {
            key: key.into(),
            facts,
            phase0: format!("{key}-phase0"),
        }
    }

    #[test]
    fn twins_on_one_file_get_distinct_ids_and_the_second_names_a_predecessor() {
        let mut cfg = defaults();
        let (a, _) = resolve_identity(&mut cfg, &host("A", "m", "h1", "c1"));
        let (b, _) = resolve_identity(&mut cfg, &host("B", "m", "h1", "c2"));
        assert_ne!(a, b);
        assert_eq!(
            cfg["agent_id"],
            json!(a),
            "the first host claims the legacy id"
        );
        assert_eq!(cfg["predecessors"]["B"], json!(a));
        // Stable on re-resolution.
        assert_eq!(resolve_identity(&mut cfg, &host("A", "m", "h1", "c1")).0, a);
        assert_eq!(resolve_identity(&mut cfg, &host("B", "m", "h1", "c2")).0, b);
    }

    #[test]
    fn same_container_under_a_new_hostname_keeps_its_node() {
        let mut cfg = defaults();
        let (a, _) = resolve_identity(&mut cfg, &host("A", "m", "h1", "c1"));
        let (renamed, _) = resolve_identity(&mut cfg, &host("A2", "m", "h2", "c1"));
        assert_eq!(a, renamed);
        assert!(cfg["agent_ids"].get("A").is_none());
    }

    #[test]
    fn legacy_single_id_goes_to_the_first_host() {
        let mut cfg = defaults();
        cfg.insert("agent_id".into(), "legacy-id".into());
        assert_eq!(
            resolve_identity(&mut cfg, &host("A", "m", "h", "")).0,
            "legacy-id"
        );
        assert_ne!(
            resolve_identity(&mut cfg, &host("B", "m", "h2", "")).0,
            "legacy-id"
        );
    }

    #[test]
    fn phase0_slot_is_claimed_once() {
        let mut cfg = defaults();
        cfg.insert("agent_ids".into(), json!({"A-phase0": "old"}));
        cfg.insert("agent_id".into(), "old".into());
        assert_eq!(
            resolve_identity(&mut cfg, &host("A", "m", "h", "c")).0,
            "old"
        );
    }

    #[test]
    fn roots_merge_cli_wins() {
        let merged = merge_cli_roots(
            &json!([{"name": "a", "path": "/x"}]),
            &["a=/y".into(), "b=/z".into()],
        )
        .unwrap();
        assert_eq!(
            merged,
            vec![
                json!({"name": "a", "path": "/y"}),
                json!({"name": "b", "path": "/z"})
            ]
        );
        assert!(merge_cli_roots(&json!([]), &["nope".into()]).is_err());
    }

    #[test]
    fn route_list_collects_url_and_candidates() {
        let mut row = Map::new();
        row.insert("url".into(), json!("https://a.example"));
        row.insert("candidates".into(), json!(["http://10.0.0.1:15000"]));
        assert_eq!(
            route_list(&row),
            vec!["https://a.example", "http://10.0.0.1:15000"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn config_rejects_symlinks_without_changing_target_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        fs::write(&target, r#"{"agent_id": "secret"}"#).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();

        let cfg_link = dir.path().join("desktop_agent.json");
        std::os::unix::fs::symlink(&target, &cfg_link).unwrap();

        let loaded = load_at(&cfg_link);
        assert_eq!(loaded["agent_id"], json!(""));
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644,
            "load must not chmod symlink target"
        );

        let updated = update_at(
            cfg_link,
            |c| {
                c.insert("agent_id".into(), json!("new"));
            },
            |_| true,
        );
        assert!(updated.is_err());
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );

        let lock_target = dir.path().join("lock_target");
        fs::write(&lock_target, "keep").unwrap();
        fs::set_permissions(&lock_target, fs::Permissions::from_mode(0o644)).unwrap();
        let cfg_path = dir.path().join("real.json");
        let lock_link = dir.path().join("real.json.lock");
        std::os::unix::fs::symlink(&lock_target, &lock_link).unwrap();
        let lock_res = update_at(
            cfg_path,
            |c| {
                c.insert("agent_id".into(), json!("x"));
            },
            |_| true,
        );
        assert!(lock_res.is_err(), "update must reject symlinked lock file");
        assert_eq!(fs::read_to_string(&lock_target).unwrap(), "keep");
        assert_eq!(
            fs::metadata(&lock_target).unwrap().permissions().mode() & 0o777,
            0o644
        );

        let regular = dir.path().join("good.json");
        fs::write(&regular, r#"{"agent_id": "real"}"#).unwrap();
        fs::set_permissions(&regular, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(load_at(&regular)["agent_id"], json!("real"));
        assert_eq!(
            fs::metadata(&regular).unwrap().permissions().mode() & 0o777,
            0o600
        );
        update_at(regular.clone(), |_| (), |_| false).unwrap();
        let regular_lock = dir.path().join("good.json.lock");
        assert_eq!(
            fs::metadata(&regular_lock).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            load_at(&dir.path().join("missing.json"))["agent_id"],
            json!("")
        );

        let huge = dir.path().join("huge.json");
        let f = File::create(&huge).unwrap();
        f.set_len(crate::contract::limit("stream_bytes_floor") as u64 + 1)
            .unwrap();
        drop(f);
        assert_eq!(load_at(&huge)["agent_id"], json!(""));
        assert!(update_at(huge, |_| (), |_| false).is_err());
    }

    #[test]
    fn share_root_validation_add_and_remove_enforce_safety_and_dedup() {
        let _guard = TEST_CONFIG_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(validate_share_root_name("  work-1 ").unwrap(), "work-1");
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "c:d",
            "a\nb",
        ] {
            assert!(
                validate_share_root_name(bad).is_err(),
                "expected invalid name: {bad:?}"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let cfg_file = dir.path().join("desktop_agent.json");
        let root_a = dir.path().join("projects");
        let root_b = dir.path().join("papers");
        let regular_file = dir.path().join("notes.txt");
        fs::create_dir(&root_a).unwrap();
        fs::create_dir(&root_b).unwrap();
        fs::write(&regular_file, "hello").unwrap();

        let prev = std::env::var_os("TOFU_DESKTOP_CONFIG");
        std::env::set_var("TOFU_DESKTOP_CONFIG", &cfg_file);

        // Missing directory and regular file are rejected.
        assert!(add_share_root("missing", &dir.path().join("nope").to_string_lossy()).is_err());
        assert!(add_share_root("file", &regular_file.to_string_lossy()).is_err());

        // Valid directory persists atomically.
        let roots = add_share_root("proj", &root_a.to_string_lossy()).unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0]["name"], json!("proj"));

        // Duplicate name or duplicate canonical path rejected.
        assert!(add_share_root("proj", &root_b.to_string_lossy()).is_err());
        assert!(add_share_root("proj2", &root_a.to_string_lossy()).is_err());

        // Second distinct root succeeds.
        let roots2 = add_share_root("papers", &root_b.to_string_lossy()).unwrap();
        assert_eq!(roots2.len(), 2);

        // Removing existing vs nonexistent root.
        let (removed, remaining) = remove_share_root("proj").unwrap();
        assert!(removed);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["name"], json!("papers"));

        let (removed_again, remaining_again) = remove_share_root("proj").unwrap();
        assert!(!removed_again);
        assert_eq!(remaining_again.len(), 1);

        match prev {
            Some(v) => std::env::set_var("TOFU_DESKTOP_CONFIG", v),
            None => std::env::remove_var("TOFU_DESKTOP_CONFIG"),
        }
    }
}
