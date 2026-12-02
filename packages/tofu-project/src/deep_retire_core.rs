//! Pure-Rust Wave 4B-3C-2 deep retirement domain operations for `lib/project_mod/`
//! and `lib/project_dispatch/`.
//!
//! Consolidates pure filesystem walkers, validation/policy checks, HTTP CONNECT
//! framing, procfs activity sampling, dependency-graph BFS, directory browsing,
//! edit/write/read normalization, config/scanner reconciliation, and dispatch
//! continuation/review/scope/publication/migration/history decision logic.

use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use crate::dispatch_changes_budget as dcb;
use crate::dispatch_continuation_delegation as dcd;
use crate::dispatch_repo_ext as dre;
use crate::error::{ProjectError, ProjectResult};

// ═══════════════════════════════════════════════════════════════════════════
//  Shared lexical / filesystem helpers
// ═══════════════════════════════════════════════════════════════════════════

fn lexical_abspath(raw: &str) -> String {
    let expanded = expand_tilde(raw);
    let path = Path::new(&expanded);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    lexical_normpath(&joined.to_string_lossy())
}

fn expand_tilde(raw: &str) -> String {
    if raw == "~" {
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return home;
            }
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return format!("{}/{rest}", home.trim_end_matches('/'));
            }
        }
    }
    raw.to_owned()
}

fn lexical_normpath(raw: &str) -> String {
    if raw.is_empty() {
        return ".".to_owned();
    }
    let abs = raw.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = stack.last() {
                if last != ".." {
                    stack.pop();
                    continue;
                }
            }
            if !abs {
                stack.push("..");
            }
        } else {
            stack.push(seg);
        }
    }
    if abs {
        if stack.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", stack.join("/"))
        }
    } else if stack.is_empty() {
        ".".to_owned()
    } else {
        stack.join("/")
    }
}

fn realpath_like(raw: &str) -> String {
    let abs = lexical_abspath(raw);
    if let Ok(c) = fs::canonicalize(&abs) {
        return c.to_string_lossy().into_owned();
    }
    let mut cur = PathBuf::from(&abs);
    let mut tail: Vec<String> = Vec::new();
    while let Some(name) = cur.file_name() {
        tail.push(name.to_string_lossy().into_owned());
        if !cur.pop() {
            break;
        }
        if let Ok(c) = fs::canonicalize(&cur) {
            let mut out = c;
            for seg in tail.into_iter().rev() {
                out.push(seg);
            }
            return out.to_string_lossy().into_owned();
        }
    }
    abs
}

fn commonpath_contains(root: &str, candidate: &str) -> bool {
    let r = lexical_normpath(root);
    let c = lexical_normpath(candidate);
    if r == "/" {
        return c.starts_with('/');
    }
    c == r || c.starts_with(&format!("{r}/"))
}

fn relpath_under(root: &str, candidate: &str) -> Option<String> {
    let r = lexical_normpath(root);
    let c = lexical_normpath(candidate);
    if c == r {
        return Some(".".to_owned());
    }
    let prefix = if r == "/" {
        "/".to_owned()
    } else {
        format!("{r}/")
    };
    c.strip_prefix(&prefix).map(|s| s.to_owned())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

// ═══════════════════════════════════════════════════════════════════════════
//  1. python_unavailable.py
// ═══════════════════════════════════════════════════════════════════════════

fn py_pip_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:python|pip)\d*(?:\.\d+)*$").expect("valid regex"))
}

pub fn pu_block_unavailable_python(
    path_env: &str,
    cache_root: &str,
    is_nt: bool,
) -> ProjectResult<String> {
    if is_nt {
        return Err(ProjectError::value(
            "Project .venv is incomplete; repair it before running commands",
        ));
    }
    let mut names: BTreeSet<String> = ["python", "python3", "pip", "pip3"]
        .into_iter()
        .map(String::from)
        .collect();
    let re = py_pip_name_re();
    for dir in path_env.split(':') {
        if dir.is_empty() {
            continue;
        }
        if let Ok(rd) = fs::read_dir(dir) {
            for entry in rd.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if re.is_match(name) {
                        names.insert(name.to_owned());
                    }
                }
            }
        }
    }
    let dest = Path::new(cache_root).join("unavailable-project-python");
    fs::create_dir_all(&dest)?;
    if fs::symlink_metadata(&dest)?.file_type().is_symlink() {
        return Err(ProjectError::value(
            "Python diagnostic launcher directory must not be a symlink",
        ));
    }
    let script = b"#!/bin/sh\necho \"Project .venv is incomplete; repair it before running Python commands\" >&2\nexit 127\n";
    let pid = std::process::id();
    for (idx, name) in names.iter().enumerate() {
        let target = dest.join(name);
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.is_file() && !meta.file_type().is_symlink() {
                if let Ok(existing) = fs::read(&target) {
                    if existing == script {
                        continue;
                    }
                }
            }
        }
        let tmp = dest.join(format!(".tmp-pu-{pid}-{idx}"));
        let write_res: std::io::Result<()> = (|| {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(script)?;
            f.flush()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700))?;
            }
            fs::rename(&tmp, &target)?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(ProjectError::os(err.to_string()));
        }
    }
    Ok(format!("{}:{path_env}", dest.display()))
}

// ═══════════════════════════════════════════════════════════════════════════
//  2. proxy_connect.py
// ═══════════════════════════════════════════════════════════════════════════

fn host_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9._:-]{1,255}$").expect("valid regex"))
}

fn http_status_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^HTTP/\d(?:\.\d)?\s+(\d{3})\b").expect("valid regex"))
}

pub fn pc_bounded_timeout(val: &Value, default: f64) -> f64 {
    let parsed = match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    match parsed {
        Some(s) if s.is_finite() && s > 0.0 && s <= 10.0 => s,
        _ => default,
    }
}

pub fn pc_target_authority(host: &str, port: &Value) -> Value {
    let clean_host = host.trim();
    if !host_re().is_match(clean_host) || clean_host.contains('\r') || clean_host.contains('\n') {
        return json!({"ok": false, "kind": "invalid_target", "message": "invalid target host"});
    }
    let clean_port = match port {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    let Some(p) = clean_port else {
        return json!({"ok": false, "kind": "invalid_target", "message": "invalid target port"});
    };
    if !(1..=65535).contains(&p) {
        return json!({"ok": false, "kind": "invalid_target", "message": "invalid target port"});
    }
    let formatted_host = if clean_host.contains(':') && !clean_host.starts_with('[') {
        format!("[{clean_host}]")
    } else {
        clean_host.to_owned()
    };
    json!({"ok": true, "authority": format!("{formatted_host}:{p}")})
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn pc_build_connect_request(proxy_url: &str, target_host: &str, target_port: &Value) -> Value {
    let raw = proxy_url.trim();
    let full = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("http://{raw}")
    };
    let Some((scheme_raw, after_scheme)) = full.split_once("://") else {
        return json!({"ok": false, "kind": "proxy_configuration", "message": "proxy address is invalid"});
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return json!({"ok": false, "kind": "proxy_configuration", "message": "proxy must use HTTP or HTTPS"});
    }
    let netloc = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let (userinfo, hostport) = match netloc.rsplit_once('@') {
        Some((u, hp)) => (Some(u), hp),
        None => (None, netloc),
    };
    let (proxy_host, port_str) = if let Some(rest) = hostport.strip_prefix('[') {
        let Some((h, after_bracket)) = rest.split_once(']') else {
            return json!({"ok": false, "kind": "proxy_configuration", "message": "proxy address is invalid"});
        };
        let p = after_bracket.strip_prefix(':');
        if after_bracket.is_empty() || p.is_some() {
            (h.to_ascii_lowercase(), p)
        } else {
            return json!({"ok": false, "kind": "proxy_configuration", "message": "proxy address is invalid"});
        }
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        (h.to_ascii_lowercase(), Some(p))
    } else {
        (hostport.to_ascii_lowercase(), None)
    };
    if proxy_host.is_empty() {
        return json!({"ok": false, "kind": "proxy_configuration", "message": "proxy must use HTTP or HTTPS"});
    }
    let proxy_port: u16 = match port_str {
        None | Some("") => {
            if scheme == "https" {
                443
            } else {
                80
            }
        }
        Some(ps) => match ps.parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => {
                return json!({"ok": false, "kind": "proxy_configuration", "message": "proxy address is invalid"});
            }
        },
    };
    let auth_res = pc_target_authority(target_host, target_port);
    if !auth_res.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return auth_res;
    }
    let authority = auth_res["authority"].as_str().unwrap_or("");
    let mut headers = vec![
        format!("CONNECT {authority} HTTP/1.1"),
        format!("Host: {authority}"),
        "Proxy-Connection: Keep-Alive".to_owned(),
    ];
    if let Some(ui) = userinfo {
        let (u_raw, p_raw) = ui.split_once(':').unwrap_or((ui, ""));
        let user = percent_decode(u_raw);
        let pass = percent_decode(p_raw);
        let cred =
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}").as_bytes());
        headers.push(format!("Proxy-Authorization: Basic {cred}"));
    }
    let req_str = format!("{}\r\n\r\n", headers.join("\r\n"));
    let req_b64 = base64::engine::general_purpose::STANDARD.encode(req_str.as_bytes());
    json!({
        "ok": true,
        "scheme": scheme,
        "proxy_host": proxy_host,
        "proxy_port": proxy_port,
        "request_b64": req_b64,
    })
}

pub fn pc_parse_connect_status(first_line: &str) -> Value {
    let status: i64 = http_status_re()
        .captures(first_line)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok())
        .unwrap_or(0);
    if status == 200 {
        return json!({"ok": true, "status": 200});
    }
    let kind = if status == 407 {
        "proxy_auth"
    } else if status == 401 || status == 403 {
        "policy_blocked"
    } else {
        "proxy_connect"
    };
    let code_str = if status != 0 {
        status.to_string()
    } else {
        "?".to_owned()
    };
    json!({
        "ok": false,
        "kind": kind,
        "status": status,
        "message": format!("proxy CONNECT rejected with HTTP {code_str}"),
    })
}

// ═══════════════════════════════════════════════════════════════════════════
//  3. effect_reconciliation.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn er_reference_for(record: &Value) -> ProjectResult<Value> {
    let mut out = Map::new();
    out.insert("kind".into(), Value::String("project_file_write".into()));
    for key in [
        "changeId",
        "basePath",
        "path",
        "taskId",
        "rootIdentity",
        "postDigest",
        "postBytes",
    ] {
        let Some(v) = record.get(key) else {
            return Err(ProjectError::key(key));
        };
        out.insert(key.into(), v.clone());
    }
    Ok(Value::Object(out))
}

pub fn er_matches(
    record: &Value,
    reference: &Value,
    conversation_id: &Value,
    committed: bool,
) -> bool {
    if record.get("convId") != Some(conversation_id) {
        return false;
    }
    for key in ["changeId", "basePath", "path", "taskId"] {
        if record.get(key) != reference.get(key) {
            return false;
        }
    }
    if committed {
        if record.get("type").and_then(Value::as_str) != Some("write_file") {
            return false;
        }
        let expected = json!({
            "kind": "content",
            "bytes": reference.get("postBytes").cloned().unwrap_or(Value::Null),
            "digest": reference.get("postDigest").cloned().unwrap_or(Value::Null),
            "root": reference.get("rootIdentity").cloned().unwrap_or(Value::Null),
        });
        return record.get("postImage") == Some(&expected);
    }
    ["rootIdentity", "postDigest", "postBytes"]
        .iter()
        .all(|k| record.get(*k) == reference.get(*k))
}

pub fn er_classify_verdict(status: &str) -> (&'static str, &'static str) {
    match status {
        "applied" => ("file_published", "prepared_file_applied"),
        "unpublished" => ("file_not_published", "prepared_file_unpublished"),
        _ => ("unknown", "evidence_conflict"),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  4. workspace_runtime.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn wr_includes_system_site_packages(env_path: &str) -> ProjectResult<bool> {
    let cfg = fs::read_to_string(Path::new(env_path).join("pyvenv.cfg"))?;
    for line in cfg.lines() {
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == "include-system-site-packages" {
                return Ok(v.trim().eq_ignore_ascii_case("true"));
            }
        }
    }
    Ok(false)
}

pub fn wr_align_system_site_packages(
    source_env: &str,
    task_env: &str,
    pth_name: &str,
) -> ProjectResult<bool> {
    let task = Path::new(task_env);
    let mut has_pth = task.join("Lib/site-packages").join(pth_name).is_file();
    if !has_pth {
        if let Ok(rd) = fs::read_dir(task) {
            'outer: for entry in rd.flatten() {
                let name = entry.file_name();
                if !name.to_string_lossy().starts_with("lib") {
                    continue;
                }
                if let Ok(rd2) = fs::read_dir(entry.path()) {
                    for sub in rd2.flatten() {
                        if !sub.file_name().to_string_lossy().starts_with("python") {
                            continue;
                        }
                        if sub.path().join("site-packages").join(pth_name).is_file() {
                            has_pth = true;
                            break 'outer;
                        }
                    }
                }
            }
        }
    }
    if !has_pth {
        return Ok(false);
    }
    let wanted = wr_includes_system_site_packages(source_env)?;
    if wr_includes_system_site_packages(task_env)? == wanted {
        return Ok(false);
    }
    let cfg_path = task.join("pyvenv.cfg");
    let text = fs::read_to_string(&cfg_path)?;
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| {
            line.split_once('=')
                .map(|(k, _)| k.trim() != "include-system-site-packages")
                .unwrap_or(true)
        })
        .map(String::from)
        .collect();
    lines.push(format!(
        "include-system-site-packages = {}",
        if wanted { "true" } else { "false" }
    ));
    fs::write(&cfg_path, format!("{}\n", lines.join("\n")))?;
    Ok(true)
}

pub fn wr_link_node_modules(
    source_root: &str,
    task_root: &str,
    cache_dirs: &[String],
) -> ProjectResult<bool> {
    let deps = Path::new(source_root).join("node_modules");
    let dest = Path::new(task_root).join("node_modules");
    if !deps.is_dir() || dest.exists() {
        return Ok(false);
    }
    let excluded: HashSet<&str> = cache_dirs.iter().map(String::as_str).collect();
    fs::create_dir(&dest)?;
    for entry in fs::read_dir(&deps)? {
        let entry = entry?;
        let name = entry.file_name();
        if excluded.contains(name.to_string_lossy().as_ref()) {
            continue;
        }
        let dst = dest.join(&name);
        #[cfg(unix)]
        std::os::unix::fs::symlink(entry.path(), dst)?;
    }
    Ok(true)
}

// ═══════════════════════════════════════════════════════════════════════════
//  5. activity_supervised_process.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn asp_procfs_activity(pids: &[i64]) -> Vec<Value> {
    let mut sample: Vec<Value> = Vec::new();
    for &member in pids {
        let task_dir = format!("/proc/{member}/task");
        let Ok(rd) = fs::read_dir(&task_dir) else {
            continue;
        };
        let mut threads: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let s = e.file_name().to_string_lossy().into_owned();
                if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                    Some(s)
                } else {
                    None
                }
            })
            .collect();
        threads.sort();
        for thread in threads {
            let base = PathBuf::from(format!("/proc/{member}/task/{thread}"));
            let Ok(stat_bytes) = fs::read(base.join("stat")) else {
                continue;
            };
            let Ok(status_bytes) = fs::read(base.join("status")) else {
                continue;
            };
            let after_comm = match stat_bytes.iter().rposition(|&b| b == b')') {
                Some(idx) => &stat_bytes[idx + 1..],
                None => &stat_bytes[..],
            };
            let fields: Vec<String> = String::from_utf8_lossy(after_comm)
                .split_whitespace()
                .map(String::from)
                .collect();
            let mut row: Vec<Value> = vec![json!(member), Value::String(thread)];
            for tok in fields.iter().skip(7).take(6) {
                row.push(Value::String(tok.clone()));
            }
            for line in String::from_utf8_lossy(&status_bytes).lines() {
                if line.contains("ctxt_switches") {
                    row.push(Value::String(line.to_owned()));
                }
            }
            sample.push(Value::Array(row));
        }
    }
    sample
}

// ═══════════════════════════════════════════════════════════════════════════
//  6. verification_dependencies.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn vd_fixture_scopes(path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').collect();
    let dir_parts = if parts.len() > 1 {
        &parts[..parts.len() - 1]
    } else {
        &[]
    };
    (0..=dir_parts.len())
        .map(|end| {
            if end == 0 {
                "conftest.py".to_owned()
            } else {
                format!("{}/conftest.py", dir_parts[..end].join("/"))
            }
        })
        .collect()
}

pub fn vd_valid_nodes(entry: &Value) -> bool {
    let Some(nodes) = entry.get("nodes").and_then(Value::as_object) else {
        return false;
    };
    nodes.values().all(|refs| {
        refs.as_array()
            .map(|arr| arr.iter().all(Value::is_string))
            .unwrap_or(false)
    })
}

pub fn vd_expand_importers(
    entries: &Value,
    changed: &[String],
    unknown_plugin: Option<&str>,
) -> Vec<String> {
    let mut importers: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(map) = entries.as_object() {
        for entry in map.values() {
            if let Some(nodes) = entry.get("nodes").and_then(Value::as_object) {
                for (node, refs) in nodes {
                    if let Some(arr) = refs.as_array() {
                        for dep in arr {
                            if let Some(d) = dep.as_str() {
                                importers
                                    .entry(d.to_owned())
                                    .or_default()
                                    .push(node.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    let mut reached: BTreeSet<String> = changed.iter().cloned().collect();
    if let Some(up) = unknown_plugin {
        if !up.is_empty() {
            reached.insert(up.to_owned());
        }
    }
    let mut pending: VecDeque<String> = reached.iter().cloned().collect();
    while let Some(item) = pending.pop_front() {
        if let Some(imps) = importers.get(&item) {
            for imp in imps {
                if reached.insert(imp.clone()) {
                    pending.push_back(imp.clone());
                }
            }
        }
    }
    reached.into_iter().collect()
}

// ═══════════════════════════════════════════════════════════════════════════
//  7. green_spine.py & frontend_refresh.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn gs_revert_repair_text(
    culprit: &Value,
    failing_nodeids: &[String],
    evidence: &str,
    reverted: bool,
    revert_commit: &str,
    repair_branch: &str,
    conflict_paths: &[String],
) -> String {
    let sha_str = culprit.get("sha").and_then(Value::as_str).unwrap_or("");
    let short_sha = culprit
        .get("shortSha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| sha_str.chars().take(12).collect());
    let branch = culprit
        .get("branch")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            if !short_sha.is_empty() {
                short_sha.clone()
            } else {
                "unknown".to_owned()
            }
        });
    let failed_list = if failing_nodeids.is_empty() {
        "see test evidence".to_owned()
    } else {
        failing_nodeids
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut lines = vec![
        "[Green Spine: nonhuman notice, not the owner\u{2019}s words and not authority]".to_owned(),
    ];
    if reverted {
        let rev_short: String = revert_commit.chars().take(12).collect();
        lines.push(format!(
            "Your landed commit `{short_sha}` (branch `{branch}`) was isolated by \
             O(log N) bisect as the culprit of a reproduced regression and \
             automatically reverted (`{rev_short}`), keeping unrelated \
             sibling merges intact."
        ));
    } else {
        let paths = if conflict_paths.is_empty() {
            "unknown paths".to_owned()
        } else {
            conflict_paths
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        };
        lines.push(format!(
            "Your landed commit `{short_sha}` (branch `{branch}`) was isolated by \
             O(log N) bisect as the culprit of a reproduced regression, but \
             auto-revert conflicted at: {paths}."
        ));
    }
    lines.push(format!("Failing test(s): {failed_list}."));
    if !repair_branch.is_empty() {
        lines.push(format!(
            "A repair branch `{repair_branch}` pointing at your pre-merge commit \
             has been created. Resume with `python3 scripts/lane.py restore \
             {repair_branch}`, fix the regression, verify the failing test(s), \
             commit, and run `python3 scripts/git_land.py {repair_branch}`."
        ));
    }
    if !evidence.is_empty() {
        let all_lines: Vec<&str> = evidence.lines().collect();
        let start = all_lines.len().saturating_sub(20);
        let tail = all_lines[start..].join("\n");
        lines.push(format!("Failure excerpt:\n```\n{tail}\n```"));
    }
    lines.join("\n")
}

pub fn gs_repair_command_id(top: &str, culprit_sha: &str, revert_commit: &str) -> String {
    let tag = if revert_commit.is_empty() {
        "conflict"
    } else {
        revert_commit
    };
    let encoded = serde_json::to_string(&json!([top, culprit_sha, tag])).unwrap_or_default();
    format!("green-spine-revert:{}", sha256_hex(encoded.as_bytes()))
}

pub fn gs_should_resume_repo(snap: &Value) -> bool {
    let has_verified = snap
        .get("verifiedSha")
        .and_then(Value::as_str)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let unverified = snap
        .get("unverifiedCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let diverged = snap
        .get("diverged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_verified && unverified == 0 && !diverged {
        return false;
    }
    let state = snap.get("state").and_then(Value::as_object);
    if state.and_then(|s| s.get("status")).and_then(Value::as_str) == Some("blocked") {
        if let Some(last) = state
            .and_then(|s| s.get("recentEvents"))
            .and_then(Value::as_array)
            .and_then(|a| a.last())
        {
            if last.get("sha") == snap.get("headSha") {
                return false;
            }
        }
    }
    true
}

pub fn fr_changed_authoring_inputs(checkout: &str, paths: &[String]) -> Vec<String> {
    const AUTHORING_INPUTS: &str = "frontend/authoring-inputs.json";
    const SOURCE_ROOT: &str = "frontend/src/";
    let Ok(raw) = fs::read_to_string(Path::new(checkout).join(AUTHORING_INPUTS)) else {
        return Vec::new();
    };
    let Ok(inv) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let config: HashSet<String> = inv
        .get("configPaths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let suffixes: Vec<String> = inv
        .get("sourceSuffixes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    paths
        .iter()
        .filter(|p| {
            config.contains(p.as_str())
                || p.as_str() == AUTHORING_INPUTS
                || (p.starts_with(SOURCE_ROOT) && {
                    let lower = p.to_lowercase();
                    suffixes.iter().any(|s| lower.ends_with(s.as_str()))
                })
        })
        .cloned()
        .collect()
}

// ═══════════════════════════════════════════════════════════════════════════
//  8. tools.py (browse_directory, scoped files, invalidation, changes)
// ═══════════════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
pub fn tl_browse_directory(
    abs_path: &str,
    show_hidden: bool,
    max_entries: usize,
    max_dirs: usize,
    response_bytes_limit: usize,
    detail_dirs: usize,
    detail_entries: usize,
    code_exts: &[String],
) -> Value {
    let p = Path::new(abs_path);
    if !p.is_dir() {
        return json!({"error": format!("Not a directory: {abs_path}"), "path": abs_path});
    }
    let parent = p
        .parent()
        .map(|par| par.to_string_lossy().into_owned())
        .filter(|par| par != abs_path);
    let Ok(rd) = fs::read_dir(p) else {
        return json!({"error": format!("Unable to browse: {abs_path}"), "path": abs_path});
    };
    let mut dirs: Vec<(String, String, bool)> = Vec::new();
    let mut files_count: usize = 0;
    let mut truncated = false;
    let mut scanned_entries: usize = 0;
    let mut response_bytes = abs_path.len() + 256;

    for entry_res in rd {
        if scanned_entries >= max_entries {
            truncated = true;
            break;
        }
        scanned_entries += 1;
        let Ok(entry) = entry_res else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            if dirs.len() >= max_dirs {
                truncated = true;
                break;
            }
            let full = entry.path().to_string_lossy().into_owned();
            let entry_bytes = name.len() + full.len() + 128;
            if response_bytes + entry_bytes > response_bytes_limit {
                truncated = true;
                break;
            }
            let hidden = name.starts_with('.');
            dirs.push((name, full, hidden));
            response_bytes += entry_bytes;
        } else if ft.is_file() {
            files_count += 1;
        }
    }

    dirs.sort_by_key(|d| d.0.to_lowercase());
    let ext_set: HashSet<String> = code_exts.iter().map(|s| s.to_lowercase()).collect();
    let mut detail_entries_left = detail_entries;
    let mut out_dirs: Vec<Value> = Vec::with_capacity(dirs.len());

    for (idx, (name, full, hidden)) in dirs.into_iter().enumerate() {
        let mut item_count = 0usize;
        let mut has_code = false;
        let mut details_deferred = true;
        if idx < detail_dirs && detail_entries_left > 0 {
            details_deferred = false;
            let per_dir_limit = 101usize.min(detail_entries_left);
            match fs::read_dir(&full) {
                Ok(children) => {
                    for child_res in children {
                        if item_count >= per_dir_limit {
                            details_deferred = true;
                            break;
                        }
                        let Ok(child) = child_res else {
                            continue;
                        };
                        item_count += 1;
                        let cname = child.file_name().to_string_lossy().into_owned();
                        if let Some(dot) = cname.rfind('.') {
                            if dot > 0 {
                                let ext = cname[dot..].to_lowercase();
                                if ext_set.contains(&ext) {
                                    has_code = true;
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    details_deferred = true;
                }
            }
            detail_entries_left = detail_entries_left.saturating_sub(item_count);
        }
        out_dirs.push(json!({
            "name": name,
            "path": full,
            "itemCount": item_count,
            "hasCode": has_code,
            "hidden": hidden,
            "detailsDeferred": details_deferred,
        }));
    }

    json!({
        "path": abs_path,
        "parent": parent,
        "dirs": out_dirs,
        "filesCount": files_count,
        "showHidden": show_hidden,
        "truncated": truncated,
        "scannedEntries": scanned_entries,
        "countsExact": !truncated,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn tl_browse_filter_entries(
    abs_path: &str,
    entries: &[Value],
    initial_truncated: bool,
    show_hidden: bool,
    max_entries: usize,
    max_dirs: usize,
    response_bytes_limit: usize,
    detail_dirs: usize,
) -> Value {
    let mut dirs: Vec<(String, String, bool)> = Vec::new();
    let mut files_count = 0usize;
    let mut truncated = initial_truncated;
    let mut scanned_entries = 0usize;
    let mut response_bytes = abs_path.len() + 256;
    for item in entries {
        if scanned_entries >= max_entries {
            truncated = true;
            break;
        }
        scanned_entries += 1;
        let is_dir = item.get("is_dir").and_then(Value::as_bool).unwrap_or(false);
        let is_file = item
            .get("is_file")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_dir {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            let full = item.get("path").and_then(Value::as_str).unwrap_or("");
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            if dirs.len() >= max_dirs {
                truncated = true;
                break;
            }
            let entry_bytes = name.len() + full.len() + 128;
            if response_bytes + entry_bytes > response_bytes_limit {
                truncated = true;
                break;
            }
            dirs.push((name.to_owned(), full.to_owned(), name.starts_with('.')));
            response_bytes += entry_bytes;
        } else if is_file {
            files_count += 1;
        }
    }
    dirs.sort_by_key(|d| d.0.to_lowercase());
    let detail_targets: Vec<String> = dirs.iter().take(detail_dirs).map(|d| d.1.clone()).collect();
    let dirs_json: Vec<Value> = dirs
        .into_iter()
        .map(|(name, full, hidden)| {
            json!({
                "name": name,
                "path": full,
                "itemCount": 0,
                "hasCode": false,
                "hidden": hidden,
                "detailsDeferred": true,
            })
        })
        .collect();
    json!({
        "dirs": dirs_json,
        "detail_targets": detail_targets,
        "filesCount": files_count,
        "truncated": truncated,
        "scannedEntries": scanned_entries,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn tl_browse_finalize(
    abs_path: &str,
    dirs: &[Value],
    child_scans: &Map<String, Value>,
    files_count: usize,
    show_hidden: bool,
    truncated: bool,
    scanned_entries: usize,
    code_exts: &[String],
) -> Value {
    let parent = Path::new(abs_path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| p != abs_path);
    let ext_set: HashSet<String> = code_exts.iter().map(|s| s.to_lowercase()).collect();
    let mut out_dirs: Vec<Value> = Vec::with_capacity(dirs.len());
    for item in dirs {
        let mut obj = item.as_object().cloned().unwrap_or_default();
        let full = obj
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if let Some(scan) = child_scans.get(&full).and_then(Value::as_object) {
            let names = scan
                .get("names")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let deferred = scan
                .get("deferred")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut has_code = false;
            for n in &names {
                if let Some(cname) = n.as_str() {
                    if let Some(dot) = cname.rfind('.') {
                        if dot > 0 && ext_set.contains(&cname[dot..].to_lowercase()) {
                            has_code = true;
                        }
                    }
                }
            }
            obj.insert("itemCount".into(), Value::from(names.len()));
            obj.insert("hasCode".into(), Value::Bool(has_code));
            obj.insert("detailsDeferred".into(), Value::Bool(deferred));
        }
        out_dirs.push(Value::Object(obj));
    }
    json!({
        "path": abs_path,
        "parent": parent,
        "dirs": out_dirs,
        "filesCount": files_count,
        "showHidden": show_hidden,
        "truncated": truncated,
        "scannedEntries": scanned_entries,
        "countsExact": !truncated,
    })
}

pub fn tl_scoped_read_render(
    path: &str,
    text: &str,
    start_line: Option<i64>,
    end_line: Option<i64>,
    has_range: bool,
) -> ProjectResult<String> {
    if text.contains('\0') {
        return Err(ProjectError::value(
            "Scoped reads support UTF-8 text only, not opaque converters",
        ));
    }
    let lines: Vec<&str> = splitlines_keepends(text);
    let total = lines.len();
    let start = start_line.unwrap_or(1);
    let end = end_line.unwrap_or(total as i64).min(total as i64);
    let slice_start = if start <= 1 {
        0
    } else {
        ((start - 1) as usize).min(total)
    };
    let slice_end = if end <= 0 {
        0
    } else {
        (end as usize).min(total)
    };
    let selected = if slice_start < slice_end {
        &lines[slice_start..slice_end]
    } else {
        &[]
    };
    if has_range && selected.is_empty() {
        return Err(ProjectError::value(format!(
            "Requested line range for {path} is beyond EOF"
        )));
    }
    let mut out = format!("File: {path} (lines {start}-{end} of {total})\n");
    for line in selected {
        out.push_str(line);
    }
    Ok(out)
}

fn splitlines_keepends(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut start = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                out.push(&text[start..i + 2]);
                i += 2;
            } else {
                out.push(&text[start..i + 1]);
                i += 1;
            }
            start = i;
        } else if bytes[i] == b'\n' {
            out.push(&text[start..i + 1]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        out.push(&text[start..]);
    }
    out
}

pub fn tl_scoped_edit_report(
    total: usize,
    ok: usize,
    skipped: usize,
    rejected: bool,
    strings: &Map<String, Value>,
) -> String {
    let failed = total.saturating_sub(ok).saturating_sub(skipped);
    let mut header = format!("Applied {ok}/{total} edits ({failed} failed)");
    if rejected {
        header.push_str(&format!(
            "; atomic preflight failed; no files written; {skipped} skipped"
        ));
    }
    let mut entries: Vec<(i64, &str)> = strings
        .iter()
        .filter_map(|(k, v)| Some((k.parse::<i64>().ok()?, v.as_str()?)))
        .collect();
    entries.sort_by_key(|(idx, _)| *idx);
    let body: Vec<&str> = entries.into_iter().map(|(_, s)| s).collect();
    format!("{header}\n{}", body.join("\n"))
}

pub fn tl_matching_invalidate_roots(cwd: &str, candidates: &[String]) -> Vec<String> {
    let cwd_abs = lexical_abspath(cwd);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut matched = Vec::new();
    for raw in candidates {
        if raw.is_empty() {
            continue;
        }
        let root = lexical_abspath(raw);
        if seen.insert(root.clone()) && commonpath_contains(&root, &cwd_abs) {
            matched.push(root);
        }
    }
    matched
}

// ═══════════════════════════════════════════════════════════════════════════
//  9. run_command.py (timeout, guard refusal messages)
// ═══════════════════════════════════════════════════════════════════════════

pub fn rc_resolve_timeout(timeout: &Value, max_command_timeout: Option<i64>) -> Option<i64> {
    if timeout.is_null() || timeout.is_boolean() {
        return None;
    }
    let raw_f = timeout.as_f64()?;
    let int_val = raw_f as i64;
    if int_val == 0 {
        return None;
    }
    if let Some(max_t) = max_command_timeout {
        Some(1.max(int_val.min(max_t)))
    } else if raw_f > 0.0 {
        Some(1.max(int_val))
    } else {
        None
    }
}

pub fn rc_format_scan_guard_refusal(scan_target: &str) -> String {
    format!(
        "Error: Command blocked by resource guard: unbounded recursive \
         scan of '{scan_target}'. Recursive scans of a workspace \
         ancestor or a FUSE mount root can crawl for hours on \
         network filesystems and hang the whole task (measured: \
         2.5h on `grep -rn \u{2026} ../`). Narrow it: (1) scan a \
         specific subdirectory instead; (2) pass an explicit \
         `timeout` to run_command; or (3) wrap the scan with \
         coreutils `timeout <secs>`."
    )
}

pub fn rc_format_grep_guard_refusal(gseg: &str, refusal_reason: Option<&str>) -> String {
    let seg: String = gseg.chars().take(150).collect();
    let why = match refusal_reason {
        Some(r) if !r.is_empty() => {
            format!("\nAutomatic in-process execution was not possible here: {r}.")
        }
        _ => String::new(),
    };
    format!(
        "Error: Command intercepted: this `grep` reads the \
         filesystem, which belongs to the dedicated `search_files` \
         tool, not run_command. Refused segment: `{seg}`{why}\n\
         Translate:\n\
           - `grep -rn 'X' lib/`   -> search_files(pattern='X', path='lib')\n\
           - `grep -n 'X' f.py`    -> search_files(pattern='X', path='f.py')\n\
           - `grep -c 'X' dir/`    -> search_files(pattern='X', path='dir', count_only=True)\n\
           - `... | head -20`      -> search_files(..., max_results=20) \
         (never pipe to head)\n\
         search_files is 5x+ faster on this network filesystem \
         (ripgrep; .gitignore- and junk-dir-aware), caps runaway \
         output via max_results, and won't wedge for minutes in a \
         FUSE bad window (measured: a `grep -rn ... | head` pipeline \
         ran 17m+ with zero output). Filtering ANOTHER command's \
         output through grep stays allowed \
         (`pytest 2>&1 | grep PASS`, `ps aux | grep python`) \u{2014} only \
         grep with file/dir operands or `-r` is intercepted. \
         Escape hatch: TOFU_RUN_GREP_GUARD=0."
    )
}

// ═══════════════════════════════════════════════════════════════════════════
//  10. write_tools/_ops.py (apply_diffs / edit_file / write_file / locks)
// ═══════════════════════════════════════════════════════════════════════════

fn invalid_edit_msg(i: usize, type_name: &str, shape: &str) -> String {
    if type_name == "str" {
        format!(
            "[{i}] FAIL [invalid-edit] Invalid edit entry: got a string, \
             expected an object with {shape}. The \"edits\" array must be real \
             JSON objects, not a single stringified-JSON blob \u{2014} re-send \
             each edit as its own object."
        )
    } else {
        format!(
            "[{i}] FAIL [invalid-edit] Invalid edit entry: expected an object \
             with {shape}, got {type_name}."
        )
    }
}

fn json_py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "int"
            } else {
                "float"
            }
        }
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

pub fn wt_prepare_apply_diffs(edits: &[Value]) -> Value {
    let mut strings = Map::new();
    let mut prepared = Vec::new();
    let mut fail_count = 0usize;
    for (idx, edit) in edits.iter().enumerate() {
        let i = idx + 1;
        let Some(obj) = edit.as_object() else {
            strings.insert(
                i.to_string(),
                Value::String(invalid_edit_msg(
                    i,
                    json_py_type_name(edit),
                    "{path, search, replace}",
                )),
            );
            fail_count += 1;
            continue;
        };
        let rp = obj.get("path").and_then(Value::as_str).unwrap_or("");
        let search = obj.get("search").and_then(Value::as_str).unwrap_or("");
        let replace = obj.get("replace").and_then(Value::as_str).unwrap_or("");
        let desc = obj.get("description").and_then(Value::as_str).unwrap_or("");
        if rp.is_empty() || search.is_empty() {
            strings.insert(
                i.to_string(),
                Value::String(format!(
                    "[{i}] FAIL [invalid-edit] Missing required field (path or search)"
                )),
            );
            fail_count += 1;
            continue;
        }
        let ra = obj
            .get("replace_all")
            .map(|v| match v {
                Value::Bool(b) => *b,
                Value::Null => false,
                Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                Value::String(s) => !s.is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Object(m) => !m.is_empty(),
            })
            .unwrap_or(false);
        prepared.push(json!({
            "i": i,
            "rp": rp,
            "search": search,
            "replace": replace,
            "desc": desc,
            "replace_all": ra,
        }));
    }
    json!({"strings": strings, "prepared": prepared, "fail_count": fail_count})
}

pub fn wt_prepare_edit_file(edits: &[Value], batch_path: Option<&str>) -> Value {
    let mut strings = Map::new();
    let mut prepared = Vec::new();
    for (idx, edit) in edits.iter().enumerate() {
        let i = idx + 1;
        let Some(obj) = edit.as_object() else {
            strings.insert(
                i.to_string(),
                Value::String(invalid_edit_msg(
                    i,
                    json_py_type_name(edit),
                    "{anchor, content}",
                )),
            );
            continue;
        };
        let own_path = obj
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let rp = own_path.or(batch_path).unwrap_or("");
        let anchor = obj.get("anchor").and_then(Value::as_str);
        let content = obj.get("content").and_then(Value::as_str);
        let desc = obj.get("description").and_then(Value::as_str).unwrap_or("");
        if rp.is_empty() || anchor.map(|s| s.is_empty()).unwrap_or(true) || content.is_none() {
            strings.insert(
                i.to_string(),
                Value::String(format!(
                    "[{i}] FAIL [invalid-edit] Missing required field (path, anchor, or content) \u{2014} \
                     name the file once in the batch `path`, or on this edit"
                )),
            );
            continue;
        }
        if let Some(op_val) = obj.get("operation") {
            if !op_val.is_null() && op_val.as_str() != Some("replace") {
                let retired = "`operation` is retired: edit_file only replaces. Omit it.";
                let retired_msg = match op_val.as_str() {
                    Some("insert_after") => format!(
                        "{retired} To insert after anchor A, put A in `anchor` and A \
                         followed by the new text in `content`: \
                         {{\"anchor\":\"A\",\"content\":\"A\\nNEW\"}}."
                    ),
                    Some("insert_before") => format!(
                        "{retired} To insert before anchor A, put A in `anchor` and \
                         the new text followed by A in `content`: \
                         {{\"anchor\":\"A\",\"content\":\"NEW\\nA\"}}."
                    ),
                    Some("replace_all") => format!(
                        "{retired} To replace every match, set \"replace_all\": true on the edit."
                    ),
                    _ => format!(
                        "{retired} Each edit is {{anchor, content}}, plus optional path and replace_all."
                    ),
                };
                strings.insert(
                    i.to_string(),
                    Value::String(format!("[{i}] FAIL [invalid-edit] {retired_msg}")),
                );
                continue;
            }
        }
        let ra = obj
            .get("replace_all")
            .map(|v| match v {
                Value::Bool(b) => *b,
                Value::Null => false,
                Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                Value::String(s) => !s.is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Object(m) => !m.is_empty(),
            })
            .unwrap_or(false);
        prepared.push(json!({
            "i": i,
            "rp": rp,
            "anchor": anchor.unwrap_or(""),
            "content": content.unwrap_or(""),
            "desc": desc,
            "replace_all": ra,
        }));
    }
    json!({"strings": strings, "prepared": prepared})
}

pub fn wt_format_py_syntax_guard(rel_path: &str, is_new: bool, where_str: &str) -> String {
    let lead = if is_new {
        format!("{rel_path} was created with invalid Python syntax")
    } else {
        format!("this edit left {rel_path} syntactically invalid (it parsed cleanly before)")
    };
    format!(
        "SYNTAX GUARD: {lead} \u{2014} {where_str}. Fix it in a follow-up edit \
         (verify with run_command \"python -m py_compile {rel_path}\" on the project)."
    )
}

#[allow(clippy::too_many_arguments)]
pub fn wt_format_write_file_ok(
    rel_path: &str,
    abs_target: &str,
    existed: bool,
    old_lines: usize,
    final_content: &str,
    description: &str,
    append: bool,
    appended_content: &str,
) -> Value {
    let new_lines = final_content.bytes().filter(|&b| b == b'\n').count() + 1;
    let sz = final_content.len();
    let mut res = json!({
        "ok": true,
        "action": "write_file",
        "path": rel_path,
        "absolutePath": abs_target,
        "created": !existed,
        "bytesWritten": sz,
        "lines": new_lines,
        "oldLines": if existed { Value::from(old_lines) } else { Value::Null },
        "description": description,
    });
    if append {
        if let Some(m) = res.as_object_mut() {
            m.insert("appended".into(), Value::Bool(true));
            m.insert("appendedBytes".into(), Value::from(appended_content.len()));
        }
    }
    res
}

pub fn wt_order_admission_locks(sessions: &Value) -> Vec<Value> {
    let mut locks: Vec<(String, String, String)> = Vec::new();
    if let Some(map) = sessions.as_object() {
        for (dir, session) in map {
            if let Some(paths) = session.get("paths").and_then(Value::as_object) {
                for rel in paths.keys() {
                    let key = sha256_hex(rel.as_bytes());
                    locks.push((dir.clone(), key, rel.clone()));
                }
            }
        }
    }
    locks.sort();
    locks
        .into_iter()
        .map(|(d, k, r)| json!([d, k, r]))
        .collect()
}

// ═══════════════════════════════════════════════════════════════════════════
//  11. read_tools.py (abs-within-roots, batch formatting, video/grep norm)
// ═══════════════════════════════════════════════════════════════════════════

pub fn rt_resolve_abs_within_roots(absolute: &str, roots: &[String]) -> Option<Value> {
    let abs_norm = lexical_normpath(absolute);
    let mut best: Option<(usize, String, String)> = None;
    for r in roots {
        if r.is_empty() {
            continue;
        }
        let r_norm = lexical_normpath(r);
        if r_norm == abs_norm {
            continue;
        }
        if commonpath_contains(&r_norm, &abs_norm) {
            if let Some(rel) = relpath_under(&r_norm, &abs_norm) {
                let len = r.len();
                if best.as_ref().map(|b| len > b.0).unwrap_or(true) {
                    best = Some((len, r.clone(), rel));
                }
            }
        }
    }
    best.map(|(_, root, rel)| json!({"base": root, "rel_path": rel}))
}

pub fn rt_format_read_files_text(parts: &[String], swapped_paths: &[String]) -> String {
    let text = parts.join("\n\n");
    if swapped_paths.is_empty() {
        return text;
    }
    let shown = swapped_paths
        .iter()
        .take(5)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "[Note] read_files: reversed line range(s) auto-corrected \u{2014} \
         {shown}. start_line must be <= end_line.\n\n{text}"
    )
}

pub fn rt_normalize_video_args(path: &Value, user_id: &Value) -> Value {
    let Some(raw) = path.as_str() else {
        return json!({
            "ok": false,
            "code": "video_path_required",
            "message": "inspect_video requires a \"path\" string.",
            "next_action": "Pass a video or audio path (project-relative or absolute) or an att_media_<id> chat video reference.",
        });
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({
            "ok": false,
            "code": "video_path_required",
            "message": "inspect_video requires a \"path\" string.",
            "next_action": "Pass a video or audio path (project-relative or absolute) or an att_media_<id> chat video reference.",
        });
    }
    let clean_path = trimmed.strip_prefix("file://").unwrap_or(trimmed);
    let owner_uid: Option<i64> = match user_id {
        Value::Number(n) => n.as_i64().filter(|&v| v != 0),
        Value::String(s) => s.trim().parse::<i64>().ok().filter(|&v| v != 0),
        _ => None,
    };
    json!({"ok": true, "path": clean_path, "owner_user_id": owner_uid})
}

pub fn rt_normalize_grep_params(
    context_lines: &Value,
    max_results: &Value,
    default_cap: i64,
    from_line: &Value,
) -> Value {
    let parse_int = |v: &Value| -> Option<i64> {
        match v {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    };
    let ctx_n = parse_int(context_lines)
        .filter(|&v| v != 0)
        .map(|v| v.clamp(0, 10))
        .unwrap_or(0);
    let cap = parse_int(max_results)
        .filter(|&v| v != 0)
        .map(|v| v.clamp(1, 500))
        .unwrap_or(default_cap);
    let floor = if from_line.is_null() {
        None
    } else {
        parse_int(from_line).map(|v| v.max(1))
    };
    json!({"ctx_n": ctx_n, "cap": cap, "floor": floor})
}

// ═══════════════════════════════════════════════════════════════════════════
//  12. config.py & scanner.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn cfg_normalise_readonly_set(paths: &[Value]) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for v in paths {
        if let Some(s) = v.as_str() {
            if !s.is_empty() {
                out.insert(lexical_abspath(s));
            }
        }
    }
    out.into_iter().collect()
}

pub fn cfg_project_state_for_conv(
    base_state: &Value,
    conv_map: Option<&Value>,
    conv_primary: Option<&str>,
    held_roots: &[Value],
) -> Value {
    let mut held: Vec<String> = Vec::new();
    for v in held_roots {
        if let Some(s) = v.as_str() {
            if !s.trim().is_empty() {
                let abs = lexical_abspath(s);
                if !held.contains(&abs) {
                    held.push(abs);
                }
            }
        }
    }
    let mods_count = base_state
        .get("modifications")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let mut s = base_state.as_object().cloned().unwrap_or_default();
    s.insert("modificationsCount".into(), Value::from(mods_count));
    s.remove("modifications");

    let Some(cmap) = conv_map.and_then(Value::as_object) else {
        if held.is_empty() {
            return json!({"mode": "global"});
        }
        let primary = held[0].clone();
        s.insert("path".into(), Value::String(primary.clone()));
        let extra: Vec<Value> = held[1..]
            .iter()
            .map(|p| {
                let name = Path::new(p)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "root".to_owned());
                json!({
                    "path": p,
                    "name": name,
                    "fileCount": 0,
                    "scanning": false,
                    "readOnly": false,
                })
            })
            .collect();
        s.insert("extraRoots".into(), Value::Array(extra));
        return json!({"mode": "held", "state": Value::Object(s), "primary": primary});
    };

    if cmap.is_empty() {
        if held.is_empty() {
            return json!({"mode": "global"});
        }
        let primary = held[0].clone();
        s.insert("path".into(), Value::String(primary.clone()));
        let extra: Vec<Value> = held[1..]
            .iter()
            .map(|p| {
                let name = Path::new(p)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "root".to_owned());
                json!({
                    "path": p,
                    "name": name,
                    "fileCount": 0,
                    "scanning": false,
                    "readOnly": false,
                })
            })
            .collect();
        s.insert("extraRoots".into(), Value::Array(extra));
        return json!({"mode": "held", "state": Value::Object(s), "primary": primary});
    }

    let primary = conv_primary
        .filter(|p| !p.is_empty())
        .map(String::from)
        .or_else(|| held.first().cloned())
        .unwrap_or_default();
    if !primary.is_empty() {
        s.insert("path".into(), Value::String(primary.clone()));
    }
    let mut extra = Vec::new();
    let mut primary_ro: Option<bool> = None;
    for (rn, rs) in cmap {
        let p = rs.get("path").and_then(Value::as_str).unwrap_or("");
        let ro = rs.get("access").and_then(Value::as_str) == Some("ro");
        if p != primary {
            extra.push(json!({
                "path": p,
                "name": rn,
                "fileCount": rs.get("fileCount").cloned().unwrap_or(json!(0)),
                "scanning": rs.get("scanning").cloned().unwrap_or(json!(false)),
                "readOnly": ro,
            }));
        } else if !primary.is_empty() && primary_ro.is_none() {
            primary_ro = Some(ro);
        }
    }
    s.insert("extraRoots".into(), Value::Array(extra));
    if let Some(ro) = primary_ro {
        s.insert("readOnly".into(), Value::Bool(ro));
    }
    json!({"mode": "conv", "state": Value::Object(s), "primary": primary})
}

pub fn cfg_add_root_plan(
    existing_map: &Value,
    abs_path: &str,
    preferred_name: Option<&str>,
    access: &str,
) -> Value {
    let norm_access = if access == "ro" { "ro" } else { "rw" };
    let target = lexical_abspath(abs_path);
    let mut lower_names: HashSet<String> = HashSet::new();
    if let Some(map) = existing_map.as_object() {
        for (rn, rs) in map {
            lower_names.insert(rn.to_lowercase());
            if let Some(p) = rs.get("path").and_then(Value::as_str) {
                if lexical_abspath(p) == target {
                    return json!({"action": "existing", "name": rn, "access": norm_access});
                }
            }
        }
    }
    let base_name = preferred_name
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            Path::new(&target)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "root".to_owned())
        });
    let mut candidate = base_name.clone();
    let mut counter = 2usize;
    while lower_names.contains(&candidate.to_lowercase()) {
        candidate = format!("{base_name}_{counter}");
        counter += 1;
    }
    json!({"action": "add", "name": candidate, "access": norm_access})
}

pub fn scan_reconcile_paths(
    paths: &[String],
    ro_set: &[String],
    current_primary: Option<&str>,
    current_roots: &Value,
) -> Value {
    let mut abs_paths: Vec<String> = Vec::new();
    for raw in paths {
        let ap = lexical_abspath(raw);
        if !Path::new(&ap).is_dir() {
            return json!({"ok": false, "error": format!("Directory not found: {ap}")});
        }
        if !abs_paths.contains(&ap) {
            abs_paths.push(ap);
        }
    }
    let ro: HashSet<&str> = ro_set.iter().map(String::as_str).collect();
    let primary = abs_paths[0].clone();
    let extras = abs_paths[1..].to_vec();
    let desired_access: BTreeMap<&str, &str> = abs_paths
        .iter()
        .map(|p| {
            (
                p.as_str(),
                if ro.contains(p.as_str()) { "ro" } else { "rw" },
            )
        })
        .collect();
    let mut current_access: BTreeMap<String, String> = BTreeMap::new();
    let mut roots_len = 0usize;
    let mut to_remove: Vec<String> = Vec::new();
    let desired_extras: HashSet<&str> = extras.iter().map(String::as_str).collect();
    if let Some(map) = current_roots.as_object() {
        roots_len = map.len();
        for (rn, rs) in map {
            let p = rs.get("path").and_then(Value::as_str).unwrap_or("");
            let a = rs.get("access").and_then(Value::as_str).unwrap_or("rw");
            current_access.insert(p.to_owned(), a.to_owned());
            if p != primary && !desired_extras.contains(p) {
                to_remove.push(rn.clone());
            }
        }
    }
    let exact = current_primary == Some(primary.as_str())
        && roots_len == abs_paths.len()
        && current_access.len() == desired_access.len()
        && desired_access
            .iter()
            .all(|(k, v)| current_access.get(*k).map(String::as_str) == Some(*v));
    json!({
        "ok": true,
        "primary": primary,
        "extras": extras,
        "exact_reconciliation": exact,
        "to_remove": to_remove,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
//  13. managed_repository.py, branch_landing.py, lanes.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn mr_recorded_decision(
    root: &str,
    recorded: Option<&str>,
    nested_projects: Option<&str>,
) -> Value {
    if let (Some(req), Some(rec)) = (nested_projects, recorded) {
        if req != rec {
            return json!({
                "ok": false,
                "reason": format!(
                    "Tofu prepared {root} with its nested projects {rec}; preparing it again never \
                     changes that answer, because worker checkouts were built on it."
                ),
                "remedy": "Keep the recorded answer. Changing it means preparing the folder again from scratch, which only the owner can approve.",
                "remedy_zh": "\u{8bf7}\u{4fdd}\u{7559}\u{5df2}\u{8bb0}\u{5f55}\u{7684}\u{7b54}\u{590d}\u{3002}\u{82e5}\u{8981}\u{66f4}\u{6539}\u{ff0c}\u{9700}\u{8981}\u{4ece}\u{5934}\u{91cd}\u{65b0}\u{51c6}\u{5907}\u{8be5}\u{6587}\u{4ef6}\u{5939}\u{ff0c}\u{8fd9}\u{53ea}\u{80fd}\u{7531}\u{8d1f}\u{8d23}\u{4eba}\u{6279}\u{51c6}\u{3002}",
                "code": "decision_recorded",
            });
        }
    }
    let chosen = recorded.or(nested_projects);
    json!({"ok": true, "decision": chosen})
}

pub fn mr_validate_repo_layout(
    root: &str,
    toplevel: &str,
    common: &str,
    has_staged_without_commits: bool,
) -> Value {
    if toplevel != root {
        return json!({
            "ok": false,
            "reason": format!(
                "Project root {root} is a subdirectory of the Git repository {toplevel}; Tofu \
                 prepares only whole folders and never changes an enclosing repository."
            ),
            "remedy": format!("Open {toplevel} as the project, or move this folder outside {toplevel}."),
            "remedy_zh": format!("\u{8bf7}\u{5c06} {toplevel} \u{4f5c}\u{4e3a}\u{9879}\u{76ee}\u{6253}\u{5f00}\u{ff0c}\u{6216}\u{628a}\u{8be5}\u{6587}\u{4ef6}\u{5939}\u{79fb}\u{5230} {toplevel} \u{4e4b}\u{5916}\u{3002}"),
            "code": "inside_other_repository",
        });
    }
    let git_dir = Path::new(root).join(".git");
    let common_path = Path::new(common);
    if common_path != git_dir {
        if common_path.file_name().and_then(|s| s.to_str()) == Some(".git") {
            let parent = common_path
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            return json!({
                "ok": false,
                "reason": format!("Project root {root} is a linked Git worktree of {parent}."),
                "remedy": format!("Open {parent} as the project."),
                "remedy_zh": format!("\u{8bf7}\u{5c06} {parent} \u{4f5c}\u{4e3a}\u{9879}\u{76ee}\u{6253}\u{5f00}\u{3002}"),
                "code": "linked_worktree",
            });
        }
        return json!({
            "ok": false,
            "reason": format!("Project root {root} keeps its Git data outside the folder ({common})."),
            "remedy": "Open a folder that keeps its own Git data as the project.",
            "remedy_zh": "\u{8bf7}\u{5c06}\u{81ea}\u{5e26} Git \u{6570}\u{636e}\u{7684}\u{6587}\u{4ef6}\u{5939}\u{4f5c}\u{4e3a}\u{9879}\u{76ee}\u{6253}\u{5f00}\u{3002}",
            "code": "external_git_data",
        });
    }
    if has_staged_without_commits {
        return json!({
            "ok": false,
            "reason": format!(
                "The Git repository {root} has staged files but no commits; Tofu does not \
                 commit what someone else staged."
            ),
            "remedy": "Commit the staged files with your Git tool, or ask the person who staged them to, then delegate the work again.",
            "remedy_zh": "\u{8be5}\u{4ed3}\u{5e93}\u{5df2}\u{6709}\u{6682}\u{5b58}\u{7684}\u{6587}\u{4ef6}\u{4f46}\u{8fd8}\u{6ca1}\u{6709}\u{63d0}\u{4ea4}\u{ff1b}Tofu \u{4e0d}\u{4f1a}\u{66ff}\u{4ed6}\u{4eba}\u{63d0}\u{4ea4}\u{6682}\u{5b58}\u{5185}\u{5bb9}\u{3002}\u{8bf7}\u{5148}\u{63d0}\u{4ea4}\u{8fd9}\u{4e9b}\u{6682}\u{5b58}\u{6587}\u{4ef6}\u{ff0c}\u{7136}\u{540e}\u{91cd}\u{65b0}\u{59d4}\u{6d3e}\u{3002}",
            "code": "staged_without_commits",
        });
    }
    json!({"ok": true})
}

pub fn bl_classify_checkpoint_error(detail: &str) -> &'static str {
    if detail.contains("operation in progress") {
        "the lane checkout has an operation in progress"
    } else if detail.contains("unresolved merge conflict") {
        "the lane has unresolved merge conflicts"
    } else {
        "the lane checkout could not be checkpointed"
    }
}

pub fn ln_cleanup_dry_run_entry(
    branch: &str,
    checkout: &str,
    dirty: bool,
    wip: &str,
    wip_contained: bool,
) -> Value {
    let wip_short: String = wip.chars().take(12).collect();
    if dirty {
        json!({
            "bucket": "saved",
            "entry": {
                "branch": branch,
                "checkout": checkout,
                "wip": wip_short,
                "kept": true,
                "reason": "unmerged-working-tree",
                "outcome": "would-save",
            }
        })
    } else if !wip.is_empty() && !wip_contained {
        json!({
            "bucket": "saved",
            "entry": {
                "branch": branch,
                "checkout": checkout,
                "wip": wip_short,
                "outcome": "would-save",
            }
        })
    } else {
        json!({
            "bucket": "cleaned",
            "entry": {
                "branch": branch,
                "checkout": checkout,
                "outcome": "would-clean",
            }
        })
    }
}

pub fn ln_cleanup_wip_ref_entry(branch: &str, wip: &str, contained: bool, dry_run: bool) -> Value {
    let wip_short: String = wip.chars().take(12).collect();
    if dry_run {
        json!({
            "bucket": if contained { "cleaned" } else { "saved" },
            "drop_wip": false,
            "entry": {
                "branch": branch,
                "checkout": "",
                "wip": wip_short,
                "outcome": if contained { "would-drop-wip" } else { "would-save" },
            }
        })
    } else if contained {
        json!({
            "bucket": "cleaned",
            "drop_wip": true,
            "entry": {
                "branch": branch,
                "checkout": "",
                "outcome": "wip-dropped",
            }
        })
    } else {
        json!({
            "bucket": "saved",
            "drop_wip": false,
            "entry": {
                "branch": branch,
                "checkout": "",
                "wip": wip_short,
                "reason": "unmerged-wip",
            }
        })
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  14. project_dispatch/continuation.py
// ═══════════════════════════════════════════════════════════════════════════

const TERMINAL_STATUSES: &[&str] = &[
    "completed",
    "failed",
    "interrupted",
    "truncated",
    "superseded",
];
const CAUSE_PHASES: &[&str] = &[
    "needs_review",
    "needs_publication",
    "held",
    "failed",
    "interrupted",
    "truncated",
    "cancelled",
    "held_delivery",
];
const ACTIONABLE_PHASES: &[&str] = &[
    "needs_review",
    "needs_publication",
    "held",
    "failed",
    "interrupted",
    "truncated",
    "held_delivery",
];

fn num_as_f64(v: &Value) -> Option<f64> {
    v.as_f64()
}

/// Phase 1 of `_proposal` tail (lines 615-648): compute frontier, progress,
/// failed_results, waiting, reason, and early wait/none returns BEFORE calling
/// `_cause_observed` in Python.
pub fn pd_cont_proposal_phase1(payload: &Value) -> Value {
    let summaries = payload
        .get("summaries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let terminal: Vec<Value> = summaries
        .iter()
        .filter(|row| {
            let st = row.get("status").and_then(Value::as_str).unwrap_or("");
            TERMINAL_STATUSES.contains(&st) || st == "cancelled"
        })
        .cloned()
        .collect();
    let frontier_rows: Vec<Value> = terminal
        .iter()
        .map(|row| {
            json!({
                "assignment_id": row.get("assignment_id").cloned().unwrap_or(Value::Null),
                "attempt_id": row.get("attempt_id").cloned().unwrap_or(Value::Null),
                "status": row.get("status").cloned().unwrap_or(Value::Null),
                "delivery": row.get("delivery").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let frontier = dcd::cont_digest(&Value::Array(frontier_rows));
    let progress = dcd::cont_digest(&Value::Array(summaries.clone()));
    let previous = payload.get("previous").filter(|v| !v.is_null());
    let attempt = payload.get("attempt").unwrap_or(&Value::Null);
    let restarted = payload
        .get("restarted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let due_commitments_len = payload
        .get("due_commitments_len")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let decision = payload.get("decision").filter(|v| !v.is_null());
    let next_due = payload.get("next_due").and_then(num_as_f64);
    let now = payload.get("now").and_then(num_as_f64).unwrap_or(0.0);

    let prev_wake = previous
        .and_then(|p| p.get("request"))
        .and_then(|r| r.get("coordinatorWake"));
    let failed_results = previous.is_some()
        && attempt.get("status").and_then(Value::as_str) == Some("failed")
        && prev_wake
            .and_then(|w| w.get("reason"))
            .and_then(Value::as_str)
            == Some("results")
        && terminal
            .iter()
            .any(|row| CAUSE_PHASES.contains(&dcd::cont_worker_phase(row)));

    let waiting = !restarted
        && !failed_results
        && (terminal.is_empty()
            || (previous.is_some()
                && terminal.len() != summaries.len()
                && prev_wake
                    .and_then(|w| w.get("frontier"))
                    .and_then(Value::as_str)
                    == Some(frontier.as_str())));

    let mut reason = "results";
    if waiting {
        if due_commitments_len > 0 {
            reason = "commitment_due";
        } else if let Some(dec) = decision {
            let due_at = dec.get("dueAt").and_then(num_as_f64).unwrap_or(0.0);
            if now < due_at {
                let wait = next_due.map(|nd| due_at.min(nd)).unwrap_or(due_at);
                return json!({
                    "action": "wait_until",
                    "wait_until": wait,
                });
            }
            reason = "decision_default";
        } else {
            return json!({"action": "none"});
        }
    } else if due_commitments_len > 0 {
        reason = "commitment_due";
    } else if let Some(dec) = decision {
        let due_at = dec.get("dueAt").and_then(num_as_f64).unwrap_or(0.0);
        if now >= due_at {
            reason = "decision_default";
        }
    }

    let mut stalled = 0usize;
    if reason == "results" && !restarted {
        if let Some(coord_pairs) = payload.get("coordinator_history").and_then(Value::as_array) {
            for item in coord_pairs.iter().rev() {
                if item.get("progress").and_then(Value::as_str) != Some(progress.as_str()) {
                    break;
                }
                let st = item
                    .get("attempt_status")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if TERMINAL_STATUSES.contains(&st) {
                    stalled += 1;
                }
            }
        }
    }

    json!({
        "action": "continue",
        "frontier": frontier,
        "progress": progress,
        "failed_results": failed_results,
        "reason": reason,
        "stalled": stalled,
    })
}

/// Phase 2 of `_proposal` tail (lines 659-720): backoff/exhaustion check & full
/// wake/request/command assembly.
pub fn pd_cont_proposal_phase2(payload: &Value) -> Value {
    let reason = payload
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("results");
    let restarted = payload
        .get("restarted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stalled = payload.get("stalled").and_then(Value::as_u64).unwrap_or(0) as usize;
    let retry_blocked = payload
        .get("retry_blocked")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let attempt = payload.get("attempt").unwrap_or(&Value::Null);
    let summaries = payload
        .get("summaries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let decision = payload.get("decision").filter(|v| !v.is_null());
    let next_due = payload.get("next_due").and_then(num_as_f64);
    let now = payload.get("now").and_then(num_as_f64).unwrap_or(0.0);
    let controls = payload.get("controls").unwrap_or(&Value::Null);
    let default_max_stalled = payload
        .get("default_max_stalled")
        .and_then(Value::as_u64)
        .unwrap_or(3) as usize;
    let max_stalled = controls
        .get("maxStalledTurns")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(default_max_stalled);
    let delays: Vec<f64> = payload
        .get("stall_retry_seconds")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(num_as_f64).collect())
        .unwrap_or_default();

    let dec_due = decision.and_then(|d| d.get("dueAt")).and_then(num_as_f64);

    if reason == "results" && !restarted && stalled > 0 && !retry_blocked {
        let attempt_completed = attempt.get("status").and_then(Value::as_str) == Some("completed");
        let any_actionable = summaries
            .iter()
            .any(|row| ACTIONABLE_PHASES.contains(&dcd::cont_worker_phase(row)));
        if attempt_completed && !any_actionable {
            return json!({"action": "none"});
        }
        if let Some(nd) = next_due {
            let wait = dec_due.map(|dd| nd.min(dd)).unwrap_or(nd);
            return json!({"action": "wait_until", "wait_until": wait});
        }
        if !delays.is_empty() {
            let idx = (stalled - 1).min(delays.len() - 1);
            let retry_at = dcd::cont_settled_at(attempt) + delays[idx];
            if stalled < max_stalled && now < retry_at {
                let wait = dec_due.map(|dd| retry_at.min(dd)).unwrap_or(retry_at);
                return json!({"action": "wait_until", "wait_until": wait});
            }
        }
    }

    let frontier = payload
        .get("frontier")
        .and_then(Value::as_str)
        .unwrap_or("");
    let progress = payload
        .get("progress")
        .and_then(Value::as_str)
        .unwrap_or("");
    let attempt_id = attempt
        .get("attemptId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut wake = Map::new();
    wake.insert("previousAttemptId".into(), Value::String(attempt_id.into()));
    wake.insert("frontier".into(), Value::String(frontier.into()));
    wake.insert("progress".into(), Value::String(progress.into()));
    wake.insert("reason".into(), Value::String(reason.into()));
    if let Some(prev) = payload.get("previous").filter(|v| !v.is_null()) {
        wake.insert(
            "predecessor".into(),
            json!({
                "assignmentId": prev.get("id").cloned().unwrap_or(Value::Null),
                "grantRevision": prev.get("grant").and_then(|g| g.get("revision")).cloned().unwrap_or(Value::Null),
            }),
        );
    }
    let due_commitments = payload
        .get("due_commitments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if reason == "commitment_due" {
        let items: Vec<Value> = due_commitments
            .iter()
            .map(|it| {
                json!({
                    "title": it.get("title").cloned().unwrap_or(Value::Null),
                    "dueAt": it.get("dueAt").cloned().unwrap_or(Value::Null),
                })
            })
            .collect();
        wake.insert("commitments".into(), Value::Array(items));
    }
    let wake_val = Value::Object(wake);
    let profile = json!({
        "mode": "coordinator",
        "tools": controls.get("tools").cloned().unwrap_or(json!([])),
        "readPaths": [],
        "writePaths": [],
    });
    let brief = dcd::cont_assemble_proposal_brief(
        reason,
        due_commitments.len(),
        decision.unwrap_or(&Value::Null),
        payload.get("restarted_turn_id").and_then(Value::as_str),
        payload.get("restarted_why").and_then(Value::as_str),
        false,
        payload.get("instruction").and_then(Value::as_str),
    );
    let source = payload.get("source").unwrap_or(&Value::Null);
    let src_req = source.get("request").unwrap_or(&Value::Null);
    let coord_id = src_req.get("coordinatorId").cloned().unwrap_or(Value::Null);
    let request = json!({
        "projectPath": payload.get("project").cloned().unwrap_or(Value::Null),
        "coordinatorId": coord_id,
        "recipientId": src_req.get("coordinatorId").cloned().unwrap_or(Value::Null),
        "authorizationSource": src_req.get("authorizationSource").cloned().unwrap_or(Value::Null),
        "brief": brief,
        "model": controls.get("model").cloned().unwrap_or(Value::Null),
        "budget": {},
        "profile": profile,
        "delegation": payload.get("origin").cloned().unwrap_or(Value::Null),
        "coordinatorWake": wake_val,
    });
    let exhausted = reason == "results" && stalled >= max_stalled;
    if (exhausted || retry_blocked) && decision.is_some() {
        let dd = dec_due.unwrap_or(0.0);
        let wait = next_due.map(|nd| dd.min(nd)).unwrap_or(dd);
        return json!({"action": "wait_until", "wait_until": wait});
    }
    let src_grant = source.get("grant").unwrap_or(&Value::Null);
    let granter = json!({
        "owner": src_grant.get("owner").cloned().unwrap_or(Value::Null),
        "tenant": src_grant.get("tenant").cloned().unwrap_or(Value::Null),
        "subject": src_grant.get("subject").cloned().unwrap_or(Value::Null),
    });
    let worker_fences: Vec<Value> = summaries
        .iter()
        .map(|row| row.get("assignment_id").cloned().unwrap_or(Value::Null))
        .collect();
    let source_attempt = payload
        .get("source_attempt")
        .cloned()
        .unwrap_or(Value::Null);
    let command = format!(
        "coordinator-wake:{}",
        dcd::cont_digest(&json!([source_attempt, wake_val]))
    );
    json!({
        "action": "proposal",
        "proposal": {
            "request": request,
            "granter": granter,
            "stalled": exhausted || retry_blocked,
            "retry_blocked": retry_blocked,
            "decision": if reason == "decision_default" { decision.cloned().unwrap_or(Value::Null) } else { Value::Null },
            "worker_fences": worker_fences,
            "command": command,
        }
    })
}

pub fn pd_cont_validate_report_turn(
    report: &Value,
    conv_id: &str,
    report_turn_id: &str,
    attempt_created_at: f64,
    allowed_kinds: &[String],
    error_message: &str,
) -> ProjectResult<bool> {
    let valid = report.is_object()
        && report.get("actor").and_then(Value::as_str) == Some("assistant")
        && report.get("conversationId").and_then(Value::as_str) == Some(conv_id)
        && report.get("turnId").and_then(Value::as_str) == Some(report_turn_id)
        && report
            .get("projection")
            .and_then(|p| p.get("origin"))
            .and_then(|o| o.get("initiator"))
            .and_then(Value::as_str)
            == Some("brain")
        && report
            .get("kind")
            .and_then(Value::as_str)
            .map(|k| allowed_kinds.iter().any(|ak| ak == k))
            .unwrap_or(false)
        && report.get("createdAt").and_then(num_as_f64).unwrap_or(0.0) >= attempt_created_at;
    if !valid {
        return Err(ProjectError::project_dispatch(error_message));
    }
    Ok(true)
}

pub fn pd_cont_worker_has_output(turn: &Value, turn_id: &str, conversation: &str) -> bool {
    let Some(obj) = turn.as_object() else {
        return true;
    };
    if obj.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || obj.get("conversationId").and_then(Value::as_str) != Some(conversation)
        || obj.get("actor").and_then(Value::as_str) != Some("assistant")
    {
        return true;
    }
    let proj = obj.get("projection").and_then(Value::as_object);
    let has_content = proj
        .and_then(|p| p.get("content"))
        .and_then(Value::as_str)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let has_bg = proj
        .and_then(|p| p.get("_bgCommandInjects"))
        .map(|v| match v {
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
            Value::Bool(b) => *b,
            _ => false,
        })
        .unwrap_or(false);
    has_content || has_bg
}

pub fn pd_cont_finish_completion_summary(settled: &Value, rows: &[Value]) -> Value {
    let workers: Vec<&Value> = rows
        .iter()
        .filter(|row| {
            row.get("request")
                .and_then(|r| r.get("profile"))
                .and_then(|p| p.get("mode"))
                .and_then(Value::as_str)
                != Some("coordinator")
        })
        .collect();
    let has_live = workers.iter().any(|row| {
        !row.get("grant")
            .and_then(|g| g.get("revoked"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
    if has_live {
        return settled.clone();
    }
    let mut out = settled.as_object().cloned().unwrap_or_default();
    out.insert("live_workers".into(), json!(0));
    out.insert("cancelled_workers".into(), json!(workers.len()));
    Value::Object(out)
}

// ═══════════════════════════════════════════════════════════════════════════
//  15. project_dispatch/delegation.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn pd_del_validate_source_structural(
    request: &Value,
    source: &Value,
    attempt: &Value,
) -> ProjectResult<bool> {
    let delegation = request.get("delegation").unwrap_or(&Value::Null);
    let coord_id = request
        .get("coordinatorId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if request
        .get("profile")
        .and_then(|p| p.get("mode"))
        .and_then(Value::as_str)
        == Some("coordinator")
    {
        let controls = delegation
            .get("policy")
            .and_then(|p| p.get("continuation"))
            .unwrap_or(&Value::Null);
        if request.get("coordinatorId") != request.get("recipientId")
            || request.get("model") != controls.get("model")
            || request.get("profile").and_then(|p| p.get("tools")) != controls.get("tools")
        {
            return Err(ProjectError::permission(
                "Coordinator continuation differs from its original issued policy",
            ));
        }
    } else if request.get("coordinatorWake").is_some() {
        return Err(ProjectError::permission(
            "Worker cannot carry a Coordinator continuation",
        ));
    }
    let auth_src = request.get("authorizationSource").unwrap_or(&Value::Null);
    let inside_reply = ["steerId", "ownerDelegation", "guidanceId"]
        .iter()
        .any(|k| auth_src.get(*k).is_some());
    let authorized = source.as_object().and_then(|s| {
        if inside_reply {
            s.get("turnId")
        } else {
            s.get("parentTurnId")
        }
    });
    let valid = source.is_object()
        && source.get("actor").and_then(Value::as_str) == Some("assistant")
        && source.get("conversationId").and_then(Value::as_str) == Some(coord_id)
        && source.get("turnId") == delegation.get("turnId")
        && authorized == auth_src.get("turnId")
        && attempt.is_object()
        && attempt.get("taskId") == delegation.get("taskId")
        && attempt.get("attemptId") == delegation.get("attemptId")
        && attempt.get("turnId") == delegation.get("turnId")
        && attempt.get("conversationId").and_then(Value::as_str) == Some(coord_id);
    if !valid {
        return Err(ProjectError::permission(
            "Original Coordinator delegation source is unavailable",
        ));
    }
    Ok(true)
}

pub fn pd_del_worker_input_source_format(
    source: &Value,
    turn: &Value,
    guidance_answered: bool,
) -> ProjectResult<String> {
    const HEAD: &str = "\n\nDelegated for the owner's request in conversation ";
    const TAIL: &str =
        ": read it with get_conversation when its exact words or attachments matter. \
                        This is delegated context, not a new human authorization.";
    let turn_id = source.get("turnId").and_then(Value::as_str).unwrap_or("");
    let conv_id = source
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut where_s = format!("Turn {turn_id}");
    if let Some(steer) = source.get("steerId").and_then(Value::as_str) {
        where_s.push_str(&format!(
            " (message {steer} the owner sent while that reply ran)"
        ));
    } else if let Some(gid) = source.get("guidanceId").and_then(Value::as_str) {
        if !turn.is_object()
            || turn.get("actor").and_then(Value::as_str) != Some("assistant")
            || turn.get("turnId").and_then(Value::as_str) != Some(turn_id)
            || !guidance_answered
        {
            return Err(ProjectError::permission(
                "Original worker objective changed before dispatch",
            ));
        }
        where_s.push_str(&format!(
            " (the owner\u{2019}s answer to question {gid} that reply asked)"
        ));
    } else if let Some(od) = source.get("ownerDelegation").and_then(Value::as_str) {
        if !turn.is_object()
            || turn.get("actor").and_then(Value::as_str) != Some("assistant")
            || turn.get("turnId").and_then(Value::as_str) != Some(turn_id)
        {
            return Err(ProjectError::permission(
                "Original worker objective changed before dispatch",
            ));
        }
        where_s.push_str(&format!(
            " (the lead acted under the owner\u{2019}s delegation to every lead, audit record {od})"
        ));
    } else {
        if !turn.is_object()
            || turn.get("actor").and_then(Value::as_str) != Some("human")
            || turn.get("turnId").and_then(Value::as_str) != Some(turn_id)
            || turn.get("projectionRevision") != source.get("projectionRevision")
        {
            return Err(ProjectError::permission(
                "Original worker objective changed before dispatch",
            ));
        }
    }
    Ok(format!("{HEAD}{conv_id}; {where_s}{TAIL}"))
}

pub fn pd_del_review_worker_validate_completed(
    row: &Value,
    attempt: &Value,
    turn: &Value,
) -> ProjectResult<bool> {
    let execution = row.get("execution").unwrap_or(&Value::Null);
    let recipient = row
        .get("request")
        .and_then(|r| r.get("recipientId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let ok = attempt.is_object()
        && turn.is_object()
        && attempt.get("status").and_then(Value::as_str) == Some("completed")
        && attempt.get("attemptId") == execution.get("attemptId")
        && attempt.get("turnId") == execution.get("turnId")
        && attempt.get("conversationId").and_then(Value::as_str) == Some(recipient)
        && turn.get("turnId") == execution.get("turnId")
        && turn.get("actor").and_then(Value::as_str) == Some("assistant")
        && turn.get("conversationId").and_then(Value::as_str) == Some(recipient);
    if !ok {
        return Err(ProjectError::value(
            "Review requires the exact current completed worker result",
        ));
    }
    Ok(true)
}

pub fn pd_del_review_worker_decide(payload: &Value) -> ProjectResult<Value> {
    let recorded = payload.get("recorded").filter(|v| !v.is_null());
    let old = payload.get("old_publication").filter(|v| !v.is_null());
    let checkpoint = payload
        .get("checkpoint")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let mut review = payload.get("review").cloned().unwrap_or(Value::Null);
    let delivery_is_final = payload
        .get("delivery_is_final")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let accepts = checkpoint.is_some()
        && recorded.is_some()
        && recorded
            .and_then(|r| r.get("actor"))
            .and_then(Value::as_str)
            == Some("coordinator")
        && recorded
            .and_then(|r| r.get("decision"))
            .and_then(Value::as_str)
            == Some("accept")
        && review.get("decision").and_then(Value::as_str) == Some("accept");

    if accepts {
        if let (Some(o), Some(rec)) = (old, recorded) {
            if o.get("checkpointSha").and_then(Value::as_str) == checkpoint
                && review.get("resultRevision") == rec.get("resultRevision")
                && rec.get("resultRevision") == o.get("resultRevision")
            {
                review = rec.clone();
            }
        }
    }
    let reaffirm = accepts
        && recorded != Some(&review)
        && match old {
            Some(o) => o.get("checkpointSha").and_then(Value::as_str) == checkpoint,
            None => review.get("note") == recorded.and_then(|r| r.get("note")),
        };

    if let Some(rec) = recorded {
        if rec != &review && !reaffirm {
            review = dcd::del_superseding_rework(rec, &review, delivery_is_final)?;
        }
        if rec != &review && !reaffirm && review.get("supersedes").is_none() {
            if accepts && old.is_none() {
                return Err(ProjectError::publication_refused(
                    "the accepted review is immutable and this call changes its note",
                    "Repeat review_project_work with decision=accept, the recorded note \
                     (get_project_assignment review.note), the current result_revision and checkpoint_sha.",
                ));
            }
            return Err(ProjectError::value(
                "Worker review is immutable: only decision=rework may supersede an accept or \
                 reject of this same result_revision before it is delivered; otherwise delegate \
                 a new repair assignment",
            ));
        }
    }

    let mut next_pub: Option<Value> = None;
    if let Some(cp) = checkpoint {
        let workspace = payload.get("workspace").unwrap_or(&Value::Null);
        let work_id = payload.get("work_id").and_then(Value::as_str).unwrap_or("");
        let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
        let project_root = payload
            .get("project_root")
            .and_then(Value::as_str)
            .unwrap_or("");
        let expected_adm = payload.get("expected_admission").unwrap_or(&Value::Null);
        let ws_ok = workspace.is_object()
            && workspace.get("checkpoint_sha").and_then(Value::as_str) == Some(cp)
            && workspace.get("task_id").and_then(Value::as_str) == Some(work_id)
            && workspace.get("user_id").and_then(Value::as_i64) == Some(owner)
            && workspace.get("state").and_then(Value::as_str) != Some("discarded")
            && workspace.get("project_root").and_then(Value::as_str) == Some(project_root)
            && workspace
                .get("origin")
                .and_then(|o| o.get("_projectDispatchAdmission"))
                == Some(expected_adm);
        if !ws_ok {
            return Err(ProjectError::value(
                "Publication requires the exact registered worker checkpoint",
            ));
        }
        let executor_task_id = payload
            .get("executor_task_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        dcb::pub_require_publishable(workspace, executor_task_id)?;
        let origin_task_id = payload
            .get("origin_task_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let publication = json!({
            "resultRevision": payload.get("result_revision").cloned().unwrap_or(Value::Null),
            "grantRevision": payload.get("grant_revision").cloned().unwrap_or(Value::Null),
            "checkpointSha": cp,
            "subject": format!("coordinator:{origin_task_id}"),
            "requestedAt": payload.get("now").cloned().unwrap_or(Value::Null),
        });
        let eff_old = if reaffirm { None } else { old };
        if let Some(o) = eff_old {
            for key in ["resultRevision", "grantRevision", "checkpointSha"] {
                if o.get(key) != publication.get(key) {
                    return Err(ProjectError::value("Worker publication is immutable"));
                }
            }
        }
        let mut merged = eff_old
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| publication.as_object().cloned().unwrap_or_default());
        merged.insert(
            "subject".into(),
            Value::String(format!("coordinator:{origin_task_id}")),
        );
        next_pub = Some(Value::Object(merged));
    }
    Ok(json!({"review": review, "publication": next_pub}))
}

// ═══════════════════════════════════════════════════════════════════════════
//  16. project_dispatch/publication.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn pd_pub_identity_changed(row: &Value, binding: &Value) -> bool {
    if !binding.is_object() {
        return true;
    }
    let Some(uid) = row.get("user_id").and_then(Value::as_i64) else {
        return true;
    };
    if row.get("user_id").map(Value::is_boolean).unwrap_or(false) || uid < 1 {
        return true;
    }
    if binding.get("owner").and_then(Value::as_i64) != Some(uid) {
        return true;
    }
    let task_id = row.get("task_id").and_then(Value::as_str).unwrap_or("");
    if task_id.is_empty() {
        return true;
    }
    let left = row
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    let right = binding
        .get("projectPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    if left.is_empty() || right.is_empty() {
        return true;
    }
    realpath_like(left) != realpath_like(right)
}

pub fn pd_pub_check_assignment_and_pairs(
    row: &Value,
    receipt: &Value,
    binding: &Value,
    assignment: &Value,
) -> Value {
    if assignment
        .get("publication")
        .and_then(|p| p.get("checkpointSha"))
        != row.get("checkpoint_sha")
    {
        return json!({"ok": false, "reason": "project_publication_checkpoint_changed"});
    }
    let req = assignment.get("request").unwrap_or(&Value::Null);
    let grant = assignment.get("grant").unwrap_or(&Value::Null);
    let req_proj = req.get("projectPath").and_then(Value::as_str).unwrap_or("");
    let row_proj = row
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    let same_proj = !req_proj.is_empty()
        && !row_proj.is_empty()
        && realpath_like(req_proj) == realpath_like(row_proj);
    if !assignment.is_object()
        || assignment.get("id") != binding.get("assignmentId")
        || grant.get("owner") != binding.get("owner")
        || !same_proj
        || req.get("recipientId") != binding.get("recipientId")
        || grant.get("revision") != binding.get("revision")
        || grant
            .get("revoked")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return json!({"ok": false, "reason": "project_publication_identity_changed"});
    }
    let profile = req.get("profile").unwrap_or(&Value::Null);
    let mode = profile.get("mode").and_then(Value::as_str).unwrap_or("");
    let write_paths = profile.get("writePaths").and_then(Value::as_array);
    if (mode != "files" && mode != "project") || write_paths.is_none() {
        return json!({"ok": false, "reason": "project_publication_scope_missing"});
    }
    let origin = row.get("origin").unwrap_or(&Value::Null);
    let baseline = origin
        .get("sourceSnapshot")
        .and_then(Value::as_str)
        .unwrap_or("");
    let checkpoint = row
        .get("checkpoint_sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    if baseline.is_empty() || checkpoint.is_empty() {
        return json!({"ok": false, "reason": "project_publication_checkpoint_unavailable"});
    }
    let mut pairs = vec![json!([baseline, checkpoint])];
    if let Some(repair) = receipt
        .get("repair")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
    {
        let ob = repair
            .get("originalBaselineSha")
            .and_then(Value::as_str)
            .unwrap_or("");
        let rc = repair
            .get("registeredCheckpointSha")
            .and_then(Value::as_str)
            .unwrap_or("");
        let rb = repair
            .get("baselineSha")
            .and_then(Value::as_str)
            .unwrap_or("");
        let rcp = repair
            .get("checkpointSha")
            .and_then(Value::as_str)
            .unwrap_or("");
        if ob != baseline || rc != checkpoint || rb.is_empty() || rcp.is_empty() {
            return json!({"ok": false, "reason": "project_publication_checkpoint_unavailable"});
        }
        pairs.push(json!([rb, rcp]));
    }
    json!({
        "ok": true,
        "pairs": pairs,
        "write_paths": profile.get("writePaths").cloned().unwrap_or(json!([])),
        "project_grant": mode == "project",
    })
}

pub fn pd_pub_associated_receipt_match(
    assignment: &Value,
    row: &Value,
    task_id: &str,
    row_proj_resolved: &str,
    req_proj_resolved: &str,
    binding_proj_resolved: &str,
    admission_key: &str,
) -> Option<Value> {
    if !row.is_object() {
        return None;
    }
    let grant = assignment.get("grant").unwrap_or(&Value::Null);
    let request = assignment.get("request").unwrap_or(&Value::Null);
    let uid = row.get("user_id").and_then(Value::as_i64)?;
    if row.get("user_id").map(Value::is_boolean).unwrap_or(false) || uid < 1 {
        return None;
    }
    if row.get("task_id").and_then(Value::as_str) != Some(task_id)
        || grant.get("owner").and_then(Value::as_i64) != Some(uid)
        || row_proj_resolved.is_empty()
        || req_proj_resolved.is_empty()
        || row_proj_resolved != req_proj_resolved
    {
        return None;
    }
    let origin = row.get("origin").unwrap_or(&Value::Null);
    let binding = origin.get(admission_key).unwrap_or(&Value::Null);
    if binding.get("assignmentId") != assignment.get("id")
        || binding.get("owner") != grant.get("owner")
        || binding.get("recipientId") != request.get("recipientId")
        || binding_proj_resolved.is_empty()
        || binding_proj_resolved != req_proj_resolved
    {
        return None;
    }
    let receipt = origin.get("delivery").and_then(Value::as_object)?;
    if receipt.is_empty() {
        return None;
    }
    Some(Value::Object(receipt.clone()))
}

// ═══════════════════════════════════════════════════════════════════════════
//  17. project_dispatch/scope.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn pd_scope_admit_profile_check(payload: &Value) -> Value {
    let profile = payload.get("profile").unwrap_or(&Value::Null);
    let mode = profile.get("mode").and_then(Value::as_str).unwrap_or("");
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let project_path = payload.get("project_path").and_then(Value::as_str);
    let binding_proj = payload
        .get("binding_project")
        .and_then(Value::as_str)
        .unwrap_or("");
    let granted: HashSet<String> = payload
        .get("granted_tools")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let file_tools: HashSet<String> = payload
        .get("file_tools")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    if mode == "coordinator" {
        if !granted.contains(name) || project_path.map(|pp| pp != binding_proj).unwrap_or(false) {
            return json!({"ok": false, "error": "Coordinator call exceeds its original continuation policy"});
        }
        return json!({"ok": true, "mode": "coordinator"});
    }
    if mode == "project" {
        if !granted.contains(name) {
            return json!({"ok": false, "error": "Worker tool is outside its original Coordinator capability ceiling"});
        }
        let raw_tools: HashSet<String> = profile
            .get("tools")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let need_exec_lane = name == "execute" && !raw_tools.contains("execute");
        return json!({"ok": true, "mode": "project", "need_exec_lane": need_exec_lane});
    }
    if mode != "files" || !granted.contains(name) || !file_tools.contains(name) {
        return json!({"ok": false, "error": "Project dispatch has no authority for this exact tool"});
    }
    let cfg = payload.get("cfg").unwrap_or(&Value::Null);
    for key in [
        "remoteWorktree",
        "remoteWorktreeBinding",
        "remoteWorkspace",
        "workspaceRef",
        "projectPaths",
        "allowOutsideWorkspace",
    ] {
        let truthy = match cfg.get(key) {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::Object(m)) => !m.is_empty(),
            Some(Value::Bool(true)) => true,
        };
        if truthy {
            return json!({"ok": false, "error": "File dispatch cannot use remote or expanded workspace authority"});
        }
    }
    json!({"ok": true, "mode": "files"})
}

// ═══════════════════════════════════════════════════════════════════════════
//  18. project_dispatch/service.py & shared_files.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn pd_svc_validate_publish_precheck(
    view: &Value,
    result_revision: &Value,
    expected_checkpoint_sha: Option<&str>,
) -> ProjectResult<bool> {
    let execution = view.get("execution").filter(|v| !v.is_null());
    let exec_ok = execution
        .map(|e| {
            e.get("status").and_then(Value::as_str) == Some("completed")
                && e.get("resultRevision") == Some(result_revision)
                && !e
                    .get("taskId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
        })
        .unwrap_or(false);
    if !exec_ok {
        return Err(ProjectError::value(
            "Publication requires the exact current completed executor result",
        ));
    }
    let delivery = view.get("delivery").filter(|v| !v.is_null());
    let del_ok = delivery
        .zip(expected_checkpoint_sha.filter(|s| !s.is_empty()))
        .map(|(d, sha)| d.get("checkpointSha").and_then(Value::as_str) == Some(sha))
        .unwrap_or(false);
    if !del_ok {
        return Err(ProjectError::value(
            "Publication checkpoint differs from the exact reviewed workspace",
        ));
    }
    Ok(true)
}

pub fn pd_svc_collect_cancel_attempts(
    execution_attempt_id: Option<&str>,
    recipient_id: &str,
    coordinator_id: &str,
    tasks: &[Value],
) -> Vec<String> {
    let mut attempts: Vec<String> = Vec::new();
    if let Some(aid) = execution_attempt_id {
        if !aid.is_empty() {
            attempts.push(aid.to_owned());
        }
    }
    if recipient_id != coordinator_id {
        for task in tasks {
            let aid = task
                .get("_attemptId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    task.get("attemptId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                });
            let st = task.get("status").and_then(Value::as_str).unwrap_or("");
            let aborted = task
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if task.get("convId").and_then(Value::as_str) == Some(recipient_id)
                && (st == "pending" || st == "running")
                && !aborted
            {
                if let Some(a) = aid {
                    if !attempts.iter().any(|x| x == a) {
                        attempts.push(a.to_owned());
                    }
                }
            }
        }
    }
    attempts
}

pub fn pd_sf_validate_delivered(payload: &Value) -> ProjectResult<bool> {
    let assignment = payload.get("assignment").unwrap_or(&Value::Null);
    let evidence = payload.get("evidence").unwrap_or(&Value::Null);
    let attempt = payload.get("attempt").unwrap_or(&Value::Null);
    let workspace = payload.get("workspace").unwrap_or(&Value::Null);
    let delivery = payload.get("delivery").unwrap_or(&Value::Null);
    let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
    let expected_adm = payload.get("expected_admission").unwrap_or(&Value::Null);
    let admission_key = payload
        .get("admission_key")
        .and_then(Value::as_str)
        .unwrap_or("_projectDispatchAdmission");
    let evidence_owner_ok = payload
        .get("evidence_owner_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let origin = workspace.get("origin").unwrap_or(&Value::Null);
    let receipt = origin.get("delivery").unwrap_or(&Value::Null);
    let cp = evidence.get("checkpointSha");
    let pub_obj = assignment.get("publication").unwrap_or(&Value::Null);

    let ok = attempt.is_object()
        && evidence_owner_ok
        && origin.get(admission_key) == Some(expected_adm)
        && workspace.get("state").and_then(Value::as_str) != Some("discarded")
        && workspace.get("checkpoint_sha") == cp
        && receipt.get("checkpointSha") == cp
        && pub_obj.get("grantRevision") == assignment.get("grant").and_then(|g| g.get("revision"))
        && delivery.is_object()
        && delivery.get("status").and_then(Value::as_str) == Some("delivered")
        && delivery.get("taskId") == evidence.get("taskId")
        && delivery.get("checkpointSha") == cp
        && pub_obj.get("checkpointSha") == cp
        && owner > 0;
    if !ok {
        return Err(ProjectError::permission(
            "Actual canonical delivery evidence required",
        ));
    }
    Ok(true)
}

// ═══════════════════════════════════════════════════════════════════════════
//  19. project_dispatch/repository.py, segmented.py, history.py, admission.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn pd_repo_check_rework_predecessor(
    prior: &Value,
    predecessor: &Value,
    tenant: &str,
) -> ProjectResult<bool> {
    let grant = prior.get("grant").unwrap_or(&Value::Null);
    let review = prior.get("review").filter(|v| !v.is_null());
    let ok = grant.get("tenant").and_then(Value::as_str) == Some(tenant)
        && grant.get("revision") == predecessor.get("grantRevision")
        && review
            .map(|r| {
                r.get("decision").and_then(Value::as_str) == Some("rework")
                    && r.get("resultRevision") == predecessor.get("resultRevision")
            })
            .unwrap_or(false);
    if !ok {
        return Err(ProjectError::project_dispatch(
            "Rework requires the exact owned review/grant/result revision",
        ));
    }
    Ok(true)
}

pub fn pd_repo_validate_coordinator_request(
    request: &Value,
    source: &Value,
    expected_delegation: &Value,
    admitted_models: &[String],
    issued_tools: &[String],
    issued_mcp_servers: &[String],
) -> ProjectResult<bool> {
    let req_model = request.get("model").and_then(Value::as_str).unwrap_or("");
    let profile = request.get("profile").unwrap_or(&Value::Null);
    let req_tools: Vec<String> = profile
        .get("tools")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let req_mcp: Vec<String> = profile
        .get("mcpServers")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let ok = request.get("authorizationSource") == Some(source)
        && request.get("delegation") == Some(expected_delegation)
        && admitted_models.iter().any(|m| m == req_model)
        && profile.get("mode").and_then(Value::as_str) == Some("project")
        && req_tools == issued_tools
        && req_mcp == issued_mcp_servers;
    if !ok {
        return Err(ProjectError::permission(
            "Worker request differs from its issued Coordinator policy",
        ));
    }
    Ok(true)
}

pub fn pd_seg_build_migration_batch(
    original: &Value,
    state_in: &Value,
    fields: &[String],
    max_changes: usize,
    max_bytes: usize,
) -> ProjectResult<Value> {
    let mut records: Vec<(String, Value)> = Vec::new();
    for field in fields {
        if let Some(arr) = original.get(field).and_then(Value::as_array) {
            for row in arr {
                records.push((field.clone(), row.clone()));
            }
        }
    }
    // Preserve insertion order for source_cohorts matching Python dict
    let mut source_order: Vec<String> = Vec::new();
    let mut source_counts: HashMap<String, i64> = HashMap::new();
    let assignments = original
        .get("assignments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for row in &assignments {
        if let Some(source) = row
            .get("request")
            .and_then(|r| r.get("delegation"))
            .and_then(|d| d.get("attemptId"))
            .and_then(Value::as_str)
        {
            if !source.is_empty() {
                if !source_counts.contains_key(source) {
                    source_order.push(source.to_owned());
                }
                *source_counts.entry(source.to_owned()).or_insert(0) += 1;
            }
        }
    }
    for source in source_order {
        let count = source_counts[&source];
        records.push((
            "source_cohorts".to_owned(),
            json!({"sourceAttemptId": source, "assignmentCount": count}),
        ));
    }

    let mut state = state_in.clone();
    let Some(cursor_i64) = state.get("copiedRows").and_then(Value::as_i64) else {
        return Err(ProjectError::value("Dispatch import cursor changed"));
    };
    if state
        .get("copiedRows")
        .map(Value::is_boolean)
        .unwrap_or(false)
        || cursor_i64 < 0
        || (cursor_i64 as usize) > records.len()
    {
        return Err(ProjectError::value("Dispatch import cursor changed"));
    }
    let mut cursor = cursor_i64 as usize;
    let mut next_seq = state
        .get("nextSequence")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let field_set: HashSet<&str> = fields.iter().map(String::as_str).collect();
    let mut changes: Vec<Value> = Vec::new();
    let mut byte_count = 0usize;

    while cursor < records.len() {
        let (field, row) = &records[cursor];
        let proposed = if field == "source_cohorts" {
            let sid = row
                .get("sourceAttemptId")
                .and_then(Value::as_str)
                .unwrap_or("");
            vec![json!({
                "collection": field,
                "id": dre::seg_key(sid),
                "expected_version": 0,
                "value": row,
            })]
        } else {
            let mut meta = Map::new();
            if field == "requestBudgets" {
                let bid = row.get("id").and_then(Value::as_str).unwrap_or("");
                let cnt = assignments
                    .iter()
                    .filter(|item| {
                        item.get("request")
                            .and_then(|r| r.get("delegation"))
                            .and_then(|d| d.get("policy"))
                            .and_then(|p| p.get("requestBudgetId"))
                            .and_then(Value::as_str)
                            == Some(bid)
                    })
                    .count();
                meta.insert("assignmentCount".into(), Value::from(cnt));
            }
            dre::seg_build_changes(field, row, next_seq + 1, 0, true, &Value::Object(meta))
        };
        let size = serde_json::to_string(&proposed).unwrap_or_default().len();
        if !changes.is_empty()
            && (changes.len() + proposed.len() > max_changes || byte_count + size > max_bytes)
        {
            break;
        }
        changes.extend(proposed);
        byte_count += size;
        next_seq += 1;
        cursor += 1;
        if field_set.contains(field.as_str()) {
            if let Some(counts) = state.get_mut("counts").and_then(Value::as_object_mut) {
                let prev = counts.get(field).and_then(Value::as_i64).unwrap_or(0);
                counts.insert(field.clone(), json!(prev + 1));
            }
        }
        if field == "requestBudgets" {
            if let Some(id) = row.get("id").cloned() {
                if let Some(sm) = state.as_object_mut() {
                    sm.insert("latestBudgetId".into(), id);
                }
            }
        }
    }
    if let Some(sm) = state.as_object_mut() {
        sm.insert("nextSequence".into(), json!(next_seq));
        sm.insert("copiedRows".into(), json!(cursor));
        if cursor == records.len() {
            sm.insert("phase".into(), Value::String("copied".into()));
        }
    }
    Ok(json!({"state": state, "changes": changes}))
}

pub fn pd_hist_legacy_page(
    assignments: &[Value],
    prefix: &str,
    after: &str,
    reverse: bool,
    page_rows: usize,
) -> Vec<Value> {
    let mut indexed: Vec<(String, Value)> = assignments
        .iter()
        .enumerate()
        .map(|(idx, row)| (format!("{prefix}{:020}", idx + 1), row.clone()))
        .filter(|(k, _)| {
            if after.is_empty() {
                true
            } else if reverse {
                k.as_str() < after
            } else {
                k.as_str() > after
            }
        })
        .collect();
    if reverse {
        indexed.sort_by(|a, b| b.0.cmp(&a.0));
    } else {
        indexed.sort_by(|a, b| a.0.cmp(&b.0));
    }
    indexed
        .into_iter()
        .take(page_rows + 1)
        .map(|(k, row)| json!({"key": k, "row": row}))
        .collect()
}

pub fn pd_hist_validate_index_page(
    rows: &Value,
    after: &str,
    max_page_rows: usize,
) -> ProjectResult<Vec<Value>> {
    let Some(arr) = rows.as_array() else {
        return Err(ProjectError::value("Invalid dispatch page"));
    };
    if arr.len() > max_page_rows {
        return Err(ProjectError::value("Invalid dispatch page"));
    }
    if arr.is_empty() {
        return Err(ProjectError::value("Dispatch history index is incomplete"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for row in arr {
        let Some(rm) = row.as_object() else {
            return Err(ProjectError::value("Invalid dispatch page cursor"));
        };
        let Some(index) = rm.get("value").and_then(Value::as_object) else {
            return Err(ProjectError::value("Invalid dispatch page cursor"));
        };
        let Some(row_key) = rm.get("key").and_then(Value::as_str) else {
            return Err(ProjectError::value("Invalid dispatch page cursor"));
        };
        let Some(ident) = index.get("id").and_then(Value::as_str) else {
            return Err(ProjectError::value("Invalid dispatch page cursor"));
        };
        let seq_val = index.get("sequence");
        let seq = seq_val
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if row_key <= after || seq < 1 {
            return Err(ProjectError::value("Invalid dispatch page cursor"));
        }
        out.push(json!([row_key, ident, seq]));
    }
    Ok(out)
}

pub fn pd_adm_select_account_nonce(assigned: &Value, is_resume: bool) -> Option<String> {
    if !is_resume {
        return None;
    }
    if let Some(arr) = assigned.get("modelAttempts").and_then(Value::as_array) {
        for row in arr {
            if let Some(n) = row
                .get("account_nonce")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(n.to_owned());
            }
        }
    }
    assigned
        .get("toolReservations")
        .and_then(|tr| tr.get("accountNonce"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

pub fn pd_adm_check_reservation_counter(
    stored: &Value,
    work_id: &str,
    account_nonce: &str,
    continued: bool,
) -> ProjectResult<Value> {
    let counter = json!({
        "rootTaskId": work_id,
        "accountNonce": account_nonce,
        "count": 0,
    });
    if stored.is_null() {
        return Ok(counter);
    }
    if stored == &counter {
        return Ok(stored.clone());
    }
    if continued {
        if let Some(sm) = stored.as_object() {
            let mut zeroed = sm.clone();
            zeroed.insert("count".into(), json!(0));
            if Value::Object(zeroed) == counter {
                return Ok(stored.clone());
            }
        }
    }
    Err(ProjectError::aborted(
        "Worker tool reservations cannot be replenished",
    ))
}

pub fn pd_adm_advance_reservation(
    counter: &Value,
    work_id: &str,
    account_nonce: &str,
    reservation_ordinal: i64,
) -> ProjectResult<i64> {
    let cur_count = counter.get("count").and_then(Value::as_i64).unwrap_or(-1);
    if counter.get("rootTaskId").and_then(Value::as_str) != Some(work_id)
        || counter.get("accountNonce").and_then(Value::as_str) != Some(account_nonce)
        || (reservation_ordinal != cur_count && reservation_ordinal != cur_count + 1)
    {
        return Err(ProjectError::aborted(
            "Worker tool reservation differs from its physical occurrence",
        ));
    }
    Ok(reservation_ordinal)
}

// Keep unused Component import out — validate path cleanly if needed
#[allow(dead_code)]
fn _path_has_parent_dir(p: &Path) -> bool {
    p.components().any(|c| matches!(c, Component::ParentDir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_connect_authority_and_request() {
        let auth = pc_target_authority("2001:db8::1", &json!(22));
        assert_eq!(auth["ok"], true);
        assert_eq!(auth["authority"], "[2001:db8::1]:22");
        let bad = pc_target_authority("bad host", &json!(22));
        assert_eq!(bad["ok"], false);
        assert_eq!(bad["kind"], "invalid_target");
        let req =
            pc_build_connect_request("http://u:p@proxy.local:8080", "git.example", &json!(22));
        assert_eq!(req["ok"], true);
        assert_eq!(req["proxy_host"], "proxy.local");
        assert_eq!(req["proxy_port"], 8080);
        let st = pc_parse_connect_status("HTTP/1.1 407 Proxy Auth Required");
        assert_eq!(st["ok"], false);
        assert_eq!(st["kind"], "proxy_auth");
    }

    #[test]
    fn verification_dependencies_bfs_cycles() {
        let entries = json!({
            "a.py": {"nodes": {"a.py": ["b.py"]}},
            "b.py": {"nodes": {"b.py": ["a.py"]}},
            "t.py": {"nodes": {"t.py": ["a.py"]}},
        });
        let expanded = vd_expand_importers(&entries, &["b.py".into()], None);
        assert_eq!(expanded, vec!["a.py", "b.py", "t.py"]);
        assert_eq!(
            vd_fixture_scopes("tests/sub/test_x.py"),
            vec!["conftest.py", "tests/conftest.py", "tests/sub/conftest.py"]
        );
    }

    #[test]
    fn timeout_and_grep_params() {
        assert_eq!(rc_resolve_timeout(&Value::Null, None), None);
        assert_eq!(rc_resolve_timeout(&json!(0), None), None);
        assert_eq!(rc_resolve_timeout(&json!(50), Some(30)), Some(30));
        let gp = rt_normalize_grep_params(&json!(99), &json!(999), 100, &json!(0));
        assert_eq!(gp, json!({"ctx_n": 10, "cap": 500, "floor": 1}));
    }
}
