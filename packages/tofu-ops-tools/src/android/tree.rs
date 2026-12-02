#![forbid(unsafe_code)]
//! Deterministic file-tree operations, canonical JSON, symlink-aware parent
//! resolution, directory import, and PAX tar + gzip (`-n -9`) archive writer.

use base64::Engine as _;
use flate2::write::GzEncoder;
use flate2::{Compression, GzBuilder};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::error::{RpcError, RpcResult};

use super::{canonical_json_string, req_str};

pub const MANIFEST_NAME: &str = ".manifest.json";
pub const MANIFEST_FORMAT: u64 = 1;
pub const ARCHIVE_SUFFIX: &str = ".tgz";
pub const VERSION_DIGEST_HEX: usize = 12;
pub const SYMLINK_HOPS: usize = 40;

const IO_BUF_SIZE: usize = 64 * 1024;
const TAR_BLOCK: usize = 512;
const MAX_OCTAL_SIZE: u64 = 0o77_777_777_777; // 8 GiB - 1

fn tree_error(msg: impl Into<String>) -> RpcError {
    RpcError::custom("TreeError", msg)
}

#[derive(Debug, Clone)]
pub struct TreeEntry {
    pub path: String,
    pub kind: String,
    pub mode: u32,
    pub target: String,
    pub source: Option<String>,
    pub size: u64,
    pub sha256: String,
}

impl TreeEntry {
    pub fn from_value(val: &Value) -> RpcResult<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| RpcError::type_error("tree entry must be an object"))?;
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::type_error("entry.path must be a string"))?
            .to_string();
        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::type_error("entry.type must be a string"))?
            .to_string();
        let mode = obj
            .get("mode")
            .and_then(Value::as_u64)
            .ok_or_else(|| RpcError::type_error("entry.mode must be an int"))?
            as u32;
        let target = obj
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let source = obj
            .get("source")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let size = obj.get("size").and_then(Value::as_u64).unwrap_or(0);
        let sha256 = obj
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Ok(Self {
            path,
            kind,
            mode,
            target,
            source,
            size,
            sha256,
        })
    }

    pub fn to_value(&self) -> Value {
        json!({
            "path": self.path,
            "type": self.kind,
            "mode": self.mode,
            "target": self.target,
            "source": self.source,
            "size": self.size,
            "sha256": self.sha256,
        })
    }

    pub fn manifest_row(&self) -> Value {
        let mut row = Map::new();
        row.insert("path".to_string(), Value::String(self.path.clone()));
        row.insert("type".to_string(), Value::String(self.kind.clone()));
        row.insert(
            "mode".to_string(),
            Value::String(format!("{:04o}", self.mode & 0o7777)),
        );
        if self.kind == "file" || self.kind == "hardlink" {
            row.insert("size".to_string(), json!(self.size));
            row.insert("sha256".to_string(), Value::String(self.sha256.clone()));
        }
        if self.kind == "symlink" || self.kind == "hardlink" {
            row.insert("target".to_string(), Value::String(self.target.clone()));
        }
        Value::Object(row)
    }
}

// ── canonical_json / normalize_path / sha256_file ───────────────────────

pub fn op_canonical_json(payload: &Value) -> RpcResult<Value> {
    let val = payload
        .get("value")
        .ok_or_else(|| RpcError::value_error("missing value"))?;
    Ok(Value::String(canonical_json_string(val)?))
}

pub fn normalize_path_internal(path: &str) -> RpcResult<String> {
    let replaced = path.replace('\\', "/");
    let mut text = replaced.as_str();
    while let Some(rest) = text.strip_prefix("./") {
        text = rest;
    }
    text = text.trim_matches('/');
    let parts: Vec<&str> = text
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty() || parts.contains(&"..") {
        return Err(tree_error(format!("unsafe archive path {path:?}")));
    }
    Ok(parts.join("/"))
}

pub fn op_normalize_path(payload: &Value) -> RpcResult<Value> {
    let path = req_str(payload, "path")?;
    Ok(Value::String(normalize_path_internal(path)?))
}

pub fn sha256_file_internal(path: &Path) -> RpcResult<(String, u64)> {
    let mut file = File::open(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            RpcError::file_not_found(format!("{}: {e}", path.display()))
        } else {
            RpcError::os_error(format!("{}: {e}", path.display()))
        }
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; IO_BUF_SIZE];
    let mut total: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| RpcError::os_error(format!("{}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

pub fn op_sha256_file(payload: &Value) -> RpcResult<Value> {
    let path = req_str(payload, "path")?;
    let (digest, size) = sha256_file_internal(Path::new(path))?;
    Ok(json!({ "sha256": digest, "size": size }))
}

// ── resolve_parent ──────────────────────────────────────────────────────

pub fn resolve_parent_internal(
    path: &str,
    symlinks: &HashMap<String, String>,
) -> RpcResult<String> {
    let normalized = normalize_path_internal(path)?;
    let parts: Vec<&str> = normalized.split('/').collect();
    let last = *parts
        .last()
        .ok_or_else(|| tree_error(format!("unsafe archive path {path:?}")))?;
    let mut pending: VecDeque<String> = parts[..parts.len() - 1]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut resolved: Vec<String> = Vec::new();
    let mut hops: usize = 0;

    while let Some(part) = pending.pop_front() {
        if part == ".." {
            resolved.pop();
            continue;
        }
        let candidate = if resolved.is_empty() {
            part.clone()
        } else {
            format!("{}/{part}", resolved.join("/"))
        };
        if let Some(target) = symlinks.get(&candidate) {
            hops += 1;
            if hops > SYMLINK_HOPS {
                return Err(tree_error(format!("symlink loop resolving {path}")));
            }
            if target.starts_with('/') {
                resolved.clear();
            }
            let pieces: Vec<String> = target
                .split('/')
                .filter(|piece| !piece.is_empty() && *piece != ".")
                .map(ToString::to_string)
                .collect();
            for piece in pieces.into_iter().rev() {
                pending.push_front(piece);
            }
            continue;
        }
        resolved.push(part);
    }

    resolved.push(last.to_string());
    Ok(resolved.join("/"))
}

pub fn op_resolve_parent(payload: &Value) -> RpcResult<Value> {
    let path = req_str(payload, "path")?;
    let syms_obj = payload
        .get("symlinks")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("symlinks must be an object"))?;
    let mut symlinks = HashMap::with_capacity(syms_obj.len());
    for (k, v) in syms_obj {
        let target = v
            .as_str()
            .ok_or_else(|| RpcError::type_error("symlink target must be a string"))?;
        symlinks.insert(k.clone(), target.to_string());
    }
    Ok(Value::String(resolve_parent_internal(path, &symlinks)?))
}

// ── ordering, manifest_rows, version_for ────────────────────────────────

pub fn order_entries_internal(mut entries: Vec<TreeEntry>) -> RpcResult<Vec<TreeEntry>> {
    entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    let mut by_path: HashMap<String, String> = HashMap::with_capacity(entries.len());
    for entry in &mut entries {
        if entry.kind == "hardlink" {
            entry.kind = "file".to_string();
            entry.target.clear();
        }
        by_path.insert(entry.path.clone(), entry.kind.clone());
    }
    for entry in &entries {
        if let Some((parent, _)) = entry.path.rsplit_once('/') {
            match by_path.get(parent) {
                Some(kind) if kind == "dir" => {}
                _ => {
                    return Err(tree_error(format!(
                        "{}: parent is not a directory entry",
                        entry.path
                    )));
                }
            }
        }
    }
    Ok(entries)
}

fn parse_entries_list(payload: &Value) -> RpcResult<Vec<TreeEntry>> {
    let arr = payload
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::type_error("entries must be a list"))?;
    arr.iter().map(TreeEntry::from_value).collect()
}

pub fn op_order_tree_entries(payload: &Value) -> RpcResult<Value> {
    let entries = parse_entries_list(payload)?;
    let ordered = order_entries_internal(entries)?;
    Ok(Value::Array(
        ordered.into_iter().map(|e| e.to_value()).collect(),
    ))
}

pub fn op_manifest_rows(payload: &Value) -> RpcResult<Value> {
    let entries = parse_entries_list(payload)?;
    Ok(Value::Array(
        entries.into_iter().map(|e| e.manifest_row()).collect(),
    ))
}

pub fn version_for_internal(label: &str, body: &Value) -> RpcResult<String> {
    let canon = canonical_json_string(body)?;
    let digest = hex::encode(Sha256::digest(canon.as_bytes()));
    Ok(format!("{label}-{}", &digest[..VERSION_DIGEST_HEX]))
}

pub fn op_version_for(payload: &Value) -> RpcResult<Value> {
    let label = req_str(payload, "label")?;
    let body = payload
        .get("body")
        .ok_or_else(|| RpcError::value_error("missing body"))?;
    Ok(Value::String(version_for_internal(label, body)?))
}

// ── import_dir ──────────────────────────────────────────────────────────

#[cfg(unix)]
fn file_inode_meta(meta: &fs::Metadata) -> (u64, u64, u64, u32) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino(), meta.nlink(), meta.mode())
}

#[cfg(not(unix))]
fn file_inode_meta(_meta: &fs::Metadata) -> (u64, u64, u64, u32) {
    (0, 0, 1, 0o644)
}

fn copy_to_blob_dir(source: &Path, blob_dir: &Path, digest: &str) -> RpcResult<String> {
    fs::create_dir_all(blob_dir)
        .map_err(|e| RpcError::os_error(format!("mkdir {}: {e}", blob_dir.display())))?;
    let final_path = blob_dir.join(digest);
    if !final_path.exists() {
        let tmp_path = blob_dir.join(format!(".{digest}.{}.tmp", std::process::id()));
        fs::copy(source, &tmp_path)
            .map_err(|e| RpcError::os_error(format!("copy {}: {e}", source.display())))?;
        fs::rename(&tmp_path, &final_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            RpcError::os_error(format!("rename {}: {e}", final_path.display()))
        })?;
    }
    Ok(final_path.to_string_lossy().into_owned())
}

struct SeenFile {
    target: String,
    mode: u32,
    source: String,
    size: u64,
    sha256: String,
}

fn walk_import_dir(
    root: &Path,
    rel_dir: &str,
    prefix: &str,
    blob_dir: Option<&Path>,
    seen_inodes: &mut HashMap<(u64, u64), SeenFile>,
    out: &mut Vec<Value>,
) -> RpcResult<()> {
    let dir_path = if rel_dir.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_dir)
    };
    let read_dir = fs::read_dir(&dir_path)
        .map_err(|e| RpcError::os_error(format!("read_dir {}: {e}", dir_path.display())))?;
    let mut names: Vec<String> = Vec::new();
    for entry in read_dir {
        let entry = entry
            .map_err(|e| RpcError::os_error(format!("read_dir {}: {e}", dir_path.display())))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        names.push(name);
    }
    names.sort();

    let mut subdirs: Vec<String> = Vec::new();
    for name in &names {
        let relative = if rel_dir.is_empty() {
            name.clone()
        } else {
            format!("{rel_dir}/{name}")
        };
        let full = dir_path.join(name);
        let meta = fs::symlink_metadata(&full)
            .map_err(|e| RpcError::os_error(format!("lstat {}: {e}", full.display())))?;
        let ft = meta.file_type();
        let raw_path = if prefix.is_empty() {
            relative.clone()
        } else {
            format!("{prefix}/{relative}")
        };
        let norm_path = normalize_path_internal(&raw_path)?;
        let (dev, ino, nlink, raw_mode) = file_inode_meta(&meta);

        if ft.is_symlink() {
            let target = fs::read_link(&full)
                .map_err(|e| RpcError::os_error(format!("readlink {}: {e}", full.display())))?;
            out.push(json!({
                "relative": relative,
                "path": norm_path,
                "type": "symlink",
                "mode": 0o777u32,
                "raw_mode": raw_mode,
                "target": target.to_string_lossy(),
                "source": Value::Null,
                "size": 0u64,
                "sha256": "",
            }));
        } else if ft.is_dir() {
            out.push(json!({
                "relative": relative,
                "path": norm_path,
                "type": "dir",
                "mode": 0o755u32,
                "raw_mode": raw_mode,
                "target": "",
                "source": Value::Null,
                "size": 0u64,
                "sha256": "",
            }));
            subdirs.push(relative);
        } else if ft.is_file() {
            let mode = if raw_mode & 0o111 != 0 {
                0o755u32
            } else {
                0o644u32
            };
            let key = (dev, ino);
            if nlink > 1 {
                if let Some(orig) = seen_inodes.get(&key) {
                    out.push(json!({
                        "relative": relative,
                        "path": norm_path,
                        "type": "hardlink",
                        "mode": orig.mode,
                        "raw_mode": raw_mode,
                        "target": orig.target,
                        "source": orig.source,
                        "size": orig.size,
                        "sha256": orig.sha256,
                    }));
                    continue;
                }
            }
            let (sha256, size) = sha256_file_internal(&full)?;
            let source_str = match blob_dir {
                Some(bdir) => copy_to_blob_dir(&full, bdir, &sha256)?,
                None => full.to_string_lossy().into_owned(),
            };
            seen_inodes.insert(
                key,
                SeenFile {
                    target: norm_path.clone(),
                    mode,
                    source: source_str.clone(),
                    size,
                    sha256: sha256.clone(),
                },
            );
            out.push(json!({
                "relative": relative,
                "path": norm_path,
                "type": "file",
                "mode": mode,
                "raw_mode": raw_mode,
                "target": "",
                "source": source_str,
                "size": size,
                "sha256": sha256,
            }));
        } else {
            return Err(tree_error(format!(
                "{}: unsupported file type",
                full.display()
            )));
        }
    }

    for sub in subdirs {
        walk_import_dir(root, &sub, prefix, blob_dir, seen_inodes, out)?;
    }
    Ok(())
}

pub fn op_import_dir(payload: &Value) -> RpcResult<Value> {
    let root = req_str(payload, "root")?;
    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
    let blob_dir = payload
        .get("blob_dir")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let mut seen_inodes = HashMap::new();
    let mut out = Vec::new();
    walk_import_dir(
        Path::new(root),
        "",
        prefix,
        blob_dir.as_deref(),
        &mut seen_inodes,
        &mut out,
    )?;
    Ok(Value::Array(out))
}

// ── Deterministic PAX tar + gzip-n-9 archive writer ─────────────────────

struct CountingWriter<W: Write> {
    inner: W,
    count: u64,
}

impl<W: Write> CountingWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, count: 0 }
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    count: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            count: 0,
        }
    }

    fn finish(mut self) -> io::Result<(String, u64)> {
        self.inner.flush()?;
        Ok((hex::encode(self.hasher.finalize()), self.count))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.count += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let body = format!(" {key}={value}\n");
    let mut digits = 1usize;
    loop {
        let total = digits + body.len();
        let actual_digits = total.to_string().len();
        if actual_digits == digits {
            return format!("{total}{body}").into_bytes();
        }
        digits = actual_digits;
    }
}

fn ascii_truncate(text: &str, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(max_bytes.min(text.len()));
    for b in text.bytes() {
        if out.len() >= max_bytes {
            break;
        }
        out.push(if b.is_ascii() && b != 0 { b } else { b'_' });
    }
    out
}

fn build_ustar_header(
    name: &[u8],
    mode: u32,
    size: u64,
    typeflag: u8,
    linkname: &[u8],
) -> [u8; TAR_BLOCK] {
    let mut hdr = [0u8; TAR_BLOCK];
    let nlen = name.len().min(100);
    hdr[..nlen].copy_from_slice(&name[..nlen]);

    let mode_str = format!("{:07o}\0", mode & 0o7777);
    hdr[100..108].copy_from_slice(mode_str.as_bytes());
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");

    let size_field = if size <= MAX_OCTAL_SIZE { size } else { 0 };
    let size_str = format!("{size_field:011o}\0");
    hdr[124..136].copy_from_slice(size_str.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].copy_from_slice(b"        ");
    hdr[156] = typeflag;

    let llen = linkname.len().min(100);
    hdr[157..157 + llen].copy_from_slice(&linkname[..llen]);

    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    // uname (265..297) and gname (297..329) remain NUL (empty strings)
    hdr[329..337].copy_from_slice(b"0000000\0");
    hdr[337..345].copy_from_slice(b"0000000\0");

    let chksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let chk_str = format!("{chksum:06o}\0 ");
    hdr[148..156].copy_from_slice(chk_str.as_bytes());
    hdr
}

fn write_padding<W: Write>(w: &mut W, byte_len: u64) -> io::Result<()> {
    let rem = (byte_len % TAR_BLOCK as u64) as usize;
    if rem != 0 {
        let pad = [0u8; TAR_BLOCK];
        w.write_all(&pad[..TAR_BLOCK - rem])?;
    }
    Ok(())
}

fn write_pax_entry_header<W: Write>(
    w: &mut W,
    path: &str,
    kind: &str,
    mode: u32,
    size: u64,
    target: &str,
) -> RpcResult<()> {
    let (typeflag, data_size, link_target) = match kind {
        "dir" => (b'5', 0u64, ""),
        "file" => (b'0', size, ""),
        "symlink" => (b'2', 0u64, target),
        "hardlink" => (b'1', 0u64, target),
        _ => return Err(tree_error(format!("{path}: unknown entry type {kind}"))),
    };

    let mut pax_data = Vec::new();
    if !path.is_ascii() || path.len() > 100 {
        pax_data.extend_from_slice(&pax_record("path", path));
    }
    if !link_target.is_empty() && (!link_target.is_ascii() || link_target.len() > 100) {
        pax_data.extend_from_slice(&pax_record("linkpath", link_target));
    }
    if data_size > MAX_OCTAL_SIZE {
        pax_data.extend_from_slice(&pax_record("size", &data_size.to_string()));
    }

    if !pax_data.is_empty() {
        let base = path.rsplit('/').next().unwrap_or("entry");
        let mut pax_name = b"PaxHeader/".to_vec();
        pax_name.extend_from_slice(&ascii_truncate(base, 90));
        let pax_hdr = build_ustar_header(&pax_name, 0o644, pax_data.len() as u64, b'x', b"");
        w.write_all(&pax_hdr)
            .map_err(|e| RpcError::os_error(format!("tar write error: {e}")))?;
        w.write_all(&pax_data)
            .map_err(|e| RpcError::os_error(format!("tar write error: {e}")))?;
        write_padding(w, pax_data.len() as u64)
            .map_err(|e| RpcError::os_error(format!("tar write error: {e}")))?;
    }

    let name_bytes = if path.is_ascii() && path.len() <= 100 {
        path.as_bytes().to_vec()
    } else {
        ascii_truncate(path, 100)
    };
    let link_bytes = if link_target.is_ascii() && link_target.len() <= 100 {
        link_target.as_bytes().to_vec()
    } else {
        ascii_truncate(link_target, 100)
    };
    let hdr = build_ustar_header(&name_bytes, mode, data_size, typeflag, &link_bytes);
    w.write_all(&hdr)
        .map_err(|e| RpcError::os_error(format!("tar write error: {e}")))?;
    Ok(())
}

fn write_pax_tar_stream<W: Write>(
    sink: W,
    entries: &[TreeEntry],
    manifest: Option<&[u8]>,
) -> RpcResult<(W, u64)> {
    let mut counter = CountingWriter::new(sink);
    let mut buf = vec![0u8; IO_BUF_SIZE];

    if let Some(mbytes) = manifest {
        write_pax_entry_header(
            &mut counter,
            MANIFEST_NAME,
            "file",
            0o644,
            mbytes.len() as u64,
            "",
        )?;
        counter
            .write_all(mbytes)
            .map_err(|e| RpcError::os_error(format!("tar write error: {e}")))?;
        write_padding(&mut counter, mbytes.len() as u64)
            .map_err(|e| RpcError::os_error(format!("tar write error: {e}")))?;
    }

    for entry in entries {
        write_pax_entry_header(
            &mut counter,
            &entry.path,
            &entry.kind,
            entry.mode,
            entry.size,
            &entry.target,
        )?;
        if entry.kind == "file" {
            let source_path = entry.source.as_deref().ok_or_else(|| {
                tree_error(format!("{}: file entry missing source path", entry.path))
            })?;
            let mut file = File::open(source_path)
                .map_err(|e| RpcError::os_error(format!("{source_path}: {e}")))?;
            let mut copied: u64 = 0;
            loop {
                let n = file
                    .read(&mut buf)
                    .map_err(|e| RpcError::os_error(format!("{source_path}: {e}")))?;
                if n == 0 {
                    break;
                }
                counter
                    .write_all(&buf[..n])
                    .map_err(|e| RpcError::os_error(format!("tar write error: {e}")))?;
                copied += n as u64;
            }
            if copied != entry.size {
                return Err(tree_error(format!(
                    "{}: expected {} bytes from {source_path}, read {copied}",
                    entry.path, entry.size
                )));
            }
            write_padding(&mut counter, copied)
                .map_err(|e| RpcError::os_error(format!("tar write error: {e}")))?;
        }
    }

    // Two 512-byte NUL EOF blocks (1024 zero bytes).
    let eof = [0u8; TAR_BLOCK * 2];
    counter
        .write_all(&eof)
        .map_err(|e| RpcError::os_error(format!("tar write error: {e}")))?;
    counter
        .flush()
        .map_err(|e| RpcError::os_error(format!("tar flush error: {e}")))?;

    let count = counter.count;
    Ok((counter.inner, count))
}

pub fn op_write_pax_tar(payload: &Value) -> RpcResult<Value> {
    let out_path = req_str(payload, "out_path")?;
    let entries = parse_entries_list(payload)?;
    let manifest_bytes: Option<Vec<u8>> = match payload.get("manifest_b64").and_then(Value::as_str)
    {
        Some(b64) => Some(
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| RpcError::value_error(format!("invalid manifest_b64: {e}")))?,
        ),
        None => None,
    };
    let file = File::create(out_path)
        .map_err(|e| RpcError::os_error(format!("create {out_path}: {e}")))?;
    let writer = BufWriter::with_capacity(IO_BUF_SIZE, file);
    let (mut writer, tar_size) = write_pax_tar_stream(writer, &entries, manifest_bytes.as_deref())?;
    writer
        .flush()
        .map_err(|e| RpcError::os_error(format!("flush {out_path}: {e}")))?;
    Ok(json!({ "tar_size": tar_size }))
}

pub fn op_write_archive(payload: &Value) -> RpcResult<Value> {
    let raw_entries = parse_entries_list(payload)?;
    let kind = req_str(payload, "kind")?;
    let abi = req_str(payload, "abi")?;
    let label = req_str(payload, "label")?;
    let inputs = payload
        .get("inputs")
        .ok_or_else(|| RpcError::value_error("missing inputs"))?
        .clone();
    let out_dir = PathBuf::from(req_str(payload, "out_dir")?);

    let entries = order_entries_internal(raw_entries)?;
    let rows: Vec<Value> = entries.iter().map(TreeEntry::manifest_row).collect();
    let body = json!({
        "abi": abi,
        "entries": rows,
        "format": MANIFEST_FORMAT,
        "inputs": inputs,
        "kind": kind,
    });
    let version = version_for_internal(label, &body)?;
    let mut manifest_map = body.as_object().cloned().unwrap_or_default();
    manifest_map.insert("version".to_string(), Value::String(version.clone()));
    let manifest_val = Value::Object(manifest_map);
    let mut manifest_bytes = canonical_json_string(&manifest_val)?.into_bytes();
    manifest_bytes.push(b'\n');

    fs::create_dir_all(&out_dir)
        .map_err(|e| RpcError::os_error(format!("mkdir {}: {e}", out_dir.display())))?;
    let archive_name = format!("{kind}-{version}{ARCHIVE_SUFFIX}");
    let final_path = out_dir.join(&archive_name);
    let partial_path = out_dir.join(format!("{archive_name}.partial"));

    let write_res: RpcResult<(String, u64, u64)> = (|| {
        let file = File::create(&partial_path)
            .map_err(|e| RpcError::os_error(format!("create {}: {e}", partial_path.display())))?;
        let buffered = BufWriter::with_capacity(IO_BUF_SIZE, file);
        let hashing = HashingWriter::new(buffered);
        // gzip -n -9: no filename (FNAME flag = 0), mtime = 0, best compression, single stream.
        let gz: GzEncoder<HashingWriter<BufWriter<File>>> = GzBuilder::new()
            .mtime(0)
            .write(hashing, Compression::best());
        let (gz, tar_size) = write_pax_tar_stream(gz, &entries, Some(&manifest_bytes))?;
        let hashing = gz
            .finish()
            .map_err(|e| RpcError::os_error(format!("gzip finish failed: {e}")))?;
        let (digest, comp_size) = hashing
            .finish()
            .map_err(|e| RpcError::os_error(format!("archive flush failed: {e}")))?;
        Ok((digest, comp_size, tar_size))
    })();

    let (digest, comp_size, tar_size) = match write_res {
        Ok(res) => res,
        Err(err) => {
            let _ = fs::remove_file(&partial_path);
            return Err(err);
        }
    };

    fs::rename(&partial_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&partial_path);
        RpcError::os_error(format!(
            "rename {} -> {}: {e}",
            partial_path.display(),
            final_path.display()
        ))
    })?;

    Ok(json!({
        "kind": kind,
        "version": version,
        "path": final_path.to_string_lossy(),
        "sha256": digest,
        "size": comp_size,
        "tar_size": tar_size,
        "manifest": manifest_val,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;

    #[test]
    fn normalize_path_handles_safe_and_unsafe() {
        assert_eq!(
            normalize_path_internal("./usr//bin/git").unwrap(),
            "usr/bin/git"
        );
        assert_eq!(normalize_path_internal("/etc/hosts").unwrap(), "etc/hosts");
        for bad in ["../escape", "a/../../b", "/", "."] {
            let err = normalize_path_internal(bad).unwrap_err();
            assert_eq!(err.error_type, "TreeError");
        }
    }

    #[test]
    fn resolve_parent_follows_symlinks_and_detects_loops() {
        let mut syms = HashMap::new();
        syms.insert("lib".into(), "usr/lib".into());
        syms.insert("usr/lib/alias".into(), "../bin".into());
        syms.insert("opt-link".into(), "/usr".into());
        syms.insert("bin".into(), "usr/bin".into());
        assert_eq!(
            resolve_parent_internal("lib/aarch64-linux-gnu/libz.so.1", &syms).unwrap(),
            "usr/lib/aarch64-linux-gnu/libz.so.1"
        );
        assert_eq!(
            resolve_parent_internal("lib/alias/tool", &syms).unwrap(),
            "usr/bin/tool"
        );
        assert_eq!(
            resolve_parent_internal("opt-link/bin/x", &syms).unwrap(),
            "usr/bin/x"
        );
        assert_eq!(resolve_parent_internal("bin", &syms).unwrap(), "bin");

        let mut loop_syms = HashMap::new();
        loop_syms.insert("a".into(), "b".into());
        loop_syms.insert("b".into(), "a".into());
        let err = resolve_parent_internal("a/x", &loop_syms).unwrap_err();
        assert_eq!(err.error_type, "TreeError");
    }

    #[test]
    fn write_archive_is_deterministic_with_gzip_n_header_and_pax_long_name() {
        let tmp = std::env::temp_dir().join(format!("tofu_ops_tree_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let src_file = tmp.join("payload.bin");
        fs::write(&src_file, b"hello world\n").unwrap();
        let (sha, size) = sha256_file_internal(&src_file).unwrap();

        let long_name = format!("etc/{}", "x".repeat(120));
        let entries = json!([
            {"path": "etc", "type": "dir", "mode": 0o755, "target": "", "source": null, "size": 0, "sha256": ""},
            {"path": long_name, "type": "file", "mode": 0o644, "target": "", "source": src_file.to_string_lossy(), "size": size, "sha256": sha},
            {"path": "etc/alias", "type": "hardlink", "mode": 0o644, "target": long_name, "source": src_file.to_string_lossy(), "size": size, "sha256": sha},
            {"path": "etc/link", "type": "symlink", "mode": 0o777, "target": "/usr/share/zoneinfo/Etc/UTC", "source": null, "size": 0, "sha256": ""},
        ]);
        let out_a = tmp.join("a");
        let out_b = tmp.join("b");
        let res_a = op_write_archive(&json!({
            "entries": entries,
            "kind": "payload",
            "abi": "arm64-v8a",
            "label": "1.0-abc",
            "inputs": {"test": true},
            "out_dir": out_a.to_string_lossy(),
        }))
        .unwrap();
        let res_b = op_write_archive(&json!({
            "entries": entries,
            "kind": "payload",
            "abi": "arm64-v8a",
            "label": "1.0-abc",
            "inputs": {"test": true},
            "out_dir": out_b.to_string_lossy(),
        }))
        .unwrap();

        let bytes_a = fs::read(res_a["path"].as_str().unwrap()).unwrap();
        let bytes_b = fs::read(res_b["path"].as_str().unwrap()).unwrap();
        assert_eq!(bytes_a, bytes_b);
        assert_eq!(&bytes_a[..3], b"\x1f\x8b\x08");
        assert_eq!(bytes_a[3] & 0x08, 0);
        assert_eq!(&bytes_a[4..8], &[0, 0, 0, 0]);

        let mut tar_bytes = Vec::new();
        GzDecoder::new(&bytes_a[..])
            .read_to_end(&mut tar_bytes)
            .unwrap();
        assert_eq!(tar_bytes.len() as u64, res_a["tar_size"].as_u64().unwrap());
        assert_eq!(&tar_bytes[tar_bytes.len() - 1024..], &[0u8; 1024]);
        let _ = fs::remove_dir_all(&tmp);
    }
}
