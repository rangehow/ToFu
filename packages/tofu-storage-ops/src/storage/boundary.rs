//! Static production cutover boundary helpers (repo scan, cache, marker scan, receiver check, owner parsing, reports).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::rpc::RpcResult;

const BOUNDARY_CACHE_VERSION: i64 = 26;
const NON_AUTHORITY_EXEMPT_PATHS: &[&str] = &[
    "lib/project_mod/impact_cache.py",
    "lib/storage/storage_capabilities.py",
];
const STRICT_INVENTORY_ROOTS: &[&str] = &["lib", "routes", "scripts", "server.py", "tools"];
const BOUNDARY_ROOTS: &[&str] = &["lib", "routes", "server.py"];
const DATABASE_RECEIVER_NAMES: &[&str] = &[
    "conn",
    "connection",
    "connections",
    "cur",
    "cursor",
    "database",
    "db",
    "session",
    "transaction",
    "tx",
    "unit_of_work",
    "uow",
];

fn marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\b(?:sqlite3|psycopg|psycopg2|get_thread_db|pooled_db|write_transaction|db_execute_with_retry|allocate_scoped_sequence|lock_scoped_sequence|cursor|commit|rollback|connect|execute|executemany)\b|tofu.{0,64}schema",
        )
        .expect("valid boundary marker regex")
    })
}

fn path_mentions_marker(path: &Path) -> bool {
    match fs::read(path) {
        Err(_) => true,
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            marker_re().is_match(&text)
        }
    }
}

fn walk_py_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let path = ent.path();
        let Ok(ft) = ent.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if !name_str.starts_with('.') {
                walk_py_files(root, &path, out);
            }
        } else if name_str.ends_with(".py") {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

fn list_repo_python_files(project_root: &Path, roots: &[&str]) -> Vec<String> {
    let mut cmd = Command::new("git");
    cmd.args(["ls-files", "-co", "--exclude-standard", "--"])
        .args(roots)
        .current_dir(project_root);
    if let Ok(output) = cmd.output() {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            let mut set: BTreeSet<String> = BTreeSet::new();
            for line in text.lines() {
                let s = line.trim();
                if s.ends_with(".py") {
                    set.insert(s.to_owned());
                }
            }
            return set.into_iter().collect();
        }
    }
    let mut indexed: Vec<String> = Vec::new();
    for rel_root in roots {
        let base = project_root.join(rel_root);
        if base.is_file() && rel_root.ends_with(".py") {
            indexed.push((*rel_root).to_owned());
        } else if base.exists() {
            walk_py_files(project_root, &base, &mut indexed);
        }
    }
    indexed.sort();
    indexed.dedup();
    indexed
}

fn file_signature(path: &Path) -> Option<Value> {
    let meta = fs::metadata(path).ok()?;
    let mtime_ns = meta
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec());
    let ctime_ns = meta
        .ctime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.ctime_nsec());
    Some(json!({
        "mtime_ns": mtime_ns,
        "ctime_ns": ctime_ns,
        "size": meta.size(),
    }))
}

fn valid_cached_violations(val: Option<&Value>) -> Option<Vec<Value>> {
    let arr = val?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object()?;
        let p = obj.get("path")?.as_str()?;
        let line = obj.get("line")?.as_i64()?;
        let cap = obj.get("capability")?.as_str()?;
        out.push(json!({"path": p, "line": line, "capability": cap}));
    }
    Some(out)
}

fn read_cache_files(cache_path: &Path, project_root_str: &str) -> Map<String, Value> {
    let Ok(text) = fs::read_to_string(cache_path) else {
        return Map::new();
    };
    let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(&text) else {
        return Map::new();
    };
    if doc.get("version").and_then(Value::as_i64) != Some(BOUNDARY_CACHE_VERSION)
        || doc.get("root").and_then(Value::as_str) != Some(project_root_str)
    {
        return Map::new();
    }
    doc.get("files")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub fn op_prepare_scan(payload: &Value) -> RpcResult<Value> {
    let root_str = payload["project_root"].as_str().unwrap_or("");
    let cache_str = payload["cache_path"].as_str().unwrap_or("");
    let root = Path::new(root_str);
    let cached = read_cache_files(Path::new(cache_str), root_str);

    let mut files_to_scan: Vec<String> = Vec::new();
    let mut cached_violations: Vec<Value> = Vec::new();
    let mut reused_entries: Map<String, Value> = Map::new();
    let mut pending_signatures: Map<String, Value> = Map::new();

    for rel in list_repo_python_files(root, BOUNDARY_ROOTS) {
        if rel.starts_with("lib/storage_authority_sql/")
            || rel.starts_with("lib/storage/tofudb_migration/")
            || NON_AUTHORITY_EXEMPT_PATHS.contains(&rel.as_str())
        {
            continue;
        }
        let full = root.join(&rel);
        let sig = file_signature(&full);
        let old = cached.get(&rel).and_then(Value::as_object);
        let old_sig = old.and_then(|o| o.get("signature"));
        let old_v = valid_cached_violations(old.and_then(|o| o.get("violations")));
        if let (Some(s), Some(os), Some(vs)) = (&sig, old_sig, old_v) {
            if s == os {
                reused_entries.insert(rel.clone(), json!({"signature": s, "violations": vs}));
                cached_violations.extend(vs);
                continue;
            }
        }
        if path_mentions_marker(&full) {
            files_to_scan.push(rel.clone());
            if let Some(s) = sig {
                pending_signatures.insert(rel, s);
            }
        } else if let Some(s) = sig {
            reused_entries.insert(rel, json!({"signature": s, "violations": []}));
        }
    }

    Ok(json!({
        "files_to_scan": files_to_scan,
        "cached_violations": cached_violations,
        "reused_entries": reused_entries,
        "pending_signatures": pending_signatures,
    }))
}

pub fn op_finalize_scan(payload: &Value) -> RpcResult<Value> {
    let root_str = payload["project_root"].as_str().unwrap_or("");
    let cache_str = payload["cache_path"].as_str().unwrap_or("");
    let cache_path = Path::new(cache_str);
    let old_cache = read_cache_files(cache_path, root_str);

    let mut next_cache = payload
        .get("reused_entries")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let pending_sigs = payload.get("pending_signatures").and_then(Value::as_object);
    let scanned = payload.get("scanned_violations").and_then(Value::as_object);

    let mut unique: BTreeSet<(String, i64, String)> = BTreeSet::new();
    if let Some(arr) = payload.get("cached_violations").and_then(Value::as_array) {
        for v in arr {
            if let (Some(p), Some(l), Some(c)) = (
                v.get("path").and_then(Value::as_str),
                v.get("line").and_then(Value::as_i64),
                v.get("capability").and_then(Value::as_str),
            ) {
                unique.insert((p.to_owned(), l, c.to_owned()));
            }
        }
    }
    if let Some(smap) = scanned {
        for (rel, vlist) in smap {
            let arr = vlist.as_array().cloned().unwrap_or_default();
            for v in &arr {
                if let (Some(p), Some(l), Some(c)) = (
                    v.get("path").and_then(Value::as_str),
                    v.get("line").and_then(Value::as_i64),
                    v.get("capability").and_then(Value::as_str),
                ) {
                    unique.insert((p.to_owned(), l, c.to_owned()));
                }
            }
            if let Some(sig) = pending_sigs.and_then(|m| m.get(rel)) {
                next_cache.insert(rel.clone(), json!({"signature": sig, "violations": arr}));
            }
        }
    }

    if next_cache != old_cache && !cache_str.is_empty() {
        if let Some(parent) = cache_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = cache_path.with_file_name(format!(
            "{}.{}.tmp",
            cache_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("cache"),
            std::process::id()
        ));
        let doc = json!({
            "version": BOUNDARY_CACHE_VERSION,
            "root": root_str,
            "files": next_cache,
        });
        if let Ok(encoded) = serde_json::to_string(&doc) {
            if fs::write(&tmp, encoded).is_ok() {
                if fs::rename(&tmp, cache_path).is_err() {
                    let _ = fs::remove_file(&tmp);
                }
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    let sorted: Vec<Value> = unique
        .into_iter()
        .map(|(p, l, c)| json!({"path": p, "line": l, "capability": c}))
        .collect();
    Ok(Value::Array(sorted))
}

pub fn op_list_strict_files(payload: &Value) -> RpcResult<Value> {
    let root = Path::new(payload["project_root"].as_str().unwrap_or(""));
    let mut out: Vec<String> = Vec::new();
    for rel in list_repo_python_files(root, STRICT_INVENTORY_ROOTS) {
        if rel.starts_with("lib/storage_authority_sql/")
            || rel.starts_with("lib/storage/")
            || NON_AUTHORITY_EXEMPT_PATHS.contains(&rel.as_str())
        {
            continue;
        }
        if root.join(&rel).is_file() {
            out.push(rel);
        }
    }
    Ok(json!(out))
}

pub fn op_finalize_strict_inventory(payload: &Value) -> RpcResult<Value> {
    let per_file_in = payload
        .get("per_file")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut total = 0usize;
    let mut files: BTreeMap<String, usize> = BTreeMap::new();
    let mut violations: HashMap<String, Value> = HashMap::new();
    for (rel, vlist) in per_file_in {
        if let Some(arr) = vlist.as_array() {
            if !arr.is_empty() {
                total += arr.len();
                files.insert(rel.clone(), arr.len());
                violations.insert(rel, Value::Array(arr.clone()));
            }
        }
    }
    Ok(json!({
        "total": total,
        "file_count": files.len(),
        "files": files,
        "violations": violations,
    }))
}

pub fn op_mentions_marker(payload: &Value) -> RpcResult<Value> {
    let path_str = payload.get("path").and_then(Value::as_str).unwrap_or("");
    Ok(json!(path_mentions_marker(Path::new(path_str))))
}

pub fn op_check_database_receiver(payload: &Value) -> RpcResult<Value> {
    let idents = payload
        .get("identifiers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for val in idents {
        let Some(raw) = val.as_str() else {
            continue;
        };
        let ident = raw.trim_matches('_').to_lowercase();
        if DATABASE_RECEIVER_NAMES.contains(&ident.as_str())
            || ident.starts_with("db_")
            || ident.starts_with("database_")
            || ident.starts_with("conn_")
            || ident.starts_with("connection_")
            || ident.starts_with("cursor_")
            || ident.starts_with("transaction_")
            || ident.ends_with("_db")
            || ident.ends_with("_database")
            || ident.ends_with("_conn")
            || ident.ends_with("_connection")
            || ident.ends_with("_cursor")
            || ident.ends_with("_transaction")
        {
            return Ok(json!(true));
        }
    }
    Ok(json!(false))
}

pub fn op_parse_owner_record(payload: &Value) -> RpcResult<Value> {
    let path_str = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("sidecar");
    let local_host = payload
        .get("hostname")
        .and_then(Value::as_str)
        .unwrap_or("");
    let path = Path::new(path_str);
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if !path.is_file() {
        return Ok(json!({
            "kind": kind, "path": fname, "present": false, "active": false,
            "pid": null, "host": null, "status": "absent", "needs_pid_check": false,
        }));
    }
    let parsed: Result<(i64, String, String), ()> = (|| {
        let text = fs::read_to_string(path).map_err(|_| ())?;
        if kind == "web" {
            let first = text.lines().next().ok_or(())?.trim();
            let (pid_text, host) = first.split_once('@').ok_or(())?;
            if pid_text.is_empty() || !pid_text.bytes().all(|b| b.is_ascii_digit()) {
                return Err(());
            }
            let pid = pid_text.parse::<i64>().map_err(|_| ())?;
            Ok((pid, host.to_owned(), "running".into()))
        } else {
            let doc: Value = serde_json::from_str(&text).map_err(|_| ())?;
            let obj = doc.as_object().ok_or(())?;
            let pid = obj.get("pid").and_then(Value::as_i64).ok_or(())?;
            let host = obj
                .get("host")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_owned();
            Ok((pid, host, status))
        }
    })();

    let Ok((pid, host, status)) = parsed else {
        return Ok(json!({
            "kind": kind, "path": fname, "present": true, "active": true,
            "pid": null, "host": null, "status": "unverifiable", "needs_pid_check": false,
        }));
    };
    let host_val = if host.is_empty() {
        Value::Null
    } else {
        Value::String(host.clone())
    };
    if status != "running" {
        return Ok(json!({
            "kind": kind, "path": fname, "present": true, "active": false,
            "pid": pid, "host": host_val, "status": status, "needs_pid_check": false,
        }));
    }
    if !host.is_empty() && host != local_host {
        return Ok(json!({
            "kind": kind, "path": fname, "present": true, "active": true,
            "pid": pid, "host": host_val, "status": "running_foreign_host", "needs_pid_check": false,
        }));
    }
    Ok(json!({
        "kind": kind, "path": fname, "present": true, "active": false,
        "pid": pid, "host": host_val, "status": status, "needs_pid_check": true,
    }))
}

pub fn op_format_report(payload: &Value) -> RpcResult<Value> {
    let violations = payload
        .get("violations")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut files: BTreeSet<String> = BTreeSet::new();
    let mut unscannable: BTreeSet<String> = BTreeSet::new();
    for item in violations {
        if let Some(p) = item.get("path").and_then(Value::as_str) {
            files.insert(p.to_owned());
            if item.get("capability").and_then(Value::as_str) == Some("unscannable_python") {
                unscannable.insert(p.to_owned());
            }
        }
    }
    let files_vec: Vec<String> = files.into_iter().collect();
    let refusal = if violations.is_empty() {
        Value::Null
    } else if !unscannable.is_empty() {
        let preview: Vec<String> = unscannable.into_iter().take(8).collect();
        Value::String(format!(
            "storage cutover refused: cannot read or parse Python source: {}; verify the checkout files on this host before retrying",
            preview.join(", ")
        ))
    } else {
        let preview: Vec<&str> = files_vec.iter().take(8).map(String::as_str).collect();
        let suffix = if files_vec.len() <= 8 {
            String::new()
        } else {
            format!(", +{} more", files_vec.len() - 8)
        };
        Value::String(format!(
            "storage cutover refused: direct database ownership remains in {} production files ({} capabilities): {}{}",
            files_vec.len(),
            violations.len(),
            preview.join(", "),
            suffix
        ))
    };
    Ok(json!({
        "ready": violations.is_empty(),
        "violation_count": violations.len(),
        "file_count": files_vec.len(),
        "files": files_vec,
        "violations": violations,
        "refusal_message": refusal,
    }))
}
