//! O(1) durable store-format watermark for loose blocks and payload segments.
//!
//! ## Responsibility
//! Records the highest loose-block format version and highest payload-segment
//! format version ever published into an authority (along with the
//! store-relative witness path of the first file that introduced each version)
//! in a single fixed-size two-slot metadata file (`<data_dir>/store-format.v1`).
//!
//! ## Why this exists
//! Scanning every `.blk` and `.pseg` header on every open is O(N) in the number
//! of cold files (hundreds of milliseconds on 50,000 segments, and tens of
//! seconds on network mounts) and violates the O(1) cold-catalog open
//! invariant. Recording format watermarks durably before publishing the first
//! file of a newer version gives **O(1) open-time fail-closed refusal** (one
//! `Open` + one 1024-byte `Read`) while legacy unmarked stores (without
//! `store-format.v1`) fall back cleanly to header scanning, and individual
//! loose-block and segment read paths also refuse unsupported versions with the
//! same typed [`UnsupportedBlockFormat`] error.
//!
//! ## Wire format (`store-format.v1`, 1024 bytes = 2 alternating 512-byte slots)
//! ```text
//! Offset   Size  Field
//! 0..8        8  magic = b"TDBFMT01"
//! 8..12       4  manifest_version: u32 LE (currently 1)
//! 12..20      8  generation: u64 LE (>= 1, strictly monotonic per bump)
//! 20..24      4  max_loose_block_version: u32 LE (>= 1)
//! 24..28      4  max_segment_version: u32 LE (>= 1)
//! 28..30      2  witness_block_path_len: u16 LE (<= 220)
//! 30..32      2  witness_segment_path_len: u16 LE (<= 220)
//! 32..252   220  witness_block_path (UTF-8 store-relative path, zero-padded)
//! 252..472  220  witness_segment_path (UTF-8 store-relative path, zero-padded)
//! 472..480    8  reserved (zero bytes)
//! 480..512   32  BLAKE3(slot[..480])
//! ```
//!
//! ## Crash-safety invariants
//! - Two alternating checksummed slots mean a torn write into the inactive slot
//!   never corrupts the previously durable watermark.
//! - Writers bump and barrier `store-format.v1` *before* renaming a newer-format
//!   `.blk` or `.pseg` temporary into place, so a newer format file is never
//!   visible without the watermark already recording it.
//! - The fast path for writes is a single `AtomicU32::load(Acquire)` — zero
//!   locks and zero syscalls once the format version is recorded.
//! - Plaintext metadata only (sibling of `CONTROL`, `LOCK`, `encryption.keyid`),
//!   never stored inside `blocks/` or `payload-segments/`.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::block::UnsupportedBlockFormat;
use crate::vfs::{sync_all_barrier, sync_directory_barrier, OpenRequest, Vfs};
use crate::FORMAT_VERSION;

pub(crate) const STORE_FORMAT_FILE: &str = "store-format.v1";

const MAGIC: &[u8; 8] = b"TDBFMT01";
const MANIFEST_VERSION: u32 = 1;
const SLOT_BYTES: usize = 512;
const SLOT_COUNT: usize = 2;
const FILE_BYTES: usize = SLOT_BYTES * SLOT_COUNT;
const CHECKSUM_BYTES: usize = 32;
const CHECKSUM_OFFSET: usize = SLOT_BYTES - CHECKSUM_BYTES;
const MAX_WITNESS_PATH_BYTES: usize = 220;
const BLOCK_PATH_OFFSET: usize = 32;
const SEGMENT_PATH_OFFSET: usize = BLOCK_PATH_OFFSET + MAX_WITNESS_PATH_BYTES;

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoreFormatManifest {
    pub(crate) generation: u64,
    pub(crate) max_loose_block_version: u32,
    pub(crate) max_segment_version: u32,
    pub(crate) witness_block_path: String,
    pub(crate) witness_segment_path: String,
}

impl StoreFormatManifest {
    pub(crate) fn initial() -> Self {
        Self {
            generation: 1,
            max_loose_block_version: FORMAT_VERSION,
            max_segment_version: FORMAT_VERSION,
            witness_block_path: String::new(),
            witness_segment_path: String::new(),
        }
    }

    /// Reads and validates `<data_dir>/store-format.v1` in one open and one
    /// fixed-size read. Returns `Ok(None)` when the file does not exist (legacy
    /// store created before this watermark). Fails closed on corruption or an
    /// unsupported manifest format version.
    pub(crate) fn load(data_dir: &Path, vfs: &dyn Vfs) -> io::Result<Option<Self>> {
        let path = data_dir.join(STORE_FORMAT_FILE);
        let mut file = match vfs.open(
            &path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        ) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = [0_u8; FILE_BYTES];
        match file.read_exact_at(0, &mut bytes) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(invalid_data("store format manifest is truncated"));
            }
            Err(error) => return Err(error),
        }
        let slot0: &[u8; SLOT_BYTES] = bytes[..SLOT_BYTES]
            .try_into()
            .map_err(|_| invalid_data("store format manifest slot 0 truncated"))?;
        let slot1: &[u8; SLOT_BYTES] = bytes[SLOT_BYTES..]
            .try_into()
            .map_err(|_| invalid_data("store format manifest slot 1 truncated"))?;
        let mut decoded = Vec::with_capacity(SLOT_COUNT);
        let mut unsupported: Option<io::Error> = None;
        for slot in [slot0, slot1] {
            match decode_slot(data_dir, &path, slot) {
                Ok(Some(manifest)) => decoded.push(manifest),
                Ok(None) => {}
                Err(error) => {
                    if crate::block::unsupported_block_format(&error).is_some() {
                        unsupported = Some(error);
                    }
                }
            }
        }
        if let Some(error) = unsupported {
            return Err(error);
        }
        decoded
            .into_iter()
            .max_by_key(|manifest| manifest.generation)
            .map(Some)
            .ok_or_else(|| invalid_data("store format manifest is corrupt"))
    }

    pub(crate) fn validate_loose_block_version(
        &self,
        data_dir: &Path,
        supported: u32,
    ) -> io::Result<()> {
        if self.max_loose_block_version > supported {
            let witness = if self.witness_block_path.is_empty() {
                data_dir.join(STORE_FORMAT_FILE)
            } else {
                data_dir.join(&self.witness_block_path)
            };
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                UnsupportedBlockFormat::loose_block(
                    data_dir.to_path_buf(),
                    witness,
                    self.max_loose_block_version,
                    supported,
                ),
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_segment_version(
        &self,
        data_dir: &Path,
        supported: u32,
    ) -> io::Result<()> {
        if self.max_segment_version > supported {
            let witness = if self.witness_segment_path.is_empty() {
                data_dir.join(STORE_FORMAT_FILE)
            } else {
                data_dir.join(&self.witness_segment_path)
            };
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                UnsupportedBlockFormat::payload_segment(
                    data_dir.to_path_buf(),
                    witness,
                    self.max_segment_version,
                    supported,
                ),
            ));
        }
        Ok(())
    }
}

fn validate_relative_witness_path(raw: &str) -> bool {
    if raw.is_empty() {
        return true;
    }
    let path = Path::new(raw);
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn encode_slot(manifest: &StoreFormatManifest) -> io::Result<[u8; SLOT_BYTES]> {
    if manifest.generation == 0
        || manifest.max_loose_block_version < FORMAT_VERSION
        || manifest.max_segment_version < FORMAT_VERSION
    {
        return Err(invalid_data("invalid store format manifest values"));
    }
    let block_bytes = manifest.witness_block_path.as_bytes();
    let segment_bytes = manifest.witness_segment_path.as_bytes();
    if block_bytes.len() > MAX_WITNESS_PATH_BYTES
        || segment_bytes.len() > MAX_WITNESS_PATH_BYTES
        || !validate_relative_witness_path(&manifest.witness_block_path)
        || !validate_relative_witness_path(&manifest.witness_segment_path)
    {
        return Err(invalid_data("store format witness path is invalid"));
    }
    let mut slot = [0_u8; SLOT_BYTES];
    slot[0..8].copy_from_slice(MAGIC);
    slot[8..12].copy_from_slice(&MANIFEST_VERSION.to_le_bytes());
    slot[12..20].copy_from_slice(&manifest.generation.to_le_bytes());
    slot[20..24].copy_from_slice(&manifest.max_loose_block_version.to_le_bytes());
    slot[24..28].copy_from_slice(&manifest.max_segment_version.to_le_bytes());
    slot[28..30].copy_from_slice(&(block_bytes.len() as u16).to_le_bytes());
    slot[30..32].copy_from_slice(&(segment_bytes.len() as u16).to_le_bytes());
    slot[BLOCK_PATH_OFFSET..BLOCK_PATH_OFFSET + block_bytes.len()].copy_from_slice(block_bytes);
    slot[SEGMENT_PATH_OFFSET..SEGMENT_PATH_OFFSET + segment_bytes.len()]
        .copy_from_slice(segment_bytes);
    let checksum = blake3::hash(&slot[..CHECKSUM_OFFSET]);
    slot[CHECKSUM_OFFSET..].copy_from_slice(checksum.as_bytes());
    Ok(slot)
}

fn decode_slot(
    data_dir: &Path,
    manifest_path: &Path,
    slot: &[u8; SLOT_BYTES],
) -> io::Result<Option<StoreFormatManifest>> {
    if slot.iter().all(|byte| *byte == 0) {
        return Ok(None);
    }
    if &slot[0..8] != MAGIC {
        return Ok(None);
    }
    let expected = blake3::hash(&slot[..CHECKSUM_OFFSET]);
    if expected.as_bytes() != &slot[CHECKSUM_OFFSET..] {
        return Ok(None);
    }
    let read_arr = |slice: &[u8]| -> io::Result<[u8; 4]> {
        slice
            .try_into()
            .map_err(|_| invalid_data("store format manifest header is truncated"))
    };
    let manifest_version = u32::from_le_bytes(read_arr(&slot[8..12])?);
    if manifest_version > MANIFEST_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            UnsupportedBlockFormat::loose_block(
                data_dir.to_path_buf(),
                manifest_path.to_path_buf(),
                manifest_version,
                MANIFEST_VERSION,
            ),
        ));
    }
    if manifest_version != MANIFEST_VERSION {
        return Ok(None);
    }
    let generation_bytes: [u8; 8] = slot[12..20]
        .try_into()
        .map_err(|_| invalid_data("store format manifest generation is truncated"))?;
    let generation = u64::from_le_bytes(generation_bytes);
    let max_loose_block_version = u32::from_le_bytes(read_arr(&slot[20..24])?);
    let max_segment_version = u32::from_le_bytes(read_arr(&slot[24..28])?);
    let block_len_bytes: [u8; 2] = slot[28..30]
        .try_into()
        .map_err(|_| invalid_data("store format manifest block path length is truncated"))?;
    let segment_len_bytes: [u8; 2] = slot[30..32]
        .try_into()
        .map_err(|_| invalid_data("store format manifest segment path length is truncated"))?;
    let block_len = u16::from_le_bytes(block_len_bytes) as usize;
    let segment_len = u16::from_le_bytes(segment_len_bytes) as usize;
    if generation == 0
        || max_loose_block_version < FORMAT_VERSION
        || max_segment_version < FORMAT_VERSION
        || block_len > MAX_WITNESS_PATH_BYTES
        || segment_len > MAX_WITNESS_PATH_BYTES
    {
        return Ok(None);
    }
    let Ok(witness_block_path) =
        std::str::from_utf8(&slot[BLOCK_PATH_OFFSET..BLOCK_PATH_OFFSET + block_len])
    else {
        return Ok(None);
    };
    let Ok(witness_segment_path) =
        std::str::from_utf8(&slot[SEGMENT_PATH_OFFSET..SEGMENT_PATH_OFFSET + segment_len])
    else {
        return Ok(None);
    };
    if !validate_relative_witness_path(witness_block_path)
        || !validate_relative_witness_path(witness_segment_path)
    {
        return Ok(None);
    }
    Ok(Some(StoreFormatManifest {
        generation,
        max_loose_block_version,
        max_segment_version,
        witness_block_path: witness_block_path.to_owned(),
        witness_segment_path: witness_segment_path.to_owned(),
    }))
}

struct PersistedFormatState {
    manifest: StoreFormatManifest,
    file_exists: bool,
}

/// Thread-safe monotonic format-version watermark shared between `BlockStore`
/// and `PayloadSegmentStore` for one authority directory.
pub(crate) struct StoreFormatTracker {
    data_dir: PathBuf,
    vfs: Arc<dyn Vfs>,
    max_loose_block_version: AtomicU32,
    max_segment_version: AtomicU32,
    state: Mutex<PersistedFormatState>,
}

impl StoreFormatTracker {
    /// Creates and persists `<data_dir>/store-format.v1` for a newly
    /// initialized store (or loads an existing one if `PayloadSegmentStore` is
    /// initialized alongside an already-initialized `BlockStore`).
    pub(crate) fn initialize(data_dir: &Path, vfs: Arc<dyn Vfs>) -> io::Result<Arc<Self>> {
        if let Some(existing) = StoreFormatManifest::load(data_dir, vfs.as_ref())? {
            return Ok(Self::from_loaded(data_dir, vfs, Some(existing)));
        }
        let manifest = StoreFormatManifest::initial();
        write_initial_manifest(data_dir, vfs.as_ref(), &manifest)?;
        Ok(Self::from_loaded(data_dir, vfs, Some(manifest)))
    }

    pub(crate) fn from_loaded(
        data_dir: &Path,
        vfs: Arc<dyn Vfs>,
        loaded: Option<StoreFormatManifest>,
    ) -> Arc<Self> {
        let (manifest, file_exists) = match loaded {
            Some(manifest) => (manifest, true),
            None => (StoreFormatManifest::initial(), false),
        };
        Arc::new(Self {
            data_dir: data_dir.to_path_buf(),
            vfs,
            max_loose_block_version: AtomicU32::new(manifest.max_loose_block_version),
            max_segment_version: AtomicU32::new(manifest.max_segment_version),
            state: Mutex::new(PersistedFormatState {
                manifest,
                file_exists,
            }),
        })
    }

    /// Persists the initial watermark when the file is absent. Open paths
    /// call this after a legacy store's header scans proved every loose
    /// block and segment is at a supported version, so the next open takes
    /// the O(1) watermark path instead of rescanning every header forever.
    /// Best-effort: a failed write leaves the store unmarked and the next
    /// open simply scans again.
    pub(crate) fn persist_initial_if_absent(&self) {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        if guard.file_exists {
            return;
        }
        let manifest = guard.manifest.clone();
        match write_initial_manifest(&self.data_dir, self.vfs.as_ref(), &manifest) {
            Ok(()) => {
                guard.file_exists = true;
            }
            Err(error) => crate::engine_log::warn(
                "store_format",
                &format!("step=initial_manifest_unpersisted error={error}"),
            ),
        }
    }

    /// Ensures `store-format.v1` durably records at least `version` for loose
    /// blocks before a block of that version is renamed into place.
    pub(crate) fn record_loose_block_version(
        &self,
        version: u32,
        block_path: &Path,
    ) -> io::Result<()> {
        if version <= self.max_loose_block_version.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("store format tracker lock poisoned"))?;
        if version <= guard.manifest.max_loose_block_version {
            self.max_loose_block_version
                .store(guard.manifest.max_loose_block_version, Ordering::Release);
            return Ok(());
        }
        let relative = relative_witness_path(&self.data_dir, block_path);
        let mut next = guard.manifest.clone();
        next.generation = next
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid_data("store format manifest generation overflow"))?;
        next.max_loose_block_version = version;
        next.witness_block_path = relative;
        persist_update(&self.data_dir, self.vfs.as_ref(), &mut guard, next)?;
        self.max_loose_block_version
            .store(guard.manifest.max_loose_block_version, Ordering::Release);
        Ok(())
    }

    /// Ensures `store-format.v1` durably records at least `version` for payload
    /// segments before a segment of that version is renamed into place.
    pub(crate) fn record_segment_version(
        &self,
        version: u32,
        segment_path: &Path,
    ) -> io::Result<()> {
        if version <= self.max_segment_version.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("store format tracker lock poisoned"))?;
        if version <= guard.manifest.max_segment_version {
            self.max_segment_version
                .store(guard.manifest.max_segment_version, Ordering::Release);
            return Ok(());
        }
        let relative = relative_witness_path(&self.data_dir, segment_path);
        let mut next = guard.manifest.clone();
        next.generation = next
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid_data("store format manifest generation overflow"))?;
        next.max_segment_version = version;
        next.witness_segment_path = relative;
        persist_update(&self.data_dir, self.vfs.as_ref(), &mut guard, next)?;
        self.max_segment_version
            .store(guard.manifest.max_segment_version, Ordering::Release);
        Ok(())
    }
}

fn relative_witness_path(data_dir: &Path, path: &Path) -> String {
    let candidate = path
        .strip_prefix(data_dir)
        .ok()
        .and_then(|rel| rel.to_str())
        .unwrap_or("");
    if candidate.len() <= MAX_WITNESS_PATH_BYTES && validate_relative_witness_path(candidate) {
        candidate.to_owned()
    } else {
        String::new()
    }
}

fn write_initial_manifest(
    data_dir: &Path,
    vfs: &dyn Vfs,
    manifest: &StoreFormatManifest,
) -> io::Result<()> {
    let slot0 = encode_slot(manifest)?;
    let mut bytes = [0_u8; FILE_BYTES];
    bytes[..SLOT_BYTES].copy_from_slice(&slot0);
    let path = data_dir.join(STORE_FORMAT_FILE);
    let mut file = vfs.open(
        &path,
        OpenRequest {
            read: true,
            write: true,
            create_new: true,
            ..OpenRequest::default()
        },
    )?;
    file.write_all_at(0, &bytes)?;
    sync_all_barrier(file.as_mut())?;
    sync_directory_barrier(vfs, data_dir)
}

fn persist_update(
    data_dir: &Path,
    vfs: &dyn Vfs,
    guard: &mut PersistedFormatState,
    next: StoreFormatManifest,
) -> io::Result<()> {
    let path = data_dir.join(STORE_FORMAT_FILE);
    if !guard.file_exists {
        // Legacy unmarked store encountering its first newer-format write:
        // publish both slots atomically from scratch.
        let mut initial = next.clone();
        initial.generation = 1;
        match write_initial_manifest(data_dir, vfs, &initial) {
            Ok(()) => {
                guard.manifest = initial;
                guard.file_exists = true;
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                // Another store handle created it concurrently; reload and fall
                // through to slot update.
                if let Some(existing) = StoreFormatManifest::load(data_dir, vfs)? {
                    guard.manifest = existing;
                    guard.file_exists = true;
                }
            }
            Err(error) => return Err(error),
        }
    }
    // Always write into the alternating inactive slot so a torn write never
    // damages the previously durable watermark.
    let target_gen = guard
        .manifest
        .generation
        .checked_add(1)
        .ok_or_else(|| invalid_data("store format manifest generation overflow"))?;
    let mut updated = next;
    updated.generation = target_gen;
    updated.max_loose_block_version = updated
        .max_loose_block_version
        .max(guard.manifest.max_loose_block_version);
    updated.max_segment_version = updated
        .max_segment_version
        .max(guard.manifest.max_segment_version);
    if updated.witness_block_path.is_empty() {
        updated.witness_block_path = guard.manifest.witness_block_path.clone();
    }
    if updated.witness_segment_path.is_empty() {
        updated.witness_segment_path = guard.manifest.witness_segment_path.clone();
    }
    let slot = encode_slot(&updated)?;
    let slot_index = ((updated.generation - 1) % SLOT_COUNT as u64) as usize;
    let offset = (slot_index * SLOT_BYTES) as u64;
    let mut file = vfs.open(
        &path,
        OpenRequest {
            read: true,
            write: true,
            ..OpenRequest::default()
        },
    )?;
    file.write_all_at(offset, &slot)?;
    sync_all_barrier(file.as_mut())?;
    guard.manifest = updated;
    Ok(())
}

#[cfg(test)]
pub(crate) fn write_manifest_for_test(
    data_dir: &Path,
    vfs: &dyn Vfs,
    manifest: &StoreFormatManifest,
) -> io::Result<()> {
    let slot0 = encode_slot(manifest)?;
    let mut bytes = [0_u8; FILE_BYTES];
    bytes[..SLOT_BYTES].copy_from_slice(&slot0);
    let path = data_dir.join(STORE_FORMAT_FILE);
    let mut file = vfs.open(
        &path,
        OpenRequest {
            read: true,
            write: true,
            create: true,
            truncate: true,
            ..OpenRequest::default()
        },
    )?;
    file.write_all_at(0, &bytes)?;
    sync_all_barrier(file.as_mut())?;
    sync_directory_barrier(vfs, data_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::RealVfs;

    #[test]
    fn scanned_legacy_store_persists_its_watermark_once() {
        let directory = tempfile::tempdir().unwrap();
        let vfs: Arc<dyn Vfs> = Arc::new(RealVfs);
        assert!(StoreFormatManifest::load(directory.path(), vfs.as_ref())
            .unwrap()
            .is_none());
        let tracker = StoreFormatTracker::from_loaded(directory.path(), Arc::clone(&vfs), None);
        tracker.persist_initial_if_absent();
        let loaded = StoreFormatManifest::load(directory.path(), vfs.as_ref())
            .unwrap()
            .expect("watermark persisted after the scan");
        assert_eq!(loaded, StoreFormatManifest::initial());
        // A second call is a no-op: the loaded manifest is unchanged.
        tracker.persist_initial_if_absent();
        let reloaded = StoreFormatManifest::load(directory.path(), vfs.as_ref())
            .unwrap()
            .expect("watermark still present");
        assert_eq!(reloaded, loaded);
    }
}
