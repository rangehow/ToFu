//! Pure-Rust undo payload pack validation/compaction/reading/orphan-scanning
//! (`undo_payloads`) and write-intent schema validation + RFC 7693 BLAKE2b-256
//! classification (`write_intents`).
//!
//! Zero `unsafe`, zero new crates.

use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::{ProjectError, ProjectResult};

const UNDO_KIND: &str = "undo-payload-v1";
const UNDO_FIELDS: [&str; 2] = ["originalContent", "reversePatch"];

// ═══════════════════════════════════════════════════════════════════════════
//  RFC 7693 BLAKE2b-256 (32-byte digest, zero external dependencies)
// ═══════════════════════════════════════════════════════════════════════════

const BLAKE2B_IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

const BLAKE2B_SIGMA: [[usize; 16]; 12] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
];

fn blake2b_g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

fn blake2b_compress(h: &mut [u64; 8], block: &[u8; 128], t: u128, last: bool) {
    let mut m = [0u64; 16];
    for (word, chunk) in m.iter_mut().zip(block.chunks_exact(8)) {
        if let Ok(bytes) = <[u8; 8]>::try_from(chunk) {
            *word = u64::from_le_bytes(bytes);
        }
    }
    let mut v = [0u64; 16];
    v[..8].copy_from_slice(h);
    v[8..].copy_from_slice(&BLAKE2B_IV);
    v[12] ^= t as u64;
    v[13] ^= (t >> 64) as u64;
    if last {
        v[14] = !v[14];
    }
    for s in &BLAKE2B_SIGMA {
        blake2b_g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        blake2b_g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        blake2b_g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        blake2b_g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        blake2b_g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        blake2b_g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        blake2b_g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        blake2b_g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

pub fn blake2b_256_hex(data: &[u8]) -> String {
    let mut h = BLAKE2B_IV;
    h[0] ^= 0x0101_0000 ^ 32u64; // fanout=1, depth=1, digest_len=32
    let mut offset = 0usize;
    let mut t: u128 = 0;
    while data.len().saturating_sub(offset) > 128 {
        let mut block = [0u8; 128];
        block.copy_from_slice(&data[offset..offset + 128]);
        offset += 128;
        t += 128;
        blake2b_compress(&mut h, &block, t, false);
    }
    let rem = &data[offset..];
    let mut block = [0u8; 128];
    block[..rem.len()].copy_from_slice(rem);
    t += rem.len() as u128;
    blake2b_compress(&mut h, &block, t, true);
    let mut out = [0u8; 32];
    for i in 0..4 {
        out[i * 8..(i + 1) * 8].copy_from_slice(&h[i].to_le_bytes());
    }
    hex::encode(out)
}

// ═══════════════════════════════════════════════════════════════════════════
//  undo_payloads
// ═══════════════════════════════════════════════════════════════════════════

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn up_is_reference(value: &Value) -> bool {
    value
        .as_object()
        .and_then(|m| m.get("kind"))
        .and_then(Value::as_str)
        == Some(UNDO_KIND)
}

fn parse_nonneg_i64(val: &Value) -> Option<i64> {
    if val.is_boolean() {
        return None;
    }
    val.as_i64().filter(|&n| n >= 0)
}

struct ParsedUndoRef<'a> {
    pack: &'a str,
    offset: u64,
    bytes_len: usize,
    digest: &'a str,
}

fn parse_undo_reference(value: &Value) -> ProjectResult<ParsedUndoRef<'_>> {
    let Some(obj) = value.as_object() else {
        return Err(ProjectError::value("Invalid undo payload reference"));
    };
    let expected_keys: HashSet<&str> = ["kind", "digest", "bytes", "pack", "offset"]
        .into_iter()
        .collect();
    if obj.len() != 5 || !obj.keys().all(|k| expected_keys.contains(k.as_str())) {
        return Err(ProjectError::value("Invalid undo payload reference"));
    }
    let kind_ok = obj.get("kind").and_then(Value::as_str) == Some(UNDO_KIND);
    let digest = obj
        .get("digest")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex(s, 64));
    let bytes_len = obj
        .get("bytes")
        .and_then(parse_nonneg_i64)
        .and_then(|n| usize::try_from(n).ok());
    let (true, Some(digest), Some(bytes_len)) = (kind_ok, digest, bytes_len) else {
        return Err(ProjectError::value("Invalid undo payload reference"));
    };
    let pack = obj
        .get("pack")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex(s, 64));
    let offset = obj
        .get("offset")
        .and_then(parse_nonneg_i64)
        .and_then(|n| u64::try_from(n).ok());
    let (Some(pack), Some(offset)) = (pack, offset) else {
        return Err(ProjectError::value("Invalid packed undo payload reference"));
    };
    Ok(ParsedUndoRef {
        pack,
        offset,
        bytes_len,
        digest,
    })
}

pub fn up_validate_reference(value: &Value) -> ProjectResult<()> {
    parse_undo_reference(value)?;
    Ok(())
}

pub fn up_read_payload(session_dir: &str, reference: &Value) -> ProjectResult<Value> {
    let ParsedUndoRef {
        pack,
        offset,
        bytes_len,
        digest: expected_digest,
    } = parse_undo_reference(reference)?;
    let dir = Path::new(session_dir).join("undo-payloads-v1");
    let dir_meta = fs::symlink_metadata(&dir)
        .map_err(|e| ProjectError::os(format!("undo dir {}: {e}", dir.display())))?;
    if (crate::fs_compat::meta_mode(&dir_meta) & 0o170000) != 0o040000 {
        return Err(ProjectError::os(
            "undo payload directory is not a real directory",
        ));
    }
    let pack_path = dir.join(format!("{pack}.pack"));
    let mut f = crate::fs_compat::open_regular_nofollow(&pack_path)
        .map_err(|e| ProjectError::os(format!("open pack {pack}: {e}")))?;
    let info = f
        .metadata()
        .map_err(|e| ProjectError::os(format!("fstat pack {pack}: {e}")))?;
    if (crate::fs_compat::meta_mode(&info) & 0o170000) != 0o100000
        || info.len() < offset.saturating_add(bytes_len as u64)
    {
        return Err(ProjectError::value("Undo payload size/type mismatch"));
    }
    f.seek(SeekFrom::Start(offset))
        .map_err(|e| ProjectError::os(format!("seek pack {pack}: {e}")))?;
    let mut data = vec![0u8; bytes_len];
    f.read_exact(&mut data)
        .map_err(|_| ProjectError::value("Undo payload digest mismatch"))?;
    let mut h = Sha256::new();
    h.update(&data);
    if hex::encode(h.finalize()) != expected_digest {
        return Err(ProjectError::value("Undo payload digest mismatch"));
    }
    serde_json::from_slice(&data)
        .map_err(|e| ProjectError::value(format!("invalid JSON payload: {e}")))
}

fn json_ensure_ascii_compact(val: &Value) -> ProjectResult<Vec<u8>> {
    let raw = serde_json::to_string(val).map_err(|e| ProjectError::value(e.to_string()))?;
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let code = ch as u32;
        if code < 0x80 {
            out.push(ch);
        } else if code <= 0xFFFF {
            out.push_str(&format!("\\u{code:04x}"));
        } else {
            let cp = code - 0x10000;
            let hi = 0xD800 + (cp >> 10);
            let lo = 0xDC00 + (cp & 0x3FF);
            out.push_str(&format!("\\u{hi:04x}\\u{lo:04x}"));
        }
    }
    Ok(out.into_bytes())
}

/// Plan compacted records & binary pack chunks (deduplicated by SHA-256,
/// respecting `buffer_budget`). Python writes + fsyncs + flocks each chunk so
/// test fsync/flock seams remain 100% observable.
pub fn up_plan_compaction(records: &[Value], buffer_budget: usize) -> ProjectResult<Value> {
    let mut result: Vec<Value> = Vec::with_capacity(records.len());
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut current_pieces: Vec<u8> = Vec::new();
    let mut current_chunk_idx = 0usize;
    let mut seen: HashMap<String, (usize, usize, usize)> = HashMap::new(); // digest -> (chunk_idx, offset, bytes)

    // Store (record_idx, field_name, digest, chunk_idx, offset, bytes)
    let mut slots: Vec<(usize, &'static str, String, usize, usize, usize)> = Vec::new();

    for (rec_idx, record) in records.iter().enumerate() {
        let compact = record.as_object().cloned().unwrap_or_default();
        for field in UNDO_FIELDS {
            let Some(val) = compact.get(field) else {
                continue;
            };
            if up_is_reference(val) {
                up_validate_reference(val)?;
                continue;
            }
            let data = json_ensure_ascii_compact(val)?;
            let mut h = Sha256::new();
            h.update(&data);
            let digest = hex::encode(h.finalize());
            if let Some(&(cidx, off, len)) = seen.get(&digest) {
                slots.push((rec_idx, field, digest, cidx, off, len));
                continue;
            }
            if !current_pieces.is_empty() && current_pieces.len() + data.len() > buffer_budget {
                chunks.push(std::mem::take(&mut current_pieces));
                current_chunk_idx += 1;
            }
            let off = current_pieces.len();
            let len = data.len();
            current_pieces.extend_from_slice(&data);
            seen.insert(digest.clone(), (current_chunk_idx, off, len));
            slots.push((rec_idx, field, digest, current_chunk_idx, off, len));
        }
        result.push(Value::Object(compact));
    }
    if !current_pieces.is_empty() {
        chunks.push(current_pieces);
    }

    let b64_chunks: Vec<Value> = chunks
        .into_iter()
        .map(|c| Value::String(base64::engine::general_purpose::STANDARD.encode(&c)))
        .collect();
    let slot_json: Vec<Value> = slots
        .into_iter()
        .map(|(r, f, d, ci, off, len)| {
            json!({
                "rec_idx": r,
                "field": f,
                "digest": d,
                "chunk_idx": ci,
                "offset": off,
                "bytes": len,
            })
        })
        .collect();
    Ok(json!({
        "records": result,
        "chunks_b64": b64_chunks,
        "slots": slot_json,
    }))
}

pub fn up_removed_packs(before: &[Value], after: &[Value]) -> Vec<String> {
    let extract = |rows: &[Value]| -> HashSet<String> {
        let mut s = HashSet::new();
        for row in rows {
            for field in UNDO_FIELDS {
                if let Some(val) = row.get(field) {
                    if up_is_reference(val) {
                        if let Some(p) = val.get("pack").and_then(Value::as_str) {
                            s.insert(p.to_owned());
                        }
                    }
                }
            }
        }
        s
    };
    let b = extract(before);
    let a = extract(after);
    let mut diff: Vec<String> = b.difference(&a).cloned().collect();
    diff.sort();
    diff
}

pub fn up_scan_orphan_candidates(
    session_dir: &str,
    records: &[Value],
    now_s: f64,
    min_age_s: f64,
) -> Value {
    let mut referenced: HashSet<String> = HashSet::new();
    for row in records {
        for field in UNDO_FIELDS {
            if let Some(val) = row.get(field) {
                if up_is_reference(val) {
                    if let Some(p) = val.get("pack").and_then(Value::as_str) {
                        referenced.insert(p.to_owned());
                    }
                }
            }
        }
    }
    let dir = Path::new(session_dir).join("undo-payloads-v1");
    let Ok(rd) = fs::read_dir(&dir) else {
        return json!({"exists": false, "candidates": []});
    };
    let mut candidates = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let pack_hex = name.strip_suffix(".pack").filter(|h| is_lower_hex(h, 64));
        let is_stage = name
            .strip_prefix(".payload-")
            .is_some_and(|h| is_lower_hex(h, 32));
        if pack_hex.is_none() && !is_stage {
            continue;
        }
        if let Some(h) = pack_hex {
            if referenced.contains(h) {
                continue;
            }
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if (crate::fs_compat::meta_mode(&meta) & 0o170000) == 0o100000 {
            let mtime = crate::fs_compat::meta_mtime_secs_f64(&meta);
            if now_s - mtime >= min_age_s {
                candidates.push(name);
            }
        }
    }
    json!({"exists": true, "candidates": candidates})
}

// ═══════════════════════════════════════════════════════════════════════════
//  write_intents
// ═══════════════════════════════════════════════════════════════════════════

pub fn wi_validate_relative_path(val: &Value) -> ProjectResult<String> {
    let Some(s) = val.as_str() else {
        return Err(ProjectError::os("Invalid write intent relative path"));
    };
    if s.is_empty()
        || s.starts_with('/')
        || s.contains('\\')
        || s.split('/').any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(ProjectError::os("Invalid write intent relative path"));
    }
    Ok(s.to_owned())
}

fn parse_identity_pair(val: &Value) -> Option<[i64; 2]> {
    let arr = val.as_array()?;
    let [first, second] = arr.as_slice() else {
        return None;
    };
    Some([parse_nonneg_i64(first)?, parse_nonneg_i64(second)?])
}

fn is_opt_str_max(val: &Value, max_len: usize) -> bool {
    val.is_null() || val.as_str().is_some_and(|s| s.chars().count() <= max_len)
}

struct ParsedWriteIntent<'a> {
    staged_expected: [i64; 2],
    post_bytes: usize,
    post_digest: &'a str,
    expected_original: Option<Vec<u8>>,
}

fn wi_parse_record(record: &Value) -> ProjectResult<ParsedWriteIntent<'_>> {
    let Some(obj) = record.as_object() else {
        return Err(ProjectError::os("Invalid write intent envelope"));
    };
    const REQUIRED: &[&str] = &[
        "version",
        "changeId",
        "basePath",
        "path",
        "stageName",
        "rootIdentity",
        "stagedIdentity",
        "original",
        "postBytes",
        "postDigest",
        "convId",
        "taskId",
        "state",
        "rootPath",
    ];
    if obj.len() != REQUIRED.len() || !REQUIRED.iter().all(|k| obj.contains_key(*k)) {
        return Err(ProjectError::os("Invalid write intent envelope"));
    }
    let version_ok = !obj["version"].is_boolean() && obj["version"].as_i64() == Some(1);
    let change_id_ok = obj["changeId"]
        .as_str()
        .is_some_and(|s| is_lower_hex(s, 32));
    let base_path = obj["basePath"]
        .as_str()
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096);
    let root_path = obj["rootPath"]
        .as_str()
        .filter(|s| !s.is_empty() && s.chars().count() <= 4096);
    let path_schema_ok = obj["path"]
        .as_str()
        .is_some_and(|s| !s.is_empty() && s.chars().count() <= 1024);
    let stage_ok = obj["stageName"]
        .as_str()
        .and_then(|s| s.strip_prefix(".tofu_atomic_"))
        .is_some_and(|h| is_lower_hex(h, 32));
    let root_id_ok = parse_identity_pair(&obj["rootIdentity"]).is_some();
    let staged_expected = parse_identity_pair(&obj["stagedIdentity"]);
    let orig_schema_ok = obj["original"].is_null() || obj["original"].is_string();
    let post_bytes = parse_nonneg_i64(&obj["postBytes"]).and_then(|n| usize::try_from(n).ok());
    let post_digest = obj["postDigest"].as_str().filter(|s| is_lower_hex(s, 64));
    let conv_ok = is_opt_str_max(&obj["convId"], 256);
    let task_ok = is_opt_str_max(&obj["taskId"], 256);
    let state_ok = matches!(obj["state"].as_str(), Some("prepared" | "aborted"));

    let (
        true,
        Some(base_path),
        Some(root_path),
        Some(staged_expected),
        Some(post_bytes),
        Some(post_digest),
    ) = (
        version_ok
            && change_id_ok
            && path_schema_ok
            && stage_ok
            && root_id_ok
            && orig_schema_ok
            && conv_ok
            && task_ok
            && state_ok,
        base_path,
        root_path,
        staged_expected,
        post_bytes,
        post_digest,
    )
    else {
        return Err(ProjectError::os("Invalid write intent envelope"));
    };
    wi_validate_relative_path(&obj["path"])?;
    if !base_path.starts_with('/') || !root_path.starts_with('/') {
        return Err(ProjectError::os("Write intent root must be absolute"));
    }
    let expected_original = match obj["original"].as_str() {
        Some(orig) => Some(
            base64::engine::general_purpose::STANDARD
                .decode(orig.as_bytes())
                .map_err(|_| ProjectError::os("Invalid original file encoding"))?,
        ),
        None => None,
    };
    Ok(ParsedWriteIntent {
        staged_expected,
        post_bytes,
        post_digest,
        expected_original,
    })
}

/// Complete Draft202012 schema + base64 + path validation matching
/// `contracts/project_write_intent_v1.schema.json`.
pub fn wi_validate_record(record: &Value) -> ProjectResult<()> {
    wi_parse_record(record)?;
    Ok(())
}

pub fn wi_digest_b64(data_b64: &str) -> ProjectResult<String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_b64.as_bytes())
        .map_err(|e| ProjectError::value(format!("invalid base64: {e}")))?;
    Ok(blake2b_256_hex(&bytes))
}

/// Evaluate write-intent classification given the already-read current & staged
/// evidence (keeps Python `_read_regular` & `anchored_parent` test hooks intact!).
pub fn wi_classify_decision(
    record: &Value,
    current_b64: Option<&str>,
    current_identity: Option<&[i64]>,
    stage_b64: Option<&str>,
    stage_identity: Option<&[i64]>,
) -> ProjectResult<&'static str> {
    let ParsedWriteIntent {
        staged_expected,
        post_bytes,
        post_digest,
        expected_original,
    } = wi_parse_record(record)?;

    let current_bytes = match current_b64 {
        Some(s) => Some(
            base64::engine::general_purpose::STANDARD
                .decode(s.as_bytes())
                .map_err(|e| ProjectError::os(format!("bad current b64: {e}")))?,
        ),
        None => None,
    };

    if let (Some(ident), Some(cur)) = (current_identity, current_bytes.as_deref()) {
        if ident == staged_expected.as_slice()
            && cur.len() == post_bytes
            && blake2b_256_hex(cur) == post_digest
        {
            return Ok("applied");
        }
    }
    if current_bytes == expected_original {
        if let (Some(s_ident), Some(s_b64)) = (stage_identity, stage_b64) {
            if let Ok(staged) = base64::engine::general_purpose::STANDARD.decode(s_b64.as_bytes()) {
                if s_ident == staged_expected.as_slice()
                    && staged.len() == post_bytes
                    && blake2b_256_hex(&staged) == post_digest
                {
                    return Ok("unpublished");
                }
            }
        }
    }
    Ok("conflict")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_blake2b_256_rfc_vectors() {
        // Matches Python: hashlib.blake2b(b"", digest_size=32).hexdigest()
        assert_eq!(
            blake2b_256_hex(b""),
            "0e5751c026e543b2e8ab2eb06099daa1d1e5df47778f7787faab45cdf12fe3a8"
        );
        // Matches Python: hashlib.blake2b(b"abc", digest_size=32).hexdigest()
        assert_eq!(
            blake2b_256_hex(b"abc"),
            "bddd813c634239723171ef3fee98579b94964e3bb1cb3e427262c8c068d52319"
        );
        // Multi-block (> 128 bytes)
        let long = vec![b'x'; 300];
        let h = blake2b_256_hex(&long);
        assert_eq!(h.len(), 64);
        // Ensure deterministic
        let h2 = blake2b_256_hex(&long);
        assert_eq!(h, h2);
    }
}
