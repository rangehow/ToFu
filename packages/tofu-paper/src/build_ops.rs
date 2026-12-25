//! Paper build cache, host/desktop document binding, source scanning, proposal
//! orchestration, SyncTeX normalization, bundle verification, archive path safety,
//! and process/PDF-validation helpers (`packages/tofu-paper/src/builds/*.py`, `packages/tofu-paper/src`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::bib_citations::extract_arxiv_id;
use crate::error::{PaperError, PaperResult};
use crate::security_qa::canonical_sort_json;

const DEFAULT_SOURCE_SUFFIXES: &[&str] = &[
    ".afm", ".bib", ".bst", ".cfg", ".clo", ".cls", ".csv", ".dat", ".def", ".enc", ".eps", ".fd",
    ".jpeg", ".jpg", ".ltx", ".map", ".otf", ".pdf", ".pfb", ".pgf", ".png", ".ps", ".sty", ".svg",
    ".tex", ".tikz", ".tsv", ".ttf", ".txt", ".woff",
];

const TEXT_SUFFIXES: &[&str] = &[
    ".tex", ".ltx", ".bib", ".bst", ".sty", ".cls", ".clo", ".cfg", ".def", ".fd", ".pgf", ".tikz",
    ".csv", ".tsv", ".dat", ".txt", ".enc", ".map", ".afm",
];

const DISCOVERY_SKIP_DIRS: &[&str] = &[
    "node_modules",
    "__pycache__",
    "venv",
    "vendor",
    "vendors",
    "build",
    "dist",
    "out",
    "output",
    "outputs",
    "target",
    "texmf",
];

const MAX_TEX_SOURCE_BYTES: usize = 4 * 1024 * 1024;
const ARCHIVE_MAX_PATH_CHARS: usize = 512;
const ARCHIVE_MAX_DEPTH: usize = 32;
const ARCHIVE_SUFFIXES: &[&str] = &[
    ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tar.xz", ".txz", ".tar", ".zip", ".bin",
];

// ── Pure-Rust Strict RFC 4648 Base64 Decoder (zero external crates) ───────

/// Strict base64 decoder matching Python's `base64.b64decode(data, validate=True)`.
pub(crate) fn base64_decode_strict(input: &str) -> Result<Vec<u8>, &'static str> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return Err("invalid base64 length");
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let total_chunks = bytes.len() / 4;
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = idx + 1 == total_chunks;
        let decode_val = |b: u8| -> Option<u8> {
            match b {
                b'A'..=b'Z' => Some(b - b'A'),
                b'a'..=b'z' => Some(b - b'a' + 26),
                b'0'..=b'9' => Some(b - b'0' + 52),
                b'+' => Some(62),
                b'/' => Some(63),
                _ => None,
            }
        };
        let v0 = decode_val(chunk[0]).ok_or("invalid base64 character")?;
        let v1 = decode_val(chunk[1]).ok_or("invalid base64 character")?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err("invalid base64 padding");
            }
            out.push((v0 << 2) | (v1 >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return Err("invalid base64 padding");
            }
            let v2 = decode_val(chunk[2]).ok_or("invalid base64 character")?;
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
        } else {
            let v2 = decode_val(chunk[2]).ok_or("invalid base64 character")?;
            let v3 = decode_val(chunk[3]).ok_or("invalid base64 character")?;
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
            out.push((v2 << 6) | v3);
        }
    }
    Ok(out)
}

// ── Shared helpers ────────────────────────────────────────────────────────

fn is_hex_len(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_decimal(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn canonical_sha256_value(value: &Value) -> String {
    let sorted = canonical_sort_json(value);
    let encoded = serde_json::to_string(&sorted).unwrap_or_else(|_| "{}".to_string());
    let mut hasher = Sha256::new();
    hasher.update(encoded.as_bytes());
    hex::encode(hasher.finalize())
}

fn strict_positive_owner(v: Option<&Value>, msg: &str) -> PaperResult<i64> {
    match v {
        Some(Value::Number(n)) if !n.is_f64() => {
            if let Some(i) = n.as_i64() {
                if i >= 1 {
                    return Ok(i);
                }
            }
            Err(PaperError::build_error("owner", msg))
        }
        _ => Err(PaperError::build_error("owner", msg)),
    }
}

fn path_to_posix(p: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in p.components() {
        match comp {
            Component::Normal(os) => parts.push(os.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => parts.push("..".to_string()),
            Component::RootDir => parts.push(String::new()),
            Component::Prefix(pre) => parts.push(pre.as_os_str().to_string_lossy().into_owned()),
        }
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn mtime_ns(path: &Path) -> u128 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Recursive regular non-symlink size (mirrors `cache:_size`).
fn dir_size_regular_nosymlink(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn strip_tex_line_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let bytes = line.as_bytes();
        let mut cut = bytes.len();
        for idx in 0..bytes.len() {
            if bytes[idx] == b'%' && (idx == 0 || bytes[idx - 1] != b'\\') {
                cut = idx;
                break;
            }
        }
        out.push_str(&line[..cut]);
    }
    out
}

fn style_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\\(?:documentclass|usepackage|RequirePackage)\s*(?:\[[^\]]*\])?\s*\{([^{}]+)\}",
        )
        .expect("valid style ref regex")
    })
}

fn include_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:input|include|subfile)\s*\{([^{}]+)\}").expect("valid include regex")
    })
}

fn documentclass_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\documentclass\s*(?:\[[^\]]*\])?\s*\{").expect("valid documentclass regex")
    })
}

fn tex_root_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?im)^\s*%\s*!\s*TEX\s+root\s*=\s*(.+?)\s*$").expect("valid tex root regex")
    })
}

fn tex_program_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?im)^\s*%\s*!\s*TEX\s+program\s*=\s*(\w+)").expect("valid tex program regex")
    })
}

fn tex_unicode_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\\(?:usepackage|documentclass)\s*(?:\[[^\]]*\])?\s*\{[^}]*(?:fontspec|xeCJK|unicode-math|ctex)",
        )
        .expect("valid tex unicode regex")
    })
}

fn orphan_dir_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[0-9a-f]{32}\.(work|reclaim|publish)$").expect("valid orphan dir regex")
    })
}

fn safe_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^0-9A-Za-z._-]+").expect("valid safe id regex"))
}

fn contained_path_fs(root: &Path, candidate_raw: &Path) -> PaperResult<PathBuf> {
    let canon_root = fs::canonicalize(root).map_err(|_| {
        PaperError::build_error("source_path", "Source must exist inside the project root")
    })?;
    let candidate = if candidate_raw.is_absolute() {
        candidate_raw.to_path_buf()
    } else {
        canon_root.join(candidate_raw)
    };
    let resolved = fs::canonicalize(&candidate).map_err(|_| {
        PaperError::build_error("source_path", "Source must exist inside the project root")
    })?;
    if !resolved.starts_with(&canon_root) {
        return Err(PaperError::build_error(
            "source_path",
            "Source must exist inside the project root",
        ));
    }
    Ok(resolved)
}

fn read_regular_bounded(root: &Path, path: &Path, byte_limit: usize) -> PaperResult<Vec<u8>> {
    let resolved = contained_path_fs(root, path)?;
    crate::build_runner::read_regular_nofollow_bounded(&resolved, byte_limit as u64).map_err(|e| {
        if e.raw_os_error().is_none() && e.kind() == std::io::ErrorKind::InvalidData {
            PaperError::build_error("source_limit", "Paper input exceeds the file byte limit")
        } else if e.raw_os_error().is_none() && e.kind() == std::io::ErrorKind::InvalidInput {
            PaperError::build_error("source_path", "Paper inputs must be regular files")
        } else {
            PaperError::build_error("source_path", "Cannot read paper source safely")
        }
    })
}

fn extract_references(settings: &Map<String, Value>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    let mut push_val = |v: &Value| {
        if let Some(s) = v.as_str() {
            if !s.trim().is_empty() && seen.insert(s.to_string()) {
                out.push(s.to_string());
            }
        }
    };
    if let Some(v) = settings.get("projectPath") {
        push_val(v);
    }
    if let Some(arr) = settings.get("projectPaths").and_then(Value::as_array) {
        for v in arr {
            push_val(v);
        }
    }
    out
}

fn path_ext_lower(p: &Path) -> String {
    p.extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default()
}

fn is_tex_suffix(p: &Path) -> bool {
    matches!(path_ext_lower(p).as_str(), ".tex" | ".ltx")
}

// ── Group 4A: Cache ops (`builds/cache`) ───────────────────────────────

/// Op: `build_cache_validate_paths`
pub fn build_cache_validate_paths(payload: &Value) -> PaperResult<Value> {
    let root = PathBuf::from(payload.get("root").and_then(Value::as_str).unwrap_or(""));
    let spool_root = payload
        .get("spool_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| root.clone());

    let owner_id = strict_positive_owner(
        payload.get("owner_user_id"),
        "Paper artifact requires an explicit owner",
    )?;
    let doc_id = payload
        .get("document_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !is_hex_len(doc_id, 64) {
        return Err(PaperError::build_error(
            "build_identity",
            "Invalid paper document identity",
        ));
    }

    let document_dir = root.join(owner_id.to_string()).join(doc_id);
    let warm_dir = spool_root
        .join("warm")
        .join(owner_id.to_string())
        .join(doc_id);

    let (build_dir, work_dir) =
        if let Some(bid_val) = payload.get("build_id").filter(|v| !v.is_null()) {
            let bid = bid_val.as_str().unwrap_or("");
            if !is_hex_len(bid, 32) {
                return Err(PaperError::build_error(
                    "build_identity",
                    "Invalid paper build identity",
                ));
            }
            let bdir = document_dir.join(bid);
            let wdir = if spool_root == root {
                document_dir.join(format!("{bid}.work"))
            } else {
                spool_root
                    .join(owner_id.to_string())
                    .join(doc_id)
                    .join(format!("{bid}.work"))
            };
            (
                Value::String(bdir.to_string_lossy().into_owned()),
                Value::String(wdir.to_string_lossy().into_owned()),
            )
        } else {
            (Value::Null, Value::Null)
        };

    Ok(json!({
        "owner_user_id": owner_id,
        "document_id": doc_id,
        "document_dir": document_dir.to_string_lossy(),
        "build_dir": build_dir,
        "work_dir": work_dir,
        "warm_dir": warm_dir.to_string_lossy(),
    }))
}

/// Op: `build_cache_scan_records`
pub fn build_cache_scan_records(payload: &Value) -> PaperResult<Value> {
    let root = PathBuf::from(payload.get("root").and_then(Value::as_str).unwrap_or(""));
    let mut records: Vec<(u128, String, u64)> = Vec::new();

    if let Ok(owners) = fs::read_dir(&root) {
        for owner in owners.flatten() {
            let op = owner.path();
            let oname = owner.file_name().to_string_lossy().into_owned();
            if !op.is_dir() || !is_decimal(&oname) {
                continue;
            }
            if let Ok(docs) = fs::read_dir(&op) {
                for doc in docs.flatten() {
                    let dp = doc.path();
                    let dname = doc.file_name().to_string_lossy().into_owned();
                    if !dp.is_dir() || !is_hex_len(&dname, 64) {
                        continue;
                    }
                    if let Ok(builds) = fs::read_dir(&dp) {
                        for b in builds.flatten() {
                            let bp = b.path();
                            let bname = b.file_name().to_string_lossy().into_owned();
                            if !bp.is_dir() || !is_hex_len(&bname, 32) {
                                continue;
                            }
                            let sz = dir_size_regular_nosymlink(&bp);
                            let mt = mtime_ns(&bp);
                            records.push((mt, bp.to_string_lossy().into_owned(), sz));
                        }
                    }
                }
            }
        }
    }

    records.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let total_bytes: u64 = records.iter().map(|r| r.2).sum();
    let count = records.len();
    let rows: Vec<Value> = records
        .into_iter()
        .map(|(mt, p, sz)| {
            json!({
                "path": p,
                "mtime_ns": mt.min(u64::MAX as u128) as u64,
                "size_bytes": sz,
            })
        })
        .collect();

    Ok(json!({
        "records": rows,
        "count": count,
        "total_bytes": total_bytes,
    }))
}

/// Op: `build_cache_scan_warm_and_orphans`
pub fn build_cache_scan_warm_and_orphans(payload: &Value) -> PaperResult<Value> {
    let root = PathBuf::from(payload.get("root").and_then(Value::as_str).unwrap_or(""));
    let spool_root = payload
        .get("spool_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| root.clone());

    let mut warm_records: Vec<(u128, String, u64)> = Vec::new();
    let warm_root = spool_root.join("warm");
    if let Ok(owners) = fs::read_dir(&warm_root) {
        for owner in owners.flatten() {
            let op = owner.path();
            let oname = owner.file_name().to_string_lossy().into_owned();
            if !op.is_dir() || !is_decimal(&oname) {
                continue;
            }
            if let Ok(docs) = fs::read_dir(&op) {
                for doc in docs.flatten() {
                    let dp = doc.path();
                    let dname = doc.file_name().to_string_lossy().into_owned();
                    if dp.is_dir() && is_hex_len(&dname, 64) {
                        warm_records.push((
                            mtime_ns(&dp),
                            dp.to_string_lossy().into_owned(),
                            dir_size_regular_nosymlink(&dp),
                        ));
                    }
                }
            }
        }
    }
    warm_records.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let warm_total_bytes: u64 = warm_records.iter().map(|r| r.2).sum();

    let mut bases: Vec<PathBuf> = vec![root.clone()];
    if spool_root != root {
        bases.push(spool_root.clone());
    }
    let mut orphan_dirs: Vec<Value> = Vec::new();
    for base in bases {
        let Ok(owners) = fs::read_dir(&base) else {
            continue;
        };
        for owner in owners.flatten() {
            let op = owner.path();
            let oname = owner.file_name().to_string_lossy().into_owned();
            if !op.is_dir() || !is_decimal(&oname) {
                continue;
            }
            let Ok(docs) = fs::read_dir(&op) else {
                continue;
            };
            for doc in docs.flatten() {
                let dp = doc.path();
                let dname = doc.file_name().to_string_lossy().into_owned();
                if !dp.is_dir() || !is_hex_len(&dname, 64) {
                    continue;
                }
                let Ok(children) = fs::read_dir(&dp) else {
                    continue;
                };
                for child in children.flatten() {
                    let cp = child.path();
                    let cname = child.file_name().to_string_lossy().into_owned();
                    if cp.is_dir() && orphan_dir_re().is_match(&cname) {
                        let build_id = cname.split('.').next().unwrap_or("").to_string();
                        orphan_dirs.push(json!({
                            "path": cp.to_string_lossy(),
                            "document_dir": dp.to_string_lossy(),
                            "build_id": build_id,
                        }));
                    }
                }
            }
        }
    }

    let toolchain_state_bytes = dir_size_regular_nosymlink(&spool_root.join("toolchain-state"));

    let warm_rows: Vec<Value> = warm_records
        .into_iter()
        .map(|(mt, p, sz)| {
            json!({
                "path": p,
                "mtime_ns": mt.min(u64::MAX as u128) as u64,
                "size_bytes": sz,
            })
        })
        .collect();

    Ok(json!({
        "warm_records": warm_rows,
        "warm_total_bytes": warm_total_bytes,
        "orphan_dirs": orphan_dirs,
        "toolchain_state_bytes": toolchain_state_bytes,
    }))
}

/// Op: `build_cache_eviction_plan`
pub fn build_cache_eviction_plan(payload: &Value) -> PaperResult<Value> {
    let reserve_bytes = payload
        .get("reserve_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reserve_records = payload
        .get("reserve_records")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(0);
    let cache_bytes = payload
        .get("cache_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_records = payload
        .get("cache_records")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(0);

    let protected_set: HashSet<String> = payload
        .get("protected")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut records: Vec<(u64, String, u64, bool)> = payload
        .get("records")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    let obj = r.as_object()?;
                    let path = obj.get("path")?.as_str()?.to_string();
                    let mt = obj.get("mtime_ns").and_then(Value::as_u64).unwrap_or(0);
                    let sz = obj.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
                    let skip = protected_set.contains(&path)
                        || obj
                            .get("protected")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        || obj
                            .get("has_viewers")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        || obj.get("locked").and_then(Value::as_bool).unwrap_or(false);
                    Some((mt, path, sz, skip))
                })
                .collect()
        })
        .unwrap_or_default();

    records.sort_by_key(|r| r.0);
    let mut total: u64 = records.iter().map(|r| r.2).sum();
    let mut count: usize = records.len();
    let mut removals: Vec<String> = Vec::new();

    for (_, path, size, skip) in records {
        if total.saturating_add(reserve_bytes) <= cache_bytes
            && count.saturating_add(reserve_records) <= cache_records
        {
            break;
        }
        if skip {
            continue;
        }
        removals.push(path);
        total = total.saturating_sub(size);
        count = count.saturating_sub(1);
    }

    Ok(json!({
        "removals": removals,
        "remaining_bytes": total,
        "remaining_count": count,
    }))
}

/// Op: `build_cache_should_promote_latest`
pub fn build_cache_should_promote_latest(payload: &Value) -> PaperResult<Value> {
    let receipt = payload.get("receipt").unwrap_or(&Value::Null);
    let prior = payload.get("prior_receipt").filter(|v| v.is_object());
    let mut make_current = payload
        .get("make_current")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let status = receipt.get("status").and_then(Value::as_str).unwrap_or("");
    let version_verified = receipt
        .get("version_verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if make_current && !version_verified {
        if let Some(p) = prior {
            let prior_ok = p.get("status").and_then(Value::as_str) == Some("success")
                && p.get("version_verified")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            if prior_ok {
                make_current = false;
            }
        }
    }

    let promote = make_current && status == "success";
    let protect_prior_latest = status != "success" || !promote;

    Ok(json!({
        "promote": promote,
        "make_current": make_current,
        "protect_prior_latest": protect_prior_latest,
    }))
}

/// Op: `build_cache_apply_viewer_op`
pub fn build_cache_apply_viewer_op(payload: &Value) -> PaperResult<Value> {
    let mut viewers: Map<String, Value> = payload
        .get("viewers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let viewer_id = payload
        .get("viewer_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let operation = payload
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = payload.get("now").and_then(Value::as_i64).unwrap_or(0);
    let lease_seconds = payload
        .get("lease_seconds")
        .and_then(Value::as_i64)
        .unwrap_or(240);

    if operation == "retain" || (operation == "renew" && viewers.contains_key(viewer_id)) {
        viewers.insert(viewer_id.to_string(), json!(now + lease_seconds));
    } else if operation == "release" {
        viewers.remove(viewer_id);
    }

    let retained = viewers.contains_key(viewer_id);
    let expires_in_seconds = if retained { lease_seconds } else { 0 };

    Ok(json!({
        "viewers": Value::Object(viewers),
        "retained": retained,
        "expires_in_seconds": expires_in_seconds,
    }))
}

// ── Group 4B: Service & Identity ops (`builds/service`) ────────────────

/// Op: `build_identity_hash`
pub fn build_identity_hash(payload: &Value) -> PaperResult<Value> {
    let parts = payload.get("parts").unwrap_or(payload);
    Ok(Value::String(canonical_sha256_value(parts)))
}

/// Op: `extract_tex_style_stems_graph`
pub fn extract_tex_style_stems_graph(payload: &Value) -> PaperResult<Value> {
    let root = PathBuf::from(payload.get("root").and_then(Value::as_str).unwrap_or(""));
    let main_raw = PathBuf::from(payload.get("main").and_then(Value::as_str).unwrap_or(""));
    let canon_root = fs::canonicalize(&root).map_err(|_| {
        PaperError::build_error("source_path", "Source must exist inside the project root")
    })?;
    let main = contained_path_fs(&canon_root, &main_raw)?;
    let main_parent = main.parent().unwrap_or(&canon_root).to_path_buf();

    let mut pending: Vec<PathBuf> = vec![main];
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut stems: BTreeSet<String> = BTreeSet::new();

    while let Some(path) = pending.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let bytes = read_regular_bounded(&canon_root, &path, MAX_TEX_SOURCE_BYTES)?;
        let raw_text = String::from_utf8_lossy(&bytes);
        let text = strip_tex_line_comments(&raw_text);

        for cap in style_ref_re().captures_iter(&text) {
            if let Some(group) = cap.get(1) {
                for name in group.as_str().split(',') {
                    let trimmed = name.trim();
                    let file_name = Path::new(trimmed)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let stem = file_name.strip_suffix(".sty").unwrap_or(&file_name);
                    let stem = stem.strip_suffix(".cls").unwrap_or(stem);
                    stems.insert(stem.to_string());
                }
            }
        }

        let path_parent = path.parent().unwrap_or(&canon_root);
        for cap in include_re().captures_iter(&text) {
            if let Some(m) = cap.get(1) {
                let name = m.as_str();
                if name.contains('\\') || name.contains('#') {
                    continue;
                }
                let relative = if Path::new(name).extension().is_some() {
                    name.to_string()
                } else {
                    format!("{name}.tex")
                };
                for directory in [main_parent.as_path(), path_parent] {
                    if let Ok(resolved) = contained_path_fs(&canon_root, &directory.join(&relative))
                    {
                        pending.push(resolved);
                        break;
                    }
                }
            }
        }
    }

    Ok(json!(stems.into_iter().collect::<Vec<_>>()))
}

/// Op: `check_venue_year_match`
pub fn check_venue_year_match(payload: &Value) -> PaperResult<Value> {
    let received_val = payload
        .get("received")
        .or_else(|| payload.get("venue_year"));
    let Some(rv) = received_val.filter(|v| !v.is_null()) else {
        return Ok(json!({"ok": true}));
    };
    let received = rv
        .as_i64()
        .ok_or_else(|| PaperError::build_error("venue_year", "Invalid venue_year"))?;

    if let Some(remote_source) = payload
        .get("remote_source")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Err(PaperError::build_error(
            "venue_year",
            format!(
                "venue_year cannot be checked for {remote_source}: its template is not readable here. Remove venue_year or preview a local project."
            ),
        ));
    }

    let stems: HashSet<String> = payload
        .get("stems")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let editions = payload
        .get("editions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut years: BTreeMap<i64, String> = BTreeMap::new();
    for row in editions {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let style = obj
            .get("main_style_file")
            .and_then(Value::as_str)
            .unwrap_or("");
        let year = match obj.get("year") {
            Some(Value::Number(n)) if !n.is_f64() => n.as_i64(),
            _ => None,
        };
        if style.is_empty() {
            continue;
        }
        let Some(y) = year else {
            continue;
        };
        let style_stem = Path::new(style)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if stems.contains(&style_stem) {
            let conf = obj
                .get("conference")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| y.to_string());
            years.entry(y).or_insert(conf);
        }
    }

    if years.len() != 1 {
        return Ok(json!({"ok": true, "matched_years": years.len()}));
    }
    let (&expected, conference) = years.iter().next().expect("len == 1");
    if received == expected {
        return Ok(json!({"ok": true, "expected": expected, "conference": conference}));
    }

    Err(PaperError::build_error(
        "venue_year",
        format!(
            "This document uses the {conference} template (expected year {expected}); \
             venue_year {received} was requested (expected {expected}, \
             received {received}). Another year's template is never used silently."
        ),
    ))
}

fn tex_includes_target(root: &Path, main: &Path, edited: &Path) -> PaperResult<bool> {
    let mut pending = vec![main.to_path_buf()];
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let main_parent = main.parent().unwrap_or(root);
    while let Some(path) = pending.pop() {
        if path == edited {
            return Ok(true);
        }
        if !seen.insert(path.clone()) {
            continue;
        }
        let bytes = read_regular_bounded(root, &path, MAX_TEX_SOURCE_BYTES)?;
        let text = strip_tex_line_comments(&String::from_utf8_lossy(&bytes));
        let path_parent = path.parent().unwrap_or(root);
        for cap in include_re().captures_iter(&text) {
            if let Some(m) = cap.get(1) {
                let name = m.as_str();
                if name.contains('\\') || name.contains('#') {
                    continue;
                }
                let rel = if Path::new(name).extension().is_some() {
                    name.to_string()
                } else {
                    format!("{name}.tex")
                };
                for directory in [main_parent, path_parent] {
                    let cand = directory.join(&rel);
                    if cand.exists() {
                        pending.push(contained_path_fs(root, &cand)?);
                        break;
                    }
                }
            }
        }
    }
    Ok(false)
}

fn resolve_main_fs(root: &Path, edited: &Path, main_file: &str) -> PaperResult<PathBuf> {
    let canon_root = fs::canonicalize(root).map_err(|_| {
        PaperError::build_error("source_path", "Source must exist inside the project root")
    })?;
    let edited_path = contained_path_fs(&canon_root, edited)?;
    if !main_file.is_empty() {
        let main = contained_path_fs(&canon_root, Path::new(main_file))?;
        let bytes = read_regular_bounded(&canon_root, &main, MAX_TEX_SOURCE_BYTES)?;
        let text = strip_tex_line_comments(&String::from_utf8_lossy(&bytes));
        if !documentclass_re().is_match(&text) {
            return Err(PaperError::build_error(
                "main_file",
                "Configured main file has no documentclass",
            ));
        }
        return Ok(main);
    }
    if is_tex_suffix(&edited_path) {
        let bytes = read_regular_bounded(&canon_root, &edited_path, MAX_TEX_SOURCE_BYTES)?;
        let raw_text = String::from_utf8_lossy(&bytes);
        if let Some(cap) = tex_root_re().captures(&raw_text) {
            if let Some(hint) = cap.get(1) {
                let parent = edited_path.parent().unwrap_or(&canon_root);
                let hinted = parent.join(hint.as_str());
                return resolve_main_fs(&canon_root, &edited_path, &hinted.to_string_lossy());
            }
        }
        if documentclass_re().is_match(&strip_tex_line_comments(&raw_text)) {
            return Ok(edited_path);
        }
    }

    let mut directory = if edited_path.is_dir() {
        edited_path.clone()
    } else {
        edited_path.parent().unwrap_or(&canon_root).to_path_buf()
    };

    loop {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = fs::read_dir(&directory) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !is_tex_suffix(&p) || !p.is_file() {
                    continue;
                }
                let resolved = contained_path_fs(&canon_root, &p)?;
                let bytes = read_regular_bounded(&canon_root, &resolved, MAX_TEX_SOURCE_BYTES)?;
                let text = strip_tex_line_comments(&String::from_utf8_lossy(&bytes));
                if documentclass_re().is_match(&text) {
                    candidates.push(resolved);
                }
            }
        }
        let mut connected: Vec<PathBuf> = Vec::new();
        for p in &candidates {
            if tex_includes_target(&canon_root, p, &edited_path)? {
                connected.push(p.clone());
            }
        }
        let choices = if !connected.is_empty() {
            connected
        } else {
            candidates
        };
        if choices.len() == 1 {
            return Ok(choices.into_iter().next().expect("len == 1"));
        }
        if choices.len() > 1 {
            return Err(PaperError::build_error(
                "main_ambiguous",
                "Multiple main documents; configure the main file",
            ));
        }
        if directory == canon_root {
            break;
        }
        let Some(parent) = directory.parent() else {
            break;
        };
        directory = parent.to_path_buf();
    }

    Err(PaperError::build_error(
        "main_file",
        "No main document found; configure the main file",
    ))
}

/// Op: `resolve_host_document_binding`
pub fn resolve_host_document_binding(payload: &Value) -> PaperResult<Value> {
    let owner_id = strict_positive_owner(
        payload.get("owner_user_id"),
        "Paper document requires an explicit owner",
    )?;
    let req = payload
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let settings = payload
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let requested_root = req
        .get("project_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let mut roots: Vec<PathBuf> = Vec::new();
    let mut references: HashMap<PathBuf, String> = HashMap::new();
    for value in extract_references(&settings) {
        if value.starts_with("remote:") {
            continue;
        }
        if let Some(rr) = requested_root {
            if value != rr {
                continue;
            }
        }
        let expanded = expand_tilde(&value);
        let Ok(resolved) = fs::canonicalize(&expanded) else {
            continue;
        };
        if resolved.is_dir() && !roots.contains(&resolved) {
            references.insert(resolved.clone(), value);
            roots.push(resolved);
        }
    }

    if roots.is_empty() {
        return Err(PaperError::build_error(
            "project_root",
            "Choose a project directory for this conversation",
        ));
    }

    let raw = req.get("path").and_then(Value::as_str).unwrap_or("");
    let mut selected_root = roots[0].clone();
    let mut path = expand_tilde(raw);
    if !path.is_absolute() && raw.contains(':') {
        let (name, relative) = raw.split_once(':').unwrap_or(("", raw));
        let matches: Vec<&PathBuf> = roots
            .iter()
            .filter(|r| {
                r.file_name()
                    .map(|n| n.to_string_lossy() == name)
                    .unwrap_or(false)
            })
            .collect();
        if matches.len() != 1 {
            return Err(PaperError::build_error(
                "project_root",
                "Choose an unambiguous project root",
            ));
        }
        selected_root = matches[0].clone();
        path = PathBuf::from(relative);
    }

    let candidate_raw = if path.is_absolute() {
        path
    } else {
        selected_root.join(path)
    };
    let candidate = fs::canonicalize(&candidate_raw)
        .map_err(|_| PaperError::build_error("source_path", "Paper source is unavailable"))?;

    let authorized: Vec<&PathBuf> = roots.iter().filter(|r| candidate.starts_with(r)).collect();
    if authorized.is_empty() {
        return Err(PaperError::build_error(
            "source_path",
            "Paper source is outside this conversation project",
        ));
    }
    let authorized_root = authorized
        .into_iter()
        .max_by_key(|r| r.components().count())
        .expect("non-empty")
        .clone();

    let main_file_req = req.get("main_file").and_then(Value::as_str).unwrap_or("");
    let main = resolve_main_fs(&authorized_root, &candidate, main_file_req)?;

    let project_root = if let Some(pp) = req
        .get("project_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        contained_path_fs(&authorized_root, Path::new(pp))?
    } else {
        main.parent().unwrap_or(&authorized_root).to_path_buf()
    };

    if !project_root.is_dir() {
        return Err(PaperError::build_error(
            "project_root",
            "Choose a paper source directory",
        ));
    }

    let edited = contained_path_fs(&project_root, &candidate)?;
    let main = contained_path_fs(&project_root, &main)?;
    let main_rel = main
        .strip_prefix(&project_root)
        .map(path_to_posix)
        .unwrap_or_default();
    let edited_rel = edited
        .strip_prefix(&project_root)
        .map(path_to_posix)
        .unwrap_or_default();

    let identity = canonical_sha256_value(&json!({
        "owner": owner_id,
        "target": "host",
        "project": project_root.to_string_lossy(),
        "main": main_rel,
    }));

    let relative_main = main
        .strip_prefix(&authorized_root)
        .map(path_to_posix)
        .unwrap_or_default();
    let root_ref = references
        .get(&authorized_root)
        .cloned()
        .unwrap_or_default();

    Ok(json!({
        "owner_user_id": owner_id,
        "document_id": identity,
        "project_root": project_root.to_string_lossy(),
        "main_file": main_rel,
        "edited_file": edited_rel,
        "source": {
            "source": "local",
            "project_root": root_ref,
            "path": relative_main,
            "main_file": relative_main,
            "label": relative_main,
        },
    }))
}

/// Op: `route_preview_root_reference`
pub fn route_preview_root_reference(payload: &Value) -> PaperResult<Value> {
    let req = payload
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let settings = payload
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut references: Vec<String> = Vec::new();
    if let Some(s) = settings.get("projectPath").and_then(Value::as_str) {
        if !s.trim().is_empty() {
            references.push(s.to_string());
        }
    }
    if let Some(arr) = settings.get("projectPaths").and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                if !s.trim().is_empty() {
                    references.push(s.to_string());
                }
            }
        }
    }

    let explicit_root = req
        .get("project_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(sel) = explicit_root {
        if !references.iter().any(|r| r == sel) {
            return Err(PaperError::build_error(
                "project_root",
                "Paper project is outside this conversation",
            ));
        }
    }

    let mut selected = explicit_root
        .map(str::to_string)
        .or_else(|| references.first().cloned())
        .unwrap_or_default();

    if explicit_root.is_none() {
        let path = req.get("path").and_then(Value::as_str).unwrap_or("");
        if Path::new(path).is_absolute() {
            selected = String::new();
        } else if let Some((label, _)) = path.split_once(':') {
            let matches: Vec<&String> = references
                .iter()
                .filter(|reference| {
                    let ref_label = if reference.starts_with("remote:") {
                        let parts: Vec<&str> = reference.splitn(3, ':').collect();
                        parts.last().copied().unwrap_or("")
                    } else {
                        Path::new(reference.as_str())
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("")
                    };
                    ref_label == label
                })
                .collect();
            if matches.len() != 1 {
                return Err(PaperError::build_error(
                    "project_root",
                    "Choose an unambiguous project root",
                ));
            }
            selected = matches[0].clone();
        }
    }

    let target = if selected.starts_with("remote:") {
        "desktop"
    } else {
        "host"
    };

    Ok(json!({
        "target": target,
        "selected": selected,
        "references": references,
    }))
}

/// Op: `check_locate_artifacts`
pub fn check_locate_artifacts(payload: &Value) -> PaperResult<Value> {
    let receipt = payload.get("receipt").unwrap_or(&Value::Null);
    let build_id = payload
        .get("build_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("forward");
    let req = payload
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let empty = if mode == "inverse" {
        json!({
            "build_id": build_id,
            "page": req.get("page").cloned().unwrap_or(Value::Null),
            "file": "",
            "line": Value::Null,
        })
    } else {
        let mut m = req.clone();
        m.insert("build_id".to_string(), Value::String(build_id.to_string()));
        m.insert("page".to_string(), Value::Null);
        m.insert("rects".to_string(), json!([]));
        Value::Object(m)
    };

    let ok_receipt = receipt.get("status").and_then(Value::as_str) == Some("success")
        && receipt
            .get("version_verified")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if !ok_receipt {
        return Ok(json!({"ready": false, "empty_result": empty}));
    }

    let declared: HashSet<&str> = receipt
        .get("artifacts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| r.get("name").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();

    if !declared.contains("document.synctex.gz")
        || (mode != "inverse" && !declared.contains("sources.json"))
    {
        return Ok(json!({"ready": false, "empty_result": empty}));
    }

    if mode != "inverse" {
        if let Some(files) = payload.get("source_files").and_then(Value::as_array) {
            let target_file = req.get("file").and_then(Value::as_str).unwrap_or("");
            let found = files
                .iter()
                .any(|row| row.get("path").and_then(Value::as_str) == Some(target_file));
            if !found {
                return Err(PaperError::build_error(
                    "source_path",
                    "Source file is not part of this paper build",
                ));
            }
        }
    }

    Ok(json!({"ready": true, "empty_result": empty}))
}

// ── Group 4C: Documents & Sources Safety (`builds/documents`, `source_*.py`, `imports`, `saved_documents`) ──

fn resolve_safe_document_root_fs(reference: &str) -> PaperResult<PathBuf> {
    if reference.starts_with("remote:") {
        return Err(PaperError::build_error(
            "desktop_unavailable",
            "Remote document discovery is unavailable; no host fallback",
        ));
    }
    let expanded = expand_tilde(reference);
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    };
    let mut cur: Option<&Path> = Some(abs.as_path());
    while let Some(p) = cur {
        if let Ok(meta) = fs::symlink_metadata(p) {
            if meta.file_type().is_symlink() {
                return Err(PaperError::build_error(
                    "source_path",
                    "Paper discovery requires a regular project root",
                ));
            }
        }
        cur = p.parent();
    }
    let root = fs::canonicalize(&abs).map_err(|_| {
        PaperError::build_error("source_path", "Paper project directory is unavailable")
    })?;
    if !root.is_dir() {
        return Err(PaperError::build_error(
            "project_root",
            "Paper project directory is unavailable",
        ));
    }
    Ok(root)
}

fn resolve_safe_relative_path_fs(root: &Path, raw: &str) -> PaperResult<PathBuf> {
    let p = Path::new(raw);
    if p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(PaperError::build_error(
            "source_path",
            "Choose a relative path inside the owned root",
        ));
    }
    let canon_root = fs::canonicalize(root).map_err(|_| {
        PaperError::build_error("source_path", "Paper source is outside the owned root")
    })?;
    let mut candidate = canon_root.clone();
    for comp in p.components() {
        if let Component::Normal(part) = comp {
            candidate = candidate.join(part);
            if let Ok(meta) = fs::symlink_metadata(&candidate) {
                if meta.file_type().is_symlink() {
                    return Err(PaperError::build_error(
                        "source_path",
                        "Paper discovery does not follow symlinks",
                    ));
                }
            }
        }
    }
    let resolved = fs::canonicalize(&candidate)
        .map_err(|_| PaperError::build_error("source_path", "Paper source is unavailable"))?;
    if !resolved.starts_with(&canon_root) {
        return Err(PaperError::build_error(
            "source_path",
            "Paper source is outside the owned root",
        ));
    }
    Ok(candidate)
}

/// Op: `resolve_safe_document_root`
pub fn resolve_safe_document_root(payload: &Value) -> PaperResult<Value> {
    let reference = payload
        .get("reference")
        .and_then(Value::as_str)
        .unwrap_or("");
    let root = resolve_safe_document_root_fs(reference)?;
    Ok(json!({
        "root": root.to_string_lossy(),
    }))
}

/// Op: `resolve_safe_relative_path`
pub fn resolve_safe_relative_path(payload: &Value) -> PaperResult<Value> {
    let root = PathBuf::from(payload.get("root").and_then(Value::as_str).unwrap_or(""));
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let candidate = resolve_safe_relative_path_fs(&root, raw)?;
    let canon_root = fs::canonicalize(&root).unwrap_or(root);
    let relative = candidate
        .strip_prefix(&canon_root)
        .map(path_to_posix)
        .unwrap_or_default();
    Ok(json!({
        "path": candidate.to_string_lossy(),
        "relative_posix": relative,
        "is_dir": candidate.is_dir(),
        "is_file": candidate.is_file(),
    }))
}

fn validate_suffix_inner(
    path_str: &str,
    allowed_suffixes: Option<&[String]>,
) -> PaperResult<String> {
    let suffix = path_ext_lower(Path::new(path_str));
    let in_source = match allowed_suffixes {
        Some(list) => list.iter().any(|s| s == &suffix),
        None => DEFAULT_SOURCE_SUFFIXES.contains(&suffix.as_str()),
    };
    if !in_source {
        return Err(PaperError::build_error(
            "source_path",
            "File is not part of a paper source tree",
        ));
    }
    if !TEXT_SUFFIXES.contains(&suffix.as_str()) {
        return Err(PaperError::build_error(
            "source_binary",
            "Binary paper source; download it from the project tree instead",
        ));
    }
    Ok(suffix)
}

/// Op: `validate_source_target_suffix`
pub fn validate_source_target_suffix(payload: &Value) -> PaperResult<Value> {
    let path_str = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let allowed: Option<Vec<String>> = payload
        .get("source_suffixes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_ascii_lowercase()))
                .collect()
        });
    let suffix = validate_suffix_inner(path_str, allowed.as_deref())?;
    Ok(json!({"suffix": suffix, "is_text": true}))
}

fn scan_local_tex_documents_inner(
    settings: &Map<String, Value>,
    requested_root: Option<&str>,
    rel_path: &str,
) -> PaperResult<(Vec<Value>, Vec<Value>)> {
    let all_refs = extract_references(settings);
    if let Some(req) = requested_root {
        if !all_refs.iter().any(|r| r == req) {
            return Err(PaperError::build_error(
                "project_root",
                "Paper project is outside this conversation",
            ));
        }
    }
    let refs: Vec<String> = match requested_root {
        Some(req) => vec![req.to_string()],
        None => all_refs,
    };

    let skip_set: HashSet<&str> = DISCOVERY_SKIP_DIRS.iter().copied().collect();
    let mut documents: Vec<Value> = Vec::new();
    let mut diagnostics: Vec<Value> = Vec::new();

    for reference in &refs {
        let scan_res: PaperResult<()> = (|| {
            let root = resolve_safe_document_root_fs(reference)?;
            let start = resolve_safe_relative_path_fs(&root, rel_path)?;
            let mut pending = vec![start];
            while let Some(next_p) = pending.pop() {
                let rel = next_p
                    .strip_prefix(&root)
                    .map(path_to_posix)
                    .unwrap_or_else(|_| ".".to_string());
                let current = resolve_safe_relative_path_fs(&root, &rel)?;
                if current.is_dir() {
                    let entries = fs::read_dir(&current).map_err(|_| {
                        PaperError::build_error(
                            "discovery_scan",
                            "Paper source scan failed; results are incomplete",
                        )
                    })?;
                    for entry in entries {
                        let entry = entry.map_err(|_| {
                            PaperError::build_error(
                                "discovery_scan",
                                "Paper source scan failed; results are incomplete",
                            )
                        })?;
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name.starts_with('.') || skip_set.contains(name.as_str()) {
                            continue;
                        }
                        let meta = fs::symlink_metadata(entry.path()).map_err(|_| {
                            PaperError::build_error(
                                "discovery_scan",
                                "Paper source scan failed; results are incomplete",
                            )
                        })?;
                        if meta.file_type().is_symlink() {
                            return Err(PaperError::build_error(
                                "source_path",
                                "Document scan encountered a symlink; scan is incomplete",
                            ));
                        }
                        let cp = entry.path();
                        if meta.file_type().is_dir() {
                            pending.push(cp);
                        } else if is_tex_suffix(&cp) {
                            let data = read_regular_bounded(&root, &cp, MAX_TEX_SOURCE_BYTES)?;
                            let text = strip_tex_line_comments(&String::from_utf8_lossy(&data));
                            if documentclass_re().is_match(&text) {
                                let relative = cp
                                    .strip_prefix(&root)
                                    .map(path_to_posix)
                                    .unwrap_or_default();
                                documents.push(json!({
                                    "source": "local",
                                    "path": relative,
                                    "project_root": reference,
                                    "main_file": relative,
                                    "label": relative,
                                }));
                            }
                        }
                    }
                } else if is_tex_suffix(&current) {
                    let data = read_regular_bounded(&root, &current, MAX_TEX_SOURCE_BYTES)?;
                    let text = strip_tex_line_comments(&String::from_utf8_lossy(&data));
                    if documentclass_re().is_match(&text) {
                        let relative = current
                            .strip_prefix(&root)
                            .map(path_to_posix)
                            .unwrap_or_default();
                        documents.push(json!({
                            "source": "local",
                            "path": relative,
                            "project_root": reference,
                            "main_file": relative,
                            "label": relative,
                        }));
                    }
                }
            }
            Ok(())
        })();

        if let Err(err) = scan_res {
            let code = err
                .code()
                .map(str::to_owned)
                .unwrap_or_else(|| "discovery_scan".to_string());
            diagnostics.push(json!({
                "severity": "warning",
                "code": code,
                "message": err.message,
                "file": "",
                "line": Value::Null,
            }));
        }
    }

    if refs.is_empty() {
        diagnostics.push(json!({
            "severity": "warning",
            "code": "project_root",
            "message": "Choose a project directory for this conversation",
            "file": "",
            "line": Value::Null,
        }));
    }

    documents.sort_by(|a, b| {
        let ar = a.get("project_root").and_then(Value::as_str).unwrap_or("");
        let br = b.get("project_root").and_then(Value::as_str).unwrap_or("");
        let ap = a.get("path").and_then(Value::as_str).unwrap_or("");
        let bp = b.get("path").and_then(Value::as_str).unwrap_or("");
        ar.cmp(br).then_with(|| ap.cmp(bp))
    });

    Ok((documents, diagnostics))
}

/// Op: `scan_local_tex_documents`
pub fn scan_local_tex_documents(payload: &Value) -> PaperResult<Value> {
    let settings = payload
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let req = payload
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let requested_root = req
        .get("project_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let rel_path = req.get("path").and_then(Value::as_str).unwrap_or(".");
    let (documents, diagnostics) =
        scan_local_tex_documents_inner(&settings, requested_root, rel_path)?;
    Ok(json!({
        "documents": documents,
        "diagnostics": diagnostics,
    }))
}

/// Op: `validate_local_selection`
pub fn validate_local_selection(payload: &Value) -> PaperResult<Value> {
    let settings = payload
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let req = payload
        .get("payload")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let reference = req
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !extract_references(&settings).iter().any(|r| r == reference) {
        return Err(PaperError::build_error(
            "project_root",
            "Paper project is outside this conversation",
        ));
    }

    let root = resolve_safe_document_root_fs(reference)?;
    let raw_path = req.get("path").and_then(Value::as_str).unwrap_or("");
    let mut path = resolve_safe_relative_path_fs(&root, raw_path)?;
    if let Some(main) = req
        .get("main_file")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let candidate = resolve_safe_relative_path_fs(&root, main)?;
        if candidate != path && (!path.is_dir() || !candidate.starts_with(&path)) {
            return Err(PaperError::build_error(
                "main_file",
                "Main file must belong to the selected path",
            ));
        }
        path = candidate;
    }

    let rel = path
        .strip_prefix(&root)
        .map(path_to_posix)
        .unwrap_or_else(|_| ".".to_string());
    let (documents, diagnostics) =
        scan_local_tex_documents_inner(&settings, Some(reference), &rel)?;
    if let Some(first_diag) = diagnostics.first() {
        let code = first_diag
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("source_path");
        let msg = first_diag
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Selected paper source is unavailable");
        return Err(PaperError::build_error(code, msg));
    }
    if documents.len() != 1 {
        let code = if documents.is_empty() {
            "main_file"
        } else {
            "main_ambiguous"
        };
        return Err(PaperError::build_error(
            code,
            "Choose one verified main document",
        ));
    }
    Ok(documents.into_iter().next().expect("len == 1"))
}

/// Op: `plan_arxiv_import_roots`
pub fn plan_arxiv_import_roots(payload: &Value) -> PaperResult<Value> {
    let raw_arxiv = payload.get("arxiv").and_then(Value::as_str).unwrap_or("");
    let arxiv_id = extract_arxiv_id(raw_arxiv).unwrap_or_default();
    if arxiv_id.is_empty() {
        return Err(PaperError::build_error(
            "arxiv_unavailable",
            "Not a recognizable arXiv id or URL",
        ));
    }
    let settings = payload
        .get("settings")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let requested = payload
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut chosen: Option<(PathBuf, String)> = None;
    for value in extract_references(&settings) {
        if value.starts_with("remote:") {
            continue;
        }
        if !requested.is_empty() && value != requested {
            continue;
        }
        if let Ok(resolved) = fs::canonicalize(expand_tilde(&value)) {
            if resolved.is_dir() {
                chosen = Some((resolved, value));
                break;
            }
        }
    }

    let Some((root, reference)) = chosen else {
        return Err(PaperError::build_error(
            "project_root",
            "Attach a local project folder to this conversation first",
        ));
    };

    let safe_id: String = safe_id_re()
        .replace_all(&arxiv_id, "-")
        .chars()
        .take(80)
        .collect();
    let name_hint = format!("arxiv-{safe_id}");

    Ok(json!({
        "arxiv_id": arxiv_id,
        "root": root.to_string_lossy(),
        "reference": reference,
        "safe_id": safe_id,
        "name_hint": name_hint,
    }))
}

/// Op: `build_saved_document_record`
pub fn build_saved_document_record(payload: &Value) -> PaperResult<Value> {
    let mut record = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let can_compile = payload
        .get("can_compile")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if record
        .get("source")
        .and_then(|s| s.get("source"))
        .and_then(Value::as_str)
        == Some("research")
    {
        return Err(PaperError::build_error(
            "document_not_found",
            "Open this manuscript from its Research workspace",
        ));
    }

    let receipt = record.remove("receipt").filter(|v| v.is_object());
    let build = if let Some(rec) = receipt {
        let doc_id = rec.get("document_id").and_then(Value::as_str).unwrap_or("");
        let build_id = rec.get("build_id").and_then(Value::as_str).unwrap_or("");
        let pdf_url = format!("/api/v4/paper/builds/{doc_id}/{build_id}/artifacts/document.pdf");
        json!({
            "receipt": rec,
            "superseded": false,
            "retained": true,
            "pdf_url": pdf_url,
        })
    } else {
        Value::Null
    };
    record.insert("build".to_string(), build);
    record.insert("can_compile".to_string(), Value::Bool(can_compile));
    Ok(Value::Object(record))
}

// ── Group 4D: Proposals (`builds/proposals`) ───────────────────────────

/// Op: `normalize_proposal_edits`
pub fn normalize_proposal_edits(payload: &Value) -> PaperResult<Value> {
    let base = PathBuf::from(payload.get("base").and_then(Value::as_str).unwrap_or(""));
    let edits = payload
        .get("edits")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let max_edits = payload
        .get("max_edits")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(20);
    let allowed_suffixes: Option<Vec<String>> = payload
        .get("source_suffixes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_ascii_lowercase()))
                .collect()
        });

    let mut normalized: Vec<Value> = Vec::new();
    for (index, edit) in edits.iter().take(max_edits).enumerate() {
        let path = edit
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let search = edit
            .get("search")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let replace = edit
            .get("replace")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if path.is_empty() || search.is_empty() {
            return Err(PaperError::build_error(
                "build_contract",
                "Every proposal edit needs a path and a search anchor",
            ));
        }
        let target = resolve_safe_relative_path_fs(&base, &path)?;
        validate_suffix_inner(&target.to_string_lossy(), allowed_suffixes.as_deref())?;
        let desc: String = edit
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(200)
            .collect();
        normalized.push(json!({
            "index": index,
            "path": path,
            "search": search,
            "replace": replace,
            "description": desc,
            "status": "pending",
        }));
    }

    if normalized.is_empty() {
        return Err(PaperError::build_error(
            "build_contract",
            "A proposal needs at least one edit",
        ));
    }

    Ok(Value::Array(normalized))
}

/// Op: `prevalidate_proposal_edits`
///
/// Groups edits by path (in first-seen order) and applies either supplied
/// `diff_results` (per-edit `{ok, error}`) + `file_errors` (per-path error string)
/// or exact unique-anchor simulation against `file_contents`.
pub fn prevalidate_proposal_edits(payload: &Value) -> PaperResult<Value> {
    let mut edits: Vec<Map<String, Value>> = payload
        .get("edits")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|v| v.as_object().cloned()).collect())
        .unwrap_or_default();

    let file_errors = payload.get("file_errors").and_then(Value::as_object);
    let diff_results = payload.get("diff_results").and_then(Value::as_array);
    let file_contents = payload.get("file_contents").and_then(Value::as_object);

    // Group indices by path preserving first-seen order
    let mut path_order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, row) in edits.iter().enumerate() {
        let p = row
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !groups.contains_key(&p) {
            path_order.push(p.clone());
        }
        groups.entry(p).or_default().push(idx);
    }

    if let Some(dr_arr) = diff_results {
        for (idx, row) in edits.iter_mut().enumerate() {
            let p = row.get("path").and_then(Value::as_str).unwrap_or("");
            if let Some(ferr) = file_errors.and_then(|m| m.get(p)).and_then(Value::as_str) {
                row.insert("status".to_string(), Value::String("failed".to_string()));
                row.insert("error".to_string(), Value::String(ferr.to_string()));
                continue;
            }
            if let Some(comp) = dr_arr.get(idx) {
                if comp.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                    row.insert("status".to_string(), Value::String("pending".to_string()));
                    row.remove("error");
                } else {
                    let err: String = comp
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Edit does not match the current file")
                        .chars()
                        .take(2000)
                        .collect();
                    row.insert("status".to_string(), Value::String("failed".to_string()));
                    row.insert("error".to_string(), Value::String(err));
                }
            }
        }
    } else if let Some(contents) = file_contents {
        for p in &path_order {
            if let Some(ferr) = file_errors.and_then(|m| m.get(p)).and_then(Value::as_str) {
                for &idx in &groups[p] {
                    edits[idx].insert("status".to_string(), Value::String("failed".to_string()));
                    edits[idx].insert("error".to_string(), Value::String(ferr.to_string()));
                }
                continue;
            }
            let Some(mut current) = contents.get(p).and_then(Value::as_str).map(str::to_string)
            else {
                for &idx in &groups[p] {
                    edits[idx].insert("status".to_string(), Value::String("failed".to_string()));
                    edits[idx].insert(
                        "error".to_string(),
                        Value::String("Paper source is unavailable".to_string()),
                    );
                }
                continue;
            };
            for &idx in &groups[p] {
                let search = edits[idx]
                    .get("search")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let replace = edits[idx]
                    .get("replace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let count = if search.is_empty() {
                    0
                } else {
                    current.matches(search).count()
                };
                if count == 1 {
                    current = current.replacen(search, replace, 1);
                    edits[idx].insert("status".to_string(), Value::String("pending".to_string()));
                    edits[idx].remove("error");
                } else {
                    edits[idx].insert("status".to_string(), Value::String("failed".to_string()));
                    edits[idx].insert(
                        "error".to_string(),
                        Value::String("Edit does not match the current file".to_string()),
                    );
                }
            }
        }
    }

    let grouped_paths: Vec<Value> = path_order
        .into_iter()
        .map(|p| json!({"path": p, "edit_indices": groups[&p]}))
        .collect();

    Ok(json!({
        "edits": edits.into_iter().map(Value::Object).collect::<Vec<_>>(),
        "groups": grouped_paths,
    }))
}

fn compute_proposal_status_slice(edits: &[Value]) -> &'static str {
    let statuses: HashSet<&str> = edits
        .iter()
        .filter_map(|row| row.get("status").and_then(Value::as_str))
        .collect();
    if statuses.len() == 1 && statuses.contains("applied") {
        "applied"
    } else if statuses.contains("applied") {
        "partial"
    } else if statuses.contains("pending") {
        "pending"
    } else if statuses.contains("rejected") {
        "rejected"
    } else {
        "partial"
    }
}

/// Op: `compute_proposal_status`
pub fn compute_proposal_status(payload: &Value) -> PaperResult<Value> {
    let edits = payload
        .get("edits")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Ok(Value::String(
        compute_proposal_status_slice(edits).to_string(),
    ))
}

/// Op: `plan_proposal_decision`
pub fn plan_proposal_decision(payload: &Value) -> PaperResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    if action != "accept" && action != "reject" {
        return Err(PaperError::build_error(
            "build_contract",
            "Proposal action must be accept or reject",
        ));
    }
    let mut proposal = payload
        .get("proposal")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut edits = proposal
        .get("edits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let known: HashSet<i64> = edits
        .iter()
        .filter_map(|r| r.get("index").and_then(Value::as_i64))
        .collect();
    let selected: HashSet<i64> = match payload.get("indexes") {
        None | Some(Value::Null) => known.clone(),
        Some(Value::Array(arr)) => {
            let mut set = HashSet::new();
            for v in arr {
                let Some(idx) = v.as_i64() else {
                    return Err(PaperError::build_error(
                        "build_contract",
                        "Unknown proposal edit index",
                    ));
                };
                set.insert(idx);
            }
            set
        }
        _ => {
            return Err(PaperError::build_error(
                "build_contract",
                "Unknown proposal edit index",
            ))
        }
    };
    if !selected.is_subset(&known) {
        return Err(PaperError::build_error(
            "build_contract",
            "Unknown proposal edit index",
        ));
    }

    let mut results: Vec<Value> = Vec::new();
    let mut pending_rows: Vec<Value> = Vec::new();

    for row in &mut edits {
        let idx = row.get("index").and_then(Value::as_i64).unwrap_or(-1);
        let status = row.get("status").and_then(Value::as_str).unwrap_or("");
        if selected.contains(&idx) && status == "pending" {
            if action == "reject" {
                if let Some(obj) = row.as_object_mut() {
                    obj.insert("status".to_string(), Value::String("rejected".to_string()));
                }
                results.push(json!({"index": idx, "ok": true}));
            } else {
                pending_rows.push(row.clone());
            }
        }
    }

    let new_status = compute_proposal_status_slice(&edits);
    proposal.insert("edits".to_string(), Value::Array(edits));
    proposal.insert("status".to_string(), Value::String(new_status.to_string()));

    Ok(json!({
        "action": action,
        "pending_rows": pending_rows,
        "proposal": Value::Object(proposal),
        "results": results,
    }))
}

/// Op: `sweep_and_evict_proposals`
pub fn sweep_and_evict_proposals(payload: &Value) -> PaperResult<Value> {
    let now = payload.get("now").and_then(Value::as_f64).unwrap_or(0.0);
    let owner = payload.get("owner").and_then(Value::as_i64).unwrap_or(0);
    let global_cap = payload
        .get("global_cap")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(4096);
    let per_owner_cap = payload
        .get("per_owner_cap")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(64);

    let records = payload
        .get("records")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut drop_ids: Vec<String> = Vec::new();
    let mut live: Vec<(String, i64)> = Vec::new();

    for rec in records {
        let id = rec
            .get("proposal_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let rec_owner = rec.get("owner").and_then(Value::as_i64).unwrap_or(0);
        let expires_at = rec.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0);
        if expires_at <= now {
            drop_ids.push(id);
        } else {
            live.push((id, rec_owner));
        }
    }

    while live.len() > global_cap {
        let (id, _) = live.remove(0);
        drop_ids.push(id);
    }

    let mut owned_positions: Vec<usize> = live
        .iter()
        .enumerate()
        .filter_map(|(i, (_, o))| if *o == owner { Some(i) } else { None })
        .collect();
    let mut to_remove: HashSet<usize> = HashSet::new();
    while owned_positions.len() > per_owner_cap {
        let pos = owned_positions.remove(0);
        drop_ids.push(live[pos].0.clone());
        to_remove.insert(pos);
    }

    let remaining_ids: Vec<String> = live
        .into_iter()
        .enumerate()
        .filter_map(|(i, (id, _))| {
            if to_remove.contains(&i) {
                None
            } else {
                Some(id)
            }
        })
        .collect();

    Ok(json!({
        "drop_ids": drop_ids,
        "remaining_ids": remaining_ids,
    }))
}

// ── Group 4E: Compiler, Sources, Bundle, SyncTeX, Toolchain, Notify, Viewers, Budget, Desktop, Location ──

/// Op: `dir_regular_output_bytes`
pub fn dir_regular_output_bytes(payload: &Value) -> PaperResult<Value> {
    let dir = PathBuf::from(
        payload
            .get("directory")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let mut size = 0u64;
    let mut pending = vec![dir];
    while let Some(current) = pending.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(it) => it,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                return Err(PaperError::build_error(
                    "output_path",
                    "Paper build output must be a regular file or directory",
                ))
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let p = entry.path();
            let info = match fs::symlink_metadata(&p) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    return Err(PaperError::build_error(
                        "output_path",
                        "Paper build output must be a regular file or directory",
                    ))
                }
            };
            let ft = info.file_type();
            if ft.is_dir() {
                pending.push(p);
            } else if ft.is_file() {
                size = size.saturating_add(info.len());
            } else {
                return Err(PaperError::build_error(
                    "output_path",
                    "Paper build output must be a regular file or directory",
                ));
            }
        }
    }
    Ok(json!({"bytes": size}))
}

/// Op: `artifact_file_metadata`
pub fn artifact_file_metadata(payload: &Value) -> PaperResult<Value> {
    let path = PathBuf::from(payload.get("path").and_then(Value::as_str).unwrap_or(""));
    let info = fs::symlink_metadata(&path).map_err(|_| {
        PaperError::build_error(
            "output_path",
            "Paper artifact must be a nonempty regular file",
        )
    })?;
    let size = info.len();
    if !info.file_type().is_file() || size == 0 {
        return Err(PaperError::build_error(
            "output_path",
            "Paper artifact must be a nonempty regular file",
        ));
    }
    let mut file = File::open(&path).map_err(|_| {
        PaperError::build_error(
            "output_path",
            "Paper artifact must be a nonempty regular file",
        )
    })?;
    let mut sha = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|_| {
            PaperError::build_error(
                "output_path",
                "Paper artifact must be a nonempty regular file",
            )
        })?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(json!({
        "name": name,
        "sha256": hex::encode(sha.finalize()),
        "size_bytes": size,
    }))
}

/// Op: `plan_compile_command_and_receipt`
pub fn plan_compile_command_and_receipt(payload: &Value) -> PaperResult<Value> {
    let owner_id = strict_positive_owner(
        payload.get("owner_user_id"),
        "Paper build requires an explicit owner",
    )?;
    let document_id = payload
        .get("document_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let build_id = payload
        .get("build_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let source_digest = payload
        .get("source_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    let main_file = payload
        .get("main_file")
        .and_then(Value::as_str)
        .unwrap_or("");
    let engine = payload
        .get("engine")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("host");
    let started_at = payload
        .get("started_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let receipt = json!({
        "schema_version": 1,
        "build_id": build_id,
        "document_id": document_id,
        "owner_user_id": owner_id,
        "target": target,
        "source_digest": source_digest,
        "version_verified": true,
        "main_file": main_file,
        "engine": if engine == "auto" { "pdflatex" } else { engine },
        "toolchain": "",
        "status": "failed",
        "started_at": started_at,
        "completed_at": started_at,
        "artifacts": [],
        "diagnostics": [],
    });

    let cmd = if let (Some(executable), Some(selected), Some(out_dir), Some(main_name)) = (
        payload.get("executable").and_then(Value::as_str),
        payload.get("selected_engine").and_then(Value::as_str),
        payload.get("out_dir").and_then(Value::as_str),
        payload.get("main_name").and_then(Value::as_str),
    ) {
        let flag = match selected {
            "pdflatex" => "-pdf",
            "xelatex" => "-xelatex",
            "lualatex" => "-lualatex",
            _ => {
                return Err(PaperError::build_error(
                    "engine",
                    "Choose pdflatex, xelatex or lualatex",
                ))
            }
        };
        json!([
            executable,
            "-norc",
            flag,
            "-no-shell-escape",
            "-synctex=1",
            "-interaction=nonstopmode",
            "-halt-on-error",
            "-file-line-error",
            format!("-outdir={out_dir}"),
            format!("./{main_name}"),
        ])
    } else {
        Value::Null
    };

    Ok(json!({
        "receipt": receipt,
        "cmd": cmd,
    }))
}

/// Op: `parse_tex_root_and_includes`
pub fn parse_tex_root_and_includes(payload: &Value) -> PaperResult<Value> {
    let raw_text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let tex_root = tex_root_re()
        .captures(raw_text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());
    let cleaned = strip_tex_line_comments(raw_text);
    let has_documentclass = documentclass_re().is_match(&cleaned);

    let mut includes: Vec<String> = Vec::new();
    for cap in include_re().captures_iter(&cleaned) {
        if let Some(m) = cap.get(1) {
            let name = m.as_str();
            if name.contains('\\') || name.contains('#') {
                continue;
            }
            let rel = if Path::new(name).extension().is_some() {
                name.to_string()
            } else {
                format!("{name}.tex")
            };
            includes.push(rel);
        }
    }

    let mut stems: BTreeSet<String> = BTreeSet::new();
    for cap in style_ref_re().captures_iter(&cleaned) {
        if let Some(group) = cap.get(1) {
            for name in group.as_str().split(',') {
                let file_name = Path::new(name.trim())
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let s = file_name.strip_suffix(".sty").unwrap_or(&file_name);
                let s = s.strip_suffix(".cls").unwrap_or(s);
                stems.insert(s.to_string());
            }
        }
    }

    Ok(json!({
        "has_documentclass": has_documentclass,
        "tex_root": tex_root,
        "includes": includes,
        "style_stems": stems.into_iter().collect::<Vec<_>>(),
    }))
}

/// Op: `manifest_digest_rows`
pub fn manifest_digest_rows(payload: &Value) -> PaperResult<Value> {
    let mut rows: Vec<Value> = payload
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    rows.sort_by(|a, b| {
        let ap = a.get("path").and_then(Value::as_str).unwrap_or("");
        let bp = b.get("path").and_then(Value::as_str).unwrap_or("");
        ap.cmp(bp)
    });
    let digest = canonical_sha256_value(&Value::Array(rows.clone()));
    Ok(json!({
        "digest": digest,
        "rows": rows,
    }))
}

/// Op: `bundle_verify_manifest_and_chunk`
pub fn bundle_verify_manifest_and_chunk(payload: &Value) -> PaperResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let frame_limit = payload
        .get("transfer_frame_bytes")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(262_144);
    let chunk_limit = payload
        .get("transfer_chunk_bytes")
        .and_then(Value::as_u64)
        .map(|u| u as usize)
        .unwrap_or(65_536);

    match action {
        "manifest" => {
            let finished = payload
                .get("finished")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_manifest = payload
                .get("has_manifest")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let data = payload.get("data").and_then(Value::as_str).ok_or_else(|| {
                PaperError::build_error(
                    "transfer_limit",
                    "Invalid or oversized paper transfer frame",
                )
            })?;
            if finished || data.len() > frame_limit {
                return Err(PaperError::build_error(
                    "transfer_limit",
                    "Invalid or oversized paper transfer frame",
                ));
            }
            if has_manifest {
                return Err(PaperError::build_error(
                    "transfer_order",
                    "Paper build manifest was repeated",
                ));
            }
            let manifest: Value = serde_json::from_str(data).map_err(|_| {
                PaperError::build_error("build_contract", "Invalid paper build manifest")
            })?;
            let receipt = manifest
                .get("receipt")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    PaperError::build_error("build_contract", "Invalid paper build manifest")
                })?;
            let identity = payload
                .get("identity")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (k, v) in &identity {
                if receipt.get(k) != Some(v) {
                    return Err(PaperError::build_error(
                        "build_identity",
                        "Remote paper build identity does not match the request",
                    ));
                }
            }
            let location = manifest.get("location").unwrap_or(&Value::Null);
            if !location.is_null() {
                let verified = receipt
                    .get("version_verified")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let ok_status = receipt.get("status").and_then(Value::as_str) == Some("success");
                let loc_bid = location.get("build_id").and_then(Value::as_str);
                let rec_bid = receipt.get("build_id").and_then(Value::as_str);
                if !verified || !ok_status || loc_bid != rec_bid {
                    return Err(PaperError::build_error(
                        "build_identity",
                        "Remote paper location does not match the verified build",
                    ));
                }
            }
            Ok(json!({
                "manifest": manifest,
                "receipt": Value::Object(receipt.clone()),
            }))
        }
        "chunk" => {
            let finished = payload
                .get("finished")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let stream = payload.get("stream").and_then(Value::as_str).unwrap_or("");
            let data = payload.get("data").and_then(Value::as_str).ok_or_else(|| {
                PaperError::build_error(
                    "transfer_limit",
                    "Invalid or oversized paper transfer frame",
                )
            })?;
            if finished || data.len() > frame_limit {
                return Err(PaperError::build_error(
                    "transfer_limit",
                    "Invalid or oversized paper transfer frame",
                ));
            }
            let Some(name) = stream.strip_prefix("paper-artifact/") else {
                return Err(PaperError::build_error(
                    "transfer_order",
                    "Unexpected paper build artifact",
                ));
            };
            let artifacts = payload
                .get("artifacts")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let Some(art_row) = artifacts.get(name) else {
                return Err(PaperError::build_error(
                    "transfer_order",
                    "Unexpected paper build artifact",
                ));
            };
            let max_b64 = 4 * chunk_limit.div_ceil(3);
            if data.len() > max_b64 {
                return Err(PaperError::build_error(
                    "transfer_limit",
                    "Paper artifact chunk exceeds its byte limit",
                ));
            }
            let chunk = base64_decode_strict(data).map_err(|_| {
                PaperError::build_error("transfer_data", "Invalid paper artifact encoding")
            })?;
            let prev_size = payload
                .get("current_size")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let new_size = prev_size.saturating_add(chunk.len() as u64);
            let declared_size = art_row
                .get("size_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if chunk.is_empty() || new_size > declared_size {
                return Err(PaperError::build_error(
                    "transfer_limit",
                    "Paper artifact exceeds its declared size",
                ));
            }
            if let Some(dir) = payload.get("directory").and_then(Value::as_str) {
                let target = Path::new(dir).join(name);
                let mut f = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&target)
                    .map_err(|_| {
                        PaperError::build_error(
                            "transfer_data",
                            "Cannot write paper artifact chunk",
                        )
                    })?;
                f.write_all(&chunk).map_err(|_| {
                    PaperError::build_error("transfer_data", "Cannot write paper artifact chunk")
                })?;
            }
            Ok(json!({
                "name": name,
                "chunk_bytes": chunk.len(),
                "new_size": new_size,
            }))
        }
        "finish" => {
            let finished = payload
                .get("finished")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_manifest = payload
                .get("has_manifest")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if finished || !has_manifest {
                return Err(PaperError::build_error(
                    "transfer_incomplete",
                    "Paper build transfer has no complete manifest",
                ));
            }
            let dir = Path::new(
                payload
                    .get("directory")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
            let artifacts = payload
                .get("artifacts")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (name, row) in &artifacts {
                let expected_size = row.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
                let expected_sha = row.get("sha256").and_then(Value::as_str).unwrap_or("");
                let target = dir.join(name);
                let meta = artifact_file_metadata(&json!({"path": target.to_string_lossy()}))
                    .map_err(|_| {
                        PaperError::build_error(
                            "artifact_changed",
                            "Paper artifact transfer failed integrity verification",
                        )
                    })?;
                if meta.get("size_bytes").and_then(Value::as_u64) != Some(expected_size)
                    || meta.get("sha256").and_then(Value::as_str) != Some(expected_sha)
                {
                    return Err(PaperError::build_error(
                        "artifact_changed",
                        "Paper artifact transfer failed integrity verification",
                    ));
                }
            }
            Ok(json!({"ok": true}))
        }
        other => Err(PaperError::value_error(format!(
            "unknown bundle action: {other:?}"
        ))),
    }
}

/// Op: `normalize_synctex_lines`
pub fn normalize_synctex_lines(payload: &Value) -> PaperResult<Value> {
    let raw = payload.get("lines").and_then(Value::as_str).unwrap_or("");
    let source_root = PathBuf::from(
        payload
            .get("source_root")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let working_dir = payload
        .get("working_directory")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| source_root.clone());

    let canon_root = fs::canonicalize(&source_root).unwrap_or(source_root);
    let canon_work = fs::canonicalize(&working_dir).unwrap_or(working_dir);

    let known: HashSet<String> = payload
        .get("source_files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    item.as_str()
                        .or_else(|| item.get("path").and_then(Value::as_str))
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();

    let mut out = String::with_capacity(raw.len());
    for segment in raw.split_inclusive('\n') {
        if segment.starts_with("Input:") {
            let trimmed = segment.trim_end_matches(['\r', '\n']);
            let mut parts = trimmed.splitn(3, ':');
            let _prefix = parts.next();
            let Some(tag) = parts.next() else {
                return Err(PaperError::build_error(
                    "synctex_invalid",
                    "Cannot decode build SyncTeX",
                ));
            };
            let Some(label) = parts.next() else {
                return Err(PaperError::build_error(
                    "synctex_invalid",
                    "Cannot decode build SyncTeX",
                ));
            };
            let p = PathBuf::from(label);
            let joined = if p.is_absolute() {
                p
            } else {
                canon_work.join(p)
            };
            let resolved = fs::canonicalize(&joined).unwrap_or_else(|_| lexical_normalize(&joined));
            let relative = resolved
                .strip_prefix(&canon_root)
                .map(path_to_posix)
                .unwrap_or_default();
            let normalized = if known.contains(&relative) {
                relative
            } else {
                format!("@toolchain/{tag}")
            };
            out.push_str(&format!("Input:{tag}:{normalized}\n"));
        } else {
            out.push_str(segment);
        }
    }

    Ok(Value::String(out))
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(stack.last(), Some(Component::Normal(_))) {
                    stack.pop();
                } else if !matches!(stack.last(), Some(Component::RootDir)) {
                    stack.push(comp);
                }
            }
            other => stack.push(other),
        }
    }
    stack.into_iter().collect()
}

/// Op: `detect_tex_engine_and_bin`
pub fn detect_tex_engine_and_bin(payload: &Value) -> PaperResult<Value> {
    let requested = payload
        .get("requested_engine")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let main_text = payload
        .get("main_text")
        .and_then(Value::as_str)
        .unwrap_or("");

    let engine = if requested == "auto" {
        if let Some(cap) = tex_program_re().captures(main_text) {
            cap.get(1)
                .map(|m| m.as_str().to_ascii_lowercase())
                .unwrap_or_else(|| "pdflatex".to_string())
        } else if tex_unicode_re().is_match(main_text) {
            "xelatex".to_string()
        } else {
            "pdflatex".to_string()
        }
    } else {
        requested.to_string()
    };

    if !matches!(engine.as_str(), "pdflatex" | "xelatex" | "lualatex") {
        return Err(PaperError::build_error(
            "engine",
            "Choose pdflatex, xelatex or lualatex",
        ));
    }

    let os_name = payload
        .get("os_name")
        .and_then(Value::as_str)
        .unwrap_or("posix");
    let platform_system = payload
        .get("platform_system")
        .and_then(Value::as_str)
        .unwrap_or("Linux");
    let raw_machine = payload
        .get("machine")
        .and_then(Value::as_str)
        .unwrap_or("x86_64")
        .to_ascii_lowercase();
    let machine = match raw_machine.as_str() {
        "amd64" => "x86_64",
        "arm64" => "aarch64",
        other => other,
    };
    let platform_name = if os_name == "nt" {
        "windows".to_string()
    } else if platform_system == "Darwin" {
        "darwin".to_string()
    } else {
        format!("{machine}-linux")
    };
    let executable_name = if os_name == "nt" {
        "latexmk.exe"
    } else {
        "latexmk"
    };

    let mut matched_bin_dirs: Vec<String> = payload
        .get("bin_dirs")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter(|name| {
                    name.contains(&platform_name)
                        || (platform_name == "windows" && *name == "win32")
                })
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    matched_bin_dirs.sort();

    Ok(json!({
        "engine": engine,
        "platform_name": platform_name,
        "executable_name": executable_name,
        "matched_bin_dirs": matched_bin_dirs,
    }))
}

/// Op: `format_build_failed_xml`
pub fn format_build_failed_xml(payload: &Value) -> PaperResult<Value> {
    let receipt = payload.get("receipt").unwrap_or(payload);
    let diagnostics = receipt
        .get("diagnostics")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let errors: Vec<&Value> = diagnostics
        .iter()
        .filter(|r| r.get("severity").and_then(Value::as_str) == Some("error"))
        .collect();
    let warnings: Vec<&Value> = diagnostics
        .iter()
        .filter(|r| r.get("severity").and_then(Value::as_str) == Some("warning"))
        .collect();

    let main_file = receipt
        .get("main_file")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("?");
    let engine = receipt
        .get("engine")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("?");

    let mut rows = vec![
        "<paper-build-update>".to_string(),
        "  <status>failed</status>".to_string(),
        format!("  <main-file>{main_file}</main-file>"),
        format!("  <engine>{engine}</engine>"),
        format!("  <errors>{}</errors>", errors.len()),
        format!("  <warnings>{}</warnings>", warnings.len()),
    ];

    for row in errors.into_iter().chain(warnings).take(8) {
        let mut where_str = row
            .get("file")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("?")
            .to_string();
        if let Some(line) = row.get("line").and_then(Value::as_i64).filter(|&l| l != 0) {
            where_str.push_str(&format!(":{line}"));
        }
        let msg: String = row
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('\n', " ")
            .chars()
            .take(280)
            .collect();
        let sev = row
            .get("severity")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Null => "None".to_string(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "None".to_string());
        let code = row
            .get("code")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Null => "None".to_string(),
                other => other.to_string(),
            })
            .unwrap_or_else(|| "None".to_string());
        rows.push(format!(
            "  <diagnostic severity=\"{sev}\" code=\"{code}\" where=\"{where_str}\">{msg}</diagnostic>"
        ));
    }

    rows.push(
        "  <action>Fix every error at its reported file:line, then call paper_build to verify; paper_build(action=diagnostics) reports the latest build without recompiling.</action>"
            .to_string(),
    );
    rows.push("</paper-build-update>".to_string());

    Ok(Value::String(rows.join("\n")))
}

/// Op: `parse_active_viewers_json`
pub fn parse_active_viewers_json(payload: &Value) -> PaperResult<Value> {
    let now = payload.get("now").and_then(Value::as_i64).unwrap_or(0);
    let lifetime = payload
        .get("lifetime")
        .and_then(Value::as_i64)
        .unwrap_or(240);
    let mtime = payload.get("mtime").and_then(Value::as_f64);
    let is_symlink = payload
        .get("is_symlink")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let parse_attempt: Result<Map<String, Value>, &'static str> = (|| {
        if is_symlink {
            return Err("invalid reader metadata");
        }
        let raw = payload
            .get("raw")
            .and_then(Value::as_str)
            .ok_or("missing raw")?;
        let parsed: Value = serde_json::from_str(raw).map_err(|_| "invalid json")?;
        let obj = parsed.as_object().ok_or("invalid reader count")?;
        let mut active = Map::new();
        for (key, val) in obj {
            let deadline = match val {
                Value::Number(n) if !n.is_f64() => n.as_i64(),
                _ => None,
            };
            let Some(dl) = deadline else {
                return Err("invalid reader identity or expiry");
            };
            if !is_hex_len(key, 32) {
                return Err("invalid reader identity or expiry");
            }
            if dl > now && dl <= now + lifetime {
                active.insert(key.clone(), json!(dl));
            }
        }
        Ok(active)
    })();

    match parse_attempt {
        Ok(active) => Ok(Value::Object(active)),
        Err(_) => {
            if let Some(mt) = mtime {
                let now_f = now as f64;
                let life_f = lifetime as f64;
                if now_f - mt >= life_f || mt > now_f + life_f {
                    return Ok(json!({}));
                }
            }
            Err(PaperError::build_error(
                "cache_busy",
                "Paper reader reservations are temporarily unavailable",
            ))
        }
    }
}

/// Op: `parse_build_budgets`
pub fn parse_build_budgets(payload: &Value) -> PaperResult<Value> {
    let env = payload
        .get("environment")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let parse_mib = |key: &str| -> PaperResult<i64> {
        let Some(val) = env.get(key) else {
            return Ok(0);
        };
        if val.is_null() {
            return Ok(0);
        }
        let s = match val {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => {
                return Err(PaperError::value_error(format!(
                    "{key} must be a nonnegative integer"
                )))
            }
        };
        if s.is_empty() {
            return Ok(0);
        }
        let mib = s
            .parse::<i64>()
            .map_err(|_| PaperError::value_error(format!("{key} must be a nonnegative integer")))?;
        if mib < 0 {
            return Err(PaperError::value_error(format!(
                "{key} must be a nonnegative integer"
            )));
        }
        Ok(mib.saturating_mul(1024 * 1024))
    };

    let compile_bytes = parse_mib("TOFU_PAPER_BUILD_COMPILE_MAX_MIB")?;
    let validation_bytes = parse_mib("TOFU_PAPER_BUILD_VALIDATION_MAX_MIB")?;
    Ok(json!({
        "compile_memory_bytes": compile_bytes,
        "validation_memory_bytes": validation_bytes,
    }))
}

/// Op: `validate_desktop_resolve_and_settlement`
pub fn validate_desktop_resolve_and_settlement(payload: &Value) -> PaperResult<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "prepare_resolve" => {
            let capability = payload.get("capability");
            let cap_ok = matches!(capability, Some(Value::Number(n)) if !n.is_f64() && n.as_i64() == Some(1));
            if !cap_ok {
                return Err(PaperError::build_error(
                    "desktop_capability",
                    "Update the Desktop Agent and enable command execution for paper builds",
                ));
            }
            let root = payload.get("root").and_then(Value::as_str).unwrap_or("");
            let req = payload
                .get("payload")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let raw_path = req.get("path").and_then(Value::as_str).unwrap_or("");
            let prefix = format!("{root}:");
            let cleaned_path = raw_path.strip_prefix(&prefix).unwrap_or(raw_path);
            let mut body = Map::new();
            body.insert("schema_version".to_string(), json!(1));
            body.insert("root".to_string(), Value::String(root.to_string()));
            body.insert("path".to_string(), Value::String(cleaned_path.to_string()));
            for key in ["project_path", "main_file"] {
                if let Some(v) = req.get(key) {
                    body.insert(key.to_string(), v.clone());
                }
            }
            Ok(Value::Object(body))
        }
        "bind_resolved" => {
            let owner_id = payload
                .get("owner_user_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let agent_id = payload
                .get("agent_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let root = payload.get("root").and_then(Value::as_str).unwrap_or("");
            let resolved = payload
                .get("resolved")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let project_path = resolved
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let main_file = resolved
                .get("main_file")
                .and_then(Value::as_str)
                .unwrap_or("");
            let edited_file = resolved
                .get("edited_file")
                .and_then(Value::as_str)
                .unwrap_or("");
            let document_id = canonical_sha256_value(&json!({
                "owner": owner_id,
                "target": "desktop",
                "agent": agent_id,
                "root": root,
                "project": project_path,
                "main": main_file,
            }));
            let main_joined = path_to_posix(&Path::new(project_path).join(main_file));
            Ok(json!({
                "document_id": document_id,
                "project_path": project_path,
                "main_file": main_file,
                "edited_file": edited_file,
                "source": {
                    "source": "local",
                    "project_root": format!("remote:{agent_id}:{root}"),
                    "path": main_joined,
                    "main_file": main_joined,
                    "label": main_joined,
                },
            }))
        }
        "verify_settlement" => {
            let build_id = payload
                .get("build_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let result = payload.get("result");
            let ok = result
                .and_then(Value::as_object)
                .map(|obj| {
                    let sv_ok = matches!(
                        obj.get("schema_version"),
                        Some(Value::Number(n)) if !n.is_f64() && n.as_i64() == Some(1)
                    );
                    sv_ok && obj.get("build_id").and_then(Value::as_str) == Some(build_id)
                })
                .unwrap_or(false);
            if !ok {
                return Err(PaperError::build_error(
                    "build_identity",
                    "Desktop build settlement does not match its command",
                ));
            }
            Ok(json!({"ok": true}))
        }
        other => Err(PaperError::value_error(format!(
            "unknown desktop action: {other:?}"
        ))),
    }
}

/// Op: `needle_to_line`
pub fn needle_to_line(text: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    if let Some(index) = text.find(needle) {
        let rest_start = index + needle.len();
        if text[rest_start..].find(needle).is_none() {
            let line_num = text[..index].bytes().filter(|&b| b == b'\n').count() + 1;
            return Some(line_num);
        }
    }
    let first = needle
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first.is_empty() {
        return None;
    }
    let matches: Vec<usize> = text
        .lines()
        .enumerate()
        .filter_map(|(idx, line)| {
            if line.trim() == first {
                Some(idx + 1)
            } else {
                None
            }
        })
        .collect();
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

// ── Group 4F: Archive ops (`packages/tofu-paper/src`) ────────────────────────

/// Op: `archive_member_parts`
pub fn archive_member_parts(raw: &str) -> PaperResult<Vec<String>> {
    if raw.contains('\0') {
        return Err(PaperError::build_error(
            "archive_path",
            "Archive member has an invalid name",
        ));
    }
    let normalized = raw.replace('\\', "/");
    let mut parts: Vec<String> = Vec::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            continue;
        }
        parts.push(part.to_string());
    }
    if parts.is_empty()
        || parts.len() > ARCHIVE_MAX_DEPTH
        || raw.chars().count() > ARCHIVE_MAX_PATH_CHARS
    {
        return Err(PaperError::build_error(
            "archive_path",
            "Archive member path is unsafe",
        ));
    }
    Ok(parts)
}

/// Op: `archive_sanitize_stem`
pub fn archive_sanitize_stem(name_hint: &str, archive_name: &str) -> String {
    let source = if name_hint.is_empty() {
        archive_name
    } else {
        name_hint
    };
    let cleaned: String = source
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '.' | '_' | '-' | ' ') {
                ch
            } else {
                '-'
            }
        })
        .take(80)
        .collect();
    let mut stem = cleaned.trim_matches(['.', ' ']).to_string();
    if stem.is_empty() {
        stem = "archive".to_string();
    }
    let lower = stem.to_ascii_lowercase();
    for suffix in ARCHIVE_SUFFIXES {
        if lower.ends_with(suffix) {
            stem.truncate(stem.len() - suffix.len());
            break;
        }
    }
    stem
}

// ── Group 4G: Process worker, process, PDF validation (`process_worker`, `process`, `pdf_validation`) ──

/// Op: `parse_process_worker_args`
pub fn parse_process_worker_args(payload: &Value) -> PaperResult<Value> {
    let raw_args: Vec<String> = payload
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut slice: &[String] = &raw_args;
    let mut stream_paths: Option<(PathBuf, PathBuf)> = None;
    let mut parent_birth: Option<f64> = None;

    if slice.first().map(String::as_str) == Some("--desktop-streams") {
        if slice.len() < 12 {
            return Ok(json!({"ok": false, "exit_code": 125}));
        }
        let pb = match slice[3].parse::<f64>() {
            Ok(v) if v.is_finite() && v > 0.0 => v,
            _ => return Ok(json!({"ok": false, "exit_code": 125})),
        };
        stream_paths = Some((PathBuf::from(&slice[1]), PathBuf::from(&slice[2])));
        parent_birth = Some(pb);
        slice = &slice[4..];
    }

    if slice.len() < 8 {
        return Ok(json!({"ok": false, "exit_code": 125}));
    }

    let Ok(memory) = slice[0].parse::<i64>() else {
        return Ok(json!({"ok": false, "exit_code": 125}));
    };
    let Ok(seconds) = slice[1].parse::<f64>() else {
        return Ok(json!({"ok": false, "exit_code": 125}));
    };
    let Ok(file_bytes) = slice[2].parse::<i64>() else {
        return Ok(json!({"ok": false, "exit_code": 125}));
    };
    let Ok(parent_pid) = slice[3].parse::<i64>() else {
        return Ok(json!({"ok": false, "exit_code": 125}));
    };

    if memory < 0 || !seconds.is_finite() || seconds < 0.0 || file_bytes < 0 || parent_pid <= 0 {
        return Ok(json!({"ok": false, "exit_code": 125}));
    }

    let ready = PathBuf::from(&slice[4]);
    let log = PathBuf::from(&slice[5]);
    let working_directory = slice[6].clone();
    let command: Vec<String> = slice[7..].to_vec();

    if let Some((ref stderr_p, ref status_p)) = stream_paths {
        let ready_parent = ready.parent();
        let parent_name = ready_parent
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let names_ok = ready.file_name().and_then(|n| n.to_str()) == Some("ready")
            && log.file_name().and_then(|n| n.to_str()) == Some("stdout")
            && stderr_p.file_name().and_then(|n| n.to_str()) == Some("stderr")
            && status_p.file_name().and_then(|n| n.to_str()) == Some("status.json");
        if log.parent() != ready_parent
            || stderr_p.parent() != ready_parent
            || status_p.parent() != ready_parent
            || !parent_name.starts_with("tofu-desktop-command-")
            || !names_ok
        {
            return Ok(json!({"ok": false, "exit_code": 125}));
        }
    }

    let desktop_streams_json = match stream_paths {
        Some((s0, s1)) => json!([s0.to_string_lossy(), s1.to_string_lossy()]),
        None => Value::Null,
    };

    Ok(json!({
        "ok": true,
        "memory": memory,
        "seconds": seconds,
        "file_bytes": file_bytes,
        "parent_pid": parent_pid,
        "ready": ready.to_string_lossy(),
        "log": log.to_string_lossy(),
        "working_directory": working_directory,
        "command": command,
        "desktop_streams": desktop_streams_json,
        "parent_birth": parent_birth,
    }))
}

/// Op: `validate_desktop_status_json`
pub fn validate_desktop_status_json(payload: &Value) -> PaperResult<Value> {
    let status: Value = if let Some(raw) = payload.get("raw").and_then(Value::as_str) {
        serde_json::from_str(raw)
            .map_err(|_| PaperError::value_error("Invalid desktop command completion record"))?
    } else {
        payload.get("status").cloned().unwrap_or(Value::Null)
    };

    let Some(obj) = status.as_object() else {
        return Err(PaperError::value_error(
            "Invalid desktop command completion record",
        ));
    };
    let keys_ok = obj.len() == 3
        && obj.contains_key("returncode")
        && obj.contains_key("error")
        && obj.contains_key("stopped");
    let rc_ok =
        matches!(obj.get("returncode"), Some(Value::Number(n)) if !n.is_f64() && n.is_i64());
    let err_ok = matches!(obj.get("error"), Some(Value::Null | Value::String(_)));
    let stopped_ok = matches!(obj.get("stopped"), Some(Value::Bool(_)));

    if !keys_ok || !rc_ok || !err_ok || !stopped_ok {
        return Err(PaperError::value_error(
            "Invalid desktop command completion record",
        ));
    }
    Ok(status)
}

/// Exact port of Python's `subprocess.list2cmdline`.
fn py_list2cmdline(seq: &[String]) -> String {
    let mut result = String::new();
    for arg in seq {
        if !result.is_empty() {
            result.push(' ');
        }
        let needquote = arg.is_empty() || arg.contains(' ') || arg.contains('\t');
        if needquote {
            result.push('"');
        }
        let mut bs_buf = String::new();
        for c in arg.chars() {
            if c == '\\' {
                bs_buf.push(c);
            } else if c == '"' {
                for _ in 0..(bs_buf.len() * 2) {
                    result.push('\\');
                }
                bs_buf.clear();
                result.push_str("\\\"");
            } else {
                if !bs_buf.is_empty() {
                    result.push_str(&bs_buf);
                    bs_buf.clear();
                }
                result.push(c);
            }
        }
        if !bs_buf.is_empty() {
            result.push_str(&bs_buf);
        }
        if needquote {
            result.push_str(&bs_buf);
            result.push('"');
        }
    }
    result
}

/// Op: `format_windows_cmdline`
pub fn format_windows_cmdline(payload: &Value) -> PaperResult<Value> {
    let command: Vec<String> = payload
        .get("command")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    if command.len() == 5 && command[1] == "/d" && command[2] == "/s" && command[3] == "/c" {
        let base = command[0]
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if base == "cmd" || base == "cmd.exe" {
            let head = py_list2cmdline(&command[..4]);
            return Ok(Value::String(format!("{head} \"{}\"", command[4])));
        }
    }
    Ok(Value::String(py_list2cmdline(&command)))
}

/// Op: `classify_compiler_returncode`
pub fn classify_compiler_returncode(payload: &Value) -> PaperResult<Value> {
    if payload.get("mode").and_then(Value::as_str) == Some("validate_args") {
        if let Some(t) = payload.get("timeout").filter(|v| !v.is_null()) {
            let ok = t
                .as_f64()
                .map(|f| f.is_finite() && f > 0.0)
                .unwrap_or(false)
                && !t.is_boolean();
            if !ok {
                return Err(PaperError::build_error(
                    "compile_timeout",
                    "Compiler timeout must be a positive finite number",
                ));
            }
        }
        if let Some(lb) = payload.get("log_bytes").filter(|v| !v.is_null()) {
            let ok = matches!(lb, Value::Number(n) if !n.is_f64() && n.as_i64().map(|i| i >= 0).unwrap_or(false));
            if !ok {
                return Err(PaperError::build_error(
                    "output_limit",
                    "Compiler log limit must be a nonnegative integer or None",
                ));
            }
        }
        if let Some(fb) = payload.get("file_bytes").filter(|v| !v.is_null()) {
            let ok = matches!(fb, Value::Number(n) if !n.is_f64() && n.as_i64().map(|i| i >= 0).unwrap_or(false));
            if !ok {
                return Err(PaperError::build_error(
                    "compile_limit",
                    "Compiler file limit must be a nonnegative integer",
                ));
            }
        }
        return Ok(json!({"ok": true}));
    }

    let rc = payload
        .get("returncode")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let log_bytes = payload.get("log_bytes").and_then(Value::as_i64);
    let log_size = payload.get("log_size").and_then(Value::as_i64).unwrap_or(0);
    let sigkill = payload.get("sigkill").and_then(Value::as_i64).unwrap_or(9);
    let sigxfsz = payload.get("sigxfsz").and_then(Value::as_i64).unwrap_or(25);
    let sigxcpu = payload.get("sigxcpu").and_then(Value::as_i64).unwrap_or(24);

    if rc == 124 || rc == -sigkill {
        return Err(PaperError::build_error(
            "compile_timeout",
            "Paper compilation exceeded its native deadline",
        ));
    }
    if rc == 125 {
        return Err(PaperError::build_error(
            "compile_unavailable",
            "Cannot start the bounded paper compiler",
        ));
    }
    if let Some(lb) = log_bytes {
        if rc != 0 && log_size >= lb {
            return Err(PaperError::build_error(
                "output_limit",
                "Compiler log exhausted its byte limit",
            ));
        }
    }
    if rc == 128 + sigxfsz {
        return Err(PaperError::build_error(
            "output_limit",
            "Paper compilation exceeded its native file byte limit",
        ));
    }
    if rc == 128 + sigxcpu || rc == 128 + sigkill {
        return Err(PaperError::build_error(
            "compile_limit",
            "Paper compilation exceeded its native resource budget",
        ));
    }
    Ok(json!({"ok": true}))
}

fn pdf_validation_message(code: &str) -> &'static str {
    match code {
        "pdf_invalid" => "Build produced a malformed or unreadable PDF",
        "pdf_limit" => {
            "PDF validation could not complete within available resources or explicit execution limits"
        }
        _ => "The PDF validation worker is unavailable",
    }
}

/// Op: `validate_pdf_validation_report`
pub fn validate_pdf_validation_report(payload: &Value) -> PaperResult<Value> {
    let returncode = payload
        .get("returncode")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let memory = payload.get("memory").and_then(Value::as_i64).unwrap_or(0);
    let observed_memory = payload
        .get("observed_memory")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let max_report_bytes = payload
        .get("max_report_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(2048);

    if returncode == 3 || returncode < 0 {
        return Err(PaperError::build_error(
            "pdf_limit",
            pdf_validation_message("pdf_limit"),
        ));
    }
    if let Some(report_size) = payload.get("report_size").and_then(Value::as_i64) {
        if report_size > max_report_bytes {
            return Err(PaperError::build_error(
                "pdf_validation_unavailable",
                pdf_validation_message("pdf_validation_unavailable"),
            ));
        }
    }

    let mut result: Value = if let Some(raw) = payload.get("raw").and_then(Value::as_str) {
        if raw.len() as i64 > max_report_bytes {
            return Err(PaperError::build_error(
                "pdf_validation_unavailable",
                pdf_validation_message("pdf_validation_unavailable"),
            ));
        }
        serde_json::from_str(raw).map_err(|_| {
            PaperError::build_error(
                "pdf_validation_unavailable",
                pdf_validation_message("pdf_validation_unavailable"),
            )
        })?
    } else {
        payload.get("report").cloned().unwrap_or(Value::Null)
    };

    let unavail = || {
        PaperError::build_error(
            "pdf_validation_unavailable",
            pdf_validation_message("pdf_validation_unavailable"),
        )
    };

    let Some(obj) = result.as_object_mut() else {
        return Err(unavail());
    };
    let expected_keys: HashSet<&str> = [
        "valid",
        "error",
        "pages",
        "objects",
        "decoded_bytes",
        "observed_memory_bytes",
    ]
    .into_iter()
    .collect();
    if obj.len() != expected_keys.len() || !obj.keys().all(|k| expected_keys.contains(k.as_str())) {
        return Err(unavail());
    }
    let Some(valid) = obj.get("valid").and_then(Value::as_bool) else {
        return Err(unavail());
    };
    for metric in ["pages", "objects", "decoded_bytes", "observed_memory_bytes"] {
        let ok = matches!(
            obj.get(metric),
            Some(Value::Number(n)) if !n.is_f64() && n.as_i64().map(|i| i >= 0).unwrap_or(false)
        );
        if !ok {
            return Err(unavail());
        }
    }
    let reported_mem = obj["observed_memory_bytes"].as_i64().unwrap_or(0);
    if memory > 0 && reported_mem > memory {
        return Err(unavail());
    }
    if !valid {
        let raw_code = obj.get("error").and_then(Value::as_str).unwrap_or("");
        let code = if matches!(
            raw_code,
            "pdf_invalid" | "pdf_limit" | "pdf_validation_unavailable"
        ) {
            raw_code
        } else {
            "pdf_validation_unavailable"
        };
        return Err(PaperError::build_error(code, pdf_validation_message(code)));
    }
    let pages = obj["pages"].as_i64().unwrap_or(0);
    if returncode != 0 || !obj["error"].is_null() || pages < 1 {
        return Err(unavail());
    }
    obj.insert(
        "observed_memory_bytes".to_string(),
        json!(reported_mem.max(observed_memory)),
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_base64_and_archive_helpers() {
        assert_eq!(base64_decode_strict("SGVsbG8=").unwrap(), b"Hello");
        assert_eq!(base64_decode_strict("YQ==").unwrap(), b"a");
        assert_eq!(base64_decode_strict(""), Ok(Vec::new()));
        assert_eq!(
            base64_decode_strict("SGVsbG8"),
            Err("invalid base64 length")
        );
        assert_eq!(
            base64_decode_strict("SGVs bG8="),
            Err("invalid base64 length")
        );
        assert_eq!(
            base64_decode_strict("SGVs bG="),
            Err("invalid base64 character")
        );
        assert_eq!(
            base64_decode_strict("YQ==YQ=="),
            Err("invalid base64 padding")
        );

        assert_eq!(
            archive_member_parts("foo/bar/../baz.tex").unwrap(),
            vec!["foo", "bar", "baz.tex"]
        );
        let nul_err = archive_member_parts("a\0b").unwrap_err();
        assert_eq!(nul_err.error_type, "BuildError");
        assert_eq!(nul_err.code(), Some("archive_path"));
        assert_eq!(nul_err.message, "Archive member has an invalid name");

        let empty_err = archive_member_parts(".././").unwrap_err();
        assert_eq!(empty_err.code(), Some("archive_path"));
        assert_eq!(empty_err.message, "Archive member path is unsafe");

        assert_eq!(archive_sanitize_stem("", "paper.tar.gz"), "paper");
        assert_eq!(
            archive_sanitize_stem("arxiv-2501.00001", "x.bin"),
            "arxiv-2501.00001"
        );
    }

    #[test]
    fn needle_to_line_unique_and_fallback() {
        let txt = "line1\nhello world\nline3\n";
        assert_eq!(needle_to_line(txt, "hello world"), Some(2));
        assert_eq!(needle_to_line("a\na\n", "a"), None);
    }

    #[test]
    fn windows_cmdline_and_worker_args() {
        let cmd = format_windows_cmdline(&json!({
            "command": ["C:\\Windows\\System32\\cmd.exe", "/d", "/s", "/c", "echo \"hi\""]
        }))
        .unwrap();
        assert_eq!(
            cmd,
            "C:\\Windows\\System32\\cmd.exe /d /s /c \"echo \"hi\"\""
        );

        let parsed = parse_process_worker_args(&json!({
            "args": ["0", "5.0", "1024", "42", "/tmp/r", "/tmp/l", "/tmp", "echo", "hi"]
        }))
        .unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["parent_pid"], 42);
    }

    #[test]
    fn venue_year_and_viewers_and_pdf_report() {
        let err = check_venue_year_match(&json!({
            "received": 2025,
            "stems": ["neurips_2026"],
            "editions": [{"main_style_file": "neurips_2026.sty", "year": 2026, "conference": "NeurIPS"}],
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "BuildError");
        assert_eq!(err.code(), Some("venue_year"));

        let v = parse_active_viewers_json(&json!({
            "raw": "{\"0123456789abcdef0123456789abcdef\": 1100, \"fedcba9876543210fedcba9876543210\": 900}",
            "now": 1000,
            "lifetime": 240,
        }))
        .unwrap();
        assert_eq!(v.as_object().unwrap().len(), 1);

        let rep = validate_pdf_validation_report(&json!({
            "report": {"valid": true, "error": null, "pages": 10, "objects": 50, "decoded_bytes": 1000, "observed_memory_bytes": 500},
            "returncode": 0,
            "memory": 0,
            "observed_memory": 800,
        }))
        .unwrap();
        assert_eq!(rep["observed_memory_bytes"], 800);
    }

    #[test]
    fn scan_local_tex_documents_warns_on_oversized_tex_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonicalize tempdir");
        let big = root.join("big.tex");
        {
            let mut file = File::create(&big).expect("create big.tex");
            file.write_all(b"\\documentclass{article}\n")
                .expect("write header");
            file.set_len((MAX_TEX_SOURCE_BYTES + 1) as u64)
                .expect("extend sparse big.tex");
        }

        for rel in [".", "big.tex"] {
            let res = scan_local_tex_documents(&json!({
                "settings": {"projectPath": root.to_string_lossy()},
                "payload": {"path": rel},
            }))
            .expect("scan_local_tex_documents should return diagnostics instead of failing");
            assert_eq!(
                res["documents"].as_array().map(Vec::len),
                Some(0),
                "oversized .tex must not be discovered for path={rel}"
            );
            let diags = res["diagnostics"].as_array().expect("diagnostics array");
            assert!(
                diags
                    .iter()
                    .any(|d| { d["severity"] == "warning" && d["code"] == "source_limit" }),
                "expected source_limit warning for path={rel}, got: {diags:?}"
            );
        }

        let dir_err = read_regular_bounded(&root, &root, MAX_TEX_SOURCE_BYTES).unwrap_err();
        assert_eq!(dir_err.code(), Some("source_path"));
        assert_eq!(dir_err.message, "Paper inputs must be regular files");

        #[cfg(unix)]
        {
            let fifo = root.join("pipe.tex");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("spawn mkfifo");
            assert!(status.success(), "mkfifo failed");
            let fifo_err = read_regular_bounded(&root, &fifo, MAX_TEX_SOURCE_BYTES).unwrap_err();
            assert_eq!(fifo_err.code(), Some("source_path"));
            assert_eq!(fifo_err.message, "Paper inputs must be regular files");
        }
    }

    #[test]
    fn saved_document_build_links_the_v4_retained_document_pdf() {
        let doc_id = "a".repeat(64);
        let build_id = "b".repeat(32);
        let record = build_saved_document_record(&json!({
            "can_compile": true,
            "record": {
                "document_id": doc_id,
                "source": {
                    "source": "local",
                    "path": "main.tex",
                    "project_root": "/tmp/project",
                    "main_file": "main.tex",
                    "label": "main.tex"
                },
                "receipt": {
                    "document_id": doc_id,
                    "build_id": build_id,
                    "status": "success"
                }
            }
        }))
        .expect("saved document record");
        assert_eq!(
            record["build"]["pdf_url"],
            format!("/api/v4/paper/builds/{doc_id}/{build_id}/artifacts/document.pdf")
        );
    }
}
