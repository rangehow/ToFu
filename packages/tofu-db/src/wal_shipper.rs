#![forbid(unsafe_code)]
//! Continuous incremental WAL + BLAKE3 content-addressed segment shipper and
//! cryptographic replica verifier.
//!
//! # Architecture
//!
//! - **Incremental O(delta) shipping**: Tracks a durable replication watermark
//!   (`shipper_watermark.json`) storing `authority_uuid`, `last_shipped_sequence`,
//!   and `last_shipped_hash`. Each shipping cycle scans committed BLAKE3-chained
//!   WAL frames strictly after `last_shipped_sequence`, verifies `parent_hash`
//!   continuity against the previous watermark, writes one immutable
//!   BLAKE3-verified WAL chunk (`wal_chunks/seq_<start>_<end>.tdbwalchunk`), and
//!   mirrors any newly created content-addressed block or payload segment files
//!   (`segments/<blake3_hex>`) that do not yet exist in the replica.
//! - **Atomic watermark publication**: Chunks and segments are fsynced BEFORE
//!   atomically replacing `shipper_watermark.json`, so an interrupted ship
//!   replays idempotently with zero data loss or torn state.
//! - **End-to-end cryptographic verification**: [`verify_wal_replica`] replays
//!   every shipped WAL chunk in sequence order, checking each chunk's BLAKE3
//!   integrity digest, every record's `parent_hash -> record_hash` linkage, and
//!   every mirrored segment's BLAKE3 digest.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::control::ControlFile;
use crate::vfs::RealVfs;
use crate::wal::{scan_selected_generation_chain, ActiveLog, WalRecord};

const CHUNK_MAGIC: &[u8; 8] = b"TDBWSHP1";
const WATERMARK_FILENAME: &str = "shipper_watermark.json";
const WAL_CHUNKS_DIR: &str = "wal_chunks";
const SEGMENTS_DIR: &str = "segments";

/// Durable replication watermark stored atomically at `<replica_dir>/shipper_watermark.json`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WalShipWatermark {
    pub format: String,
    pub authority_uuid: String,
    pub base_sequence: u64,
    pub base_hash_hex: String,
    pub last_shipped_sequence: u64,
    pub last_shipped_hash_hex: String,
    pub total_chunks: u64,
    pub total_records: u64,
    pub total_segments: u64,
    pub updated_at_unix_ms: u64,
    /// Active WAL generation at `last_shipped_sequence` so subsequent delta ships
    /// seek directly to `wal_byte_offset` instead of rescanning from byte 0.
    #[serde(default)]
    pub wal_generation: Option<u64>,
    /// Verified byte offset in `wal_generation` immediately after `last_shipped_sequence`.
    #[serde(default)]
    pub wal_byte_offset: u64,
    /// Immutable source relative paths (`blocks/...`, `payload_segments/...`) already
    /// durably mirrored to `segments/<blake3_hex>`, avoiding re-reading and re-hashing
    /// unchanged segments on every delta ship.
    #[serde(default)]
    pub shipped_segments: BTreeMap<String, String>,
}

/// Metrics produced by a single [`ship_incremental_wal`] cycle.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WalShipMetrics {
    pub authority_uuid: String,
    pub from_sequence: u64,
    pub to_sequence: u64,
    pub shipped_records: u64,
    pub shipped_wal_bytes: u64,
    pub shipped_segments: u64,
    pub skipped_existing_segments: u64,
    pub shipped_segment_bytes: u64,
    pub chunk_filename: Option<String>,
}

/// Result of verifying a replica's shipped WAL chunks and content-addressed segments.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WalReplicaVerification {
    pub authority_uuid: String,
    pub verified_chunks: u64,
    pub verified_records: u64,
    pub verified_segments: u64,
    pub highest_sequence: u64,
    pub tip_hash_hex: String,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn hex_decode_32(hex: &str) -> io::Result<[u8; 32]> {
    if hex.len() != 64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected 64-char hex digest",
        ));
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let s = std::str::from_utf8(chunk)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf8 hex"))?;
        out[idx] = u8::from_str_radix(s, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid hex digit"))?;
    }
    Ok(out)
}

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn sync_dir(dir: &Path) -> io::Result<()> {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
    Ok(())
}

/// Atomically write and fsync `path`, leaving parent directory fsync to the caller
/// so a batch of segment writes pays one parent-directory `fsync` instead of N.
fn write_file_atomic_synced_no_dir_sync(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "target file must have a parent",
        )
    })?;
    fs::create_dir_all(parent)?;
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!(
        "tmp.{}.{}.{}",
        std::process::id(),
        now_unix_ms(),
        seq
    ));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn write_file_atomic_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "target file must have a parent",
        )
    })?;
    write_file_atomic_synced_no_dir_sync(path, bytes)?;
    sync_dir(parent)
}

/// Encode a contiguous sequence of committed `WalRecord`s into a self-verifying
/// binary chunk framed with `CHUNK_MAGIC` and a trailing 32-byte BLAKE3 digest.
fn encode_wal_chunk(authority_uuid: &str, records: &[WalRecord]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(CHUNK_MAGIC);
    let uuid_bytes = authority_uuid.as_bytes();
    body.extend_from_slice(&(uuid_bytes.len() as u32).to_le_bytes());
    body.extend_from_slice(uuid_bytes);
    body.extend_from_slice(&(records.len() as u32).to_le_bytes());
    for rec in records {
        body.extend_from_slice(&rec.sequence.to_le_bytes());
        body.extend_from_slice(&rec.parent_hash);
        body.extend_from_slice(&rec.record_hash);
        body.extend_from_slice(&(rec.payload.len() as u32).to_le_bytes());
        body.extend_from_slice(&rec.payload);
    }
    let digest = blake3::hash(&body);
    body.extend_from_slice(digest.as_bytes());
    body
}

/// Decode and BLAKE3-verify one WAL chunk written by [`encode_wal_chunk`].
fn decode_wal_chunk(raw: &[u8]) -> io::Result<(String, Vec<WalRecord>)> {
    if raw.len() < CHUNK_MAGIC.len() + 4 + 4 + 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wal chunk is truncated",
        ));
    }
    let (body, trailer) = raw.split_at(raw.len() - 32);
    let expected = blake3::hash(body);
    if expected.as_bytes() != trailer {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wal chunk BLAKE3 digest mismatch (corrupted or tampered)",
        ));
    }
    if &body[..8] != CHUNK_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wal chunk magic mismatch",
        ));
    }
    let mut off = 8usize;
    let uuid_len_bytes: [u8; 4] = body[off..off + 4]
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "wal chunk uuid_len truncated"))?;
    let uuid_len = u32::from_le_bytes(uuid_len_bytes) as usize;
    off += 4;
    if off + uuid_len + 4 > body.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wal chunk uuid truncated",
        ));
    }
    let authority_uuid = std::str::from_utf8(&body[off..off + uuid_len])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid uuid utf8"))?
        .to_owned();
    off += uuid_len;
    let count_bytes: [u8; 4] = body[off..off + 4]
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "wal chunk count truncated"))?;
    let count = u32::from_le_bytes(count_bytes) as usize;
    off += 4;

    let mut records = Vec::with_capacity(count);
    for _ in 0..count {
        if off + 8 + 32 + 32 + 4 > body.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "wal chunk record header truncated",
            ));
        }
        let seq_bytes: [u8; 8] = body[off..off + 8].try_into().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "wal chunk sequence truncated")
        })?;
        let sequence = u64::from_le_bytes(seq_bytes);
        off += 8;
        let mut parent_hash = [0u8; 32];
        parent_hash.copy_from_slice(&body[off..off + 32]);
        off += 32;
        let mut record_hash = [0u8; 32];
        record_hash.copy_from_slice(&body[off..off + 32]);
        off += 32;
        let payload_len_bytes: [u8; 4] = body[off..off + 4].try_into().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "wal chunk payload_len truncated",
            )
        })?;
        let payload_len = u32::from_le_bytes(payload_len_bytes) as usize;
        off += 4;
        if off + payload_len > body.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "wal chunk record payload truncated",
            ));
        }
        let payload = body[off..off + payload_len].to_vec();
        off += payload_len;
        records.push(WalRecord {
            sequence,
            parent_hash,
            record_hash,
            payload,
            end_offset: 0,
        });
    }
    if off != body.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "wal chunk has trailing unparsed bytes",
        ));
    }
    Ok((authority_uuid, records))
}

fn collect_immutable_segment_files(source_data_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut files = Vec::new();
    for subdir in ["blocks", "payload_segments"] {
        let root = source_data_dir.join(subdir);
        if !root.is_dir() {
            continue;
        }
        let mut stack = vec![(subdir.to_owned(), root)];
        while let Some((rel_dir, dir)) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.starts_with('.') || name.contains(".tmp") {
                    continue;
                }
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                let rel = format!("{rel_dir}/{name}");
                if file_type.is_dir() {
                    stack.push((rel, path));
                } else if file_type.is_file() {
                    files.push((rel, path));
                }
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

/// Runs one incremental shipping pass from `source_data_dir` into `replica_dir`.
///
/// Ships only committed WAL frames strictly newer than `shipper_watermark.json`
/// (seeking directly to `wal_byte_offset` when the WAL generation matches) plus
/// any content-addressed immutable block/payload-segment files not yet mirrored
/// in `<replica_dir>/segments/`, batching one directory `fsync` per directory.
pub fn ship_incremental_wal(
    source_data_dir: &Path,
    replica_dir: &Path,
) -> io::Result<WalShipMetrics> {
    fs::create_dir_all(replica_dir.join(WAL_CHUNKS_DIR))?;
    fs::create_dir_all(replica_dir.join(SEGMENTS_DIR))?;

    let mut control = ControlFile::open(source_data_dir)?;
    let state = control.read_current()?;
    let authority_uuid = state.authority_uuid.to_string();

    let watermark_path = replica_dir.join(WATERMARK_FILENAME);
    let existing_wm: Option<WalShipWatermark> = if watermark_path.is_file() {
        let raw = fs::read_to_string(&watermark_path)?;
        let wm: WalShipWatermark = serde_json::from_str(&raw)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if wm.authority_uuid != authority_uuid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "replica authority_uuid {} does not match source {}",
                    wm.authority_uuid, authority_uuid
                ),
            ));
        }
        Some(wm)
    } else {
        None
    };

    let from_sequence = existing_wm
        .as_ref()
        .map_or(state.checkpoint_sequence, |wm| wm.last_shipped_sequence);
    let mut expected_prev_hash = match &existing_wm {
        Some(wm) => hex_decode_32(&wm.last_shipped_hash_hex)?,
        None => state.checkpoint_hash,
    };

    let vfs: Arc<dyn crate::vfs::Vfs> = Arc::new(RealVfs);
    let mut active = ActiveLog::open_generation_with_vfs(
        source_data_dir,
        state.active_log_generation,
        Arc::clone(&vfs),
    )?;

    let can_seek_delta = existing_wm.as_ref().is_some_and(|wm| {
        wm.wal_generation == Some(state.active_log_generation)
            && wm.wal_byte_offset <= active.len()
            && state
                .sealed_log
                .as_ref()
                .is_none_or(|sealed| from_sequence >= sealed.terminal_sequence)
    });

    let (delta_records, next_wal_offset) = if let Some(start_offset) = can_seek_delta
        .then(|| existing_wm.as_ref().map(|wm| wm.wal_byte_offset))
        .flatten()
    {
        let recovery = active.scan_from_offset(
            start_offset,
            from_sequence,
            expected_prev_hash,
            state.durable_sequence,
        )?;
        let next_offset = recovery
            .records
            .last()
            .map_or(start_offset, |rec| rec.end_offset);
        (recovery.records, next_offset)
    } else {
        let scanned =
            scan_selected_generation_chain(source_data_dir, &state, &mut active, Arc::clone(&vfs))?;
        let active_records = &scanned.recovery.records[scanned.predecessor_record_count..];
        let next_offset = active_records.last().map_or(0, |rec| rec.end_offset);
        let delta: Vec<WalRecord> = scanned
            .recovery
            .records
            .into_iter()
            .filter(|rec| rec.sequence > from_sequence)
            .collect();
        (delta, next_offset)
    };

    // Verify strict BLAKE3 parent_hash chain continuity before writing anything.
    let mut expected_seq = from_sequence;
    for rec in &delta_records {
        expected_seq = expected_seq.saturating_add(1);
        if rec.sequence != expected_seq {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "WAL sequence gap while shipping: expected {expected_seq}, got {}",
                    rec.sequence
                ),
            ));
        }
        if rec.parent_hash != expected_prev_hash {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("WAL parent_hash discontinuity at sequence {}", rec.sequence),
            ));
        }
        expected_prev_hash = rec.record_hash;
    }

    // 1. Ship any new immutable content-addressed block / payload segment files (O(delta)).
    let seg_dir = replica_dir.join(SEGMENTS_DIR);
    let mut shipped_segments = 0u64;
    let mut skipped_existing_segments = 0u64;
    let mut shipped_segment_bytes = 0u64;
    let mut seen_digests = BTreeSet::new();
    let prev_shipped_segments = existing_wm.as_ref().map(|wm| &wm.shipped_segments);
    let mut next_shipped_segments = BTreeMap::new();
    let mut seg_dir_dirty = false;

    for (rel_path, src_path) in collect_immutable_segment_files(source_data_dir) {
        if let Some(known_digest) = prev_shipped_segments.and_then(|map| map.get(&rel_path)) {
            next_shipped_segments.insert(rel_path, known_digest.clone());
            if seen_digests.insert(known_digest.clone()) {
                skipped_existing_segments += 1;
            }
            continue;
        }
        let bytes = match fs::read(&src_path) {
            Ok(b) => b,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let digest_hex = blake3::hash(&bytes).to_hex().to_string();
        next_shipped_segments.insert(rel_path, digest_hex.clone());
        if !seen_digests.insert(digest_hex.clone()) {
            continue;
        }
        let dst = seg_dir.join(&digest_hex);
        if dst.is_file() {
            skipped_existing_segments += 1;
            continue;
        }
        write_file_atomic_synced_no_dir_sync(&dst, &bytes)?;
        seg_dir_dirty = true;
        shipped_segments += 1;
        shipped_segment_bytes += bytes.len() as u64;
    }
    if seg_dir_dirty {
        sync_dir(&seg_dir)?;
    }

    // 2. Write BLAKE3-verified incremental WAL chunk when new frames exist.
    let mut chunk_filename = None;
    let mut shipped_wal_bytes = 0u64;
    let to_sequence = delta_records
        .last()
        .map_or(from_sequence, |rec| rec.sequence);
    if let Some(first_rec) = delta_records.first() {
        let start_seq = first_rec.sequence;
        let filename = format!("seq_{start_seq:020}_{to_sequence:020}.tdbwalchunk");
        let chunk_bytes = encode_wal_chunk(&authority_uuid, &delta_records);
        shipped_wal_bytes = chunk_bytes.len() as u64;
        write_file_atomic_synced(
            &replica_dir.join(WAL_CHUNKS_DIR).join(&filename),
            &chunk_bytes,
        )?;
        chunk_filename = Some(filename);
    }

    // 3. Atomically advance the durable watermark once chunk & segments are synced.
    let total_chunks =
        existing_wm.as_ref().map_or(0, |wm| wm.total_chunks) + u64::from(chunk_filename.is_some());
    let total_records =
        existing_wm.as_ref().map_or(0, |wm| wm.total_records) + delta_records.len() as u64;
    let total_segments = existing_wm.as_ref().map_or(0, |wm| wm.total_segments) + shipped_segments;
    let (base_sequence, base_hash_hex) = match &existing_wm {
        Some(wm) => (wm.base_sequence, wm.base_hash_hex.clone()),
        None => (
            state.checkpoint_sequence,
            hex_encode(&state.checkpoint_hash),
        ),
    };
    let next_wm = WalShipWatermark {
        format: "tofu-db.wal-shipper.v1".to_owned(),
        authority_uuid: authority_uuid.clone(),
        base_sequence,
        base_hash_hex,
        last_shipped_sequence: to_sequence,
        last_shipped_hash_hex: hex_encode(&expected_prev_hash),
        total_chunks,
        total_records,
        total_segments,
        updated_at_unix_ms: now_unix_ms(),
        wal_generation: Some(state.active_log_generation),
        wal_byte_offset: next_wal_offset,
        shipped_segments: next_shipped_segments,
    };
    let wm_bytes = serde_json::to_vec_pretty(&next_wm)
        .map_err(|err| io::Error::other(format!("serialize watermark: {err}")))?;
    write_file_atomic_synced(&watermark_path, &wm_bytes)?;

    Ok(WalShipMetrics {
        authority_uuid,
        from_sequence,
        to_sequence,
        shipped_records: delta_records.len() as u64,
        shipped_wal_bytes,
        shipped_segments,
        skipped_existing_segments,
        shipped_segment_bytes,
        chunk_filename,
    })
}

/// Cryptographically verifies an entire WAL + BLAKE3 segment replica directory:
/// - Validates `shipper_watermark.json`
/// - Replays every `wal_chunks/*.tdbwalchunk` verifying BLAKE3 chunk integrity
///   and continuous `sequence` + `parent_hash -> record_hash` chaining up to the
///   published watermark tip
/// - Re-hashes every content-addressed file in `segments/<blake3_hex>`
pub fn verify_wal_replica(replica_dir: &Path) -> io::Result<WalReplicaVerification> {
    let wm_raw = fs::read_to_string(replica_dir.join(WATERMARK_FILENAME))?;
    let wm: WalShipWatermark = serde_json::from_str(&wm_raw)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    let mut expected_seq = wm.base_sequence;
    let mut expected_hash = hex_decode_32(&wm.base_hash_hex)?;

    let chunks_dir = replica_dir.join(WAL_CHUNKS_DIR);
    let mut chunk_paths: Vec<PathBuf> = fs::read_dir(&chunks_dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext == "tdbwalchunk")
        })
        .collect();
    chunk_paths.sort();

    let mut verified_chunks = 0u64;
    let mut verified_records = 0u64;
    for chunk_path in chunk_paths {
        let raw = fs::read(&chunk_path)?;
        let (chunk_uuid, records) = decode_wal_chunk(&raw)?;
        if chunk_uuid != wm.authority_uuid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "chunk {} authority_uuid {chunk_uuid} != watermark {}",
                    chunk_path.display(),
                    wm.authority_uuid
                ),
            ));
        }
        for rec in records {
            expected_seq = expected_seq.saturating_add(1);
            if rec.sequence != expected_seq {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "chunk {} sequence mismatch: expected {expected_seq}, got {}",
                        chunk_path.display(),
                        rec.sequence
                    ),
                ));
            }
            if rec.parent_hash != expected_hash {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "chunk {} broken BLAKE3 hash chain at sequence {}",
                        chunk_path.display(),
                        rec.sequence
                    ),
                ));
            }
            expected_hash = rec.record_hash;
            verified_records += 1;
        }
        verified_chunks += 1;
    }

    let tip_hash_hex = hex_encode(&expected_hash);
    if expected_seq != wm.last_shipped_sequence || tip_hash_hex != wm.last_shipped_hash_hex {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "replica tip ({expected_seq}, {tip_hash_hex}) does not match watermark ({}, {})",
                wm.last_shipped_sequence, wm.last_shipped_hash_hex
            ),
        ));
    }

    let mut verified_segments = 0u64;
    let seg_dir = replica_dir.join(SEGMENTS_DIR);
    if seg_dir.is_dir() {
        for entry in fs::read_dir(&seg_dir)?.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') || name.contains(".tmp") {
                continue;
            }
            let bytes = fs::read(&path)?;
            let actual = blake3::hash(&bytes).to_hex().to_string();
            if actual != name {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "segment {} failed BLAKE3 verification (actual {actual})",
                        path.display()
                    ),
                ));
            }
            verified_segments += 1;
        }
    }

    Ok(WalReplicaVerification {
        authority_uuid: wm.authority_uuid,
        verified_chunks,
        verified_records,
        verified_segments,
        highest_sequence: expected_seq,
        tip_hash_hex,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::AuthorityDatabase;
    use crate::entity::EntityKey;

    #[test]
    fn incremental_wal_ship_chains_batches_dedups_segments_and_detects_tampering() {
        let src_dir = tempfile::tempdir().unwrap();
        let rep_dir = tempfile::tempdir().unwrap();

        let mut db = AuthorityDatabase::initialize(src_dir.path()).unwrap();

        // Batch 1: commit 2 transactions.
        for i in 0..2u64 {
            let mut tx = db.begin(1, 1).unwrap();
            let key = EntityKey::new(1, 1, "ship_test", format!("k{i}").as_bytes()).unwrap();
            db.entity_put(&mut tx, key, format!("payload-batch1-{i}").into_bytes())
                .unwrap();
            db.commit(tx).unwrap();
        }

        let ship1 = ship_incremental_wal(src_dir.path(), rep_dir.path()).unwrap();
        assert!(ship1.shipped_records >= 2);
        assert!(ship1.chunk_filename.is_some());
        let first_chunk = ship1.chunk_filename.clone().unwrap();

        // Idempotent no-op ship immediately after produces zero duplicate chunks.
        let ship_noop = ship_incremental_wal(src_dir.path(), rep_dir.path()).unwrap();
        assert_eq!(ship_noop.shipped_records, 0);
        assert!(ship_noop.chunk_filename.is_none());

        // Batch 2: commit 3 more transactions and ship incrementally.
        for i in 2..5u64 {
            let mut tx = db.begin(1, 1).unwrap();
            let key = EntityKey::new(1, 1, "ship_test", format!("k{i}").as_bytes()).unwrap();
            db.entity_put(&mut tx, key, format!("payload-batch2-{i}").into_bytes())
                .unwrap();
            db.commit(tx).unwrap();
        }

        let ship2 = ship_incremental_wal(src_dir.path(), rep_dir.path()).unwrap();
        assert_eq!(ship2.from_sequence, ship1.to_sequence);
        assert!(ship2.shipped_records >= 3);
        assert!(ship2.chunk_filename.is_some());

        // Verify complete replica chain + segment hashes.
        let verified = verify_wal_replica(rep_dir.path()).unwrap();
        assert_eq!(verified.verified_chunks, 2);
        assert_eq!(
            verified.verified_records,
            ship1.shipped_records + ship2.shipped_records
        );
        assert_eq!(verified.highest_sequence, ship2.to_sequence);

        // Single-byte tamper in chunk 1 must be caught immediately by BLAKE3 check.
        let chunk_path = rep_dir.path().join(WAL_CHUNKS_DIR).join(first_chunk);
        let mut corrupted = fs::read(&chunk_path).unwrap();
        corrupted[10] ^= 0xFF;
        fs::write(&chunk_path, corrupted).unwrap();
        let err = verify_wal_replica(rep_dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn delta_shipping_preserves_replica_parity_across_multi_tx_and_generation_rotations() {
        let src_dir = tempfile::tempdir().unwrap();
        let rep_dir = tempfile::tempdir().unwrap();

        let mut db = AuthorityDatabase::initialize(src_dir.path()).unwrap();
        // Disable deferred write overlay so checkpoint rotates generations cleanly
        // without injecting an unshipped overlay-merge commit before retiring gen 1.
        db.set_write_overlay_for_test(false);

        // Batch 1 in generation 1.
        for i in 0..3u64 {
            let mut tx = db.begin(1, 1).unwrap();
            let key = EntityKey::new(1, 1, "rot_ship", format!("g1-a-{i}").as_bytes()).unwrap();
            db.entity_put(&mut tx, key, format!("gen1-batch1-{i}").into_bytes())
                .unwrap();
            db.commit(tx).unwrap();
        }
        let s1 = ship_incremental_wal(src_dir.path(), rep_dir.path()).unwrap();
        let wm1: WalShipWatermark = serde_json::from_str(
            &fs::read_to_string(rep_dir.path().join(WATERMARK_FILENAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(wm1.wal_generation, Some(1));
        assert!(wm1.wal_byte_offset > 0);

        // Batch 2 in generation 1: seeks directly to wm1.wal_byte_offset and skips already-shipped segments.
        for i in 0..4u64 {
            let mut tx = db.begin(1, 1).unwrap();
            let key = EntityKey::new(1, 1, "rot_ship", format!("g1-b-{i}").as_bytes()).unwrap();
            db.entity_put(&mut tx, key, format!("gen1-batch2-{i}").into_bytes())
                .unwrap();
            db.commit(tx).unwrap();
        }
        let s2 = ship_incremental_wal(src_dir.path(), rep_dir.path()).unwrap();
        assert_eq!(s2.from_sequence, s1.to_sequence);
        assert!(s2.shipped_records >= 4);
        assert!(s2.skipped_existing_segments >= s1.shipped_segments);
        let wm2: WalShipWatermark = serde_json::from_str(
            &fs::read_to_string(rep_dir.path().join(WATERMARK_FILENAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(wm2.wal_generation, Some(1));
        assert!(wm2.wal_byte_offset > wm1.wal_byte_offset);

        // Force a checkpoint + WAL generation rotation, flushing immutable block segments to disk,
        // then commit batch 3 in the new generation.
        db.checkpoint_for_test().unwrap();
        for i in 0..3u64 {
            let mut tx = db.begin(1, 1).unwrap();
            let key = EntityKey::new(1, 1, "rot_ship", format!("g2-a-{i}").as_bytes()).unwrap();
            db.entity_put(&mut tx, key, format!("gen2-batch3-{i}").into_bytes())
                .unwrap();
            db.commit(tx).unwrap();
        }
        let s3 = ship_incremental_wal(src_dir.path(), rep_dir.path()).unwrap();
        assert_eq!(s3.from_sequence, s2.to_sequence);
        assert!(s3.shipped_records >= 3);
        let wm3: WalShipWatermark = serde_json::from_str(
            &fs::read_to_string(rep_dir.path().join(WATERMARK_FILENAME)).unwrap(),
        )
        .unwrap();
        assert!(wm3.wal_generation.unwrap() > wm2.wal_generation.unwrap());
        assert!(wm3.wal_byte_offset > 0);
        assert!(!wm3.shipped_segments.is_empty());

        // Batch 4 in the new generation: O(delta) seek in rotated generation and segment skip.
        for i in 0..2u64 {
            let mut tx = db.begin(1, 1).unwrap();
            let key = EntityKey::new(1, 1, "rot_ship", format!("g2-b-{i}").as_bytes()).unwrap();
            db.entity_put(&mut tx, key, format!("gen2-batch4-{i}").into_bytes())
                .unwrap();
            db.commit(tx).unwrap();
        }
        let s4 = ship_incremental_wal(src_dir.path(), rep_dir.path()).unwrap();
        assert_eq!(s4.from_sequence, s3.to_sequence);
        assert!(s4.shipped_records >= 2);
        assert!(s4.skipped_existing_segments >= s3.shipped_segments);
        let wm4: WalShipWatermark = serde_json::from_str(
            &fs::read_to_string(rep_dir.path().join(WATERMARK_FILENAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(wm4.wal_generation, wm3.wal_generation);
        assert!(wm4.wal_byte_offset > wm3.wal_byte_offset);

        // Full cryptographic verification of all 4 chunks + all segments across generation boundary.
        let verified = verify_wal_replica(rep_dir.path()).unwrap();
        assert_eq!(verified.verified_chunks, 4);
        assert_eq!(
            verified.verified_records,
            s1.shipped_records + s2.shipped_records + s3.shipped_records + s4.shipped_records
        );
        assert_eq!(verified.highest_sequence, s4.to_sequence);
    }
}
