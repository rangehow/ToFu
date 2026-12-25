//! Durable, BLAKE3-verified mark-1 confirmation state for online GC.
//!
//! Persisting completed mark-1 segment dead bitsets (bound strictly to the
//! immutable installed `payload_manifest_block_id`, `mark_fingerprint`, and
//! per-segment immutable witnesses) prevents daemon restarts from erasing
//! multi-minute mark passes and leaving catalog-saturated stores stuck at
//! `consolidations=0`.
//!
//! Safety (Rules S1 / S4):
//! - Fail-closed on missing, truncated, corrupt, or checksum-mismatched files.
//! - Rejected unless `payload_manifest_block_id` matches the live installed
//!   manifest block ID and every segment's `(segment_id, file_bytes,
//!   block_count, first_block_id, last_block_id)` matches the live catalog.
//! - On the next epoch, blocks are confirmed dead ONLY if dead in BOTH the
//!   restored mark-1 bitset AND the newly built mark-2 live set.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::Path;

use uuid::Uuid;

use super::{
    ensure_directory, MARKS_DIRECTORY, PREVIOUS_MARKS_DIRECTORY, SUSPECTS_DIRECTORIES,
    WORK_DIRECTORY,
};
use crate::backup_gc::is_spill_entry_name;
use crate::block::{BlockId, BlockStore};
use crate::payload_manifest::PayloadSegmentReference;
use crate::vfs::{sync_directory_barrier, OpenRequest, Vfs};

const MARK_CONFIRMATION_MAGIC: &[u8; 16] = b"TOFU_OGC_MARK1\x01\x00";
const MARK_CONFIRMATION_FILE: &str = "mark-confirmation.v1";
const MARK_CONFIRMATION_TEMP: &str = "mark-confirmation.v1.tmp";

/// Cached immutable-segment liveness summary from the previous epoch's mark
/// set, keyed by `(segment_id, reference witnesses)` and valid whenever
/// `mark_fingerprint` is unchanged.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CachedSegmentScan {
    pub(super) file_bytes: u64,
    pub(super) block_count: u32,
    pub(super) first_block_id: BlockId,
    pub(super) last_block_id: BlockId,
    pub(super) digest: [u8; 32],
    pub(super) dead_bits: Vec<u8>,
    pub(super) dead_blocks: usize,
    pub(super) live_blocks: usize,
    pub(super) total_dead_bytes: u64,
    pub(super) total_live_bytes: u64,
    pub(super) contains_protected_manifest: bool,
}

/// Restored mark-1 confirmation state hydrated on the first epoch after a restart.
pub(super) struct RestoredMarkConfirmation {
    pub(super) payload_manifest_block_id: BlockId,
    pub(super) mark_fingerprint: [u8; 32],
    pub(super) segment_dead: BTreeMap<Uuid, [u8; 32]>,
    pub(super) segment_dead_bits: BTreeMap<Uuid, Vec<u8>>,
    pub(super) segment_scan_cache: BTreeMap<Uuid, CachedSegmentScan>,
}

/// Digest of a segment's dead set: its sorted block IDs absent from the sorted
/// retained ones. Two marks confirm a segment's dead blocks when their digests
/// agree; 32 bytes per segment replace the sets themselves, so confirmation
/// tracks every catalogued segment without a count.
#[cfg(test)]
pub(super) fn dead_set_digest(block_ids: &[BlockId], retained_ids: &[BlockId]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tofu-db:online-gc:segment-dead-set:v1\0");
    for block_id in block_ids {
        if retained_ids.binary_search(block_id).is_err() {
            hasher.update(&block_id.0);
        }
    }
    *hasher.finalize().as_bytes()
}

/// Bitset-driven equivalent of `dead_set_digest`: computes the identical BLAKE3
/// digest directly from a packed 1-bit-per-position `live_bits` slice without
/// cloning or allocating a `retained_ids` vector.
pub(super) fn dead_set_digest_from_live_bits(block_ids: &[BlockId], live_bits: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tofu-db:online-gc:segment-dead-set:v1\0");
    for (pos, block_id) in block_ids.iter().enumerate() {
        let is_live = live_bits
            .get(pos >> 3)
            .is_some_and(|byte| (byte & (1_u8 << (pos & 7))) != 0);
        if !is_live {
            hasher.update(&block_id.0);
        }
    }
    *hasher.finalize().as_bytes()
}

/// Best-effort removal of the online collector's ephemeral per-epoch spill
/// runs. Only files the collector itself names are touched; anything else is
/// left in place. The BLAKE3-verified `subtree-cache` and `mark-confirmation.v1`
/// are preserved across clean restarts so restarts neither re-walk unchanged
/// Merkle subtrees nor erase completed mark-1 confirmation state.
pub(crate) fn wipe_work_directories(data_dir: &Path, vfs: &dyn Vfs) {
    let work = data_dir.join(WORK_DIRECTORY);
    for leaf in [
        MARKS_DIRECTORY,
        PREVIOUS_MARKS_DIRECTORY,
        SUSPECTS_DIRECTORIES[0],
        SUSPECTS_DIRECTORIES[1],
    ] {
        let runs = work.join(leaf).join("gc-runs");
        let Ok(entries) = vfs.read_directory(&runs) else {
            continue;
        };
        for path in entries {
            let removable = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_spill_entry_name);
            if removable {
                let _ = vfs.remove_file(&path);
            }
        }
        let _ = sync_directory_barrier(vfs, &runs);
    }
}

fn encode(
    payload_manifest_block_id: BlockId,
    mark_fingerprint: [u8; 32],
    segments: &BTreeMap<Uuid, CachedSegmentScan>,
) -> io::Result<Vec<u8>> {
    let seg_count = u32::try_from(segments.len())
        .map_err(|_| io::Error::other("online GC segment scan cache count exceeds u32::MAX"))?;
    let mut out = Vec::with_capacity(16 + 32 + 32 + 4 + segments.len() * 192 + 32);
    out.extend_from_slice(MARK_CONFIRMATION_MAGIC);
    out.extend_from_slice(&payload_manifest_block_id.0);
    out.extend_from_slice(&mark_fingerprint);
    out.extend_from_slice(&seg_count.to_le_bytes());
    for (segment_id, scan) in segments {
        let bits_len = u32::try_from(scan.dead_bits.len())
            .map_err(|_| io::Error::other("online GC segment dead bitset exceeds u32::MAX"))?;
        out.extend_from_slice(segment_id.as_bytes());
        out.extend_from_slice(&scan.file_bytes.to_le_bytes());
        out.extend_from_slice(&scan.block_count.to_le_bytes());
        out.extend_from_slice(&scan.first_block_id.0);
        out.extend_from_slice(&scan.last_block_id.0);
        out.extend_from_slice(&scan.digest);
        out.extend_from_slice(&(scan.dead_blocks as u64).to_le_bytes());
        out.extend_from_slice(&(scan.live_blocks as u64).to_le_bytes());
        out.extend_from_slice(&scan.total_dead_bytes.to_le_bytes());
        out.extend_from_slice(&scan.total_live_bytes.to_le_bytes());
        out.push(u8::from(scan.contains_protected_manifest));
        out.extend_from_slice(&bits_len.to_le_bytes());
        out.extend_from_slice(&scan.dead_bits);
    }
    let checksum = blake3::hash(&out);
    out.extend_from_slice(checksum.as_bytes());
    Ok(out)
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn take_array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let slice = self.take(N)?;
        let mut arr = [0_u8; N];
        arr.copy_from_slice(slice);
        Some(arr)
    }

    fn take_u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take_array::<4>()?))
    }

    fn take_u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take_array::<8>()?))
    }
}

fn decode_verified(
    bytes: &[u8],
    expected_manifest_block_id: BlockId,
    installed_segments: &HashMap<Uuid, PayloadSegmentReference>,
) -> Option<RestoredMarkConfirmation> {
    if bytes.len() < 16 + 32 + 32 + 4 + 32 {
        return None;
    }
    let body_len = bytes.len() - 32;
    let expected_checksum = blake3::hash(&bytes[..body_len]);
    if expected_checksum.as_bytes() != &bytes[body_len..] {
        return None;
    }
    let mut reader = Reader {
        bytes: &bytes[..body_len],
        pos: 0,
    };
    if reader.take(16)? != MARK_CONFIRMATION_MAGIC {
        return None;
    }
    let manifest_block_id = BlockId(reader.take_array::<32>()?);
    if manifest_block_id != expected_manifest_block_id {
        return None;
    }
    let mark_fingerprint = reader.take_array::<32>()?;
    let seg_count = reader.take_u32()? as usize;
    let mut segment_dead = BTreeMap::new();
    let mut segment_dead_bits = BTreeMap::new();
    let mut segment_scan_cache = BTreeMap::new();

    for _ in 0..seg_count {
        let segment_id = Uuid::from_bytes(reader.take_array::<16>()?);
        let file_bytes = reader.take_u64()?;
        let block_count = reader.take_u32()?;
        let first_block_id = BlockId(reader.take_array::<32>()?);
        let last_block_id = BlockId(reader.take_array::<32>()?);
        let digest = reader.take_array::<32>()?;
        let dead_blocks = usize::try_from(reader.take_u64()?).ok()?;
        let live_blocks = usize::try_from(reader.take_u64()?).ok()?;
        let total_dead_bytes = reader.take_u64()?;
        let total_live_bytes = reader.take_u64()?;
        let contains_protected_manifest = match reader.take(1)?[0] {
            0 => false,
            1 => true,
            _ => return None,
        };
        let bits_len = reader.take_u32()? as usize;
        let expected_bits_len = (block_count as usize).div_ceil(8);
        if bits_len != expected_bits_len {
            return None;
        }
        let dead_bits = reader.take(bits_len)?.to_vec();
        if dead_blocks.saturating_add(live_blocks) != block_count as usize {
            return None;
        }

        // Bind every restored segment entry strictly to the live immutable catalog.
        let Some(reference) = installed_segments.get(&segment_id) else {
            continue;
        };
        if reference.file_bytes != file_bytes
            || reference.block_count != block_count
            || reference.first_block_id != first_block_id
            || reference.last_block_id != last_block_id
        {
            return None;
        }
        if dead_blocks != 0 {
            segment_dead.insert(segment_id, digest);
            segment_dead_bits.insert(segment_id, dead_bits.clone());
        }
        segment_scan_cache.insert(
            segment_id,
            CachedSegmentScan {
                file_bytes,
                block_count,
                first_block_id,
                last_block_id,
                digest,
                dead_bits,
                dead_blocks,
                live_blocks,
                total_dead_bytes,
                total_live_bytes,
                contains_protected_manifest,
            },
        );
    }
    if reader.pos != reader.bytes.len() {
        return None;
    }
    Some(RestoredMarkConfirmation {
        payload_manifest_block_id: manifest_block_id,
        mark_fingerprint,
        segment_dead,
        segment_dead_bits,
        segment_scan_cache,
    })
}

/// Atomically persists mark-1 confirmation state bound to
/// `(payload_manifest_block_id, mark_fingerprint)`. Clears any stale file when
/// no manifest or mark fingerprint is present.
pub(super) fn save(
    data_dir: &Path,
    vfs: &dyn Vfs,
    payload_manifest_block_id: Option<BlockId>,
    mark_fingerprint: Option<[u8; 32]>,
    segments: &BTreeMap<Uuid, CachedSegmentScan>,
) -> io::Result<()> {
    let work_dir = data_dir.join(WORK_DIRECTORY);
    let final_path = work_dir.join(MARK_CONFIRMATION_FILE);
    let temp_path = work_dir.join(MARK_CONFIRMATION_TEMP);
    let (Some(manifest_id), Some(fingerprint)) = (payload_manifest_block_id, mark_fingerprint)
    else {
        let _ = vfs.remove_file(&final_path);
        return Ok(());
    };
    if segments.is_empty() {
        let _ = vfs.remove_file(&final_path);
        return Ok(());
    }
    let parent_gc = data_dir.join("authority-gc");
    ensure_directory(&parent_gc, data_dir, vfs)?;
    ensure_directory(&work_dir, &parent_gc, vfs)?;
    let encoded = encode(manifest_id, fingerprint, segments)?;
    let write_result = (|| -> io::Result<()> {
        let mut file = vfs.open(
            &temp_path,
            OpenRequest {
                read: false,
                write: true,
                create: true,
                create_new: false,
                truncate: true,
            },
        )?;
        file.write_all_at(0, &encoded)?;
        file.sync_data()?;
        drop(file);
        match vfs.rename(&temp_path, &final_path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                vfs.remove_file(&final_path)?;
                vfs.rename(&temp_path, &final_path)?;
            }
            Err(error) => return Err(error),
        }
        sync_directory_barrier(vfs, &work_dir)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = vfs.remove_file(&temp_path);
    }
    write_result
}

/// Loads persisted mark-1 confirmation state fail-closed if and only if the file
/// checksum verifies, `payload_manifest_block_id` matches the live immutable
/// manifest block ID, and all restored segment witnesses match the live catalog.
pub(super) fn load(
    data_dir: &Path,
    vfs: &dyn Vfs,
    blocks: &BlockStore,
    current_manifest_block_id: Option<BlockId>,
) -> Option<RestoredMarkConfirmation> {
    let expected_manifest_id = current_manifest_block_id?;
    let manifest = blocks.installed_payload_manifest().ok()??;
    if manifest.segments.is_empty() {
        return None;
    }
    let path = data_dir.join(WORK_DIRECTORY).join(MARK_CONFIRMATION_FILE);
    let mut file = vfs
        .open(
            &path,
            OpenRequest {
                read: true,
                ..Default::default()
            },
        )
        .ok()?;
    let len = usize::try_from(file.len().ok()?).ok()?;
    let bytes = file.read_all(len).ok()?;
    let installed: HashMap<Uuid, PayloadSegmentReference> = manifest
        .segments
        .into_iter()
        .map(|reference| (reference.segment_id, reference))
        .collect();
    decode_verified(&bytes, expected_manifest_id, &installed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::DeterministicVfs;

    fn sample_ref(id: Uuid) -> PayloadSegmentReference {
        PayloadSegmentReference {
            segment_id: id,
            shard: 0,
            payload_bytes: 3840,
            file_bytes: 4096,
            block_count: 10,
            first_block_id: BlockId([1; 32]),
            last_block_id: BlockId([2; 32]),
        }
    }

    #[test]
    fn mark_confirmation_roundtrips_and_fails_closed_on_corruption_or_manifest_mismatch() {
        let vfs = DeterministicVfs::new(None);
        vfs.create_dir(Path::new("/data")).unwrap();
        let seg_id = Uuid::from_u128(42);
        let reference = sample_ref(seg_id);
        let mut segments = BTreeMap::new();
        segments.insert(
            seg_id,
            CachedSegmentScan {
                file_bytes: reference.file_bytes,
                block_count: reference.block_count,
                first_block_id: reference.first_block_id,
                last_block_id: reference.last_block_id,
                digest: [7; 32],
                dead_bits: vec![0b0000_0101, 0b0000_0001],
                dead_blocks: 3,
                live_blocks: 7,
                total_dead_bytes: 300,
                total_live_bytes: 700,
                contains_protected_manifest: false,
            },
        );
        let manifest_id = BlockId([9; 32]);
        let fp = [5; 32];
        save(
            Path::new("/data"),
            &vfs,
            Some(manifest_id),
            Some(fp),
            &segments,
        )
        .unwrap();
        // Repeated saves across epochs must overwrite the existing file cleanly.
        save(
            Path::new("/data"),
            &vfs,
            Some(manifest_id),
            Some(fp),
            &segments,
        )
        .unwrap();

        let path = Path::new("/data")
            .join(WORK_DIRECTORY)
            .join(MARK_CONFIRMATION_FILE);
        let mut file = vfs
            .open(
                &path,
                OpenRequest {
                    read: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let len = usize::try_from(file.len().unwrap()).unwrap();
        let encoded = file.read_all(len).unwrap();
        let installed = HashMap::from([(seg_id, reference)]);

        // Exact manifest match restores full state.
        let restored = decode_verified(&encoded, manifest_id, &installed).unwrap();
        assert_eq!(restored.payload_manifest_block_id, manifest_id);
        assert_eq!(restored.mark_fingerprint, fp);
        assert_eq!(restored.segment_dead.get(&seg_id), Some(&[7; 32]));
        assert_eq!(
            restored.segment_dead_bits.get(&seg_id).map(Vec::as_slice),
            Some(&[0b0000_0101, 0b0000_0001][..])
        );
        assert_eq!(restored.segment_scan_cache, segments);

        // Different manifest block ID fails closed.
        assert!(decode_verified(&encoded, BlockId([8; 32]), &installed).is_none());

        // Single-bit corruption fails checksum fail-closed.
        let mut corrupted = encoded.clone();
        corrupted[20] ^= 0x01;
        assert!(decode_verified(&corrupted, manifest_id, &installed).is_none());

        // Segment witness mismatch fails closed.
        let mut wrong_ref = reference;
        wrong_ref.file_bytes += 1;
        assert!(
            decode_verified(&encoded, manifest_id, &HashMap::from([(seg_id, wrong_ref)])).is_none()
        );
    }

    #[test]
    fn collector_restart_hydrates_mark_confirmation_and_consolidates_on_first_epoch_after_reopen() {
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use super::super::tests::{authority, metrics, run_epoch, test_budget};
        use super::super::OnlineGarbageCollector;
        use crate::authority::AuthorityDatabase;

        let (vfs, database) = authority();
        let mut budget = test_budget();
        // Keep maximum_temporary_bytes / 4 (512 B) below each segment's file_bytes
        // so epoch 1 cannot consolidate unconfirmed segments, while all retained
        // live blocks easily fit in one replacement segment after mark-2 confirms.
        budget.maximum_temporary_bytes = 2_048;
        let mut live_ids = Vec::new();
        {
            let mut db = database.lock().unwrap();
            for batch in 0..3_u32 {
                let live_payload = format!("restart-live-{batch:02}-{}", "L".repeat(96));
                let mut dead_payload = vec![0_u8; 1_024];
                blake3::Hasher::new()
                    .update(format!("restart-dead-{batch:02}").as_bytes())
                    .finalize_xof()
                    .fill(&mut dead_payload);
                let live = db
                    .commit_block_payload_for_test(live_payload.as_bytes())
                    .unwrap();
                let dead = db.write_orphan_block_for_test(&dead_payload).unwrap();
                db.compact_payload_blocks_for_test(&[live, dead]).unwrap();
                live_ids.push((live, live_payload.into_bytes()));
            }
            assert_eq!(db.payload_segment_count_for_test(), 3);
        }

        // Daemon incarnation 1 completes mark-1 (no consolidation yet) and persists confirmation.
        let mut collector1 =
            OnlineGarbageCollector::with_min_epoch_interval(budget, Duration::from_millis(1));
        collector1.set_catalog_pressure_floor_for_test(1);
        run_epoch(&mut collector1, &database);
        assert_eq!(metrics(&collector1).epochs_completed, 1);
        assert_eq!(metrics(&collector1).total_consolidations, 0);
        assert_eq!(database.lock().unwrap().payload_segment_count_for_test(), 3);
        drop(collector1);
        drop(database);

        // Simulated daemon restart: reopen authority (which runs `wipe_work_directories`)
        // and launch a fresh collector. Its VERY FIRST epoch must hydrate mark-1 and consolidate.
        let reopened = Arc::new(Mutex::new(
            AuthorityDatabase::open_with_vfs(Path::new("/data"), vfs).unwrap(),
        ));
        let mut collector2 =
            OnlineGarbageCollector::with_min_epoch_interval(budget, Duration::from_millis(1));
        collector2.set_catalog_pressure_floor_for_test(1);
        let stop = AtomicBool::new(false);
        let outcome = collector2.run_epoch(&reopened, &stop).unwrap();
        assert_eq!(
            outcome,
            super::super::OnlineGarbageCollectionOutcome::EpochComplete
        );
        let m2 = metrics(&collector2);
        assert_eq!(m2.epochs_completed, 1);
        assert!(
            m2.total_consolidations >= 1,
            "fresh collector after restart must hydrate mark-1 and consolidate on epoch 1: {m2:?}"
        );
        let db = reopened.lock().unwrap();
        assert!(
            db.payload_segment_count_for_test() < 3,
            "restarted consolidation must free catalog slots, remaining={}",
            db.payload_segment_count_for_test()
        );
        for (id, payload) in live_ids {
            assert_eq!(db.read_block_for_test(id).unwrap(), payload);
        }
    }
}
