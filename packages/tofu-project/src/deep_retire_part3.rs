//! Pure-Rust domain kernels for Wave 4B-3C-3 retirement across `lib/project_mod`
//! and `lib/project_dispatch`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{ProjectError, ProjectResult};

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    let bytes = h.finalize();
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn canonical_json_str(v: &Value) -> String {
    match v {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned()),
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(canonical_json_str).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let ks = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_owned());
                    format!("{ks}:{}", canonical_json_str(&map[k]))
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

fn is_strict_int(v: &Value) -> bool {
    matches!(v, Value::Number(n) if n.is_i64() || n.is_u64())
}

fn strict_i64(v: &Value) -> Option<i64> {
    if is_strict_int(v) {
        v.as_i64()
    } else {
        None
    }
}

fn lexical_abspath(p: &str) -> String {
    let path = Path::new(p);
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(pre) => out.push(pre.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    let s = out.to_string_lossy().into_owned();
    if s.is_empty() {
        ".".to_owned()
    } else {
        s
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  1. config.py & scanner.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn cfg_project_global_state(
    base_state: &Value,
    roots: &Map<String, Value>,
    mods_count: usize,
) -> Value {
    let mut s = base_state.as_object().cloned().unwrap_or_default();
    s.insert("modificationsCount".into(), Value::from(mods_count));
    s.remove("modifications");
    let primary = s.get("path").and_then(Value::as_str).map(str::to_owned);
    let mut extra = Vec::new();
    let mut primary_ro: Option<bool> = None;
    for (rn, rs) in roots {
        let rpath = rs.get("path").and_then(Value::as_str).unwrap_or("");
        let is_ro = rs.get("access").and_then(Value::as_str) == Some("ro");
        if primary.as_deref() == Some(rpath) {
            if primary_ro.is_none() {
                primary_ro = Some(is_ro);
            }
        } else {
            extra.push(json!({
                "path": rpath,
                "name": rn,
                "fileCount": rs.get("fileCount").cloned().unwrap_or(Value::from(0)),
                "scanning": rs.get("scanning").cloned().unwrap_or(Value::Bool(false)),
                "readOnly": is_ro,
            }));
        }
    }
    s.insert("extraRoots".into(), Value::Array(extra));
    if let Some(ro) = primary_ro {
        s.insert("readOnly".into(), Value::Bool(ro));
    }
    Value::Object(s)
}

pub fn cfg_collect_branch_paths(primary: Option<&str>, extra_roots: &[Value]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(p) = primary {
        if !p.is_empty() && seen.insert(p.to_owned()) {
            out.push(p.to_owned());
        }
    }
    for r in extra_roots {
        if let Some(p) = r.get("path").and_then(Value::as_str) {
            if !p.is_empty() && seen.insert(p.to_owned()) {
                out.push(p.to_owned());
            }
        }
    }
    out
}

pub fn scan_normalize_extras(abs_path: &str, extra_paths: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for ep in extra_paths {
        if ep != abs_path && !out.contains(ep) && Path::new(ep).is_dir() {
            out.push(ep.clone());
        }
    }
    out
}

pub fn scan_plan_set_project(
    abs_path: &str,
    ro_set: &[String],
    old_path: Option<&str>,
    roots: &Map<String, Value>,
    now_ms: i64,
) -> Value {
    let ro: HashSet<&str> = ro_set.iter().map(String::as_str).collect();
    let access = if ro.contains(abs_path) { "ro" } else { "rw" };
    let same_primary = old_path == Some(abs_path);
    let name = Path::new(abs_path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "root".to_owned());
    let replace_stale = same_primary
        && roots
            .get(&name)
            .and_then(|rs| rs.get("path"))
            .and_then(Value::as_str)
            .map(|p| p != abs_path)
            .unwrap_or(false);
    let state_update = json!({
        "path": abs_path,
        "tree": Value::Null,
        "fileCount": 0,
        "dirCount": 0,
        "totalSize": 0,
        "languages": {},
        "scannedAt": now_ms,
        "scanning": false,
        "scanProgress": "",
        "scanDetail": "",
    });
    json!({
        "same_primary": same_primary,
        "clear_roots": !same_primary,
        "name": name,
        "access": access,
        "replace_stale": replace_stale,
        "state_update": state_update,
    })
}

pub fn scan_plan_add_root(
    abs_path: &str,
    name: Option<&str>,
    access: &str,
    primary_path: Option<&str>,
    roots: &Map<String, Value>,
) -> ProjectResult<Value> {
    if primary_path.map(str::is_empty).unwrap_or(true) {
        return Err(ProjectError::value(
            "Set a primary project first before adding extra roots",
        ));
    }
    let norm_access = if access == "ro" { "ro" } else { "rw" };
    let base_name = name
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            Path::new(abs_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
        })
        .unwrap_or_else(|| "root".to_owned());
    let mut rname = base_name.clone();
    let mut counter = 2usize;
    while let Some(existing) = roots.get(&rname) {
        if existing.get("path").and_then(Value::as_str) == Some(abs_path) {
            return Ok(json!({
                "action": "refresh",
                "name": rname,
                "access": norm_access,
            }));
        }
        rname = format!("{base_name}_{counter}");
        counter += 1;
    }
    Ok(json!({
        "action": "insert",
        "name": rname,
        "access": norm_access,
    }))
}

pub fn scan_remove_root_check(
    name: &str,
    primary_path: Option<&str>,
    roots: &Map<String, Value>,
) -> ProjectResult<bool> {
    let mut primary_name: Option<&str> = None;
    for (rn, rs) in roots {
        if primary_path.is_some() && rs.get("path").and_then(Value::as_str) == primary_path {
            primary_name = Some(rn.as_str());
            break;
        }
    }
    if primary_name == Some(name) {
        return Err(ProjectError::value(
            "Cannot remove the primary root \u{2014} use set_project to change it",
        ));
    }
    if !roots.contains_key(name) {
        let avail: Vec<&str> = roots.keys().map(String::as_str).collect();
        return Err(ProjectError::value(format!(
            "Root not found: {name}  (available: {})",
            avail.join(", ")
        )));
    }
    Ok(true)
}

pub fn scan_format_roots_info(roots: &Map<String, Value>, primary_path: Option<&str>) -> Value {
    let mut out = Map::new();
    for (rn, rs) in roots {
        let rpath = rs.get("path").and_then(Value::as_str).unwrap_or("");
        out.insert(
            rn.clone(),
            json!({
                "path": rpath,
                "fileCount": rs.get("fileCount").cloned().unwrap_or(Value::from(0)),
                "dirCount": rs.get("dirCount").cloned().unwrap_or(Value::from(0)),
                "totalSize": rs.get("totalSize").cloned().unwrap_or(Value::from(0)),
                "scanning": rs.get("scanning").cloned().unwrap_or(Value::Bool(false)),
                "isPrimary": primary_path == Some(rpath),
                "readOnly": rs.get("access").and_then(Value::as_str) == Some("ro"),
            }),
        );
    }
    Value::Object(out)
}

// ═══════════════════════════════════════════════════════════════════════════
//  2. tools.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn tl_search_scope_label(spec: &Value) -> String {
    let inc = spec.get("include").and_then(Value::as_str).unwrap_or("");
    let search_path = spec.get("path").and_then(Value::as_str).unwrap_or("");
    if !inc.is_empty() && !search_path.is_empty() {
        format!(" in {inc} ({search_path})")
    } else if !inc.is_empty() {
        format!(" in {inc}")
    } else if !search_path.is_empty() {
        format!(" in {search_path}")
    } else {
        String::new()
    }
}

pub fn tl_cp_timeout(
    timeout_arg: &Value,
    max_command_timeout: Option<i64>,
    multiplier: f64,
) -> Option<i64> {
    if timeout_arg.is_boolean() {
        return None;
    }
    let raw = timeout_arg
        .as_i64()
        .or_else(|| timeout_arg.as_f64().map(|f| f as i64))?;
    if raw <= 0 {
        return None;
    }
    let mut timeout = raw.max(1);
    if let Some(cap) = max_command_timeout {
        timeout = timeout.min(cap);
    }
    if multiplier > 1.0 {
        timeout = ((timeout as f64) * multiplier) as i64;
    }
    Some(timeout)
}

pub fn tl_format_read_files_invalid(invalid_specs: &[Value], all_invalid: bool) -> String {
    let details: Vec<String> = invalid_specs
        .iter()
        .take(5)
        .map(|item| {
            let idx = item.get("index").and_then(Value::as_i64).unwrap_or(0);
            let tname = item.get("type").and_then(Value::as_str).unwrap_or("object");
            let repr_v = item.get("repr").and_then(Value::as_str).unwrap_or("''");
            format!("index {idx}: {tname} {repr_v}")
        })
        .collect();
    let details_s = details.join("; ");
    let n = invalid_specs.len();
    if all_invalid {
        format!(
            "Error: read_files received {n} invalid spec(s) and no valid ones. \
             Each entry in \"reads\" must be {{\"path\": \"...\", \"start_line\"?: int, \"end_line\"?: int}} \u{2014} \
             a bare path string is also accepted as a shorthand. \
             Invalid entries: {details_s}. Retry with correct schema."
        )
    } else {
        format!(
            "[Note] read_files: {n} invalid spec(s) skipped \u{2014} {details_s}. \
             Each entry must be {{\"path\": \"...\"}} or a bare path string.\n\n"
        )
    }
}

pub fn tl_run_cmd_post_warnings(
    result: &str,
    missing_original: bool,
    recorded_len: usize,
    changes_len: usize,
    recorded: &[Value],
) -> Value {
    let mut out = result.to_owned();
    if missing_original {
        out.push_str(
            "\n[Undo unavailable for some changed files: original content was not captured.]",
        );
    }
    if recorded_len < changes_len {
        out.push_str("\n[File history unavailable: some changes could not be saved for undo.]");
    }
    let summary = recorded
        .iter()
        .take(10)
        .map(|r| {
            let p = r.get("path").and_then(Value::as_str).unwrap_or("");
            let a = r.get("action").and_then(Value::as_str).unwrap_or("");
            format!("{p}({a})")
        })
        .collect::<Vec<_>>()
        .join(", ");
    json!({"result": out, "summary": summary})
}

pub fn tl_group_batch_specs(specs: &[Value], default_base: &str) -> Vec<Value> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<Value>> = HashMap::new();
    for item in specs {
        let Some(mut obj) = item.as_object().cloned() else {
            continue;
        };
        let bp = obj
            .remove("_base")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| default_base.to_owned());
        if !grouped.contains_key(&bp) {
            order.push(bp.clone());
        }
        grouped.entry(bp).or_default().push(Value::Object(obj));
    }
    order
        .into_iter()
        .map(|bp| {
            let list = grouped.remove(&bp).unwrap_or_default();
            json!({"base": bp, "specs": list})
        })
        .collect()
}

// ═══════════════════════════════════════════════════════════════════════════
//  3. write_tools/_ops.py & read_tools.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn wt_write_file_error(
    kind: &str,
    action: &str,
    rel_path: &Value,
    base: &str,
    target: &str,
    detail: &str,
    salvage_note: &str,
) -> Value {
    let msg = match kind {
        "empty_path" => format!(
            "path is required (it was missing or empty) \u{2014} without a file path, \
             write_file would target the project root directory itself ({base}), which \
             cannot work. Pass a FILE path, e.g. path='docs/README.md'.{salvage_note}"
        ),
        "is_dir" => {
            let rp = rel_path.as_str().unwrap_or("");
            let trimmed = rp.trim_end_matches('/');
            format!(
                "path '{rp}' resolves to a directory ('{target}') \u{2014} write_file \
                 creates/overwrites FILES; choose a file path inside it, e.g. \
                 '{trimmed}/<filename>'.{salvage_note}"
            )
        }
        "read_failed" => format!(
            "Cannot read original file safely; no write was performed: {detail}"
        ),
        "mkdir_failed" => format!("Cannot create directory: {detail}{salvage_note}"),
        "upload_not_bytes" => "save_uploaded_file expects bytes".to_owned(),
        "upload_outside_roots" => {
            "Destination is not inside any attached workspace folder. Add it as a project folder first, then drop.".to_owned()
        }
        _ => format!("{detail}{salvage_note}"),
    };
    let mut obj = Map::new();
    obj.insert("ok".into(), Value::Bool(false));
    obj.insert("action".into(), Value::String(action.to_owned()));
    obj.insert("path".into(), rel_path.clone());
    obj.insert("error".into(), Value::String(msg));
    if kind == "read_failed" {
        obj.insert("errorKind".into(), Value::String("read-failed".to_owned()));
        obj.insert("mutationApplied".into(), Value::Bool(false));
    }
    Value::Object(obj)
}

pub fn wt_batch_file_error_lines(
    ops: &[Value],
    mode: &str,
    error_kind: &str,
    detail: &str,
) -> Map<String, Value> {
    let mut out = Map::new();
    let tag = if mode == "edit_file" {
        " [replace]"
    } else {
        ""
    };
    for op in ops {
        let i = op.get("i").and_then(Value::as_i64).unwrap_or(0);
        let rp = op.get("rp").and_then(Value::as_str).unwrap_or("");
        let resolved_rp = op.get("resolved_rp").and_then(Value::as_str).unwrap_or(rp);
        let msg = if error_kind == "file-not-found" {
            format!("[{i}] FAIL {rp}{tag} [{error_kind}]: File not found: {resolved_rp}")
        } else {
            format!("[{i}] FAIL {rp}{tag} [{error_kind}]: Cannot read file: {detail}")
        };
        out.insert(i.to_string(), Value::String(msg));
    }
    out
}

pub fn rt_validate_batch_searches(searches: &Value) -> Value {
    let Some(arr) = searches.as_array() else {
        return json!({
            "ok": false,
            "error": "Error: \"searches\" must be a non-empty array of {pattern, ...} objects.",
        });
    };
    if arr.is_empty() {
        return json!({
            "ok": false,
            "error": "Error: \"searches\" must be a non-empty array of {pattern, ...} objects.",
        });
    }
    let mut items = Vec::with_capacity(arr.len());
    for (idx, spec) in arr.iter().enumerate() {
        let valid = spec
            .as_object()
            .map(|o| o.contains_key("pattern"))
            .unwrap_or(false);
        if valid {
            items.push(json!({"index": idx, "valid": true}));
        } else {
            items.push(json!({
                "index": idx,
                "valid": false,
                "error": format!("[{}] Error: each entry must have a \"pattern\" field", idx + 1),
            }));
        }
    }
    json!({"ok": true, "items": items})
}

pub fn rt_format_binary_notice(rel_path: &str, size_str: &str, video_hint: &str) -> String {
    format!(
        "[Binary file: {rel_path} ({size_str}) \u{2014} not shown. \
         Content is not valid text.{video_hint} Images are read via the native \
         image protocol; other binaries (archives, compiled objects) \
         cannot be read as text.]"
    )
}

// ═══════════════════════════════════════════════════════════════════════════
//  4. modifications.py
// ═══════════════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
pub fn mod_build_record(
    base_path: &str,
    mod_type: &str,
    path: &str,
    change_id: Option<&str>,
    generated_id: &str,
    now_ts: f64,
    conv_id: Option<&str>,
    task_id: Option<&str>,
    action: Option<&str>,
    has_original: bool,
    conv_roots: &Map<String, Value>,
    global_roots: &Map<String, Value>,
    same_git_common_as_primary: bool,
    primary_root: Option<&str>,
) -> ProjectResult<Value> {
    if let Some(cid) = change_id {
        if cid.len() != 32 || !cid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(ProjectError::value("Invalid prepared change identity"));
        }
    }
    let mut m = Map::new();
    m.insert(
        "changeId".into(),
        Value::String(change_id.unwrap_or(generated_id).to_owned()),
    );
    m.insert("type".into(), Value::String(mod_type.to_owned()));
    m.insert("path".into(), Value::String(path.to_owned()));
    m.insert("timestamp".into(), Value::from(now_ts));
    let abs_base = if base_path.is_empty() {
        String::new()
    } else {
        lexical_abspath(base_path)
    };
    m.insert("basePath".into(), Value::String(abs_base.clone()));
    if !abs_base.is_empty() {
        if let Some(prim) = primary_root {
            if !prim.is_empty() {
                for (name, st) in conv_roots {
                    if let Some(rp) = st.get("path").and_then(Value::as_str) {
                        if lexical_abspath(rp) == abs_base {
                            m.insert("root".into(), Value::String(name.clone()));
                            break;
                        }
                    }
                }
                if lexical_abspath(prim) != abs_base && same_git_common_as_primary {
                    m.insert("undoAvailable".into(), Value::Bool(false));
                }
            }
        }
        if !m.contains_key("root") {
            for (rn, rs) in global_roots {
                if let Some(rp) = rs.get("path").and_then(Value::as_str) {
                    if lexical_abspath(rp) == abs_base {
                        m.insert("root".into(), Value::String(rn.clone()));
                        break;
                    }
                }
            }
        }
    }
    if let Some(c) = conv_id.filter(|s| !s.is_empty()) {
        m.insert("convId".into(), Value::String(c.to_owned()));
    }
    if let Some(t) = task_id.filter(|s| !s.is_empty()) {
        m.insert("taskId".into(), Value::String(t.to_owned()));
    }
    match mod_type {
        "write_file" => {
            m.insert("existed".into(), Value::Bool(has_original));
        }
        "apply_diff" => {
            if has_original {
                m.insert("existed".into(), Value::Bool(true));
            }
        }
        "run_command" => {
            let norm_action = match action {
                Some("created") => "created",
                Some("deleted") => "deleted",
                Some("modified") => "modified",
                _ => "unknown",
            };
            m.insert("action".into(), Value::String(norm_action.to_owned()));
            m.insert(
                "existed".into(),
                Value::Bool(action != Some("created") || has_original),
            );
        }
        _ => {}
    }
    Ok(Value::Object(m))
}

pub fn mod_build_live_entry(mod_row: &Value, action: Option<&str>) -> Value {
    let mod_type = mod_row.get("type").and_then(Value::as_str).unwrap_or("");
    let existed = mod_row
        .get("existed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let default_action = if mod_type == "write_file" && !existed {
        "created"
    } else {
        "modified"
    };
    let effective_action = action.filter(|s| !s.is_empty()).unwrap_or(default_action);
    let mut entry = Map::new();
    entry.insert(
        "path".into(),
        mod_row
            .get("path")
            .cloned()
            .unwrap_or(Value::String(String::new())),
    );
    entry.insert(
        "changeId".into(),
        mod_row
            .get("changeId")
            .cloned()
            .unwrap_or(Value::String(String::new())),
    );
    entry.insert("source".into(), Value::String("local".to_owned()));
    if let Some(bp) = mod_row
        .get("basePath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        entry.insert("rootPath".into(), Value::String(bp.to_owned()));
    }
    entry.insert("action".into(), Value::String(effective_action.to_owned()));
    if let Some(r) = mod_row
        .get("root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        entry.insert("root".into(), Value::String(r.to_owned()));
    }
    if mod_row.get("undoAvailable").and_then(Value::as_bool) == Some(false) {
        entry.insert("undoAvailable".into(), Value::Bool(false));
    }
    Value::Object(entry)
}

// ═══════════════════════════════════════════════════════════════════════════
//  5. lanes.py, lane_cli.py, merge_queue.py, integration_radar.py, branch_landing.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn ln_format_lane_row(
    branch: &str,
    checkout: &str,
    counts_stdout: &str,
    uncommitted: usize,
    saved: &str,
    landing: Option<&str>,
) -> Value {
    let parts: Vec<&str> = counts_stdout.split_whitespace().collect();
    let (behind, ahead) = if parts.len() == 2 {
        (
            parts[0]
                .parse::<i64>()
                .ok()
                .map(Value::from)
                .unwrap_or(Value::Null),
            parts[1]
                .parse::<i64>()
                .ok()
                .map(Value::from)
                .unwrap_or(Value::Null),
        )
    } else {
        (Value::Null, Value::Null)
    };
    let saved_short: String = saved.chars().take(12).collect();
    let mut obj = Map::new();
    obj.insert("branch".into(), Value::String(branch.to_owned()));
    obj.insert("checkout".into(), Value::String(checkout.to_owned()));
    obj.insert("behind".into(), behind);
    obj.insert("ahead".into(), ahead);
    obj.insert("uncommitted".into(), Value::from(uncommitted));
    obj.insert("savedWork".into(), Value::String(saved_short));
    if let Some(l) = landing {
        obj.insert("landing".into(), Value::String(l.to_owned()));
    }
    Value::Object(obj)
}

pub fn lane_cli_env_ids(environ: &Map<String, Value>) -> Value {
    let conv = environ
        .get("TOFU_CONV_ID")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            environ
                .get("TOFU_CONVERSATION_ID")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let user = environ
        .get("TOFU_USER_ID")
        .and_then(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        })
        .unwrap_or(0)
        .max(0);
    json!({"conversation": conv, "user_id": user})
}

pub fn lane_cli_format_green(payload: &Value, audit_mode: bool, run_mode: bool) -> String {
    if audit_mode {
        let mut pairs: Vec<(String, Value)> = payload
            .get("byClass")
            .and_then(Value::as_object)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        let classes = pairs
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        let total = payload.get("total").and_then(Value::as_i64).unwrap_or(0);
        let pruned = payload
            .get("prunedCount")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let kept = payload
            .get("keptCount")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        return format!("worktrees: total={total} pruned={pruned} kept={kept} ({classes})");
    }
    if run_mode {
        let st = payload
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("None");
        let ver_src = payload
            .get("verifiedSha")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                payload
                    .get("revertCommit")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("-");
        let ver: String = ver_src.chars().take(12).collect();
        return format!("green-spine: {st} verified={ver}");
    }
    let ver: String = payload
        .get("verifiedSha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("-")
        .chars()
        .take(12)
        .collect();
    let head: String = payload
        .get("headSha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("-")
        .chars()
        .take(12)
        .collect();
    let state_name = payload
        .get("state")
        .and_then(|s| s.get("status"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("idle");
    let unverified = payload
        .get("unverifiedCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    format!("green-spine: status={state_name} verified={ver} head={head} unverified={unverified}")
}

pub fn mq_register_repo(path: &str, top: &str, version: i64) -> ProjectResult<bool> {
    let p = Path::new(path);
    let mut repos: Vec<String> = match fs::read_to_string(p) {
        Ok(text) => serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("repos").and_then(Value::as_array).cloned())
            .map(|arr| {
                arr.into_iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    if repos.iter().any(|r| r == top) {
        return Ok(false);
    }
    repos.push(top.to_owned());
    let payload = json!({"version": version, "repos": repos});
    crate::landing_ops_core::mq_atomic_write(path, &payload)?;
    Ok(true)
}

pub fn mq_registered_repos(path: &str) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("repos").and_then(Value::as_array).cloned())
        .map(|arr| {
            arr.into_iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn radar_locate_rel(parent_real: &str, name: &str, checkout_root: &str) -> Option<String> {
    let rel = Path::new(parent_real)
        .strip_prefix(Path::new(checkout_root))
        .ok()?;
    let joined = rel.join(name);
    let posix = joined.to_string_lossy().replace('\\', "/");
    let clean = posix.strip_prefix("./").unwrap_or(&posix);
    let first = clean.split('/').next().unwrap_or("");
    if first.is_empty() || first == ".git" || clean == "." {
        return None;
    }
    Some(clean.to_owned())
}

pub fn radar_writer_of(task: &Value) -> Value {
    let conv_id = task
        .get("convId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let writer = if !conv_id.is_empty() {
        conv_id.to_owned()
    } else if let Some(id_val) = task.get("id").filter(|v| !v.is_null()) {
        let s = match id_val {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        if s.is_empty() {
            String::new()
        } else {
            format!("task-{s}")
        }
    } else {
        String::new()
    };
    let title = task
        .get("config")
        .and_then(|c| c.get("convTitle"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    json!({"writer": writer, "title": title})
}

pub fn bl_merge_conflict_advice(
    unmerged_stdout: &str,
    merged_stdout: &str,
    all_generated: bool,
    paths_override: Option<&[String]>,
) -> Value {
    let paths: Vec<String> = match paths_override {
        Some(p) => p.to_vec(),
        None => {
            let mut set = BTreeSet::new();
            for entry in unmerged_stdout.split('\0') {
                if let Some((_, p)) = entry.split_once('\t') {
                    set.insert(p.to_owned());
                }
            }
            set.into_iter().collect()
        }
    };
    let advice = if !paths.is_empty() && all_generated {
        "Only generated files conflict. Merge the current branch into the \
         worktree branch, regenerate these files from the merged sources \
         with their generators (never hand-merge them), run their checks, \
         commit there, then rerun."
    } else {
        "Merge the current branch into the worktree branch, resolve and \
         commit there, then rerun."
    };
    let display_paths = if !paths.is_empty() {
        paths
    } else {
        merged_stdout
            .lines()
            .filter(|l| l.starts_with("CONFLICT"))
            .map(str::to_owned)
            .collect()
    };
    json!({"paths": display_paths, "advice": advice})
}

// ═══════════════════════════════════════════════════════════════════════════
//  6. delivery.py & task_delta_delivery.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn del_merge_task_metadata(task: &Value) -> Value {
    let mut out = task.as_object().cloned().unwrap_or_default();
    if let Some(meta) = out.get("metadata").and_then(Value::as_object).cloned() {
        for key in ["finishReason", "streamState", "aborted", "_abort_reason"] {
            if !out.contains_key(key) {
                if let Some(v) = meta.get(key) {
                    out.insert(key.to_owned(), v.clone());
                }
            }
        }
    }
    Value::Object(out)
}

#[allow(clippy::too_many_arguments)]
pub fn del_adoption_precheck(
    receipt: &Value,
    captured_same: bool,
    branch: &str,
    head: &str,
    dirty_total: i64,
    dirty_timed_out: bool,
    is_ancestor: bool,
    in_use: bool,
) -> Value {
    if !captured_same {
        return json!({"action": "save", "state": "blocked", "phase": "adoption", "reason": "checkpoint_changed_during_validation"});
    }
    let target_ref = receipt
        .get("targetRef")
        .and_then(Value::as_str)
        .unwrap_or("");
    if target_ref.is_empty() || branch != target_ref {
        return json!({"action": "save", "state": "blocked", "phase": "adoption", "reason": "target_branch_changed"});
    }
    if dirty_total != 0 || dirty_timed_out {
        return json!({"action": "save", "state": "blocked", "phase": "adoption", "reason": "canonical_dirty", "headSha": head});
    }
    if is_ancestor {
        return json!({"action": "save", "state": "delivered", "phase": "adoption", "reason": "", "headSha": head, "targetSha": head});
    }
    if in_use {
        return json!({"action": "save", "state": "blocked", "phase": "adoption", "reason": "workspace_busy", "headSha": head});
    }
    let reason = receipt.get("reason").and_then(Value::as_str).unwrap_or("");
    let head_sha = receipt.get("headSha").and_then(Value::as_str).unwrap_or("");
    if reason.starts_with("merge_conflict:") && head_sha == head {
        return json!({"action": "return_receipt"});
    }
    json!({"action": "proceed"})
}

pub fn tdd_validate_baseline_repair(row: &Value, receipt: &Value) -> ProjectResult<Value> {
    let baseline = row
        .get("origin")
        .and_then(|o| o.get("sourceSnapshot"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let checkpoint = row
        .get("checkpoint_sha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let (Some(mut base), Some(mut cp)) = (baseline, checkpoint) else {
        return Err(ProjectError::value(
            "Task delta is missing its registered immutable baseline",
        ));
    };
    let repair = receipt
        .get("repair")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty());
    if let Some(rep) = repair {
        if rep.get("originalBaselineSha").and_then(Value::as_str) != Some(base)
            || rep.get("registeredCheckpointSha").and_then(Value::as_str) != Some(cp)
        {
            return Err(ProjectError::value(
                "Conflict repair checkpoint changed; request a new owned retry",
            ));
        }
        base = rep
            .get("baselineSha")
            .and_then(Value::as_str)
            .unwrap_or(base);
        cp = rep
            .get("checkpointSha")
            .and_then(Value::as_str)
            .unwrap_or(cp);
    }
    Ok(json!({"baseline": base, "checkpoint": cp, "has_repair": repair.is_some()}))
}

pub fn tdd_format_refusal_hold(
    changed: &[String],
    reason: &str,
    paths: &[String],
    advice: &str,
) -> Value {
    let held: Vec<String> = changed
        .iter()
        .filter(|path| {
            let prefix = format!("{path}: ");
            paths
                .iter()
                .any(|item| item == *path || item.starts_with(&prefix))
        })
        .cloned()
        .collect();
    let suffix: String = paths
        .iter()
        .take(10)
        .map(|item| format!("; {item}"))
        .collect();
    let adv = if advice.is_empty() {
        String::new()
    } else {
        format!(" | {advice}")
    };
    json!({
        "reason": format!("task_delta_entangled: {reason}{suffix}{adv}"),
        "held": held,
    })
}

pub fn tdd_check_admitted(
    latest: &Value,
    current: &Value,
    row: &Value,
    repair: &Value,
) -> ProjectResult<Value> {
    let outcome = current
        .get("taskOutcome")
        .and_then(Value::as_str)
        .unwrap_or("");
    let state = current.get("state").and_then(Value::as_str).unwrap_or("");
    if outcome != "completed" || matches!(state, "delivered" | "preserved" | "closed") {
        return Ok(json!({"allowed": false}));
    }
    let cur_repair = current
        .get("repair")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let req_repair = if repair.is_object() {
        repair.clone()
    } else {
        json!({})
    };
    if cur_repair != req_repair
        || latest.get("checkpoint_sha") != row.get("checkpoint_sha")
        || latest.get("origin").and_then(|o| o.get("sourceSnapshot"))
            != row.get("origin").and_then(|o| o.get("sourceSnapshot"))
        || latest.get("state").and_then(Value::as_str) == Some("discarded")
    {
        return Err(ProjectError::value("checkpoint_changed_during_publication"));
    }
    Ok(json!({"allowed": true}))
}

// ═══════════════════════════════════════════════════════════════════════════
//  7. project_dispatch/responsibilities.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn pd_resp_control_apply(
    body: &Value,
    project: &str,
    view: &Value,
    state: &str,
) -> ProjectResult<Value> {
    if body.get("projectPath").and_then(Value::as_str) != Some(project) {
        return Err(ProjectError::project_dispatch(
            "Responsibility command project mismatch",
        ));
    }
    let mut updated = view.as_object().cloned().unwrap_or_default();
    let cur_state = updated.get("state").and_then(Value::as_str).unwrap_or("");
    if cur_state != state {
        if updated.get("revision") != body.get("expectedRevision") {
            return Err(ProjectError::project_dispatch(
                "Responsibility revision changed",
            ));
        }
        if state == "paused" && matches!(cur_state, "cancelled" | "expired" | "exhausted") {
            return Err(ProjectError::project_dispatch(
                "Terminal responsibility cannot resume",
            ));
        }
        let rev = updated.get("revision").and_then(Value::as_i64).unwrap_or(0);
        updated.insert("state".into(), Value::String(state.to_owned()));
        updated.insert("revision".into(), Value::from(rev + 1));
    }
    Ok(Value::Object(updated))
}

pub fn pd_resp_check_child(
    row: &Value,
    occurrence: &Value,
    child: &Value,
    owner: i64,
    tenant: &str,
    subject: &str,
) -> ProjectResult<bool> {
    let mut expected = row
        .get("view")
        .and_then(|v| v.get("request"))
        .and_then(|r| r.get("assignment"))
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(budget) = expected.get_mut("budget").and_then(Value::as_object_mut) {
        budget.insert(
            "deadline".into(),
            occurrence.get("deadline").cloned().unwrap_or(Value::Null),
        );
    }
    let grant = child.get("grant").unwrap_or(&Value::Null);
    let g_owner = grant.get("owner").and_then(strict_i64);
    let g_rev = grant.get("bindingRevision").and_then(strict_i64);
    let row_rev = row.get("bindingRevision").and_then(strict_i64);
    if child.get("request") != Some(&expected)
        || g_owner != Some(owner)
        || grant.get("tenant").and_then(Value::as_str) != Some(tenant)
        || grant.get("subject").and_then(Value::as_str) != Some(subject)
        || g_rev.is_none()
        || g_rev != row_rev
    {
        return Err(ProjectError::project_dispatch(
            "Deterministic child differs from frozen human authorization",
        ));
    }
    Ok(true)
}

pub fn pd_resp_occurrence_update(
    view: &Value,
    occurrence_id: &str,
    status: &str,
    assignment_id: Option<&str>,
) -> ProjectResult<Value> {
    let mut updated = view.as_object().cloned().unwrap_or_default();
    let occs = updated
        .get_mut("occurrences")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| ProjectError::project_dispatch("Missing occurrences list"))?;
    let occ = occs
        .iter_mut()
        .find(|o| o.get("occurrenceId").and_then(Value::as_str) == Some(occurrence_id))
        .ok_or_else(|| ProjectError::project_dispatch("Occurrence not found"))?;
    let cur_status = occ.get("status").and_then(Value::as_str).unwrap_or("");
    if matches!(cur_status, "completed" | "failed" | "cancelled") {
        let occ_out = occ.clone();
        return Ok(
            json!({"view": Value::Object(updated), "occurrence": occ_out, "changed": false}),
        );
    }
    let cur_aid = occ.get("assignmentId").and_then(Value::as_str);
    let bump = cur_status != status || (assignment_id.is_some() && cur_aid != assignment_id);
    if let Some(aid) = assignment_id {
        if let Some(existing) = cur_aid {
            if existing != aid {
                return Err(ProjectError::project_dispatch(
                    "Child assignment association changed",
                ));
            }
        }
    }
    if let Some(o_map) = occ.as_object_mut() {
        o_map.insert("status".into(), Value::String(status.to_owned()));
        if let Some(aid) = assignment_id {
            o_map.insert("assignmentId".into(), Value::String(aid.to_owned()));
        }
    }
    let occ_out = occ.clone();
    if bump {
        let rev = updated.get("revision").and_then(Value::as_i64).unwrap_or(0);
        updated.insert("revision".into(), Value::from(rev + 1));
    }
    Ok(json!({"view": Value::Object(updated), "occurrence": occ_out, "changed": true}))
}

pub fn pd_resp_parse_run_id(occurrence_id: &str) -> Option<String> {
    let (run_id, step_id) = occurrence_id.rsplit_once(':')?;
    if step_id == "responsibility" && run_id.starts_with("ar_") {
        Some(run_id.to_owned())
    } else {
        None
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  8. project_dispatch/scope_changes.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn pd_sc_validate_attempt(
    revocation: &Value,
    attempt: &Value,
    owner: i64,
    owner_matches: bool,
) -> ProjectResult<bool> {
    let assoc = revocation.get("execution").unwrap_or(&Value::Null);
    if !attempt.is_object()
        || !owner_matches
        || attempt.get("attemptId") != assoc.get("attemptId")
        || attempt.get("turnId") != assoc.get("turnId")
        || attempt.get("conversationId") != revocation.get("recipientId")
    {
        return Err(ProjectError::project_dispatch(
            "Existing cancellation association is unavailable or changed",
        ));
    }
    let _ = owner;
    Ok(true)
}

pub fn pd_sc_cancel_precheck(
    revocation: &Value,
    status: &Value,
    terminal_statuses: &[String],
) -> ProjectResult<Value> {
    let term: HashSet<&str> = terminal_statuses.iter().map(String::as_str).collect();
    let s = status.as_str().unwrap_or("");
    if term.contains(s) {
        return Ok(
            json!({"done": true, "outcome": {"state": "terminal", "status": s, "error": ""}}),
        );
    }
    if s != "pending" && s != "running" {
        return Err(ProjectError::project_dispatch(
            "Unknown existing attempt status",
        ));
    }
    if revocation
        .get("cancellation")
        .and_then(|c| c.get("state"))
        .and_then(Value::as_str)
        == Some("signaled")
    {
        return Ok(
            json!({"done": true, "outcome": revocation.get("cancellation").cloned().unwrap_or(Value::Null)}),
        );
    }
    Ok(json!({"done": false}))
}

pub fn pd_sc_cancel_postcheck(
    attempt_id: &str,
    response: &Value,
    observed_status: &Value,
    terminal_statuses: &[String],
) -> ProjectResult<Value> {
    if !response.is_object()
        || response.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
    {
        return Err(ProjectError::project_dispatch(
            "Cancellation owner returned no exact receipt",
        ));
    }
    let term: HashSet<&str> = terminal_statuses.iter().map(String::as_str).collect();
    if let Some(obs) = observed_status.as_str() {
        if term.contains(obs) {
            return Ok(json!({"state": "terminal", "status": obs, "error": ""}));
        }
    }
    if response.get("status").and_then(Value::as_str) == Some("abort_signaled") {
        return Ok(json!({"state": "signaled", "status": "abort_signaled", "error": ""}));
    }
    if response.get("status").and_then(Value::as_str) == Some("cancelled")
        && response.get("cancelled").and_then(Value::as_bool) == Some(true)
    {
        return Ok(json!({"state": "terminal", "status": "cancelled", "error": ""}));
    }
    Err(ProjectError::project_dispatch(
        "Cancellation outcome is not durably confirmed",
    ))
}

pub fn pd_sc_build_view(change: &Value, evidence_by_recipient: &Map<String, Value>) -> Value {
    let revocations = change
        .get("revocations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let stop_confirmed = revocations.iter().all(|r| {
        matches!(
            r.get("cancellation")
                .and_then(|c| c.get("state"))
                .and_then(Value::as_str),
            Some("unbound" | "terminal")
        )
    });
    let mut notifs = change
        .get("notifications")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for n in &mut notifs {
        if let Some(obj) = n.as_object_mut() {
            let mut ev = Value::Null;
            if obj.get("state").and_then(Value::as_str) == Some("submitted") {
                if let Some(rid) = obj.get("recipientId").and_then(Value::as_str) {
                    if let Some(orig) = evidence_by_recipient.get(rid).and_then(Value::as_object) {
                        ev = json!({
                            "id": orig.get("id").cloned().unwrap_or(Value::Null),
                            "revision": orig.get("revision").cloned().unwrap_or(Value::Null),
                            "state": orig.get("state").cloned().unwrap_or(Value::Null),
                            "decision": orig.get("decision").cloned().unwrap_or(Value::Null),
                        });
                    }
                }
            }
            obj.insert("messageEvidence".into(), ev);
        }
    }
    json!({
        "changeId": change.get("changeId").cloned().unwrap_or(Value::Null),
        "request": change.get("request").cloned().unwrap_or(Value::Null),
        "createdAt": change.get("createdAt").cloned().unwrap_or(Value::Null),
        "revocations": revocations,
        "notifications": notifs,
        "authorityRevoked": true,
        "stopConfirmed": stop_confirmed,
    })
}

pub fn pd_sc_notification_body(change: &Value) -> Value {
    let cid = change.get("changeId").and_then(Value::as_str).unwrap_or("");
    let req = change.get("request").unwrap_or(&Value::Null);
    let kind = req.get("kind").and_then(Value::as_str).unwrap_or("");
    let note = req.get("note").and_then(Value::as_str).unwrap_or("");
    json!({
        "kind": "steer",
        "idempotency_key": format!("scope-change:{cid}"),
        "content": format!(
            "Scope change {cid} ({kind}). Pinned existing grants were revoked; \
             this passive notice grants no execution authority.\n{note}"
        ),
    })
}

// ═══════════════════════════════════════════════════════════════════════════
//  9. project_dispatch/pending_wakes.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn pd_wake_retain_entry(
    wakes: &Map<String, Value>,
    entry: &str,
    kind: &str,
    error_type: &str,
    error_msg: &str,
    fields: &Map<String, Value>,
    now_ms: i64,
) -> Value {
    if wakes.contains_key(entry) {
        return json!({"changed": false, "proposed": Value::Null});
    }
    let mut proposed = Map::new();
    proposed.insert("kind".into(), Value::String(kind.to_owned()));
    for (k, v) in fields {
        let truthy = match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
        };
        if truthy {
            proposed.insert(k.clone(), v.clone());
        }
    }
    let err_full = format!("{error_type}: {error_msg}");
    let err_trunc: String = err_full.chars().take(256).collect();
    proposed.insert("since".into(), Value::from(now_ms));
    proposed.insert("error".into(), Value::String(err_trunc));
    proposed.insert("signalId".into(), Value::Null);
    json!({"changed": true, "proposed": Value::Object(proposed)})
}

pub fn pd_wake_plan_process(entries: &Map<String, Value>, due: Option<&[String]>) -> Value {
    let due_set: Option<HashSet<&str>> = due.map(|d| d.iter().map(String::as_str).collect());
    let mut sources = Vec::new();
    let mut actions = Vec::new();
    let mut selected_count = 0usize;
    for (name, entry) in entries {
        if let Some(ref ds) = due_set {
            if !ds.contains(name.as_str()) {
                continue;
            }
        }
        selected_count += 1;
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "source" => {
                if let Some(sid) = entry.get("sourceAttemptId").and_then(Value::as_str) {
                    sources.push(Value::String(sid.to_owned()));
                }
            }
            "recipient" => {
                actions.push(json!({
                    "kind": "recipient",
                    "name": name,
                    "recipientId": entry.get("recipientId").cloned().unwrap_or(Value::Null),
                }));
            }
            "dependents" => {
                actions.push(json!({
                    "kind": "dependents",
                    "name": name,
                    "assignmentId": entry.get("assignmentId").cloned().unwrap_or(Value::Null),
                }));
            }
            "project" => {
                actions.push(json!({"kind": "project", "name": name}));
            }
            _ => {}
        }
    }
    json!({"selected_count": selected_count, "sources": sources, "actions": actions})
}

pub fn pd_wake_validate_page(page: &Value, cursor: &str, limit: usize) -> ProjectResult<Value> {
    let Some(arr) = page.as_array() else {
        return Err(ProjectError::value("Invalid pending wake page"));
    };
    if arr.len() > limit {
        return Err(ProjectError::value("Invalid pending wake page"));
    }
    let mut cur = cursor.to_owned();
    let mut items = Vec::new();
    for item in arr {
        let Some(k) = item.get("key").and_then(Value::as_str) else {
            return Err(ProjectError::value("Invalid pending wake cursor"));
        };
        if k <= cur.as_str() {
            return Err(ProjectError::value("Invalid pending wake cursor"));
        }
        let Some(val) = item.get("value").and_then(Value::as_object) else {
            return Err(ProjectError::value("Invalid pending wake cursor"));
        };
        cur = k.to_owned();
        let has_wakes = val
            .get("wakes")
            .and_then(Value::as_object)
            .map(|w| !w.is_empty())
            .unwrap_or(false);
        if has_wakes {
            items.push(json!({
                "key": k,
                "owner": val.get("owner").cloned().unwrap_or(Value::Null),
                "projectPath": val.get("projectPath").cloned().unwrap_or(Value::Null),
                "wakes": val.get("wakes").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    Ok(json!({"cursor": cur, "items": items, "done": arr.len() < limit}))
}

// ═══════════════════════════════════════════════════════════════════════════
//  10. project_dispatch/request_budget.py & recovery.py
// ═══════════════════════════════════════════════════════════════════════════

pub fn pd_budget_register_account(
    rows: &[Value],
    identity: &str,
    proposed: &Value,
    task_id: &str,
    account: &Value,
) -> ProjectResult<Value> {
    let Some(old) = rows
        .iter()
        .find(|r| r.get("id").and_then(Value::as_str) == Some(identity))
    else {
        return Ok(json!({"action": "append_row", "row": proposed}));
    };
    for key in [
        "coordinatorId",
        "bindingRevision",
        "authorizationSource",
        "tenant",
        "subject",
    ] {
        if old.get(key) != proposed.get(key) {
            return Err(ProjectError::permission(
                "Original request account identity changed",
            ));
        }
    }
    let accounts = old
        .get("accounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if let Some(prior) = accounts
        .iter()
        .find(|a| a.get("taskId").and_then(Value::as_str) == Some(task_id))
    {
        if prior != account {
            return Err(ProjectError::permission(
                "A physical source account cannot be replenished",
            ));
        }
        return Ok(json!({"action": "existing"}));
    }
    Ok(json!({"action": "append_account"}))
}

pub fn pd_rec_extract_settings_project(
    metadata: &Value,
    require_coordinator_source: bool,
) -> Option<String> {
    let settings = metadata.get("settings").and_then(Value::as_object)?;
    if require_coordinator_source {
        let cs = settings.get("_coordinatorSource")?;
        let truthy = match cs {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
        };
        if !truthy {
            return None;
        }
    }
    let raw = settings
        .get("canonicalProjectPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            settings
                .get("projectPath")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

pub fn pd_rec_validate_persisted_page(page: &Value, cursor: &str) -> ProjectResult<Value> {
    let Some(arr) = page.as_array() else {
        return Err(ProjectError::value(
            "Invalid bounded project dispatch recovery page",
        ));
    };
    if arr.len() > 4 {
        return Err(ProjectError::value(
            "Invalid bounded project dispatch recovery page",
        ));
    }
    let mut cur = cursor.to_owned();
    let mut rows = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(k) = item.get("key").and_then(Value::as_str) else {
            return Err(ProjectError::value(
                "Invalid project dispatch recovery cursor/binding",
            ));
        };
        if k.is_empty() || k <= cur.as_str() {
            return Err(ProjectError::value(
                "Invalid project dispatch recovery cursor/binding",
            ));
        }
        let Some(val) = item.get("value").and_then(Value::as_object) else {
            return Err(ProjectError::value(
                "Invalid project dispatch recovery cursor/binding",
            ));
        };
        cur = k.to_owned();
        rows.push(json!({"key": k, "value": Value::Object(val.clone())}));
    }
    Ok(json!({"cursor": cur, "rows": rows}))
}

pub fn pd_rec_latest_worker_assignment_id(rows: &[Value], conversation_id: &str) -> Option<String> {
    rows.iter()
        .filter(|r| {
            r.get("request")
                .and_then(|req| req.get("recipientId"))
                .and_then(Value::as_str)
                == Some(conversation_id)
        })
        .max_by(|a, b| {
            let ta = a
                .get("grant")
                .and_then(|g| g.get("createdAt"))
                .and_then(Value::as_f64)
                .unwrap_or(f64::NEG_INFINITY);
            let tb = b
                .get("grant")
                .and_then(|g| g.get("createdAt"))
                .and_then(Value::as_f64)
                .unwrap_or(f64::NEG_INFINITY);
            ta.partial_cmp(&tb).unwrap_or(std::cmp::Ordering::Equal)
        })
        .and_then(|r| r.get("id").and_then(Value::as_str))
        .map(str::to_owned)
}

// ═══════════════════════════════════════════════════════════════════════════
//  11. project_dispatch/repository.py & segmented.py
// ═══════════════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
pub fn pd_repo_authorize_batch_precheck(
    value: &Value,
    identity: &str,
    manifest: &Value,
    granter: &Map<String, Value>,
    ids: &[String],
    children_len: usize,
    storage_version: i64,
    max_batches: usize,
    max_assignments: usize,
    deadline: Option<f64>,
    created_at: f64,
) -> ProjectResult<Value> {
    let batches = value
        .get("batches")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let assignments = value
        .get("assignments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if let Some(old) = batches
        .iter()
        .find(|r| r.get("id").and_then(Value::as_str) == Some(identity))
    {
        if old != manifest {
            return Err(ProjectError::project_dispatch(
                "Batch command identity reused with changed request/granter",
            ));
        }
        let old_ids = old
            .get("assignmentIds")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for mid_v in old_ids {
            let mid = mid_v.as_str().unwrap_or("");
            let Some(member) = assignments
                .iter()
                .find(|a| a.get("id").and_then(Value::as_str) == Some(mid))
            else {
                return Err(ProjectError::project_dispatch(
                    "Assignment not found in owned project",
                ));
            };
            let grant = member.get("grant").and_then(Value::as_object);
            for (k, v) in granter {
                if grant.and_then(|g| g.get(k)) != Some(v) {
                    return Err(ProjectError::project_dispatch(
                        "Batch command identity reused with changed request/granter",
                    ));
                }
            }
        }
        return Ok(json!({"replay": true, "manifest": old}));
    }
    if storage_version == 1 && batches.len() >= max_batches {
        return Err(ProjectError::project_dispatch(
            "Dispatch batch capacity reached; no evidence evicted",
        ));
    }
    if storage_version == 1 && assignments.len() + children_len > max_assignments {
        return Err(ProjectError::project_dispatch(
            "Dispatch assignment capacity reached; no evidence evicted",
        ));
    }
    let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();
    if assignments.iter().any(|r| {
        r.get("id")
            .and_then(Value::as_str)
            .map(|id| id_set.contains(id))
            .unwrap_or(false)
    }) {
        return Err(ProjectError::project_dispatch(
            "Batch child identity already exists without manifest",
        ));
    }
    if let Some(dl) = deadline {
        if dl <= created_at {
            return Err(ProjectError::project_dispatch("Dispatch batch expired"));
        }
    }
    Ok(json!({"replay": false}))
}

pub fn pd_repo_authorize_request_selection(assignment_id: &str, request: &Value) -> Value {
    let mut assignments = vec![Value::String(assignment_id.to_owned())];
    if let Some(deps) = request.get("dependencies").and_then(Value::as_array) {
        for dep in deps {
            if let Some(aid) = dep.get("assignmentId").and_then(Value::as_str) {
                assignments.push(Value::String(aid.to_owned()));
            }
        }
    }
    if let Some(rw) = request
        .get("reworkOf")
        .and_then(|r| r.get("assignmentId"))
        .and_then(Value::as_str)
    {
        assignments.push(Value::String(rw.to_owned()));
    }
    let mut request_budgets = Vec::new();
    let mut first_of_budgets = Vec::new();
    let mut sources = Vec::new();
    let mut cohort = true;
    let delegation = request.get("delegation").and_then(Value::as_object);
    let budget = delegation
        .and_then(|d| d.get("policy"))
        .and_then(|p| p.get("requestBudgetId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(b) = budget {
        request_budgets.push(Value::String(b.to_owned()));
        first_of_budgets.push(Value::String(b.to_owned()));
        cohort = false;
        if request
            .get("profile")
            .and_then(|p| p.get("mode"))
            .and_then(Value::as_str)
            == Some("coordinator")
        {
            if let Some(att) = delegation
                .and_then(|d| d.get("attemptId"))
                .and_then(Value::as_str)
            {
                sources.push(Value::String(att.to_owned()));
            }
        }
    } else if let Some(att) = delegation
        .and_then(|d| d.get("attemptId"))
        .and_then(Value::as_str)
    {
        sources.push(Value::String(att.to_owned()));
    }
    let mut fences = Vec::new();
    if let Some(wake) = request.get("coordinatorWake").and_then(Value::as_object) {
        if let Some(pin_aid) = wake
            .get("predecessor")
            .and_then(|p| p.get("assignmentId"))
            .and_then(Value::as_str)
        {
            fences.push(json!(["assignments", pin_aid]));
        }
        if let Some(b) = budget {
            fences.push(json!(["requestBudgets", b]));
        }
    }
    json!({
        "assignments": assignments,
        "requestBudgets": request_budgets,
        "firstOfBudgets": first_of_budgets,
        "sources": sources,
        "cohort": cohort,
        "fences": fences,
    })
}

pub fn pd_repo_validate_point_doc(ident: &str, document: &Value) -> ProjectResult<Value> {
    let envelope = document.get("value").and_then(Value::as_object);
    let record = envelope.and_then(|e| e.get("record"));
    let seq = envelope
        .and_then(|e| e.get("sequence"))
        .and_then(strict_i64);
    let ver = document.get("version").and_then(strict_i64);
    let Some(rec) = record.filter(|r| r.is_object()) else {
        return Err(ProjectError::value(
            "Dispatch assignment point read changed identity",
        ));
    };
    if rec.get("id").and_then(Value::as_str) != Some(ident)
        || seq.map(|s| s < 1).unwrap_or(true)
        || ver.map(|v| v < 1).unwrap_or(true)
    {
        return Err(ProjectError::value(
            "Dispatch assignment point read changed identity",
        ));
    }
    Ok(json!({"record": rec, "version": ver.unwrap_or(0)}))
}

pub fn pd_repo_check_bind_execution(
    assignment: &Value,
    admission: &Value,
    actual_admission: &Value,
    association: &Map<String, Value>,
    source: Option<&str>,
    all_assignments: &[Value],
) -> ProjectResult<Value> {
    if let Some(exec) = assignment.get("execution").and_then(Value::as_object) {
        let mut current = Map::new();
        for k in association.keys() {
            if let Some(v) = exec.get(k) {
                current.insert(k.clone(), v.clone());
            }
        }
        if &current != association {
            return Err(ProjectError::project_dispatch(
                "Execution association is immutable",
            ));
        }
        return Ok(json!({"existing": true}));
    }
    if assignment
        .get("grant")
        .and_then(|g| g.get("revoked"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        let aid = assignment.get("id").and_then(Value::as_str).unwrap_or("");
        let cid = assignment
            .get("request")
            .and_then(|r| r.get("coordinatorId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return Err(ProjectError::project_dispatch(format!(
            "REVOKED:Grant revoked (assignment {aid}, Coordinator conversation {cid})"
        )));
    }
    if actual_admission != admission {
        return Err(ProjectError::project_dispatch(
            "Admission tenant/recipient/revision mismatch",
        ));
    }
    if let Some(src) = source {
        let aid = assignment.get("id").and_then(Value::as_str).unwrap_or("");
        let newer = all_assignments.iter().rev().find(|c| {
            let req = c.get("request").unwrap_or(&Value::Null);
            let has_wake = req
                .get("coordinatorWake")
                .map(|w| !w.is_null() && w != &Value::Bool(false))
                .unwrap_or(false);
            has_wake
                && req
                    .get("delegation")
                    .and_then(|d| d.get("attemptId"))
                    .and_then(Value::as_str)
                    == Some(src)
        });
        if newer.and_then(|n| n.get("id").and_then(Value::as_str)) != Some(aid) {
            return Err(ProjectError::project_dispatch(
                "Coordinator wake was superseded before birth",
            ));
        }
    }
    Ok(json!({"existing": false}))
}

pub fn pd_seg_check_legacy(
    value: &Value,
    binding: &Value,
    format_tag: &str,
) -> ProjectResult<Value> {
    if value.get("format").and_then(Value::as_str) == Some(format_tag) {
        if value.get("binding") != Some(binding) {
            return Err(ProjectError::value("Dispatch cutover owner changed"));
        }
        let original = value.get("original").cloned().unwrap_or(Value::Null);
        if !original.is_null() {
            let computed = sha256_hex(canonical_json_str(&original).as_bytes());
            if value.get("digest").and_then(Value::as_str) != Some(computed.as_str()) {
                return Err(ProjectError::value("Dispatch frozen evidence changed"));
            }
        }
        return Ok(json!({"is_marker": true, "original": original}));
    }
    Ok(json!({"is_marker": false}))
}

pub fn pd_seg_validate_budget_index_page(
    page: &Value,
    repo_key: &str,
    prefix: &str,
    max_rows: usize,
) -> ProjectResult<Vec<Value>> {
    let Some(arr) = page.as_array() else {
        return Err(ProjectError::value("Invalid dispatch page"));
    };
    if arr.len() > max_rows {
        return Err(ProjectError::value("Invalid dispatch page"));
    }
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut after = String::new();
    let mut items = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(item) = entry.get("value").and_then(Value::as_object) else {
            return Err(ProjectError::value("Invalid dispatch budget index"));
        };
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            return Err(ProjectError::value("Invalid dispatch budget index"));
        };
        let Some(seq) = item.get("sequence").and_then(strict_i64) else {
            return Err(ProjectError::value("Invalid dispatch budget index"));
        };
        if seq < 1 || !seen.insert(id.to_owned()) {
            return Err(ProjectError::value("Invalid dispatch budget index"));
        }
        let expected_key = format!("{repo_key}:indexes:{prefix}{seq:020}");
        let entry_key = entry.get("key").and_then(Value::as_str).unwrap_or("");
        if entry_key != expected_key || entry_key <= after.as_str() {
            return Err(ProjectError::value("Invalid dispatch budget index"));
        }
        after = entry_key.to_owned();
        items.push(json!({"id": id, "sequence": seq}));
    }
    Ok(items)
}

pub fn pd_seg_validate_doc_envelope(
    ident: &str,
    expected_id: &str,
    envelope: &Value,
    expected_seq: Option<i64>,
    err_msg: &str,
) -> ProjectResult<Value> {
    let Some(env_obj) = envelope.as_object() else {
        return Err(ProjectError::value(err_msg));
    };
    let Some(record) = env_obj.get("record").filter(|r| r.is_object()) else {
        return Err(ProjectError::value(err_msg));
    };
    let Some(seq) = env_obj.get("sequence").and_then(strict_i64) else {
        return Err(ProjectError::value(err_msg));
    };
    if expected_id != ident || seq < 1 {
        return Err(ProjectError::value(err_msg));
    }
    if let Some(exp) = expected_seq {
        if seq != exp {
            return Err(ProjectError::value(err_msg));
        }
    }
    Ok(json!({"record": record, "sequence": seq}))
}

pub fn pd_seg_index_check_fields(
    record: &Value,
    budget: Option<&str>,
    source: Option<&str>,
) -> bool {
    let delegation = record
        .get("request")
        .and_then(|r| r.get("delegation"))
        .and_then(Value::as_object);
    if let Some(b) = budget {
        let got = delegation
            .and_then(|d| d.get("policy"))
            .and_then(|p| p.get("requestBudgetId"))
            .and_then(Value::as_str);
        if got != Some(b) {
            return false;
        }
    }
    if let Some(s) = source {
        let got = delegation
            .and_then(|d| d.get("attemptId"))
            .and_then(Value::as_str);
        if got != Some(s) {
            return false;
        }
    }
    true
}

// Keep BTreeMap imported and used via unit tests or helpers
pub fn pd_seg_sort_sequences(items: &[(String, i64)]) -> Vec<String> {
    let mut by_seq: BTreeMap<(i64, usize), String> = BTreeMap::new();
    for (idx, (id, seq)) in items.iter().enumerate() {
        by_seq.insert((*seq, idx), id.clone());
    }
    by_seq.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scan_plan_and_scope_label() {
        assert_eq!(
            tl_search_scope_label(&json!({"include": "*.py", "path": "src"})),
            " in *.py (src)"
        );
        assert_eq!(tl_cp_timeout(&json!(10), Some(5), 2.0), Some(10));
        assert_eq!(tl_cp_timeout(&json!(true), None, 1.0), None);
        let mut roots = Map::new();
        roots.insert("app".into(), json!({"path": "/a/app"}));
        let res = scan_plan_add_root("/b/app", None, "ro", Some("/a/app"), &roots).unwrap();
        assert_eq!(res["name"], "app_2");
        assert_eq!(res["access"], "ro");
    }

    #[test]
    fn test_resp_and_scope_change_state_machines() {
        let updated = pd_resp_control_apply(
            &json!({"projectPath": "/p", "expectedRevision": 2}),
            "/p",
            &json!({"state": "active", "revision": 2}),
            "paused",
        )
        .unwrap();
        assert_eq!(updated["state"], "paused");
        assert_eq!(updated["revision"], 3);
        assert_eq!(
            pd_resp_parse_run_id("ar_123:responsibility").as_deref(),
            Some("ar_123")
        );
        assert_eq!(pd_resp_parse_run_id("x:other"), None);
    }

    #[test]
    fn test_wake_and_seg_helpers() {
        let wakes = Map::new();
        let ret = pd_wake_retain_entry(
            &wakes,
            "project",
            "project",
            "RuntimeError",
            "boom",
            &Map::new(),
            1234,
        );
        assert_eq!(ret["changed"], true);
        assert_eq!(ret["proposed"]["error"], "RuntimeError: boom");
        assert_eq!(
            pd_seg_sort_sequences(&[("b".into(), 2), ("a".into(), 1)]),
            vec!["a".to_owned(), "b".to_owned()]
        );
    }
}
