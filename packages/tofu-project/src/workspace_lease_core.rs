//! Pure-Rust checkout binding discovery, multi-target physical claim planning,
//! lease ordering, admission decision, and diagnostic formatting for
//! `lib/project_mod/workspace_lease.py`.
//!
//! Zero `unsafe`, zero new crates.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use crate::error::{ProjectError, ProjectResult};

const WRITE: &str = "write";
const FILE_BARRIER: &str = "file-write";
const READ: &str = "read";
const UNKNOWN: &str = "unknown";
const QUEUED: &str = "queued";

const REQUEST_CLAIMS_SHOWN: usize = 4;
const PURPOSE_CHARS: usize = 160;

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

pub fn realpath_best_effort(path: &Path) -> PathBuf {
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

fn is_dir_mode(mode: u32) -> bool {
    (mode & 0o170000) == 0o040000
}

fn is_reg_mode(mode: u32) -> bool {
    (mode & 0o170000) == 0o100000
}

fn is_lnk_mode(mode: u32) -> bool {
    (mode & 0o170000) == 0o120000
}

fn read_metadata_file(path: &Path) -> Result<String, ProjectError> {
    let mut f = File::open(path).map_err(|e| {
        ProjectError::workspace_busy(format!("Cannot resolve workspace lease: {e}"))
    })?;
    let mut buf = Vec::new();
    f.by_ref().take(8193).read_to_end(&mut buf).map_err(|e| {
        ProjectError::workspace_busy(format!("Cannot resolve workspace lease: {e}"))
    })?;
    let text = String::from_utf8(buf).map_err(|e| {
        ProjectError::workspace_busy(format!("Cannot resolve workspace lease: {e}"))
    })?;
    let trimmed = text.trim();
    if text.chars().count() > 8192 || trimmed.is_empty() {
        return Err(ProjectError::workspace_busy(format!(
            "Invalid Git workspace metadata: {}",
            path.display()
        )));
    }
    Ok(trimmed.to_owned())
}

pub fn binding_at_root(root: &Path) -> ProjectResult<Option<Value>> {
    let marker = root.join(".git");
    let marker_info = match fs::symlink_metadata(&marker) {
        Ok(m) => m,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.kind() == std::io::ErrorKind::NotADirectory =>
        {
            return Ok(None);
        }
        Err(e) => {
            return Err(ProjectError::os(format!("lstat {}: {e}", marker.display())));
        }
    };
    let marker_is_symlink = is_lnk_mode(marker_info.mode());
    let marker_info = if marker_is_symlink {
        match fs::metadata(&marker) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ProjectError::workspace_busy(format!(
                    "Broken Git directory pointer: {}",
                    marker.display()
                )));
            }
            Err(e) => {
                return Err(ProjectError::os(format!("stat {}: {e}", marker.display())));
            }
        }
    } else {
        marker_info
    };

    let (pointer, git_dir, git_info): (Option<String>, PathBuf, fs::Metadata) =
        if is_dir_mode(marker_info.mode()) {
            let gd = if marker_is_symlink {
                realpath_best_effort(&marker)
            } else {
                marker.clone()
            };
            (None, gd, marker_info)
        } else if is_reg_mode(marker_info.mode()) {
            let ptr = read_metadata_file(&marker)?;
            let Some(rest) = ptr.strip_prefix("gitdir: ") else {
                return Err(ProjectError::workspace_busy(format!(
                    "Invalid Git directory pointer: {}",
                    marker.display()
                )));
            };
            let gd = realpath_best_effort(&root.join(rest));
            let gi = fs::metadata(&gd)
                .map_err(|e| ProjectError::os(format!("stat {}: {e}", gd.display())))?;
            (Some(ptr), gd, gi)
        } else {
            return Err(ProjectError::workspace_busy(format!(
                "Invalid Git workspace marker type: {}",
                marker.display()
            )));
        };

    if !is_dir_mode(git_info.mode()) {
        return Err(ProjectError::workspace_busy(format!(
            "Git directory is unavailable: {}",
            git_dir.display()
        )));
    }

    let common_file = git_dir.join("commondir");
    let common_marker = match fs::symlink_metadata(&common_file) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(ProjectError::os(format!(
                "lstat {}: {e}",
                common_file.display()
            )));
        }
    };

    let (common_pointer, common, common_info): (Option<String>, PathBuf, fs::Metadata) =
        match common_marker {
            None => (None, git_dir.clone(), git_info.clone()),
            Some(mut cm) => {
                if is_lnk_mode(cm.mode()) {
                    cm = match fs::metadata(&common_file) {
                        Ok(m) => m,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            return Err(ProjectError::workspace_busy(format!(
                                "Invalid Git common-directory pointer: {}",
                                common_file.display()
                            )));
                        }
                        Err(e) => {
                            return Err(ProjectError::os(format!(
                                "stat {}: {e}",
                                common_file.display()
                            )));
                        }
                    };
                }
                if !is_reg_mode(cm.mode()) {
                    return Err(ProjectError::workspace_busy(format!(
                        "Invalid Git common-directory pointer: {}",
                        common_file.display()
                    )));
                }
                let cp = read_metadata_file(&common_file)?;
                let cpath = realpath_best_effort(&git_dir.join(&cp));
                let cinfo = if cpath == git_dir {
                    git_info.clone()
                } else {
                    fs::metadata(&cpath)
                        .map_err(|e| ProjectError::os(format!("stat {}: {e}", cpath.display())))?
                };
                (Some(cp), cpath, cinfo)
            }
        };

    if !is_dir_mode(common_info.mode()) {
        return Err(ProjectError::workspace_busy(format!(
            "Git common directory is unavailable: {}",
            common.display()
        )));
    }
    let root_info = fs::metadata(root)
        .map_err(|e| ProjectError::os(format!("stat {}: {e}", root.display())))?;

    Ok(Some(json!([
        root.to_string_lossy(),
        common.to_string_lossy(),
        git_dir.to_string_lossy(),
        [root_info.dev(), root_info.ino()],
        [git_info.dev(), git_info.ino()],
        [common_info.dev(), common_info.ino()],
        pointer,
        common_pointer,
    ])))
}

pub fn checkout_binding(path: &str) -> ProjectResult<Option<Value>> {
    let mut current = realpath_best_effort(Path::new(path));
    if !current.is_dir() {
        if let Some(p) = current.parent() {
            current = p.to_path_buf();
        }
    }
    let mut cur = current.as_path();
    loop {
        if let Some(b) = binding_at_root(cur)? {
            return Ok(Some(b));
        }
        match cur.parent() {
            Some(p) if p != cur => cur = p,
            _ => return Ok(None),
        }
    }
}

pub fn checkout_chain(path: &str) -> ProjectResult<Vec<Value>> {
    let mut current = realpath_best_effort(Path::new(path));
    if !current.is_dir() {
        if let Some(p) = current.parent() {
            current = p.to_path_buf();
        }
    }
    let mut chain = Vec::new();
    let mut cur = current.as_path();
    loop {
        if let Some(b) = binding_at_root(cur)? {
            chain.push(b);
        }
        match cur.parent() {
            Some(p) if p != cur => cur = p,
            _ => break,
        }
    }
    chain.reverse();
    Ok(chain)
}

pub fn lease_claim_order(scope: &str, path: &str, neutral_ns: &str) -> ProjectResult<Value> {
    if !matches!(scope, "root" | "file" | "metadata" | "tree") {
        return Err(ProjectError::value(
            "workspace lease claim scope must be root, file, metadata or tree",
        ));
    }
    let target_pb = realpath_best_effort(Path::new(path));
    let target = target_pb.to_string_lossy().into_owned();
    let chain = checkout_chain(&target).map_err(|e| match e {
        ProjectError::WorkspaceBusy(_) => e,
        other => {
            ProjectError::workspace_busy(format!("Cannot resolve workspace lease order: {other}"))
        }
    })?;
    let (checkout, common) = if let Some(last) = chain.last() {
        (
            last[0].as_str().unwrap_or(&target).to_owned(),
            last[1].as_str().unwrap_or(neutral_ns).to_owned(),
        )
    } else {
        (target.clone(), neutral_ns.to_owned())
    };
    if scope == "tree" {
        return Ok(json!([0, target, 0, "", target]));
    }
    if scope == "metadata" {
        return Ok(json!([1, common, 0, "", common]));
    }
    Ok(json!([1, common, 1, checkout, [scope != "root", target]]))
}

pub fn is_source_workspace_path(
    path: &str,
    forbidden_roots: &HashSet<String>,
) -> ProjectResult<bool> {
    let Some(binding) = checkout_binding(path)? else {
        return Ok(true);
    };
    let root = Path::new(binding[0].as_str().unwrap_or(""));
    let real = realpath_best_effort(Path::new(path));
    let rel = match real.strip_prefix(root) {
        Ok(r) => r,
        Err(_) => return Ok(true),
    };
    let first = rel.components().next().and_then(|c| match c {
        Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
        _ => None,
    });
    Ok(first.is_none_or(|f| !forbidden_roots.contains(&f)))
}

fn path_common_prefix_is(a: &Path, b: &Path) -> Option<PathBuf> {
    let mut common = PathBuf::new();
    let mut ac = a.components();
    let mut bc = b.components();
    while let (Some(x), Some(y)) = (ac.next(), bc.next()) {
        if x == y {
            common.push(x.as_os_str());
        } else {
            break;
        }
    }
    if common.as_os_str().is_empty() {
        None
    } else {
        Some(common)
    }
}

pub fn check_lease_namespace(target: &str, namespace: &str, tree: bool) -> bool {
    let t = Path::new(target);
    let ns = realpath_best_effort(Path::new(namespace));
    let Some(shared) = path_common_prefix_is(t, &ns) else {
        return false;
    };
    shared == ns || (tree && shared == t)
}

pub fn check_file_identity_metadata(target: &str) -> bool {
    let p = Path::new(target);
    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if name == ".git" && !p.is_dir() {
        return true;
    }
    if name == "commondir" {
        if let Some(parent) = p.parent() {
            let grand = parent
                .parent()
                .and_then(|g| g.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if grand == "worktrees" || parent.join("HEAD").is_file() {
                return true;
            }
        }
    }
    false
}

pub fn regular_file_destination(target: &str) -> bool {
    match fs::metadata(target) {
        Ok(m) => is_reg_mode(m.mode()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

pub fn tree_target_node(target: &str) -> ProjectResult<Option<Value>> {
    match fs::metadata(target) {
        Ok(m) => Ok(Some(json!([m.dev(), m.ino(), m.mode() & 0o170000]))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ProjectError::os(format!("stat {target}: {e}"))),
    }
}

/// Complete multi-target physical claim expansion (`_physical_claim_plan`).
/// Returns `{"ok": true, "ordered": [...], "evidence": [...]}` or
/// `{"ok": false, "error_kind": "namespace"|"busy"|"value", "message": "..."}`.
pub fn physical_claim_plan(
    claims: &[(String, String)],
    neutral_ns: &str,
    forbidden_roots: &HashSet<String>,
) -> Value {
    type PhysicalLeaseMap =
        BTreeMap<(String, String), (i64, String, String, String, Value, String)>;
    // Map (key, common_str) -> (phase, key, mode, common_str, binding_opt, path)
    let mut physical: PhysicalLeaseMap = BTreeMap::new();
    let mut evidence: Vec<Value> = Vec::new();

    let add = |map: &mut PhysicalLeaseMap,
               phase: i64,
               key: String,
               mode: &str,
               common: String,
               binding: Value,
               path: String| {
        let addr = (key.clone(), common.clone());
        if !map.contains_key(&addr) || mode == WRITE {
            map.insert(addr, (phase, key, mode.to_owned(), common, binding, path));
        }
    };

    let add_ancestors =
        |map: &mut PhysicalLeaseMap, paths: &[&str], prefix: &str, exclusive: Option<&str>| {
            let mut targets: BTreeSet<String> = BTreeSet::new();
            for &p in paths {
                let mut cur = Path::new(p);
                loop {
                    targets.insert(cur.to_string_lossy().into_owned());
                    match cur.parent() {
                        Some(par) if par != cur => cur = par,
                        _ => break,
                    }
                }
            }
            let phase = if prefix == "tree:" { 0 } else { 1 };
            for t in targets {
                let mode = if exclusive == Some(t.as_str()) {
                    WRITE
                } else {
                    FILE_BARRIER
                };
                add(
                    map,
                    phase,
                    format!("{prefix}{t}"),
                    mode,
                    neutral_ns.to_owned(),
                    Value::String("__NEUTRAL__".to_owned()),
                    t,
                );
            }
        };

    for (scope, lexical) in claims {
        let target_pb = realpath_best_effort(Path::new(lexical));
        let target = target_pb.to_string_lossy().into_owned();
        if scope == "tree" && check_lease_namespace(&target, neutral_ns, true) {
            return json!({
                "ok": false,
                "error_kind": "namespace",
                "message": format!("Internal workspace lease namespace cannot be mutated: {target}"),
            });
        }
        if scope == "file" && check_lease_namespace(&target, neutral_ns, false) {
            return json!({
                "ok": false,
                "error_kind": "namespace",
                "message": format!("Internal workspace lease namespace cannot be mutated: {target}"),
            });
        }
        let chain = match checkout_chain(&target) {
            Ok(c) => c,
            Err(e) => {
                return json!({"ok": false, "error_kind": "busy", "message": e.to_string()});
            }
        };
        let node = if scope == "tree" {
            match tree_target_node(&target) {
                Ok(n) => n.unwrap_or(Value::Null),
                Err(e) => {
                    return json!({"ok": false, "error_kind": "busy", "message": format!("Cannot resolve workspace effects: {e}")});
                }
            }
        } else {
            Value::Null
        };
        evidence.push(json!([scope, lexical, target, chain, node]));

        if scope == "file" && check_file_identity_metadata(&target) {
            return json!({
                "ok": false,
                "error_kind": "busy",
                "message": format!("Git workspace identity metadata cannot be rebound by a file lease; use an admitted Git lifecycle operation: {target}"),
            });
        }
        if scope == "tree" {
            add_ancestors(&mut physical, &[target.as_str()], "tree:", Some(&target));
            add_ancestors(&mut physical, &[target.as_str()], "git-metadata:", None);
            continue;
        }
        let Some(binding) = chain.last().cloned() else {
            if scope != "file" {
                continue;
            }
            if regular_file_destination(&target) {
                add_ancestors(&mut physical, &[target.as_str()], "tree:", None);
                add_ancestors(&mut physical, &[target.as_str()], "git-metadata:", None);
                add(
                    &mut physical,
                    3,
                    target.clone(),
                    WRITE,
                    neutral_ns.to_owned(),
                    Value::String("__NEUTRAL__".to_owned()),
                    target,
                );
            } else {
                add_ancestors(&mut physical, &[target.as_str()], "tree:", Some(&target));
                add_ancestors(&mut physical, &[target.as_str()], "git-metadata:", None);
            }
            continue;
        };
        let root = binding[0].as_str().unwrap_or("").to_owned();
        let common = binding[1].as_str().unwrap_or("").to_owned();
        let git_dir = binding[2].as_str().unwrap_or("").to_owned();
        let lease_sub = Path::new(&common)
            .join("tofu-workspace-leases")
            .to_string_lossy()
            .into_owned();
        add_ancestors(
            &mut physical,
            &[
                target.as_str(),
                root.as_str(),
                git_dir.as_str(),
                common.as_str(),
                lease_sub.as_str(),
            ],
            "tree:",
            None,
        );
        add_ancestors(&mut physical, &[target.as_str()], "git-metadata:", None);
        match scope.as_str() {
            "metadata" => {
                add_ancestors(
                    &mut physical,
                    &[common.as_str()],
                    "git-metadata:",
                    Some(&common),
                );
                add(
                    &mut physical,
                    2,
                    root,
                    FILE_BARRIER,
                    common,
                    binding,
                    target,
                );
            }
            "root" => {
                add(&mut physical, 2, root, WRITE, common, binding, target);
            }
            "file" => {
                let is_source = is_source_workspace_path(&target, forbidden_roots).unwrap_or(true);
                if !is_source {
                    if regular_file_destination(&target) {
                        add(
                            &mut physical,
                            3,
                            target.clone(),
                            WRITE,
                            neutral_ns.to_owned(),
                            Value::String("__NEUTRAL__".to_owned()),
                            target,
                        );
                    } else {
                        add_ancestors(&mut physical, &[target.as_str()], "tree:", Some(&target));
                    }
                } else if regular_file_destination(&target) {
                    add(
                        &mut physical,
                        2,
                        root,
                        FILE_BARRIER,
                        common.clone(),
                        binding.clone(),
                        target.clone(),
                    );
                    add(
                        &mut physical,
                        3,
                        target.clone(),
                        WRITE,
                        common,
                        binding,
                        target,
                    );
                } else {
                    add(&mut physical, 2, root, WRITE, common, binding, target);
                }
            }
            other => {
                return json!({
                    "ok": false,
                    "error_kind": "value",
                    "message": format!("Unknown workspace effect scope: {other}"),
                });
            }
        }
    }

    let mut ordered: Vec<(i64, String, String, String, Value, String)> =
        physical.into_values().collect();
    ordered.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.3.cmp(&b.3))
            .then_with(|| a.1.cmp(&b.1))
    });
    let ordered_json: Vec<Value> = ordered
        .into_iter()
        .map(|(phase, key, mode, common, binding, path)| {
            json!([phase, key, mode, common, binding, path])
        })
        .collect();
    json!({"ok": true, "ordered": ordered_json, "evidence": evidence})
}

// ═══════════════════════════════════════════════════════════════════════════
//  Diagnostics, Labels, Queue Order & Admission Decision
// ═══════════════════════════════════════════════════════════════════════════

pub fn bounded_identifier(value: &str) -> String {
    if value.is_empty() || value.len() > 96 {
        return String::new();
    }
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        value.to_owned()
    } else {
        String::new()
    }
}

pub fn describe_request(claims: &[(String, String)], purpose: &str) -> Value {
    let shown: Vec<Value> = claims
        .iter()
        .take(REQUEST_CLAIMS_SHOWN)
        .map(|(s, p)| json!([s, p]))
        .collect();
    let cleaned: String = purpose
        .chars()
        .map(|ch| {
            if !ch.is_control() && ch != '\u{2028}' && ch != '\u{2029}' {
                ch
            } else {
                ' '
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = if collapsed.chars().count() > PURPOSE_CHARS {
        let prefix: String = collapsed.chars().take(PURPOSE_CHARS - 1).collect();
        format!("{prefix}\u{2026}")
    } else {
        collapsed
    };
    json!({"claims": shown, "total": claims.len(), "purpose": text})
}

pub fn path_label(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    let base = trimmed.rsplit('/').next().unwrap_or("");
    let name = if base.is_empty() { "/" } else { base };
    name.chars()
        .map(|ch| {
            if ch.is_alphanumeric()
                || matches!(ch, '_' | ' ' | '.' | '@' | '+' | '=' | ',' | '~' | '-')
            {
                ch
            } else {
                '?'
            }
        })
        .take(96)
        .collect()
}

pub fn request_label(request: &Value, full_paths: bool) -> String {
    let Some(obj) = request.as_object() else {
        return String::new();
    };
    let Some(claims) = obj.get("claims").and_then(Value::as_array) else {
        return String::new();
    };
    if claims.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    for pair in claims {
        let Some(arr) = pair.as_array() else {
            continue;
        };
        let scope = arr.first().and_then(Value::as_str).unwrap_or("");
        let path = arr.get(1).and_then(Value::as_str).unwrap_or("");
        if full_paths {
            parts.push(format!("{scope}:{path}"));
        } else {
            parts.push(format!("{scope}:{}", path_label(path)));
        }
    }
    let total = obj.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
    if total > claims.len() {
        parts.push(format!("+{} more", total - claims.len()));
    }
    parts.join(",")
}

pub fn lease_domain(root: &str) -> (&'static str, &str) {
    if let Some(rest) = root.strip_prefix("tree:") {
        ("Workspace tree lifecycle", rest)
    } else if let Some(rest) = root.strip_prefix("git-metadata:") {
        ("Git common-directory metadata", rest)
    } else {
        ("Workspace", root)
    }
}

pub fn lock_root_label(root: &str) -> (&'static str, String) {
    let (domain, path) = if let Some(rest) = root.strip_prefix("tree:") {
        ("tree", rest)
    } else if let Some(rest) = root.strip_prefix("git-metadata:") {
        ("git-metadata", rest)
    } else if let Some(rest) = root.strip_prefix("runtime-setup:") {
        ("runtime-setup", rest)
    } else {
        ("workspace", root)
    };
    let trimmed = path.trim_end_matches('/');
    let base = trimmed.rsplit('/').next().unwrap_or("");
    let label = if base.is_empty() { "/" } else { base };
    (domain, label.to_owned())
}

fn quoted_str(text: &str) -> String {
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn holder_mode_label(holder: &Value) -> String {
    let mode = holder.get("mode").and_then(Value::as_str).unwrap_or("");
    let queued = holder
        .get("queued")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if queued && !mode.is_empty() {
        format!("queued-{mode}")
    } else {
        mode.to_owned()
    }
}

pub fn holder_fields(holder: &Value, show_command: bool, now: f64) -> String {
    let since = holder.get("since").and_then(Value::as_f64).unwrap_or(now);
    let age = (now - since).max(0.0);
    let pid = holder.get("pid").and_then(Value::as_i64).unwrap_or(0);
    let thread = holder.get("thread").and_then(Value::as_i64).unwrap_or(0);
    let queued = holder
        .get("queued")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut fields = vec![
        format!("pid={pid}"),
        format!("thread={thread}"),
        if queued {
            format!("queued_seconds={age:.1}")
        } else {
            format!("held_seconds={age:.1}")
        },
    ];
    let mode_lbl = holder_mode_label(holder);
    if !mode_lbl.is_empty() {
        fields.push(format!("mode={mode_lbl}"));
    }
    for name in ["thread_name", "tool", "task", "conversation"] {
        if let Some(val) = holder.get(name).and_then(Value::as_str) {
            if !val.is_empty() {
                fields.push(format!("{name}={val}"));
            }
        }
    }
    if let Some(req) = holder.get("request").filter(|v| v.is_object()) {
        let claims = request_label(req, true);
        if !claims.is_empty() {
            fields.push(format!("claims={claims}"));
        }
        let purpose = req.get("purpose").and_then(Value::as_str).unwrap_or("");
        if !purpose.is_empty() && show_command {
            fields.push(format!("cmd={}", quoted_str(purpose)));
        }
    }
    fields.join(", ")
}

pub fn holder_summary(blockers: &[Value], viewer: Option<&Value>, now: f64) -> String {
    let viewer_owner = viewer
        .and_then(|v| v.get("owner"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let details: Vec<String> = blockers
        .iter()
        .map(|h| {
            let show = match viewer {
                None => true,
                Some(_) => h.get("owner").and_then(Value::as_str).unwrap_or("") == viewer_owner,
            };
            holder_fields(h, show, now)
        })
        .collect();
    if details.is_empty() {
        String::new()
    } else {
        format!(" [holder: {}]", details.join("; "))
    }
}

pub fn busy_message(
    root: &str,
    active: &str,
    blockers: &[Value],
    viewer: Option<&Value>,
    now: f64,
) -> String {
    let (domain, clean_root) = lease_domain(root);
    if active == UNKNOWN {
        return format!("{domain} lease contention is active (holder type unknown): {clean_root}");
    }
    let mut msg = if active == QUEUED {
        format!("{domain} admission is queued behind an earlier conflicting request: {clean_root}")
    } else {
        format!("{domain} {active} is active: {clean_root}")
    };
    msg.push_str(&holder_summary(blockers, viewer, now));
    msg
}

fn modes_conflict(first: &str, second: &str) -> bool {
    !(first == second && matches!(first, FILE_BARRIER | READ))
}

/// Evaluate `_queued_ahead` and `_try_acquire` against a compact JSON snapshot
/// of an entry's threads/holders/queue.
pub fn queued_ahead_owner(
    queued: &[Value],
    holders: &[Value],
    thread_id: i64,
    mode: &str,
    now: f64,
    max_holder_age: f64,
) -> Option<i64> {
    let own_since = queued
        .iter()
        .find(|q| q.get("owner").and_then(Value::as_i64) == Some(thread_id))
        .and_then(|q| q.get("since").and_then(Value::as_f64))
        .unwrap_or(now);

    for req in queued {
        let owner = req.get("owner").and_then(Value::as_i64).unwrap_or(0);
        let since = req.get("since").and_then(Value::as_f64).unwrap_or(now);
        let req_mode = req.get("mode").and_then(Value::as_str).unwrap_or("");
        if owner == thread_id || since >= own_since || !modes_conflict(req_mode, mode) {
            continue;
        }
        let all_young = holders
            .iter()
            .filter(|h| {
                let h_owner = h.get("owner").and_then(Value::as_i64).unwrap_or(0);
                let h_mode = h.get("mode").and_then(Value::as_str).unwrap_or("");
                h_owner != owner && modes_conflict(h_mode, req_mode)
            })
            .all(|h| {
                let h_since = h.get("since").and_then(Value::as_f64).unwrap_or(now);
                now - h_since < max_holder_age
            });
        if all_young {
            return Some(owner);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn try_acquire_decision(
    acquiring_thread: Option<i64>,
    writer_thread: Option<i64>,
    readers: &[i64],
    file_writers: &[i64],
    queued: &[Value],
    holders: &[Value],
    thread_id: i64,
    mode: &str,
    now: f64,
    max_holder_age: f64,
) -> &'static str {
    if acquiring_thread.is_some() {
        return UNKNOWN;
    }
    if writer_thread == Some(thread_id) {
        return "enter";
    }
    if writer_thread.is_some() {
        return WRITE;
    }
    if mode == FILE_BARRIER {
        if !readers.is_empty() {
            return READ;
        }
    } else if mode == WRITE {
        if !file_writers.is_empty() {
            return WRITE;
        }
        if !readers.is_empty() && !(readers.len() == 1 && readers.contains(&thread_id)) {
            return READ;
        }
    } else if !file_writers.is_empty() {
        return WRITE;
    }
    if !queued.is_empty()
        && !readers.contains(&thread_id)
        && !file_writers.contains(&thread_id)
        && queued_ahead_owner(queued, holders, thread_id, mode, now, max_holder_age).is_some()
    {
        return QUEUED;
    }
    "acquire"
}
