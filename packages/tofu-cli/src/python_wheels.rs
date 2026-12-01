//! Portable Python wheelhouse admission, reuse, release bundling, and
//! `tofu-search` artifact preparation.
//!
//! Replaces `bootstrap_pkg/python_wheels.py` (266L) and
//! `bootstrap_pkg/install_artifacts.py` (287L) natively inside `tofu install`.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use tofu_manager::certification::sha256_file;

pub const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
pub const MAX_UNPACKED_BYTES: u64 = 4 * MAX_ARCHIVE_BYTES;
pub const MAX_MEMBERS: usize = 2048;
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

static WHEEL_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

// ── Minimal FIPS 180-4 SHA-256 (zero external crate additions to Cargo.lock) ─

pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (i, &wi) in w.iter().enumerate() {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
            data = &data[need..];
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buf_len > 56 {
            while self.buf_len < 64 {
                self.buf[self.buf_len] = 0;
                self.buf_len += 1;
            }
            let block = self.buf;
            Self::compress(&mut self.state, &block);
            self.buf_len = 0;
        }
        while self.buf_len < 56 {
            self.buf[self.buf_len] = 0;
            self.buf_len += 1;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.state, &block);

        let mut hex = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write as _;
            let _ = write!(hex, "{word:08x}");
        }
        hex
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize_hex()
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn make_temp_dir(parent: &Path, prefix: &str) -> io::Result<PathBuf> {
    let seq = WHEEL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = parent.join(format!("{prefix}{}-{seq}", std::process::id()));
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn percent_decode_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&raw[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn file_url_to_path(value: &str) -> PathBuf {
    if let Some(rest) = value.strip_prefix("file://") {
        // file:///abs/path or file://localhost/abs/path
        let path_part = if let Some(after_local) = rest.strip_prefix("localhost") {
            after_local
        } else {
            rest
        };
        let path_only = path_part.split(['?', '#']).next().unwrap_or(path_part);
        PathBuf::from(percent_decode_path(path_only))
    } else if let Some(rest) = value.strip_prefix("file:") {
        let path_only = rest.split(['?', '#']).next().unwrap_or(rest);
        PathBuf::from(percent_decode_path(path_only))
    } else {
        PathBuf::from(value)
    }
}

/// Probe the TARGET interpreter, including its actual accepted wheel tags.
pub fn identity(python: &str) -> Result<Value, String> {
    const PROBE: &str = "import json, platform, sys\n\
from pip._vendor.packaging.tags import sys_tags\n\
machine = platform.machine().lower()\n\
machine = {'amd64': 'x86_64', 'arm64': 'aarch64'}.get(machine, machine)\n\
print(json.dumps({'python': sys.implementation.cache_tag,\n\
 'platform': sys.platform, 'machine': machine,\n\
 'tags': [str(tag) for tag in sys_tags()]}))";
    let out = Command::new(python)
        .args(["-I", "-c", PROBE])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "python wheel tag probe failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
}

pub fn source_root(requirements: &Path) -> Option<PathBuf> {
    let mut cur = requirements.parent();
    for _ in 0..4 {
        let Some(dir) = cur else {
            break;
        };
        if dir.join("VERSION").is_file() && dir.join("install.sh").is_file() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

/// Canonical digest of requirements + local first-party wheel hashes + VERSION/uv.lock.
pub fn requirements_digest(requirements: &Path) -> Result<String, String> {
    let text = fs::read_to_string(requirements).map_err(|e| e.to_string())?;
    let mut normalized: Vec<String> = Vec::new();
    for line in text.lines() {
        let value = line.trim();
        if value.is_empty() || value.starts_with('#') {
            continue;
        }
        let local = file_url_to_path(value);
        if value.ends_with(".whl") && local.is_file() {
            let name = local
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let h = sha256_file(&local).map_err(|e| e.to_string())?;
            normalized.push(format!("{name}:{h}"));
        } else {
            normalized.push(value.to_owned());
        }
    }
    if let Some(root) = source_root(requirements) {
        for name in ["VERSION", "uv.lock"] {
            let authority = root.join(name);
            if authority.is_file() {
                let h = sha256_file(&authority).map_err(|e| e.to_string())?;
                normalized.push(format!("{name}:{h}"));
            }
        }
    }
    let joined = format!("{}\n", normalized.join("\n"));
    Ok(sha256_bytes(joined.as_bytes()))
}

pub fn target(runtime: &Value) -> Result<Value, String> {
    let py = runtime
        .get("python")
        .and_then(Value::as_str)
        .ok_or_else(|| "runtime missing python".to_owned())?;
    let plat = runtime
        .get("platform")
        .and_then(Value::as_str)
        .ok_or_else(|| "runtime missing platform".to_owned())?;
    let mach = runtime
        .get("machine")
        .and_then(Value::as_str)
        .ok_or_else(|| "runtime missing machine".to_owned())?;
    // Key ordering matches Python json.dumps(..., sort_keys=True)
    let mut map = Map::new();
    map.insert("machine".into(), json!(mach));
    map.insert("platform".into(), json!(plat));
    map.insert("python".into(), json!(py));
    Ok(Value::Object(map))
}

pub fn asset_name(version: &str, runtime: &Value) -> Result<String, String> {
    let valid_version = version
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'));
    if !valid_version {
        return Err("Invalid Python bundle release version".into());
    }
    let py = runtime["python"].as_str().unwrap_or("");
    let plat = runtime["platform"].as_str().unwrap_or("");
    let mach = runtime["machine"].as_str().unwrap_or("");
    Ok(format!("python-wheels-{version}-{py}-{plat}-{mach}.tar.gz"))
}

/// Whether a wheel filename's tags are accepted by the target runtime.
pub fn compatible(filename: &str, runtime: &Value) -> bool {
    let Some(stem) = filename.strip_suffix(".whl") else {
        return false;
    };
    let parts: Vec<&str> = stem.rsplitn(4, '-').collect();
    if parts.len() != 4 {
        return false;
    }
    // rsplitn reverses: [platforms, abi, python, name_ver]
    let platforms = parts[0];
    let abi = parts[1];
    let python = parts[2];
    let Some(tags) = runtime.get("tags").and_then(Value::as_array) else {
        return false;
    };
    let tag_set: HashSet<&str> = tags.iter().filter_map(Value::as_str).collect();
    for p in python.split('.') {
        for a in abi.split('.') {
            for s in platforms.split('.') {
                if tag_set.contains(format!("{p}-{a}-{s}").as_str()) {
                    return true;
                }
            }
        }
    }
    false
}

fn canonical_json_string(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let mut out = String::from("{");
            for (idx, (k, v)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push_str(": ");
                out.push_str(&canonical_json_string(v));
            }
            out.push('}');
            out
        }
        Value::Array(arr) => {
            let mut out = String::from("[");
            for (idx, v) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                out.push_str(&canonical_json_string(v));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

pub fn reuse(
    house: &Path,
    requirements: &Path,
    runtime: &Value,
) -> Result<Option<PathBuf>, String> {
    let manifest = house.join("manifest.json");
    if !manifest.is_file() {
        return Ok(None);
    }
    if is_symlink(&manifest)
        || fs::metadata(&manifest)
            .map(|m| m.len())
            .unwrap_or(MAX_MANIFEST_BYTES + 1)
            > MAX_MANIFEST_BYTES
    {
        return Err("Invalid Python artifact manifest".into());
    }
    let record: Value =
        serde_json::from_str(&fs::read_to_string(&manifest).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    if record.get("schema") != Some(&json!(1)) {
        return Err("Unsupported Python artifact manifest".into());
    }
    let req_hash = requirements_digest(requirements)?;
    let tgt = target(runtime)?;
    if record.get("requirements_sha256").and_then(Value::as_str) != Some(req_hash.as_str())
        || record.get("target") != Some(&tgt)
    {
        return Ok(None);
    }
    let Some(files) = record.get("wheels").and_then(Value::as_object) else {
        return Err("Invalid Python artifact inventory".into());
    };
    if files.len() > MAX_MEMBERS {
        return Err("Invalid Python artifact inventory".into());
    }
    for (filename, expected_val) in files {
        let Some(expected) = expected_val.as_str() else {
            return Err("Invalid Python artifact inventory".into());
        };
        if Path::new(filename).file_name().and_then(|n| n.to_str()) != Some(filename.as_str())
            || !filename.ends_with(".whl")
        {
            return Err("Unsafe Python artifact filename".into());
        }
        let artifact = house.join(filename);
        if is_symlink(&artifact)
            || !artifact.is_file()
            || sha256_file(&artifact).map_err(|e| e.to_string())? != expected
        {
            return Err("Python artifact hash mismatch; cache preserved for diagnosis".into());
        }
        if !compatible(filename, runtime) {
            return Ok(None);
        }
    }
    let lock = house.join("install.lock");
    let expected_lock = record
        .get("lock_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    if is_symlink(&lock)
        || !lock.is_file()
        || sha256_file(&lock).map_err(|e| e.to_string())? != expected_lock
    {
        return Err("Python artifact lock hash mismatch".into());
    }
    let mut actual_wheels: HashSet<String> = HashSet::new();
    if let Ok(entries) = fs::read_dir(house) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".whl") {
                actual_wheels.insert(name);
            }
        }
    }
    let expected_set: HashSet<String> = files.keys().cloned().collect();
    if actual_wheels != expected_set {
        return Err("Undeclared Python artifact in cache".into());
    }
    Ok(Some(lock))
}

pub fn replace_house(stage: &Path, house: &Path) -> Result<PathBuf, String> {
    if is_symlink(house) {
        return Err("Refusing a symlinked Python artifact cache".into());
    }
    if house.exists() {
        let has_entries = house.is_dir()
            && fs::read_dir(house)
                .ok()
                .and_then(|mut it| it.next())
                .is_some();
        if !house.is_dir() || (has_entries && !house.join("manifest.json").is_file()) {
            return Err("Refusing to replace an unowned Python artifact directory".into());
        }
    }
    let parent = house
        .parent()
        .ok_or_else(|| "invalid house path".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = make_temp_dir(parent, ".previous-wheels-").map_err(|e| e.to_string())?;
    let backup = tmp.join("wheelhouse");
    let had_house = house.exists();
    if had_house {
        if let Err(err) = fs::rename(house, &backup) {
            let _ = fs::remove_dir_all(&tmp);
            return Err(err.to_string());
        }
    }
    if let Err(err) = fs::rename(stage, house) {
        if backup.exists() {
            let _ = fs::rename(&backup, house);
        }
        let _ = fs::remove_dir_all(&tmp);
        return Err(err.to_string());
    }
    let _ = fs::remove_dir_all(&tmp);
    Ok(house.join("install.lock"))
}

pub fn publish(
    stage: &Path,
    house: &Path,
    requirements: &Path,
    runtime: &Value,
) -> Result<PathBuf, String> {
    let mut wheels_map = Map::new();
    let mut wheel_paths: Vec<PathBuf> = fs::read_dir(stage)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("whl"))
        .collect();
    wheel_paths.sort();
    for p in wheel_paths {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let h = sha256_file(&p).map_err(|e| e.to_string())?;
        wheels_map.insert(name, json!(h));
    }
    let record = json!({
        "lock_sha256": sha256_file(&stage.join("install.lock")).map_err(|e| e.to_string())?,
        "requirements_sha256": requirements_digest(requirements)?,
        "schema": 1,
        "target": target(runtime)?,
        "wheels": Value::Object(wheels_map),
    });
    fs::write(
        stage.join("manifest.json"),
        format!("{}\n", canonical_json_string(&record)),
    )
    .map_err(|e| e.to_string())?;
    if reuse(stage, requirements, runtime)?.is_none() {
        return Err("Python wheelhouse is incompatible with its target".into());
    }
    replace_house(stage, house)
}

fn parse_octal(field: &[u8]) -> Option<u64> {
    let s = std::str::from_utf8(field)
        .ok()?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() {
        Some(0)
    } else {
        u64::from_str_radix(s, 8).ok()
    }
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut offset = 0;
    while offset < buf.len() {
        let n = reader.read(&mut buf[offset..])?;
        if n == 0 {
            if offset == 0 {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated tar archive",
            ));
        }
        offset += n;
    }
    Ok(true)
}

fn parse_pax_path(data: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(data).ok()?;
    for line in text.lines() {
        if let Some((_, kv)) = line.split_once(' ') {
            if let Some(val) = kv.strip_prefix("path=") {
                return Some(val.to_owned());
            }
        }
    }
    None
}

/// Verify checksum & extract a `.tar.gz` wheel bundle strictly in Rust (via `gzip -dc` stream).
pub fn import_bundle(
    archive: &Path,
    checksum: &Path,
    house: &Path,
    requirements: &Path,
    runtime: &Value,
) -> Result<Option<PathBuf>, String> {
    let arc_size = fs::metadata(archive).map_err(|e| e.to_string())?.len();
    let sum_size = fs::metadata(checksum).map_err(|e| e.to_string())?.len();
    if arc_size > MAX_ARCHIVE_BYTES || sum_size > 4096 {
        return Err("Python bundle exceeds download budget".into());
    }
    let sum_text = fs::read_to_string(checksum).map_err(|e| e.to_string())?;
    let trimmed = sum_text.trim();
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let expected_hex = parts.next().unwrap_or("");
    let expected_name = parts
        .next()
        .unwrap_or("")
        .trim_start()
        .trim_start_matches('*');
    let hex_ok = expected_hex.len() == 64
        && expected_hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let arc_name = archive.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !hex_ok
        || expected_name != arc_name
        || sha256_file(archive).map_err(|e| e.to_string())? != expected_hex
    {
        return Err("Python bundle checksum mismatch".into());
    }

    let parent = house
        .parent()
        .ok_or_else(|| "invalid house path".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = make_temp_dir(parent, ".import-wheels-").map_err(|e| e.to_string())?;
    let stage = tmp.join("wheelhouse");
    fs::create_dir_all(&stage).map_err(|e| e.to_string())?;

    let outcome = (|| -> Result<Option<PathBuf>, String> {
        let mut child = Command::new("gzip")
            .args(["-dc", &archive.to_string_lossy()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| "gzip stdout unavailable".to_owned())?;

        let mut seen: HashSet<String> = HashSet::new();
        let mut total: u64 = 0;
        let mut next_long_name: Option<String> = None;
        let mut header = [0u8; 512];

        while read_exact_or_eof(&mut stdout, &mut header).map_err(|e| e.to_string())? {
            if header.iter().all(|&b| b == 0) {
                break;
            }
            let typeflag = header[156];
            let size = parse_octal(&header[124..136])
                .ok_or_else(|| "Invalid tar entry size".to_owned())?;
            let pad = ((512 - (size % 512)) % 512) as usize;

            if typeflag == b'L' || typeflag == b'x' {
                if size > 65536 {
                    return Err("Unsafe or duplicate Python bundle member".into());
                }
                let mut meta = vec![0u8; size as usize];
                stdout.read_exact(&mut meta).map_err(|e| e.to_string())?;
                if pad > 0 {
                    let mut sink = vec![0u8; pad];
                    stdout.read_exact(&mut sink).map_err(|e| e.to_string())?;
                }
                if typeflag == b'L' {
                    let s = String::from_utf8_lossy(&meta)
                        .trim_end_matches('\0')
                        .to_owned();
                    next_long_name = Some(s);
                } else if let Some(p) = parse_pax_path(&meta) {
                    next_long_name = Some(p);
                }
                continue;
            }
            if typeflag == b'g' {
                let skip = size + pad as u64;
                io::copy(&mut stdout.by_ref().take(skip), &mut io::sink())
                    .map_err(|e| e.to_string())?;
                continue;
            }

            let name = if let Some(long) = next_long_name.take() {
                long
            } else {
                let raw_name = std::str::from_utf8(&header[0..100])
                    .unwrap_or("")
                    .trim_end_matches('\0');
                let prefix = std::str::from_utf8(&header[345..500])
                    .unwrap_or("")
                    .trim_end_matches('\0');
                if prefix.is_empty() {
                    raw_name.to_owned()
                } else {
                    format!("{prefix}/{raw_name}")
                }
            };

            let is_regular = typeflag == b'0' || typeflag == 0;
            let allowed_name =
                name.ends_with(".whl") || name == "manifest.json" || name == "install.lock";
            let flat_name = Path::new(&name).file_name().and_then(|n| n.to_str())
                == Some(name.as_str())
                && !name.contains('/')
                && !name.contains('\\');
            if seen.contains(&name) || !flat_name || !is_regular || !allowed_name {
                return Err("Unsafe or duplicate Python bundle member".into());
            }
            seen.insert(name.clone());
            total = total.saturating_add(size);
            if seen.len() > MAX_MEMBERS || total > MAX_UNPACKED_BYTES {
                return Err("Python bundle exceeds extraction budget".into());
            }
            if (name == "manifest.json" || name == "install.lock") && size > MAX_MANIFEST_BYTES {
                return Err("Python bundle metadata exceeds budget".into());
            }
            let dest = stage.join(&name);
            let mut out_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&dest)
                .map_err(|e| e.to_string())?;
            io::copy(&mut stdout.by_ref().take(size), &mut out_file).map_err(|e| e.to_string())?;
            if pad > 0 {
                let mut sink = vec![0u8; pad];
                stdout.read_exact(&mut sink).map_err(|e| e.to_string())?;
            }
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("Failed to decompress Python bundle".into());
        }

        if reuse(&stage, requirements, runtime)?.is_none() {
            return Ok(None);
        }
        Ok(Some(replace_house(&stage, house)?))
    })();
    let _ = fs::remove_dir_all(&tmp);
    outcome
}

fn write_tar_header<W: Write>(writer: &mut W, name: &str, size: u64) -> io::Result<()> {
    let mut header = [0u8; 512];
    let name_bytes = name.as_bytes();
    if name_bytes.len() > 100 {
        // GNU longname header ('L')
        let mut long_hdr = [0u8; 512];
        long_hdr[..13].copy_from_slice(b"././@LongLink");
        long_hdr[100..108].copy_from_slice(b"0000000\0");
        long_hdr[108..116].copy_from_slice(b"0000000\0");
        long_hdr[116..124].copy_from_slice(b"0000000\0");
        let len_with_nul = name_bytes.len() + 1;
        let size_oct = format!("{len_with_nul:011o}\0");
        long_hdr[124..136].copy_from_slice(size_oct.as_bytes());
        long_hdr[136..148].copy_from_slice(b"00000000000\0");
        long_hdr[148..156].copy_from_slice(b"        ");
        long_hdr[156] = b'L';
        long_hdr[257..263].copy_from_slice(b"ustar\0");
        long_hdr[263..265].copy_from_slice(b"00");
        let sum: u32 = long_hdr.iter().map(|&b| b as u32).sum();
        let sum_oct = format!("{sum:06o}\0 ");
        long_hdr[148..156].copy_from_slice(sum_oct.as_bytes());
        writer.write_all(&long_hdr)?;
        writer.write_all(name_bytes)?;
        writer.write_all(&[0u8])?;
        let pad = (512 - (len_with_nul % 512)) % 512;
        if pad > 0 {
            writer.write_all(&vec![0u8; pad])?;
        }
        header[..100].copy_from_slice(&name_bytes[..100]);
    } else {
        header[..name_bytes.len()].copy_from_slice(name_bytes);
    }
    header[100..108].copy_from_slice(b"0000644\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    let size_oct = format!("{size:011o}\0");
    header[124..136].copy_from_slice(size_oct.as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[148..156].copy_from_slice(b"        ");
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    let sum: u32 = header.iter().map(|&b| b as u32).sum();
    let sum_oct = format!("{sum:06o}\0 ");
    header[148..156].copy_from_slice(sum_oct.as_bytes());
    writer.write_all(&header)
}

/// Package a verified wheelhouse into a deterministic `.tar.gz` + `.sha256`.
pub fn package(
    house: &Path,
    requirements: &Path,
    runtime: &Value,
    version: &str,
    out: &Path,
) -> Result<PathBuf, String> {
    if reuse(house, requirements, runtime)?.is_none() {
        return Err("Cannot publish an incompatible Python wheelhouse".into());
    }
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let name = asset_name(version, runtime)?;
    let archive = out.join(&name);
    let tmp = make_temp_dir(out, ".package-wheels-").map_err(|e| e.to_string())?;
    let pending = tmp.join(&name);

    let outcome = (|| -> Result<PathBuf, String> {
        let record: Value = serde_json::from_str(
            &fs::read_to_string(house.join("manifest.json")).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let mut names: Vec<String> = record["wheels"]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        names.push("manifest.json".into());
        names.push("install.lock".into());
        names.sort();

        let out_file = File::create(&pending).map_err(|e| e.to_string())?;
        let mut gzip = Command::new("gzip")
            .args(["-n", "-c"])
            .stdin(Stdio::piped())
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        {
            let mut stdin = gzip
                .stdin
                .take()
                .ok_or_else(|| "gzip stdin unavailable".to_owned())?;
            for filename in &names {
                let src = house.join(filename);
                let size = fs::metadata(&src).map_err(|e| e.to_string())?.len();
                write_tar_header(&mut stdin, filename, size).map_err(|e| e.to_string())?;
                let mut reader = File::open(&src).map_err(|e| e.to_string())?;
                io::copy(&mut reader, &mut stdin).map_err(|e| e.to_string())?;
                let pad = ((512 - (size % 512)) % 512) as usize;
                if pad > 0 {
                    stdin
                        .write_all(&vec![0u8; pad])
                        .map_err(|e| e.to_string())?;
                }
            }
            stdin.write_all(&[0u8; 1024]).map_err(|e| e.to_string())?;
        }
        let status = gzip.wait().map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("gzip packaging failed".into());
        }
        fs::rename(&pending, &archive).map_err(|e| e.to_string())?;
        let hash = sha256_file(&archive).map_err(|e| e.to_string())?;
        fs::write(
            archive.with_file_name(format!("{name}.sha256")),
            format!("{hash}  {name}\n"),
        )
        .map_err(|e| e.to_string())?;
        Ok(archive)
    })();
    let _ = fs::remove_dir_all(&tmp);
    outcome
}

fn download_https_bounded(url: &str, dest: &Path, limit: u64) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("Python bundle downloads require HTTPS without URL credentials".into());
    }
    let after = &url["https://".len()..];
    let authority = after.split('/').next().unwrap_or("");
    if authority.contains('@') {
        return Err("Python bundle downloads require HTTPS without URL credentials".into());
    }
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "10",
            "--max-time",
            "60",
            "--max-filesize",
            &limit.to_string(),
            "-o",
            &dest.to_string_lossy(),
            url,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let _ = fs::remove_file(dest);
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    let size = fs::metadata(dest).map(|m| m.len()).unwrap_or(limit + 1);
    if size > limit {
        let _ = fs::remove_file(dest);
        return Err("Python bundle download exceeded its budget".into());
    }
    Ok(())
}

pub fn release_bundle(
    house: &Path,
    requirements: &Path,
    runtime: &Value,
) -> Result<Option<PathBuf>, String> {
    if let Ok(local) = std::env::var("TOFU_PYTHON_BUNDLE") {
        if !local.is_empty() {
            let archive = PathBuf::from(&local);
            let sum_name = format!(
                "{}.sha256",
                archive
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
            );
            let checksum = archive.with_file_name(sum_name);
            let lock = import_bundle(&archive, &checksum, house, requirements, runtime)?;
            return match lock {
                Some(p) => Ok(Some(p)),
                None => Err("Explicit Python bundle does not match source/Python/platform".into()),
            };
        }
    }
    if std::env::var("TOFU_PYTHON_BUNDLE_NO_DOWNLOAD")
        .ok()
        .as_deref()
        == Some("1")
    {
        return Ok(None);
    }
    let Some(root) = source_root(requirements) else {
        return Ok(None);
    };
    let version = fs::read_to_string(root.join("VERSION"))
        .map_err(|e| e.to_string())?
        .trim()
        .to_owned();
    let name = asset_name(&version, runtime)?;
    let base = std::env::var("TOFU_PYTHON_BUNDLE_BASE_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let gh = std::env::var("TOFU_GH_RELEASE_BASE")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "https://github.com".into());
            format!(
                "{}/rangehow/ToFu/releases/download/v{version}",
                gh.trim_end_matches('/')
            )
        });
    let parent = house
        .parent()
        .ok_or_else(|| "invalid house path".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = make_temp_dir(parent, ".download-wheels-").map_err(|e| e.to_string())?;
    let archive = tmp.join(&name);
    let checksum = tmp.join(format!("{name}.sha256"));
    let base_trimmed = base.trim_end_matches('/');
    let dl_ok = download_https_bounded(&format!("{base_trimmed}/{name}.sha256"), &checksum, 4096)
        .and_then(|()| {
            download_https_bounded(
                &format!("{base_trimmed}/{name}"),
                &archive,
                MAX_ARCHIVE_BYTES,
            )
        });
    let result = match dl_ok {
        Ok(()) => import_bundle(&archive, &checksum, house, requirements, runtime),
        Err(_) => {
            eprintln!("Release Python bundle unavailable; preparing artifacts locally.");
            Ok(None)
        }
    };
    let _ = fs::remove_dir_all(&tmp);
    result
}

// ── install_artifacts: wheel metadata + tofu-search + wheelhouse prefetch ────

fn parse_metadata_name_version(text: &str) -> Result<(String, String), String> {
    let mut name = None;
    let mut version = None;
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("Name") && name.is_none() {
                name = Some(v.trim().to_owned());
            } else if k.eq_ignore_ascii_case("Version") && version.is_none() {
                version = Some(v.trim().to_owned());
            }
        }
    }
    match (name, version) {
        (Some(n), Some(v)) => Ok((n, v)),
        _ => Err("Invalid wheel metadata".into()),
    }
}

/// Read `(Name, Version)` from a wheel's `.dist-info/METADATA`.
/// Reads stored ZIP entries directly in Rust; falls back to `python` for deflated entries.
pub fn read_wheel_name_version(
    wheel: &Path,
    python_hint: Option<&str>,
) -> Result<(String, String), String> {
    let bytes = fs::read(wheel).map_err(|e| e.to_string())?;
    // Scan End-of-Central-Directory (signature 0x06054b50) backwards.
    let eocd = bytes
        .windows(4)
        .rposition(|w| w == [0x50, 0x4b, 0x05, 0x06])
        .ok_or_else(|| format!("Invalid wheel metadata: {}", wheel.display()))?;
    if eocd + 22 > bytes.len() {
        return Err(format!("Invalid wheel metadata: {}", wheel.display()));
    }
    let cd_size = u32::from_le_bytes(bytes[eocd + 12..eocd + 16].try_into().unwrap()) as usize;
    let cd_offset = u32::from_le_bytes(bytes[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
    if cd_offset + cd_size > bytes.len() {
        return Err(format!("Invalid wheel metadata: {}", wheel.display()));
    }

    let mut cursor = cd_offset;
    let mut matches: Vec<(u16, usize, usize)> = Vec::new();
    while cursor + 46 <= cd_offset + cd_size {
        if bytes[cursor..cursor + 4] != [0x50, 0x4b, 0x01, 0x02] {
            break;
        }
        let method = u16::from_le_bytes(bytes[cursor + 10..cursor + 12].try_into().unwrap());
        let comp_size =
            u32::from_le_bytes(bytes[cursor + 20..cursor + 24].try_into().unwrap()) as usize;
        let name_len =
            u16::from_le_bytes(bytes[cursor + 28..cursor + 30].try_into().unwrap()) as usize;
        let extra_len =
            u16::from_le_bytes(bytes[cursor + 30..cursor + 32].try_into().unwrap()) as usize;
        let comment_len =
            u16::from_le_bytes(bytes[cursor + 32..cursor + 34].try_into().unwrap()) as usize;
        let local_offset =
            u32::from_le_bytes(bytes[cursor + 42..cursor + 46].try_into().unwrap()) as usize;
        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        if name_end > bytes.len() {
            break;
        }
        let entry_name = String::from_utf8_lossy(&bytes[name_start..name_end]);
        if entry_name.ends_with(".dist-info/METADATA") {
            matches.push((method, local_offset, comp_size));
        }
        cursor = name_end + extra_len + comment_len;
    }

    if matches.len() != 1 {
        let wname = wheel
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Err(format!("Invalid wheel metadata: {wname}"));
    }

    let (method, local_offset, comp_size) = matches[0];
    if method == 0 {
        if local_offset + 30 > bytes.len()
            || bytes[local_offset..local_offset + 4] != [0x50, 0x4b, 0x03, 0x04]
        {
            return Err("Invalid wheel metadata".into());
        }
        let l_name_len = u16::from_le_bytes(
            bytes[local_offset + 26..local_offset + 28]
                .try_into()
                .unwrap(),
        ) as usize;
        let l_extra_len = u16::from_le_bytes(
            bytes[local_offset + 28..local_offset + 30]
                .try_into()
                .unwrap(),
        ) as usize;
        let data_start = local_offset + 30 + l_name_len + l_extra_len;
        let data_end = data_start + comp_size;
        if data_end > bytes.len() {
            return Err("Invalid wheel metadata".into());
        }
        let meta_text = String::from_utf8_lossy(&bytes[data_start..data_end]);
        return parse_metadata_name_version(&meta_text);
    }

    // Deflated entry: use target Python stdlib zipfile to inflate cleanly.
    let py = python_hint.unwrap_or("python3");
    let code = "import json,sys,zipfile; from email.parser import BytesParser\n\
with zipfile.ZipFile(sys.argv[1]) as z:\n\
  names=[n for n in z.namelist() if n.endswith('.dist-info/METADATA')]\n\
  assert len(names)==1\n\
  m=BytesParser().parsebytes(z.read(names[0]))\n\
  print(json.dumps([m['Name'], m['Version']]))";
    let out = Command::new(py)
        .args(["-I", "-c", code, &wheel.to_string_lossy()])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("Invalid wheel metadata: {}", wheel.display()));
    }
    let arr: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let name = arr[0]
        .as_str()
        .ok_or_else(|| "Invalid wheel metadata".to_owned())?
        .to_owned();
    let ver = arr[1]
        .as_str()
        .ok_or_else(|| "Invalid wheel metadata".to_owned())?
        .to_owned();
    Ok((name, ver))
}

pub fn search_wheel_version(wheel: &Path, python_hint: Option<&str>) -> Result<String, String> {
    let (name, version) = read_wheel_name_version(wheel, python_hint)?;
    if name.to_ascii_lowercase().replace('_', "-") != "tofu-search" {
        let wname = wheel
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Err(format!("Unexpected package in {wname}"));
    }
    Ok(version)
}

fn parse_numeric_version(value: &str) -> Result<Vec<u64>, String> {
    if value.is_empty() {
        return Err(format!("Unsupported release version: {value}"));
    }
    let mut parts = Vec::new();
    for seg in value.split('.') {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("Unsupported release version: {value}"));
        }
        parts.push(
            seg.parse::<u64>()
                .map_err(|_| format!("Unsupported release version: {value}"))?,
        );
    }
    Ok(parts)
}

fn find_in_path_bin(name: &str) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let cand = dir.join(name);
        if crate::dispatch::is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

pub fn build_search_wheel(member: &Path, out_dir: &Path, python: &str) -> Result<PathBuf, String> {
    let status = if let Some(uv) = find_in_path_bin("uv") {
        Command::new(uv)
            .args([
                "build",
                &member.to_string_lossy(),
                "--wheel",
                "--out-dir",
                &out_dir.to_string_lossy(),
            ])
            .stdout(Stdio::from(io::stderr()))
            .status()
            .map_err(|e| e.to_string())?
    } else {
        Command::new(python)
            .args([
                "-m",
                "pip",
                "wheel",
                "--no-deps",
                "--wheel-dir",
                &out_dir.to_string_lossy(),
                &member.to_string_lossy(),
            ])
            .stdout(Stdio::from(io::stderr()))
            .status()
            .map_err(|e| e.to_string())?
    };
    if !status.success() {
        return Err(format!(
            "Search wheel build failed (exit {})",
            status.code().unwrap_or(1)
        ));
    }
    let candidates: Vec<PathBuf> = fs::read_dir(out_dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("tofu_search-") && n.ends_with(".whl"))
        })
        .collect();
    if candidates.len() != 1 {
        return Err("Search build did not produce exactly one wheel".into());
    }
    Ok(candidates.into_iter().next().unwrap())
}

fn collect_py_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_py_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("py") {
            out.push(path);
        }
    }
}

fn find_search_floor(requirements_text: &str) -> Option<String> {
    for line in requirements_text.lines() {
        if let Some(rest) = line.strip_prefix("tofu-search>=") {
            let floor: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if !floor.is_empty() {
                return Some(floor);
            }
        }
    }
    None
}

pub fn prepare_search_wheel(
    root: &Path,
    python: &str,
    runtime_opt: Option<Value>,
) -> Result<PathBuf, String> {
    let root = fs::canonicalize(root).map_err(|e| e.to_string())?;
    let req_text = fs::read_to_string(root.join("requirements.txt")).map_err(|e| e.to_string())?;
    let floor = find_search_floor(&req_text)
        .ok_or_else(|| "No tofu-search compatibility floor declared".to_owned())?;
    let floor_ver = parse_numeric_version(&floor)?;
    let runtime = match runtime_opt {
        Some(rt) => rt,
        None => identity(python)?,
    };
    let tgt = target(&runtime)?;
    let py_hint = if crate::dispatch::is_executable_file(Path::new(python)) {
        Some(python)
    } else {
        None
    };

    let require_compatible = |wheel: &Path| -> Result<(), String> {
        let wname = wheel
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !compatible(wname, &runtime) {
            return Err(format!(
                "Search artifact {wname} is incompatible with target {}/{}/{}; refusing a foreign-platform wheel",
                tgt["python"].as_str().unwrap_or(""),
                tgt["platform"].as_str().unwrap_or(""),
                tgt["machine"].as_str().unwrap_or(""),
            ));
        }
        Ok(())
    };

    let member = root.join("packages/tofu-search");
    let mut source = Sha256::new();
    let bundled_wheels = || -> Vec<PathBuf> {
        let mut list: Vec<PathBuf> = fs::read_dir(root.join("vendor"))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("tofu_search-") && n.ends_with(".whl"))
            })
            .collect();
        list.sort();
        list
    };

    if member.join("pyproject.toml").is_file() {
        let mut files = vec![member.join("pyproject.toml"), member.join("README.md")];
        let mut py_files = Vec::new();
        collect_py_files(&member.join("tofu_search"), &mut py_files);
        py_files.sort();
        files.extend(py_files);
        for path in files {
            let rel = path
                .strip_prefix(&member)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            source.update(rel.as_bytes());
            source.update(b"\0");
            source.update(&fs::read(&path).map_err(|e| e.to_string())?);
        }
    } else {
        source.update(&fs::read(root.join("requirements.txt")).map_err(|e| e.to_string())?);
        for bundled in bundled_wheels() {
            source.update(&fs::read(&bundled).map_err(|e| e.to_string())?);
        }
    }

    let release_manifest = root.join("vendor/install-manifest.json");
    let mut manifest_artifact: Option<PathBuf> = None;
    if release_manifest.is_file() {
        let manifest_bytes = fs::read(&release_manifest).map_err(|e| e.to_string())?;
        let release: Value = serde_json::from_slice(&manifest_bytes).map_err(|e| e.to_string())?;
        if release.get("schema") != Some(&json!(1)) {
            return Err("Unsupported release artifact manifest".into());
        }
        let declared = &release["artifacts"]["tofu_search"];
        let filename = declared["filename"]
            .as_str()
            .ok_or_else(|| "Unsafe release artifact filename".to_owned())?;
        if Path::new(filename).file_name().and_then(|n| n.to_str()) != Some(filename) {
            return Err("Unsafe release artifact filename".into());
        }
        let artifact = root.join("vendor").join(filename);
        let declared_ver = declared["version"].as_str().unwrap_or("");
        let declared_sha = declared["sha256"].as_str().unwrap_or("");
        if search_wheel_version(&artifact, py_hint)? != declared_ver
            || sha256_file(&artifact).map_err(|e| e.to_string())? != declared_sha
        {
            return Err(
                "Release search artifact hash/version mismatch; refusing installation".into(),
            );
        }
        if parse_numeric_version(declared_ver)? < floor_ver {
            return Err("Release manifest search version is below application floor".into());
        }
        require_compatible(&artifact)?;
        source.update(&manifest_bytes);
        manifest_artifact = Some(artifact);
    }

    for bundled in bundled_wheels() {
        source.update(&fs::read(&bundled).map_err(|e| e.to_string())?);
    }
    source.update(canonical_json_string(&tgt).as_bytes());
    let input_sha = source.finalize_hex();

    let cache = root.join(".tofu-install-cache/search").join(&input_sha);
    fs::create_dir_all(&cache).map_err(|e| e.to_string())?;
    let receipt = cache.join("manifest.json");
    if receipt.is_file() {
        let record: Value =
            serde_json::from_str(&fs::read_to_string(&receipt).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        let filename = record["filename"]
            .as_str()
            .ok_or_else(|| "Unsafe artifact cache filename".to_owned())?;
        if Path::new(filename).file_name().and_then(|n| n.to_str()) != Some(filename) {
            return Err("Unsafe artifact cache filename".into());
        }
        let wheel = cache.join(filename);
        let expected_sha = record["sha256"].as_str().unwrap_or("");
        if sha256_file(&wheel).map_err(|e| e.to_string())? != expected_sha {
            return Err("Artifact hash mismatch; refusing installation. Remove the corrupt search cache and retry.".into());
        }
        if parse_numeric_version(&search_wheel_version(&wheel, py_hint)?)? < floor_ver {
            return Err("Cached search wheel is below the required floor".into());
        }
        require_compatible(&wheel)?;
        return Ok(wheel);
    }

    let staging = make_temp_dir(&cache, ".build-").map_err(|e| e.to_string())?;
    let outcome = (|| -> Result<PathBuf, String> {
        let candidate = if let Some(art) = manifest_artifact {
            art
        } else {
            let mut bundled_with_ver: Vec<(Vec<u64>, PathBuf)> = Vec::new();
            for wheel in bundled_wheels() {
                let wname = wheel
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                let ver = parse_numeric_version(&search_wheel_version(&wheel, py_hint)?)?;
                if ver >= floor_ver && compatible(wname, &runtime) {
                    bundled_with_ver.push((ver, wheel));
                }
            }
            bundled_with_ver.sort_by(|a, b| a.0.cmp(&b.0));
            if let Some((_, best)) = bundled_with_ver.pop() {
                best
            } else if member.join("pyproject.toml").is_file() {
                build_search_wheel(&member, &staging, python)?
            } else {
                return Err(format!(
                    "RELEASE CONSISTENCY ERROR: requires tofu-search>={floor} for target {}/{}/{}; \
                     no compatible bundled wheel or retained source. Changing mirrors or retrying \
                     cannot repair a missing release artifact.",
                    tgt["python"].as_str().unwrap_or(""),
                    tgt["platform"].as_str().unwrap_or(""),
                    tgt["machine"].as_str().unwrap_or(""),
                ));
            }
        };
        require_compatible(&candidate)?;
        let version = search_wheel_version(&candidate, py_hint)?;
        if parse_numeric_version(&version)? < floor_ver {
            return Err(format!(
                "Search artifact {version} is below required {floor}"
            ));
        }
        let content = fs::read(&candidate).map_err(|e| e.to_string())?;
        let cname = candidate
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "invalid wheel filename".to_owned())?;
        let wheel = cache.join(cname);
        let temp_wheel = staging.join(format!("verified-{cname}"));
        fs::write(&temp_wheel, &content).map_err(|e| e.to_string())?;
        fs::rename(&temp_wheel, &wheel).map_err(|e| e.to_string())?;
        let record = json!({
            "schema": 1,
            "version": version,
            "filename": cname,
            "sha256": sha256_bytes(&content),
            "input_sha256": input_sha,
            "target": tgt,
        });
        let pending = staging.join("manifest.json");
        fs::write(
            &pending,
            format!("{}\n", tofu_manager::json::python_pretty(&record)),
        )
        .map_err(|e| e.to_string())?;
        fs::rename(&pending, &receipt).map_err(|e| e.to_string())?;
        Ok(wheel)
    })();
    let _ = fs::remove_dir_all(&staging);
    outcome
}

fn compiled_versions(lock: &Path, python: &str) -> Result<HashMap<String, String>, String> {
    let mut expected: HashMap<String, String> = HashMap::new();
    let text = fs::read_to_string(lock).map_err(|e| e.to_string())?;
    for raw in text.lines() {
        let line = raw.trim().trim_end_matches('\\').trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("--") {
            continue;
        }
        let (name, version) = if let Some((lhs, rhs)) = line.split_once("==") {
            let clean_lhs = lhs.trim();
            let valid_lhs = !clean_lhs.is_empty()
                && clean_lhs
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
            let ver = rhs
                .split(|c: char| c.is_whitespace() || c == ';')
                .next()
                .unwrap_or("");
            if valid_lhs && !ver.is_empty() {
                (clean_lhs.to_owned(), ver.to_owned())
            } else {
                let url = line.split_once(" @ ").map(|(_, u)| u).unwrap_or(line);
                let path = file_url_to_path(url);
                if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("whl") {
                    return Err(
                        "Resolved Python artifact is not exact-pinned or a local wheel".into(),
                    );
                }
                read_wheel_name_version(&path, Some(python))?
            }
        } else {
            let url = line.split_once(" @ ").map(|(_, u)| u).unwrap_or(line);
            let path = file_url_to_path(url);
            if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("whl") {
                return Err("Resolved Python artifact is not exact-pinned or a local wheel".into());
            }
            read_wheel_name_version(&path, Some(python))?
        };
        let package = name.to_ascii_lowercase().replace('_', "-");
        if let Some(prev) = expected.get(&package) {
            if prev != &version {
                return Err("Conflicting resolved Python artifacts".into());
            }
        }
        expected.insert(package, version);
    }
    Ok(expected)
}

pub fn acquire_python_wheels(
    python: &str,
    requirements: &Path,
    wheelhouse: &Path,
) -> Result<PathBuf, String> {
    fs::create_dir_all(wheelhouse).map_err(|e| e.to_string())?;
    let report = wheelhouse.join("resolution.json");
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.insert("PIP_CONFIG_FILE".into(), "/dev/null".into());
    env.insert("PIP_DISABLE_PIP_VERSION_CHECK".into(), "1".into());
    env.remove("PIP_USER");
    env.remove("PYTHONUSERBASE");

    let acquisition = wheelhouse.join("acquisition.lock");
    let constraints = requirements
        .parent()
        .map(|p| p.join("install-constraints.txt"))
        .filter(|p| p.is_file());
    let expected: HashMap<String, String>;

    if let Some(uv) = find_in_path_bin("uv") {
        let mut cmd = Command::new(uv);
        cmd.args([
            "pip",
            "compile",
            "--no-config",
            "--python",
            python,
            "--generate-hashes",
            "--output-file",
            &acquisition.to_string_lossy(),
        ]);
        if let Some(c) = &constraints {
            cmd.args(["--constraint", &c.to_string_lossy()]);
        }
        cmd.arg(requirements);
        let status = cmd
            .env_clear()
            .envs(&env)
            .stdout(Stdio::from(io::stderr()))
            .status()
            .map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("uv pip compile failed".into());
        }
        expected = compiled_versions(&acquisition, python)?;
    } else {
        let mut cmd = Command::new(python);
        cmd.args([
            "-m",
            "pip",
            "install",
            "--dry-run",
            "--ignore-installed",
            "--upgrade",
            "--no-user",
            "--report",
            &report.to_string_lossy(),
        ]);
        if let Some(c) = &constraints {
            cmd.args(["--constraint", &c.to_string_lossy()]);
        }
        cmd.args(["-r", &requirements.to_string_lossy()]);
        let status = cmd
            .env_clear()
            .envs(&env)
            .stdout(Stdio::from(io::stderr()))
            .status()
            .map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("pip dry-run resolution failed".into());
        }
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(&report).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        let records = doc["install"].as_array().cloned().unwrap_or_default();
        if records.is_empty() {
            let lock = wheelhouse.join("install.lock");
            fs::write(&lock, "").map_err(|e| e.to_string())?;
            return Ok(lock);
        }
        let mut lines = Vec::new();
        let mut exp = HashMap::new();
        for record in &records {
            let info = &record["download_info"];
            let digest = info["archive_info"]["hashes"]["sha256"]
                .as_str()
                .unwrap_or("");
            let url = info["url"].as_str().unwrap_or("");
            let name = record["metadata"]["name"].as_str().unwrap_or("");
            let version = record["metadata"]["version"].as_str().unwrap_or("");
            let spec = if url.starts_with("file:") {
                url.to_owned()
            } else {
                format!("{name}=={version}")
            };
            lines.push(format!("{spec} --hash=sha256:{digest}"));
            exp.insert(
                name.to_ascii_lowercase().replace('_', "-"),
                version.to_owned(),
            );
        }
        fs::write(&acquisition, format!("{}\n", lines.join("\n"))).map_err(|e| e.to_string())?;
        expected = exp;
    }

    let status = Command::new(python)
        .args([
            "-m",
            "pip",
            "wheel",
            "--no-deps",
            "--require-hashes",
            "--wheel-dir",
            &wheelhouse.to_string_lossy(),
            "-r",
            &acquisition.to_string_lossy(),
        ])
        .env_clear()
        .envs(&env)
        .stdout(Stdio::from(io::stderr()))
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err("pip wheel acquisition failed".into());
    }

    let mut admitted: BTreeMap<String, String> = BTreeMap::new();
    for entry in fs::read_dir(wheelhouse)
        .map_err(|e| e.to_string())?
        .flatten()
    {
        let wheel = entry.path();
        if wheel.extension().and_then(|e| e.to_str()) != Some("whl") {
            continue;
        }
        let (name, version) = read_wheel_name_version(&wheel, Some(python))?;
        let package = name.to_ascii_lowercase().replace('_', "-");
        if admitted.contains_key(&package) {
            return Err("Duplicate package in Python wheelhouse".into());
        }
        if expected.get(&package).map(String::as_str) == Some(version.as_str()) {
            let h = sha256_file(&wheel).map_err(|e| e.to_string())?;
            admitted.insert(
                package.clone(),
                format!("{package}=={version} --hash=sha256:{h}"),
            );
        }
    }
    let admitted_keys: HashSet<&String> = admitted.keys().collect();
    let expected_keys: HashSet<&String> = expected.keys().collect();
    if admitted_keys != expected_keys {
        return Err(
            "Required Python artifacts are incomplete; no environment commit permitted".into(),
        );
    }
    let lock = wheelhouse.join("install.lock");
    let lines: Vec<String> = admitted.into_values().collect();
    fs::write(&lock, format!("{}\n", lines.join("\n"))).map_err(|e| e.to_string())?;
    Ok(lock)
}

pub fn prepare_python_wheels(
    python: &str,
    requirements: &Path,
    wheelhouse: &Path,
    runtime_opt: Option<Value>,
) -> Result<PathBuf, String> {
    if is_symlink(wheelhouse) {
        return Err("Refusing a symlinked Python artifact cache".into());
    }
    if let Some(parent) = wheelhouse.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let runtime = match runtime_opt {
        Some(rt) => rt,
        None => identity(python)?,
    };
    if let Some(lock) = reuse(wheelhouse, requirements, &runtime)? {
        eprintln!("Reusing verified Python wheels; no dependency resolution or download.");
        return Ok(lock);
    }
    if let Some(lock) = release_bundle(wheelhouse, requirements, &runtime)? {
        eprintln!("Using verified release Python wheels.");
        return Ok(lock);
    }
    let parent = wheelhouse
        .parent()
        .ok_or_else(|| "invalid wheelhouse path".to_owned())?;
    let tmp = make_temp_dir(parent, ".prepare-wheels-").map_err(|e| e.to_string())?;
    let stage = tmp.join("wheelhouse");
    let outcome = acquire_python_wheels(python, requirements, &stage)
        .and_then(|_| publish(&stage, wheelhouse, requirements, &runtime));
    let _ = fs::remove_dir_all(&tmp);
    outcome
}

fn read_stdin_json() -> Result<Value, String> {
    let mut buf = String::new();
    io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&buf).map_err(|e| e.to_string())
}

/// CLI entrypoint for `tofu install wheels <action>`.
pub fn run_wheels_cli(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!(
            "Usage: tofu install wheels <digest|identity|requirements-digest|asset-name|compatible|reuse|publish|replace|import-bundle|package|release-bundle>"
        );
        return 2;
    };
    let rest = &args[1..];
    match sub {
        "digest" => {
            let Some(p) = rest.first() else {
                eprintln!("path required");
                return 2;
            };
            match sha256_file(Path::new(p)) {
                Ok(h) => {
                    println!("{h}");
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        "identity" => {
            let Some(py) = rest.first() else {
                eprintln!("python required");
                return 2;
            };
            match identity(py) {
                Ok(v) => {
                    println!("{v}");
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        "requirements-digest" => {
            let Some(p) = rest.first() else {
                eprintln!("requirements path required");
                return 2;
            };
            match requirements_digest(Path::new(p)) {
                Ok(h) => {
                    println!("{h}");
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        "asset-name" | "compatible" | "reuse" | "publish" | "replace" | "import-bundle"
        | "package" | "release-bundle" => {
            let payload = match read_stdin_json() {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            let res: Result<Value, String> = match sub {
                "asset-name" => asset_name(
                    payload["version"].as_str().unwrap_or(""),
                    &payload["runtime"],
                )
                .map(|s| json!(s)),
                "compatible" => Ok(json!(compatible(
                    payload["filename"].as_str().unwrap_or(""),
                    &payload["runtime"]
                ))),
                "reuse" => reuse(
                    Path::new(payload["house"].as_str().unwrap_or("")),
                    Path::new(payload["requirements"].as_str().unwrap_or("")),
                    &payload["runtime"],
                )
                .map(|opt| match opt {
                    Some(p) => json!(p.to_string_lossy()),
                    None => Value::Null,
                }),
                "publish" => publish(
                    Path::new(payload["stage"].as_str().unwrap_or("")),
                    Path::new(payload["house"].as_str().unwrap_or("")),
                    Path::new(payload["requirements"].as_str().unwrap_or("")),
                    &payload["runtime"],
                )
                .map(|p| json!(p.to_string_lossy())),
                "replace" => replace_house(
                    Path::new(payload["stage"].as_str().unwrap_or("")),
                    Path::new(payload["house"].as_str().unwrap_or("")),
                )
                .map(|p| json!(p.to_string_lossy())),
                "import-bundle" => import_bundle(
                    Path::new(payload["archive"].as_str().unwrap_or("")),
                    Path::new(payload["checksum"].as_str().unwrap_or("")),
                    Path::new(payload["house"].as_str().unwrap_or("")),
                    Path::new(payload["requirements"].as_str().unwrap_or("")),
                    &payload["runtime"],
                )
                .map(|opt| match opt {
                    Some(p) => json!(p.to_string_lossy()),
                    None => Value::Null,
                }),
                "package" => package(
                    Path::new(payload["house"].as_str().unwrap_or("")),
                    Path::new(payload["requirements"].as_str().unwrap_or("")),
                    &payload["runtime"],
                    payload["version"].as_str().unwrap_or(""),
                    Path::new(payload["out"].as_str().unwrap_or("")),
                )
                .map(|p| json!(p.to_string_lossy())),
                "release-bundle" => release_bundle(
                    Path::new(payload["house"].as_str().unwrap_or("")),
                    Path::new(payload["requirements"].as_str().unwrap_or("")),
                    &payload["runtime"],
                )
                .map(|opt| match opt {
                    Some(p) => json!(p.to_string_lossy()),
                    None => Value::Null,
                }),
                _ => Err("unknown subcommand".into()),
            };
            match res {
                Ok(v) => {
                    println!("{v}");
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        other => {
            eprintln!("error: unknown wheels action `{other}`");
            2
        }
    }
}

/// CLI entrypoint for `tofu install artifacts <action>`.
pub fn run_artifacts_cli(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!(
            "Usage: tofu install artifacts <wheel-version|prepare-search|build-search|prepare-wheels|acquire-wheels>"
        );
        return 2;
    };
    let rest = &args[1..];
    match sub {
        "wheel-version" => {
            let Some(p) = rest.first() else {
                eprintln!("wheel path required");
                return 2;
            };
            match search_wheel_version(Path::new(p), None) {
                Ok(v) => {
                    println!("{v}");
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        "prepare-search" => {
            let mut root: Option<PathBuf> = None;
            let mut python: Option<String> = None;
            let mut stdin_runtime = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--root" => {
                        root = rest.get(i + 1).map(PathBuf::from);
                        i += 2;
                    }
                    "--python" => {
                        python = rest.get(i + 1).cloned();
                        i += 2;
                    }
                    "--runtime-stdin" => {
                        stdin_runtime = true;
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            let Some(root) = root else {
                eprintln!("--root required");
                return 2;
            };
            let Some(python) = python else {
                eprintln!("--python required");
                return 2;
            };
            let rt = if stdin_runtime {
                match read_stdin_json() {
                    Ok(v) if !v.is_null() => Some(v),
                    Ok(_) => None,
                    Err(e) => {
                        eprintln!("{e}");
                        return 2;
                    }
                }
            } else {
                None
            };
            match prepare_search_wheel(&root, &python, rt) {
                Ok(p) => {
                    println!("{}", p.display());
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        "build-search" => {
            let Some(member) = rest.first() else {
                eprintln!("member out_dir python required");
                return 2;
            };
            let Some(out_dir) = rest.get(1) else {
                eprintln!("member out_dir python required");
                return 2;
            };
            let Some(python) = rest.get(2) else {
                eprintln!("member out_dir python required");
                return 2;
            };
            match build_search_wheel(Path::new(member), Path::new(out_dir), python) {
                Ok(p) => {
                    println!("{}", p.display());
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        "acquire-wheels" | "prepare-wheels" => {
            let payload = match read_stdin_json() {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("{e}");
                    return 2;
                }
            };
            let py = payload["python"].as_str().unwrap_or("");
            let req = Path::new(payload["requirements"].as_str().unwrap_or(""));
            let house = Path::new(payload["wheelhouse"].as_str().unwrap_or(""));
            let rt = payload.get("runtime").filter(|v| !v.is_null()).cloned();
            let res = if sub == "acquire-wheels" {
                acquire_python_wheels(py, req, house)
            } else {
                prepare_python_wheels(py, req, house, rt)
            };
            match res {
                Ok(p) => {
                    println!("{}", p.display());
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        other => {
            eprintln!("error: unknown artifacts action `{other}`");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_standard_test_vector() {
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn compatible_parses_compressed_wheel_tags() {
        let rt = json!({
            "python": "cpython-312",
            "platform": "linux",
            "machine": "x86_64",
            "tags": ["py3-none-any", "cp312-cp312-manylinux_2_17_x86_64"]
        });
        assert!(compatible("demo-1.0-py3-none-any.whl", &rt));
        assert!(compatible(
            "demo-1.0-cp311.cp312-cp312-manylinux_2_17_x86_64.whl",
            &rt
        ));
        assert!(!compatible(
            "demo-1.0-cp312-cp312-macosx_14_0_arm64.whl",
            &rt
        ));
    }
}
