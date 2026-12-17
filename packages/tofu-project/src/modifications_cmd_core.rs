//! Pure-Rust journal index/log parsing, span location, undo target validation,
//! command environment sanitization, `/proc` stdin detection, and journal lock
//! helpers for `modifications`, `run_command`, and `journal_locks`.
//!
//! Zero `unsafe`, zero new crates.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

use crate::error::{ProjectError, ProjectResult};
use crate::fs_compat::{open_regular_nofollow, read_regular_nofollow_bounded};
use crate::undo_intents_core::up_validate_reference;

fn read_regular_utf8_bounded(path: &Path, max_bytes: u64) -> Option<String> {
    let bytes = read_regular_nofollow_bounded(path, max_bytes).ok()?;
    String::from_utf8(bytes).ok()
}

// ═══════════════════════════════════════════════════════════════════════════
//  Pure-Rust RFC 1321 MD5 (for session_id = md5(base_path)[:12])
// ═══════════════════════════════════════════════════════════════════════════

pub use tofu_bytes_util::md5_hex;

// ═══════════════════════════════════════════════════════════════════════════
//  modifications helpers
// ═══════════════════════════════════════════════════════════════════════════

fn is_valid_record_name(name: &str) -> bool {
    // r'(\d{20}-\d{12})-([0-9a-f]{32})\.json' (71 chars)
    let b = name.as_bytes();
    if b.len() != 71 || !name.ends_with(".json") {
        return false;
    }
    b[0..20].iter().all(u8::is_ascii_digit)
        && b[20] == b'-'
        && b[21..33].iter().all(u8::is_ascii_digit)
        && b[33] == b'-'
        && b[34..66]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

fn is_hex_lower(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn is_payload_ref(val: &Value) -> bool {
    val.as_object()
        .and_then(|m| m.get("undoPayload"))
        .and_then(Value::as_u64)
        == Some(1)
}

/// Build the existing project file receipt for a committed native creation.
pub fn created_file_receipt(reference: &Value, output: &str) -> Value {
    json!({
        "file_receipts_version":1,
        "output":output,
        "file_changes":[{
            "changeId":reference["changeId"],
            "path":reference["path"],
            "action":"created",
        }],
    })
}

/// A creation receipt must belong to this exact native write confirmation.
pub fn created_file_output(reference: &Value, result: &str) -> Option<String> {
    if reference["kind"] != "project_file_write" {
        return None;
    }
    let receipt: Value = serde_json::from_str(result).ok()?;
    let output = receipt["output"].as_str()?;
    (receipt == created_file_receipt(reference, output)).then(|| output.to_owned())
}

/// Recognize a settled receipt whose displayed filename may have been redacted.
pub fn settled_creation_status(reference: &Value, result: &str) -> Option<bool> {
    let receipt: Value = serde_json::from_str(result).ok()?;
    if receipt["file_receipts_version"] != 1 {
        return None;
    }
    let Some((path, output)) = receipt["file_changes"][0]["path"]
        .as_str()
        .zip(receipt["output"].as_str())
    else {
        return Some(false);
    };
    let mut display_reference = reference.clone();
    display_reference["path"] = json!(path);
    Some(receipt == created_file_receipt(&display_reference, output))
}

pub fn mc_validate_records(records: &[Value]) -> ProjectResult<()> {
    for rec in records {
        let Some(obj) = rec.as_object() else {
            return Err(ProjectError::value("Invalid modification journal record"));
        };
        let ok_type = obj
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let ok_path = obj
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !ok_type || !ok_path {
            return Err(ProjectError::value("Invalid modification journal record"));
        }
        for name in ["basePath", "taskId", "convId", "changeId", "journalKey"] {
            if let Some(v) = obj.get(name) {
                if !v.is_null() && !v.is_string() {
                    return Err(ProjectError::value(
                        "Invalid modification journal attribution",
                    ));
                }
            }
        }
    }
    for rec in records {
        if let Some(obj) = rec.as_object() {
            for field in ["originalContent", "reversePatch"] {
                if let Some(val) = obj.get(field) {
                    if is_payload_ref(val) {
                        up_validate_reference(val)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn parse_log_bytes(data: &[u8]) -> ProjectResult<Vec<Value>> {
    let Some(complete) = data.iter().rposition(|&b| b == b'\n') else {
        return Ok(Vec::new());
    };
    let mut records = Vec::new();
    for line in data[..complete].split(|&b| b == b'\n') {
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let rec: Value = serde_json::from_slice(line)
            .map_err(|_| ProjectError::value("Invalid modification journal tail record"))?;
        mc_validate_records(std::slice::from_ref(&rec))?;
        records.push(rec);
    }
    Ok(records)
}

pub fn mc_parse_log_records(raw_b64: &str) -> ProjectResult<Vec<Value>> {
    let bytes = B64
        .decode(raw_b64)
        .map_err(|e| ProjectError::value(format!("invalid base64: {e}")))?;
    parse_log_bytes(&bytes)
}

fn stat_identity_vec(m: &fs::Metadata) -> Value {
    json!([
        crate::fs_compat::meta_dev(m),
        crate::fs_compat::meta_ino(m),
        m.len(),
        crate::fs_compat::meta_mtime_ns(m),
        crate::fs_compat::meta_ctime_ns(m),
    ])
}

pub fn mc_clean_stale_tmp(session_dir: &str, records_dir: &str, now_s: f64, min_age_s: f64) -> i64 {
    let mut cleaned = 0i64;
    let dirs = [(session_dir, ".modifications_"), (records_dir, ".record-")];
    for (dir, prefix) in dirs {
        let Ok(rd) = fs::read_dir(dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(prefix) || !name.ends_with(".tmp") {
                continue;
            }
            let p = entry.path();
            let Ok(meta) = fs::metadata(&p) else {
                continue;
            };
            let mtime = crate::fs_compat::meta_mtime_secs_f64(&meta);
            if now_s - mtime < min_age_s {
                continue;
            }
            if fs::remove_file(&p).is_ok() {
                cleaned += 1;
            }
        }
    }
    cleaned
}

pub fn mc_read_index_file(index_path: &str, raw_b64: Option<&str>) -> ProjectResult<Value> {
    let bytes = if let Some(b64) = raw_b64 {
        B64.decode(b64)
            .map_err(|e| ProjectError::value(format!("invalid base64: {e}")))?
    } else {
        let p = Path::new(index_path);
        match read_regular_nofollow_bounded(p, MAX_PAYLOAD_BYTES as u64) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json!({
                    "found": false,
                    "size": 0,
                    "data": {"modifications": []},
                    "absorbed": [],
                }));
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return Ok(json!({
                    "permission_denied": true,
                    "error": format!("read {index_path}: {e}"),
                }));
            }
            Err(e) => return Err(ProjectError::os(format!("read {index_path}: {e}"))),
        }
    };
    let size = bytes.len();
    let data: Value = serde_json::from_slice(&bytes)
        .map_err(|e| ProjectError::value(format!("Invalid modification journal envelope: {e}")))?;
    let Some(obj) = data.as_object() else {
        return Err(ProjectError::value("Invalid modification journal envelope"));
    };
    let Some(mods) = obj.get("modifications").and_then(Value::as_array) else {
        return Err(ProjectError::value("Invalid modification journal envelope"));
    };
    let absorbed_val = obj.get("absorbedRecords");
    let mut absorbed: Vec<String> = Vec::new();
    if let Some(av) = absorbed_val {
        let Some(arr) = av.as_array() else {
            return Err(ProjectError::value("Invalid modification journal envelope"));
        };
        for item in arr {
            let Some(name) = item.as_str() else {
                return Err(ProjectError::value("Invalid modification journal envelope"));
            };
            if !is_valid_record_name(name) {
                return Err(ProjectError::value("Invalid modification journal envelope"));
            }
            absorbed.push(name.to_owned());
        }
    }
    mc_validate_records(mods)?;
    Ok(json!({
        "found": true,
        "size": size,
        "data": data,
        "absorbed": absorbed,
    }))
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    i
}

/// Skip a single JSON value starting at `start`, returning the byte offset immediately after it.
fn scan_json_value(b: &[u8], start: usize) -> ProjectResult<usize> {
    let i = skip_ws(b, start);
    if i >= b.len() {
        return Err(ProjectError::value("Invalid modification journal envelope"));
    }
    match b[i] {
        b'"' => scan_json_string(b, i),
        b'{' => {
            let mut pos = skip_ws(b, i + 1);
            if pos < b.len() && b[pos] == b'}' {
                return Ok(pos + 1);
            }
            loop {
                if pos >= b.len() || b[pos] != b'"' {
                    return Err(ProjectError::value("Invalid modification journal envelope"));
                }
                pos = scan_json_string(b, pos)?;
                pos = skip_ws(b, pos);
                if pos >= b.len() || b[pos] != b':' {
                    return Err(ProjectError::value("Invalid modification journal envelope"));
                }
                pos = scan_json_value(b, pos + 1)?;
                pos = skip_ws(b, pos);
                if pos >= b.len() {
                    return Err(ProjectError::value("Invalid modification journal envelope"));
                }
                if b[pos] == b',' {
                    pos = skip_ws(b, pos + 1);
                } else if b[pos] == b'}' {
                    return Ok(pos + 1);
                } else {
                    return Err(ProjectError::value("Invalid modification journal envelope"));
                }
            }
        }
        b'[' => {
            let mut pos = skip_ws(b, i + 1);
            if pos < b.len() && b[pos] == b']' {
                return Ok(pos + 1);
            }
            loop {
                pos = scan_json_value(b, pos)?;
                pos = skip_ws(b, pos);
                if pos >= b.len() {
                    return Err(ProjectError::value("Invalid modification journal envelope"));
                }
                if b[pos] == b',' {
                    pos = skip_ws(b, pos + 1);
                } else if b[pos] == b']' {
                    return Ok(pos + 1);
                } else {
                    return Err(ProjectError::value("Invalid modification journal envelope"));
                }
            }
        }
        _ => {
            let mut pos = i;
            while pos < b.len()
                && !matches!(b[pos], b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
            {
                pos += 1;
            }
            if pos == i {
                return Err(ProjectError::value("Invalid modification journal envelope"));
            }
            // Validate scalar literal via serde_json
            let _: Value = serde_json::from_slice(&b[i..pos])
                .map_err(|_| ProjectError::value("Invalid modification journal envelope"))?;
            Ok(pos)
        }
    }
}

fn scan_json_string(b: &[u8], start: usize) -> ProjectResult<usize> {
    if start >= b.len() || b[start] != b'"' {
        return Err(ProjectError::value("Invalid modification journal envelope"));
    }
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return Ok(i + 1),
            c if c < 0x20 => {
                return Err(ProjectError::value("Invalid modification journal envelope"))
            }
            _ => i += 1,
        }
    }
    Err(ProjectError::value("Invalid modification journal envelope"))
}

pub fn mc_locate_index(index_path: &str) -> ProjectResult<Value> {
    let file = match open_regular_nofollow(Path::new(index_path)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({"found": false})),
        Err(e) => return Err(ProjectError::os(format!("open {index_path}: {e}"))),
    };
    let meta = file
        .metadata()
        .map_err(|e| ProjectError::os(format!("fstat {index_path}: {e}")))?;
    let limit = MAX_PAYLOAD_BYTES as u64;
    if meta.len() > limit {
        return Err(ProjectError::os(format!(
            "read {index_path}: file exceeds maximum size of {limit} bytes"
        )));
    }
    let mut data = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut data)
        .map_err(|e| ProjectError::os(format!("read {index_path}: {e}")))?;
    if (data.len() as u64) > limit {
        return Err(ProjectError::os(format!(
            "read {index_path}: file exceeds maximum size of {limit} bytes"
        )));
    }
    if !data.is_ascii() {
        return Ok(json!({"found": true, "is_ascii": false, "size": data.len()}));
    }

    let mut pos = skip_ws(&data, 0);
    if pos >= data.len() || data[pos] != b'{' {
        return Err(ProjectError::value("Invalid modification journal envelope"));
    }
    pos = skip_ws(&data, pos + 1);

    let mut rows: Option<Vec<Value>> = None;
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut absorbed_val: Value = Value::Array(Vec::new());

    while pos < data.len() && data[pos] != b'}' {
        let key_end = scan_json_string(&data, pos)?;
        let key: String = serde_json::from_slice(&data[pos..key_end])
            .map_err(|_| ProjectError::value("Invalid modification journal envelope"))?;
        pos = skip_ws(&data, key_end);
        if pos >= data.len() || data[pos] != b':' {
            return Err(ProjectError::value("Invalid modification journal envelope"));
        }
        pos = skip_ws(&data, pos + 1);
        if key == "absorbedRecords" {
            let end = scan_json_value(&data, pos)?;
            absorbed_val = serde_json::from_slice(&data[pos..end])
                .map_err(|_| ProjectError::value("Invalid modification journal envelope"))?;
            pos = end;
        } else if key != "modifications" {
            pos = scan_json_value(&data, pos)?;
        } else {
            if pos >= data.len() || data[pos] != b'[' {
                return Err(ProjectError::value("Invalid modification journal envelope"));
            }
            let mut rvec = Vec::new();
            let mut svec = Vec::new();
            pos = skip_ws(&data, pos + 1);
            while pos < data.len() && data[pos] != b']' {
                let start = pos;
                let end = scan_json_value(&data, pos)?;
                let row: Value = serde_json::from_slice(&data[start..end])
                    .map_err(|_| ProjectError::value("Invalid modification journal envelope"))?;
                rvec.push(row);
                svec.push((start, end));
                pos = skip_ws(&data, end);
                if pos < data.len() && data[pos] == b',' {
                    pos = skip_ws(&data, pos + 1);
                    if pos >= data.len() || data[pos] == b']' {
                        return Err(ProjectError::value("Invalid modification journal envelope"));
                    }
                } else if pos >= data.len() || data[pos] != b']' {
                    return Err(ProjectError::value("Invalid modification journal envelope"));
                }
            }
            if pos >= data.len() || data[pos] != b']' {
                return Err(ProjectError::value("Invalid modification journal envelope"));
            }
            pos += 1;
            rows = Some(rvec);
            spans = svec;
        }
        pos = skip_ws(&data, pos);
        if pos < data.len() && data[pos] == b',' {
            pos = skip_ws(&data, pos + 1);
        } else if pos >= data.len() || data[pos] != b'}' {
            return Err(ProjectError::value("Invalid modification journal envelope"));
        }
    }
    let Some(rvec) = rows else {
        return Err(ProjectError::value("Invalid modification journal envelope"));
    };
    if pos >= data.len() || data[pos] != b'}' || skip_ws(&data, pos + 1) != data.len() {
        return Err(ProjectError::value("Invalid modification journal envelope"));
    }
    let Some(abs_arr) = absorbed_val.as_array() else {
        return Err(ProjectError::value("Invalid modification journal envelope"));
    };
    let mut absorbed: Vec<String> = Vec::with_capacity(abs_arr.len());
    for item in abs_arr {
        let Some(name) = item.as_str() else {
            return Err(ProjectError::value("Invalid modification journal envelope"));
        };
        if !is_valid_record_name(name) {
            return Err(ProjectError::value("Invalid modification journal envelope"));
        }
        absorbed.push(name.to_owned());
    }
    mc_validate_records(&rvec)?;

    // Build ranges map keyed by Option<String> (represented as null_ranges + keyed ranges).
    let mut keyed: Map<String, Value> = Map::new();
    let mut null_ranges: Vec<usize> = Vec::new();
    let mut by_key: HashMap<String, Vec<usize>> = HashMap::new();
    for ((start, end), row) in spans.into_iter().zip(rvec.iter()) {
        match row.get("convId").and_then(Value::as_str) {
            Some(cid) => {
                let v = by_key.entry(cid.to_owned()).or_default();
                v.push(start);
                v.push(end);
            }
            None => {
                null_ranges.push(start);
                null_ranges.push(end);
            }
        }
    }
    for (k, v) in by_key {
        keyed.insert(k, json!(v));
    }

    Ok(json!({
        "found": true,
        "is_ascii": true,
        "size": data.len(),
        "identity": stat_identity_vec(&meta),
        "ranges": keyed,
        "null_ranges": null_ranges,
        "absorbed": absorbed,
    }))
}

pub fn mc_located_rows(
    index_path: &str,
    expected_identity: &Value,
    ranges: &[usize],
) -> ProjectResult<Value> {
    let mut file = match open_regular_nofollow(Path::new(index_path)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Null),
        Err(e) => return Err(ProjectError::os(format!("open {index_path}: {e}"))),
    };
    let meta = file
        .metadata()
        .map_err(|e| ProjectError::os(format!("fstat {index_path}: {e}")))?;
    let limit = MAX_PAYLOAD_BYTES as u64;
    if meta.len() > limit {
        return Err(ProjectError::os(format!(
            "read {index_path}: file exceeds maximum size of {limit} bytes"
        )));
    }
    if &stat_identity_vec(&meta) != expected_identity {
        return Ok(Value::Null);
    }
    let mut rows: Vec<Value> = Vec::new();
    let mut pos = 0usize;
    while pos + 1 < ranges.len() {
        let run_start = ranges[pos];
        let mut run_end = ranges[pos + 1];
        let mut last = pos + 2;
        while last + 1 < ranges.len() && ranges[last].saturating_sub(run_end) <= 1 {
            run_end = ranges[last + 1];
            last += 2;
        }
        if run_end > MAX_PAYLOAD_BYTES {
            return Err(ProjectError::os(format!(
                "read {index_path}: range exceeds maximum size of {limit} bytes"
            )));
        }
        let need = run_end.saturating_sub(run_start);
        file.seek(SeekFrom::Start(run_start as u64))
            .map_err(|e| ProjectError::os(format!("seek {index_path}: {e}")))?;
        let mut buf = vec![0u8; need];
        file.read_exact(&mut buf)
            .map_err(|_| ProjectError::os("Short modification journal index read"))?;
        let mut item = pos;
        while item < last {
            let s = ranges[item] - run_start;
            let e = ranges[item + 1] - run_start;
            let row: Value = serde_json::from_slice(&buf[s..e])
                .map_err(|err| ProjectError::value(format!("invalid index row: {err}")))?;
            rows.push(row);
            item += 2;
        }
        pos = last;
    }
    Ok(Value::Array(rows))
}

pub fn mc_extends_oversized(
    memo_before: Option<&Value>,
    memo_limit: Option<i64>,
    identity: &Value,
    limit: i64,
) -> bool {
    let (Some(before), Some(ml)) = (memo_before, memo_limit) else {
        return false;
    };
    if ml != limit {
        return false;
    }
    let (Some(ba), Some(ia)) = (before.as_array(), identity.as_array()) else {
        return false;
    };
    if ba.len() < 3 || ia.len() < 3 {
        return false;
    }
    if ba[0] != ia[0] || ba[2] != ia[2] {
        return false;
    }
    if ba[1].is_null() {
        return true;
    }
    let (Some(t0), Some(t1)) = (ba[1].as_array(), ia[1].as_array()) else {
        return false;
    };
    t0.len() >= 3
        && t1.len() >= 3
        && t0[0] == t1[0]
        && t0[1] == t1[1]
        && t1[2].as_u64() >= t0[2].as_u64()
}

pub fn mc_resolve_undo_target(base_path: &str, modification: &Value) -> ProjectResult<String> {
    let base_abs = fs::canonicalize(base_path).unwrap_or_else(|_| PathBuf::from(base_path));
    if let Some(rec_base) = modification.get("basePath").and_then(Value::as_str) {
        if !rec_base.is_empty() {
            let rec_real = fs::canonicalize(rec_base).unwrap_or_else(|_| PathBuf::from(rec_base));
            if rec_real != base_abs {
                return Err(ProjectError::value(
                    "Modification belongs to a different project root",
                ));
            }
        }
    }
    let Some(path) = modification.get("path").and_then(Value::as_str) else {
        return Err(ProjectError::value("Invalid modification path"));
    };
    if path.is_empty() || path.contains('\0') {
        return Err(ProjectError::value("Invalid modification path"));
    }
    // Lexically normalize base_abs.join(path) matching Python os.path.abspath(os.path.join(base, path)).
    let joined = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        base_abs.join(path)
    };
    let target = lexical_clean(&joined);
    if target == base_abs || !target.starts_with(&base_abs) {
        return Err(ProjectError::value(
            "Undo path escapes the selected project root",
        ));
    }
    let rel = target
        .strip_prefix(&base_abs)
        .map_err(|_| ProjectError::value("Undo path escapes the selected project root"))?;
    let parts: Vec<&std::ffi::OsStr> = rel.iter().collect();
    let mut current = base_abs.clone();
    for (idx, comp) in parts.iter().enumerate() {
        current.push(comp);
        let meta = match fs::symlink_metadata(&current) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(ProjectError::os(format!(
                    "lstat {}: {e}",
                    current.display()
                )))
            }
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(ProjectError::value(
                "Undo path contains a symlink or reparse point",
            ));
        }
        if idx < parts.len() - 1 && !ft.is_dir() {
            return Err(ProjectError::value("Undo parent is not a directory"));
        }
        if idx == parts.len() - 1 && !ft.is_file() {
            return Err(ProjectError::value("Undo target is not a regular file"));
        }
    }
    Ok(target.to_string_lossy().into_owned())
}

fn lexical_clean(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
        }
    }
    out
}

pub fn mc_task_modification_paths(
    rows: &[Value],
    base_path: &str,
    task_id: &str,
    limit: usize,
    exclude: &[Value],
) -> Vec<Value> {
    if task_id.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for pair in exclude {
        if let Some(arr) = pair.as_array() {
            if arr.len() == 2 {
                if let (Some(a), Some(b)) = (arr[0].as_str(), arr[1].as_str()) {
                    seen.insert((a.to_owned(), b.to_owned()));
                }
            }
        }
    }
    let mut result = Vec::new();
    for row in rows {
        if row.get("taskId").and_then(Value::as_str) != Some(task_id) {
            continue;
        }
        let Some(path) = row.get("path").and_then(Value::as_str) else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let root = row
            .get("basePath")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(base_path);
        if root.starts_with("remote:") {
            continue;
        }
        let key = (path.to_owned(), root.to_owned());
        if !seen.insert(key) {
            continue;
        }
        result.push(json!({"path": path, "rootPath": root}));
        if result.len() >= limit {
            break;
        }
    }
    result
}

pub fn mc_task_output_fingerprints(
    rows: &[Value],
    base_path: &str,
    task_id: &str,
    conv_id: &str,
    paths: &[String],
) -> Map<String, Value> {
    let mut pending: HashSet<&str> = paths.iter().map(String::as_str).collect();
    let mut found: HashMap<&str, String> = HashMap::new();
    for row in rows.iter().rev() {
        let Some(path) = row.get("path").and_then(Value::as_str) else {
            continue;
        };
        if !pending.contains(path) || row.get("basePath").and_then(Value::as_str) != Some(base_path)
        {
            continue;
        }
        pending.remove(path);
        let row_type = row.get("type").and_then(Value::as_str).unwrap_or("");
        let image = row.get("postImage").and_then(Value::as_object);
        let kind_ok = image.and_then(|m| m.get("kind")).and_then(Value::as_str) == Some("content");
        let digest = image
            .and_then(|m| m.get("digest"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if row.get("taskId").and_then(Value::as_str) == Some(task_id)
            && row.get("convId").and_then(Value::as_str) == Some(conv_id)
            && matches!(row_type, "write_file" | "apply_diff")
            && kind_ok
            && is_hex_lower(digest, 64)
        {
            found.insert(path, digest.to_owned());
        }
        if pending.is_empty() {
            break;
        }
    }
    let mut out = Map::new();
    for p in paths {
        if let Some(d) = found.get(p.as_str()) {
            out.insert(p.clone(), Value::String(d.clone()));
        }
    }
    out
}

pub fn mc_resolve_base_path_scan(
    sessions_dir: &str,
    task_id: Option<&str>,
    conv_id: Option<&str>,
) -> Value {
    let Ok(rd) = fs::read_dir(sessions_dir) else {
        return json!({"found": null, "candidates": [], "history_roots": []});
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut history_roots: Vec<String> = Vec::new();
    let mut candidates: Vec<String> = Vec::new();
    for name in names {
        let sdir = Path::new(sessions_dir).join(&name);
        let marker = sdir.join("project.json");
        if let Some(raw) = read_regular_utf8_bounded(&marker, MAX_PAYLOAD_BYTES as u64) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(bp) = val.get("basePath").and_then(Value::as_str) {
                    if !bp.is_empty() {
                        history_roots.push(bp.to_owned());
                    }
                }
            }
        }
        let intents_dir = sdir.join("write-intents-v1");
        if intents_dir.is_dir() {
            if let Ok(ird) = fs::read_dir(&intents_dir) {
                for ient in ird.flatten() {
                    let ip = ient.path();
                    if ip.extension().and_then(|e| e.to_str()) != Some("json") {
                        continue;
                    }
                    let Some(iraw) = read_regular_utf8_bounded(&ip, MAX_PAYLOAD_BYTES as u64)
                    else {
                        continue;
                    };
                    let Ok(iv) = serde_json::from_str::<Value>(&iraw) else {
                        continue;
                    };
                    let Some(bp) = iv.get("basePath").and_then(Value::as_str) else {
                        continue;
                    };
                    let matches = if let Some(tid) = task_id {
                        iv.get("taskId").and_then(Value::as_str) == Some(tid)
                    } else if let Some(cid) = conv_id {
                        iv.get("convId").and_then(Value::as_str) == Some(cid)
                    } else {
                        false
                    };
                    if matches && md5_hex(bp.as_bytes()).starts_with(&name) && name.len() == 12 {
                        return json!({
                            "found": bp,
                            "candidates": [],
                            "history_roots": history_roots,
                        });
                    }
                }
            }
        }
        let has_journal = sdir.join("modifications.json").is_file()
            || sdir.join("modifications.journal").is_file()
            || sdir.join("modifications.journal.fold").is_file();
        let has_records = fs::read_dir(sdir.join("records"))
            .ok()
            .into_iter()
            .flat_map(|r| r.flatten())
            .any(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.len() == 71 && !n.starts_with('.') && n.ends_with(".json")
            });
        if has_journal || has_records {
            candidates.push(sdir.to_string_lossy().into_owned());
        }
    }
    json!({
        "found": null,
        "candidates": candidates,
        "history_roots": history_roots,
    })
}

pub fn mc_redo_result_shape(task_id: &str, result: &Value) -> Value {
    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !ok {
        let failed = result
            .get("failed")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let refused_flag = result.get("refused").and_then(Value::as_bool) == Some(true);
        if failed.is_empty() && !refused_flag {
            return json!({"fault": "Redo failed because of an internal file-history error"});
        }
        let files: Vec<String> = result
            .get("files")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|f| f.get("path").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let all_refused = failed
            .iter()
            .all(|row| row.get("refused").and_then(Value::as_bool) == Some(true));
        let err = result
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("restore failed");
        return json!({
            "response": {
                "ok": false,
                "taskId": task_id,
                "refused": all_refused,
                "error": err,
                "redone": files.len(),
                "files": files,
                "details": {"failed": failed},
            }
        });
    }
    let files: Vec<String> = result
        .get("files")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|f| {
                    f.get("path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    let snap = result.get("newSnapshotId").cloned().unwrap_or(Value::Null);
    json!({
        "response": {
            "ok": true,
            "taskId": task_id,
            "redone": files.len(),
            "files": files,
            "sha": snap,
            "snapshotId": snap,
        }
    })
}

// ═══════════════════════════════════════════════════════════════════════════
//  run_command helpers
// ═══════════════════════════════════════════════════════════════════════════

pub fn rc_is_child_reading_stdin(
    pids: &[i64],
    stdin_pipe_ino: u64,
    non_interactive: &[String],
) -> Value {
    #[cfg(not(unix))]
    {
        let _ = (pids, stdin_pipe_ino, non_interactive);
        json!({"kind": "none"})
    }
    #[cfg(unix)]
    {
        let non_int: HashSet<&str> = non_interactive.iter().map(String::as_str).collect();
        let mut found_non_interactive = false;
        for &pid in pids {
            let Ok(meta) = fs::metadata(format!("/proc/{pid}/fd/0")) else {
                continue;
            };
            if crate::fs_compat::meta_ino(&meta) != stdin_pipe_ino {
                continue;
            }
            let Ok(sc) = fs::read_to_string(format!("/proc/{pid}/syscall")) else {
                continue;
            };
            let parts: Vec<&str> = sc.split_whitespace().collect();
            if parts.len() < 2 || parts[0] == "running" {
                continue;
            }
            let Ok(syscall_nr) = parts[0].parse::<i64>() else {
                continue;
            };
            let arg0_str = parts[1].strip_prefix("0x").unwrap_or(parts[1]);
            let Ok(arg0) = u64::from_str_radix(arg0_str, 16) else {
                continue;
            };
            if syscall_nr == 0 && arg0 == 0 {
                let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
                    .map(|s| s.trim().to_owned())
                    .unwrap_or_else(|_| "?".to_owned());
                if non_int.contains(comm.as_str()) {
                    found_non_interactive = true;
                    continue;
                }
                return json!({"kind": "interactive", "pid": pid, "comm": comm});
            }
        }
        if found_non_interactive {
            json!({"kind": "non_interactive"})
        } else {
            json!({"kind": "none"})
        }
    }
}

pub fn rc_pop_cmd_interrupt(intr: &Value, proc_pid: Option<i64>) -> Value {
    if intr.is_null() || intr == &Value::Bool(false) {
        return json!({"action": "none"});
    }
    let (src, note) = if let Some(obj) = intr.as_object() {
        let flag_pid = obj.get("pid").and_then(Value::as_i64);
        if let (Some(fp), Some(pp)) = (flag_pid, proc_pid) {
            if fp != pp {
                return json!({"action": "void", "flag_pid": fp});
            }
        }
        let s = obj
            .get("source")
            .and_then(Value::as_str)
            .filter(|x| !x.is_empty())
            .unwrap_or("user");
        let n = obj.get("note").and_then(Value::as_str).unwrap_or("");
        (s, n)
    } else {
        ("user", "")
    };
    let label = if src == "watchdog" {
        let base = if note.is_empty() {
            "stall-watchdog".to_string()
        } else {
            format!("stall-watchdog: {note}")
        };
        format!(
            "{base} — partial output above; the task was NOT stopped. The command may have partially taken effect. Inspect output and current state before repeating any operation; do not automatically replay writes. Continue independent work. For a verified safe retry, narrow the scope or use background execution."
        )
    } else {
        "user".to_string()
    };
    json!({"action": "consume", "label": label})
}

pub fn rc_sanitize_cmd_env_base(
    env: &Map<String, Value>,
    strip_credential_vars: &[String],
    allow_global_pip: bool,
    is_posix: bool,
    conv_id: Option<&str>,
    task_id: Option<&str>,
    owner_user_id: Option<&str>,
    root: Option<&str>,
    cwd: Option<&str>,
    managed_workspaces_base: Option<&str>,
    restricted: bool,
) -> Map<String, Value> {
    let mut out = env.clone();
    out.insert("PYTHONUNBUFFERED".into(), json!("1"));
    if is_posix {
        out.entry("TERM".to_string())
            .or_insert_with(|| json!("dumb"));
    }
    if let Some(c) = conv_id.filter(|s| !s.is_empty()) {
        out.insert("TOFU_CONV_ID".into(), json!(c));
    }
    if let Some(t) = task_id.filter(|s| !s.is_empty()) {
        out.insert("TOFU_TASK_ID".into(), json!(t));
    }
    if let Some(o) = owner_user_id.filter(|s| !s.is_empty()) {
        out.insert("TOFU_USER_ID".into(), json!(o));
    }
    for var in strip_credential_vars {
        out.remove(var);
    }
    out.insert("DX_BROWSERLESS_WEB_LOCK_TIMEOUT_MS".into(), json!("0"));
    out.insert("PYTHONNOUSERSITE".into(), json!("1"));
    out.insert("PIP_USER".into(), json!("0"));
    out.remove("PIP_TARGET");
    if !allow_global_pip {
        out.insert("PIP_REQUIRE_VIRTUALENV".into(), json!("1"));
    } else {
        out.remove("PIP_REQUIRE_VIRTUALENV");
    }
    for key in [
        "CONDA_DEFAULT_ENV",
        "CONDA_PROMPT_MODIFIER",
        "CONDA_SHLVL",
        "CONDA_EXE",
        "_CE_CONDA",
        "_CE_M",
        "CONDA_PREFIX",
        "CONDA_PREFIX_1",
        "CONDA_PREFIX_2",
        "LD_LIBRARY_PATH",
        "PYTHONPATH",
    ] {
        out.remove(key);
    }
    if let (Some(r), Some(mb)) = (root, managed_workspaces_base) {
        let rp = Path::new(r);
        let mbp = Path::new(mb);
        if let Ok(rel) = rp.strip_prefix(mbp) {
            let parts: Vec<&std::ffi::OsStr> = rel.iter().collect();
            if parts.len() >= 2 {
                let ceiling = mbp.join(parts[0]).to_string_lossy().into_owned();
                let existing = out
                    .get("GIT_CEILING_DIRECTORIES")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let joined = if existing.is_empty() {
                    ceiling
                } else {
                    format!("{existing}:{ceiling}")
                };
                out.insert("GIT_CEILING_DIRECTORIES".into(), json!(joined));
                for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"] {
                    out.remove(key);
                }
            }
        }
    }
    if restricted {
        if let Some(c) = cwd.filter(|s| !s.is_empty()) {
            for key in [
                "UV_CACHE_DIR",
                "XDG_CACHE_HOME",
                "npm_config_cache",
                "PIP_CACHE_DIR",
                "XDG_DATA_HOME",
                "UV_PYTHON_INSTALL_DIR",
                "UV_TOOL_DIR",
                "UV_TOOL_BIN_DIR",
                "CARGO_HOME",
                "npm_config_prefix",
                "NPM_CONFIG_PREFIX",
            ] {
                out.remove(key);
            }
            let real_cwd = fs::canonicalize(c)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| c.to_owned());
            out.insert("HOME".into(), json!(real_cwd));
        }
    }
    out
}

pub fn rc_find_project_venv(
    cwd: &str,
    root: &str,
    venv_start: Option<&str>,
    restricted: bool,
    existing_path: &str,
) -> ProjectResult<Value> {
    let root_p = fs::canonicalize(root).unwrap_or_else(|_| PathBuf::from(root));
    let mut current = fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd));
    if !current.starts_with(&root_p) {
        return Err(ProjectError::value(
            "Command directory is outside its environment root",
        ));
    }
    if let Some(vs) = venv_start.filter(|s| !s.is_empty()) {
        let start_p = fs::canonicalize(vs).unwrap_or_else(|_| PathBuf::from(vs));
        if start_p.starts_with(&root_p) {
            current = start_p;
        }
    }
    loop {
        let venv = current.join(".venv");
        if venv.join("pyvenv.cfg").is_file() {
            #[cfg(unix)]
            let (venv_bin, python) = {
                let bin = venv.join("bin");
                let py = bin.join("python");
                (bin, py)
            };
            #[cfg(not(unix))]
            let (venv_bin, python) = {
                let scripts = venv.join("Scripts");
                let py_exe = scripts.join("python.exe");
                if crate::fs_compat::is_executable_file(&py_exe) {
                    (scripts, py_exe)
                } else {
                    let bin = venv.join("bin");
                    let py = bin.join("python");
                    (bin, py)
                }
            };
            if restricted {
                let real_venv = fs::canonicalize(&venv).unwrap_or_else(|_| venv.clone());
                if !real_venv.starts_with(&root_p) {
                    return Err(ProjectError::value(
                        "Project .venv escapes its authorized environment root",
                    ));
                }
            }
            let py_exec = crate::fs_compat::is_executable_file(&python);
            if !py_exec {
                return Ok(json!({"status": "unavailable"}));
            }
            let venv_s = venv.to_string_lossy().into_owned();
            let vbin_s = venv_bin.to_string_lossy().into_owned();
            let new_path = format!("{vbin_s}:{existing_path}");
            let cur_s = current.to_string_lossy().into_owned();
            let src_dir = current.join("src");
            let py_path = if src_dir.is_dir() {
                format!("{}:{cur_s}", src_dir.to_string_lossy())
            } else {
                cur_s
            };
            return Ok(json!({
                "status": "found",
                "VIRTUAL_ENV": venv_s,
                "PATH": new_path,
                "PYTHONPATH": py_path,
            }));
        }
        if current == root_p {
            break;
        }
        match current.parent() {
            Some(p) if p != current => current = p.to_path_buf(),
            _ => break,
        }
    }
    Ok(json!({"status": "none"}))
}

// ═══════════════════════════════════════════════════════════════════════════
//  journal_locks helpers
// ═══════════════════════════════════════════════════════════════════════════

pub fn jl_path_key(path: &str) -> String {
    let mut h = Sha256::new();
    h.update(path.as_bytes());
    hex::encode(h.finalize())
}

pub fn jl_describe_holder(evidence: &Value, now_wall: f64, own_task: Option<&Value>) -> String {
    let tool = evidence
        .get("tool")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let task = evidence.get("task").filter(|v| !v.is_null());
    let thread = evidence
        .get("thread")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Null => "None".to_string(),
            other => other.to_string(),
        })
        .unwrap_or_else(|| "None".to_string());
    let pid = evidence
        .get("pid")
        .map(|v| match v {
            Value::Null => "None".to_string(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_else(|| "None".to_string());
    let where_str = format!("thread {thread}, pid {pid}");
    let who = if let Some(t) = tool {
        let relation = match (task, own_task.filter(|v| !v.is_null())) {
            (Some(a), Some(b)) => {
                if a == b {
                    " in this task"
                } else {
                    " in another task"
                }
            }
            _ => "",
        };
        format!("{t}{relation} ({where_str})")
    } else {
        format!("{where_str} outside a project tool call")
    };
    let held = match evidence.get("since").and_then(Value::as_f64) {
        Some(since) => format!(" for {:.2}s", (now_wall - since).max(0.0)),
        None => String::new(),
    };
    format!("{who}{held}")
}

pub fn jl_busy_message(
    waited_seconds: f64,
    session_dir: &str,
    subject: &str,
    holders: &[String],
) -> String {
    let holder = if holders.is_empty() {
        " Held by another operation.".to_string()
    } else {
        format!(" Held by {}.", holders.join("; "))
    };
    format!(
        "Journal lock for {subject} is busy after {waited_seconds:.2}s; no file mutation was performed. Wait for the active operation on this file, then re-read the file and recompute the edit before retrying.{holder} Journal: {session_dir}."
    )
}

pub fn jl_next_key(state: &Value, now_ns: i64) -> Value {
    let mut obj = state.as_object().cloned().unwrap_or_default();
    let prev_ns = obj
        .get("lastNs")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .unwrap_or(0);
    let seq = obj
        .get("sequence")
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
        .unwrap_or(0)
        + 1;
    let moment = now_ns.max(prev_ns + 1);
    obj.insert("sequence".into(), json!(seq));
    obj.insert("lastNs".into(), json!(moment));
    let key = format!("{moment:020}-{seq:012}");
    json!({"state": obj, "key": key})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
    }

    #[test]
    fn locate_index_spans_roundtrip() {
        let dir = std::env::temp_dir().join(format!("tofu_mc_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("modifications.json");
        let content = r#"{"modifications":[{"type":"write_file","path":"a.py","convId":"c1"},{"type":"apply_diff","path":"b.py","convId":"c2"},{"type":"write_file","path":"c.py","convId":"c1"}]}"#;
        fs::write(&p, content).unwrap();
        let loc = mc_locate_index(p.to_str().unwrap()).unwrap();
        assert_eq!(loc["found"], json!(true));
        assert_eq!(loc["is_ascii"], json!(true));
        let ranges: Vec<usize> = loc["ranges"]["c1"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap() as usize)
            .collect();
        assert_eq!(ranges.len(), 4);
        let rows = mc_located_rows(p.to_str().unwrap(), &loc["identity"], &ranges).unwrap();
        let arr = rows.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["path"], json!("a.py"));
        assert_eq!(arr[1]["path"], json!("c.py"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_and_fifos_in_index_and_scan_reads() {
        use crate::fs_compat::make_fifo;
        use crate::state_file::run_nonblocking_fifo;
        use crate::tempdir_guard::TempDirGuard;
        use std::os::unix::fs::symlink;

        let dir = TempDirGuard::new("tofu-mc-nf-").unwrap();
        let valid_index = dir.path().join("real.json");
        let content = r#"{"modifications":[{"type":"write_file","path":"a.rs","convId":"c1"}]}"#;
        fs::write(&valid_index, content).unwrap();
        let real_id = stat_identity_vec(&fs::metadata(&valid_index).unwrap());

        let sym_index = dir.path().join("sym.json");
        symlink(&valid_index, &sym_index).unwrap();
        let sym_s = sym_index.to_string_lossy().into_owned();
        assert!(mc_read_index_file(&sym_s, None).is_err());
        assert!(mc_locate_index(&sym_s).is_err());
        assert!(mc_located_rows(&sym_s, &real_id, &[]).is_err());

        let fifo_index = dir.path().join("fifo.json");
        make_fifo(&fifo_index);
        let f1 = fifo_index.to_string_lossy().into_owned();
        assert!(
            run_nonblocking_fifo(&fifo_index, "mc_read_index_file", move || {
                mc_read_index_file(&f1, None)
            })
            .is_err()
        );
        let f2 = fifo_index.to_string_lossy().into_owned();
        assert!(
            run_nonblocking_fifo(&fifo_index, "mc_locate_index", move || mc_locate_index(&f2))
                .is_err()
        );
        let f3 = fifo_index.to_string_lossy().into_owned();
        assert!(
            run_nonblocking_fifo(&fifo_index, "mc_located_rows", move || {
                mc_located_rows(&f3, &json!([]), &[])
            })
            .is_err()
        );

        let bp = "/repo/secret";
        let sid = &md5_hex(bp.as_bytes())[..12];
        let real_proj = dir.path().join("real-proj.json");
        fs::write(&real_proj, json!({"basePath": bp}).to_string()).unwrap();
        let real_intent = dir.path().join("real-intent.json");
        fs::write(
            &real_intent,
            json!({"basePath": bp, "taskId": "t1"}).to_string(),
        )
        .unwrap();

        let sym_sessions = dir.path().join("sym-sessions");
        let sym_sdir = sym_sessions.join(sid);
        fs::create_dir_all(sym_sdir.join("write-intents-v1")).unwrap();
        symlink(&real_proj, sym_sdir.join("project.json")).unwrap();
        symlink(&real_intent, sym_sdir.join("write-intents-v1/i.json")).unwrap();
        let sym_scan = mc_resolve_base_path_scan(&sym_sessions.to_string_lossy(), Some("t1"), None);
        assert_eq!(sym_scan["history_roots"], json!([]));
        assert_eq!(sym_scan["found"], Value::Null);

        let fifo_sessions = dir.path().join("fifo-sessions");
        let fifo_sdir = fifo_sessions.join(sid);
        fs::create_dir_all(fifo_sdir.join("write-intents-v1")).unwrap();
        let fifo_proj = fifo_sdir.join("project.json");
        make_fifo(&fifo_proj);
        let fs1 = fifo_sessions.to_string_lossy().into_owned();
        let fifo_scan1 = run_nonblocking_fifo(&fifo_proj, "scan project.json", move || {
            mc_resolve_base_path_scan(&fs1, Some("t1"), None)
        });
        assert_eq!(fifo_scan1["history_roots"], json!([]));
        fs::remove_file(&fifo_proj).unwrap();

        let fifo_intent = fifo_sdir.join("write-intents-v1/i.json");
        make_fifo(&fifo_intent);
        let fs2 = fifo_sessions.to_string_lossy().into_owned();
        let fifo_scan2 = run_nonblocking_fifo(&fifo_intent, "scan write-intent", move || {
            mc_resolve_base_path_scan(&fs2, Some("t1"), None)
        });
        assert_eq!(fifo_scan2["found"], Value::Null);
    }

    #[test]
    fn rejects_oversized_index_and_scan_files() {
        use crate::tempdir_guard::TempDirGuard;
        use tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES;

        let dir = TempDirGuard::new("tofu-mc-sz-").unwrap();
        let over = MAX_PAYLOAD_BYTES + 1;
        let big_index = dir.path().join("big.json");
        let mut buf =
            br#"{"modifications":[{"type":"write_file","path":"a.rs","convId":"c1"}]}"#.to_vec();
        buf.resize(over, b' ');
        fs::write(&big_index, &buf).unwrap();
        let big_s = big_index.to_string_lossy().into_owned();
        let big_id = stat_identity_vec(&fs::metadata(&big_index).unwrap());

        assert!(mc_read_index_file(&big_s, None)
            .unwrap_err()
            .to_string()
            .contains("exceeds maximum size"));
        assert!(mc_locate_index(&big_s)
            .unwrap_err()
            .to_string()
            .contains("exceeds maximum size"));
        assert!(mc_located_rows(&big_s, &big_id, &[])
            .unwrap_err()
            .to_string()
            .contains("exceeds maximum size"));

        let small = dir.path().join("small.json");
        fs::write(&small, r#"{"modifications":[]}"#).unwrap();
        let small_id = stat_identity_vec(&fs::metadata(&small).unwrap());
        assert!(mc_located_rows(&small.to_string_lossy(), &small_id, &[0, over]).is_err());

        let bp = "/repo/oversized";
        let sid = &md5_hex(bp.as_bytes())[..12];
        let sessions = dir.path().join("sessions");
        let sdir = sessions.join(sid);
        fs::create_dir_all(sdir.join("write-intents-v1")).unwrap();
        let proj_prefix = json!({"basePath": bp}).to_string();
        buf.clear();
        buf.extend_from_slice(proj_prefix.as_bytes());
        buf.resize(over, b' ');
        fs::write(sdir.join("project.json"), &buf).unwrap();
        let intent_prefix = json!({"basePath": bp, "taskId": "t1"}).to_string();
        buf.clear();
        buf.extend_from_slice(intent_prefix.as_bytes());
        buf.resize(over, b' ');
        fs::write(sdir.join("write-intents-v1/i.json"), &buf).unwrap();
        let scan = mc_resolve_base_path_scan(&sessions.to_string_lossy(), Some("t1"), None);
        assert_eq!(scan["history_roots"], json!([]));
        assert_eq!(scan["found"], Value::Null);
    }
}
