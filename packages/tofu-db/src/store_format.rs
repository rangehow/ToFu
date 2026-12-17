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
use crate::vfs::{sync_all_barrier, sync_directory_barrier, FileKind, OpenRequest, Vfs, VfsFile};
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

    /// The marker describes the whole store, even when a caller opens just
    /// the segment store. Collect both maxima before exposing either one.
    fn scan_legacy(data_dir: &Path, vfs: &dyn Vfs) -> io::Result<Self> {
        let present = |name: &str| match vfs.metadata(&data_dir.join(name)) {
            Ok(FileKind::Directory) => Ok(true),
            Ok(FileKind::File) => Err(invalid_data(format!("{name} root is a file"))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        };
        let mut scanned = Self::initial();
        if present("blocks")? {
            crate::block::scan_legacy_loose_headers(data_dir, vfs, &mut scanned)?;
        }
        if present("payload-segments")? {
            crate::payload_segment::scan_legacy_segment_headers(data_dir, vfs, &mut scanned)?;
        }
        Ok(scanned)
    }

    pub(crate) fn observe_loose(&mut self, data_dir: &Path, path: &Path, version: u32) {
        if version > self.max_loose_block_version {
            self.max_loose_block_version = version;
            self.witness_block_path = relative_witness_path(data_dir, path);
        }
    }

    pub(crate) fn observe_segment(&mut self, data_dir: &Path, path: &Path, version: u32) {
        if version > self.max_segment_version {
            self.max_segment_version = version;
            self.witness_segment_path = relative_witness_path(data_dir, path);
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
    confirmed: bool,
}

#[derive(Clone, Copy)]
enum FormatFile {
    LooseBlock,
    Segment,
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
            return Self::from_loaded(data_dir, vfs, Some(existing));
        }
        let manifest = StoreFormatManifest::initial();
        write_initial_manifest(data_dir, vfs.as_ref(), &manifest)?;
        Self::new(data_dir, vfs, Some(manifest), true)
    }

    pub(crate) fn from_loaded(
        data_dir: &Path,
        vfs: Arc<dyn Vfs>,
        loaded: Option<StoreFormatManifest>,
    ) -> io::Result<Arc<Self>> {
        Self::new(data_dir, vfs, loaded, false)
    }

    fn new(
        data_dir: &Path,
        vfs: Arc<dyn Vfs>,
        loaded: Option<StoreFormatManifest>,
        confirmed: bool,
    ) -> io::Result<Arc<Self>> {
        let (manifest, file_exists) = match loaded {
            Some(manifest) => (manifest, true),
            None => (
                StoreFormatManifest::scan_legacy(data_dir, vfs.as_ref())?,
                false,
            ),
        };
        Ok(Arc::new(Self {
            data_dir: data_dir.to_path_buf(),
            vfs,
            // The read-side manifest may reflect a visible but unsynced slot.
            // Only baseline formats can publish before the first confirmation.
            max_loose_block_version: AtomicU32::new(FORMAT_VERSION),
            max_segment_version: AtomicU32::new(FORMAT_VERSION),
            state: Mutex::new(PersistedFormatState {
                manifest,
                file_exists,
                confirmed,
            }),
        }))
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
                guard.confirmed = true;
                self.publish_confirmed(&guard.manifest);
            }
            Err(error) => crate::engine_log::warn(
                "store_format",
                &format!("step=initial_manifest_unpersisted error={error}"),
            ),
        }
    }

    pub(crate) fn sync_loose_block(
        &self,
        file: &mut dyn VfsFile,
        version: u32,
        path: &Path,
    ) -> io::Result<()> {
        self.sync_before_rename(file, FormatFile::LooseBlock, version, path)
    }

    pub(crate) fn sync_segment(
        &self,
        file: &mut dyn VfsFile,
        version: u32,
        path: &Path,
    ) -> io::Result<()> {
        self.sync_before_rename(file, FormatFile::Segment, version, path)
    }

    /// The data file and watermark can sync independently, but both must
    /// succeed before rename. Only the thread owning the pending upgrade
    /// starts a worker. Its peers sync their own files before waiting.
    fn sync_before_rename(
        &self,
        file: &mut dyn VfsFile,
        kind: FormatFile,
        version: u32,
        path: &Path,
    ) -> io::Result<()> {
        let confirmed = match kind {
            FormatFile::LooseBlock => &self.max_loose_block_version,
            FormatFile::Segment => &self.max_segment_version,
        };
        if version <= confirmed.load(Ordering::Acquire) {
            return sync_all_barrier(file);
        }
        if self.vfs.supports_concurrent_file_publication() {
            if let Ok(mut guard) = self.state.try_lock() {
                if version <= confirmed.load(Ordering::Acquire) {
                    drop(guard);
                    return sync_all_barrier(file);
                }
                let component = crate::fsync_stats::current_component();
                let result = std::thread::scope(|scope| {
                    let worker = std::thread::Builder::new()
                        .name("tofu-db-format".to_owned())
                        .spawn_scoped(scope, || {
                            crate::fsync_stats::set_current_component(component);
                            sync_all_barrier(file)
                        })
                        .ok()?;
                    let watermark = self.record_version(&mut guard, kind, version, path);
                    drop(guard);
                    let synced = worker
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                    Some(synced.and(watermark))
                });
                if let Some(result) = result {
                    return result;
                }
            }
        }
        sync_all_barrier(file)?;
        let mut guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("store format tracker lock poisoned"))?;
        self.record_version(&mut guard, kind, version, path)
    }

    fn record_version(
        &self,
        guard: &mut PersistedFormatState,
        kind: FormatFile,
        version: u32,
        path: &Path,
    ) -> io::Result<()> {
        let current = match kind {
            FormatFile::LooseBlock => guard.manifest.max_loose_block_version,
            FormatFile::Segment => guard.manifest.max_segment_version,
        };
        if version > current || !guard.file_exists {
            let mut next = guard.manifest.clone();
            match kind {
                FormatFile::LooseBlock => next.observe_loose(&self.data_dir, path, version),
                FormatFile::Segment => next.observe_segment(&self.data_dir, path, version),
            }
            persist_update(&self.data_dir, self.vfs.as_ref(), guard, next)?;
        } else if !guard.confirmed {
            confirm_inherited(&self.data_dir, self.vfs.as_ref(), guard)?;
        }
        self.publish_confirmed(&guard.manifest);
        Ok(())
    }

    fn publish_confirmed(&self, manifest: &StoreFormatManifest) {
        self.max_loose_block_version
            .store(manifest.max_loose_block_version, Ordering::Release);
        self.max_segment_version
            .store(manifest.max_segment_version, Ordering::Release);
    }
}

/// An earlier process may have failed either the slot sync or the initial
/// directory barrier. A successful confirmation covers both file kinds.
fn confirm_inherited(
    data_dir: &Path,
    vfs: &dyn Vfs,
    guard: &mut PersistedFormatState,
) -> io::Result<()> {
    let mut file = vfs.open(
        &data_dir.join(STORE_FORMAT_FILE),
        OpenRequest {
            write: true,
            ..OpenRequest::default()
        },
    )?;
    sync_all_barrier(file.as_mut())?;
    sync_directory_barrier(vfs, data_dir)?;
    guard.confirmed = true;
    Ok(())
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
    if let Err(error) = file.write_all_at(0, &bytes) {
        // We created the name exclusively. An incomplete marker must not
        // make the next scan or publication fail on a truncated header.
        drop(file);
        let _ = vfs.remove_file(&path);
        return Err(error);
    }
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
                guard.confirmed = true;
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
    // A newer visible slot may still be volatile. Confirm it before
    // overwriting its durable predecessor. With only the baseline slot
    // present, the update itself can cover the initial file sync.
    if !guard.confirmed && guard.manifest.generation > 1 {
        confirm_inherited(data_dir, vfs, guard)?;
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
    if !guard.confirmed {
        sync_directory_barrier(vfs, data_dir)?;
        guard.confirmed = true;
    }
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
    use crate::block::{BlockId, BlockStore};
    use crate::vfs::{DeterministicVfs, FaultAction, Operation, RealVfs};

    fn simulated_store() -> (Arc<DeterministicVfs>, BlockStore) {
        let vfs = Arc::new(DeterministicVfs::new(None));
        vfs.create_dir(Path::new("/data")).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let store = BlockStore::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
        (vfs, store)
    }

    #[test]
    fn a_visible_unsynced_loose_bump_cannot_authorize_a_durable_v2_file() {
        assert_bump_survives_retry(false);
    }

    #[test]
    fn a_visible_unsynced_segment_bump_cannot_authorize_a_durable_v2_file() {
        assert_bump_survives_retry(true);
    }

    fn assert_bump_survives_retry(segment: bool) {
        let (vfs, store) = simulated_store();
        let root = Path::new("/data");
        let payload = vec![b'a'; 128 * 1024];
        let id = BlockId::for_payload(&payload);
        let write = |blocks: &BlockStore| -> io::Result<()> {
            if segment {
                blocks
                    .payload_segment_store()?
                    .create(uuid::Uuid::new_v4(), vec![id], |_| Ok(payload.clone()))?;
            } else {
                blocks.put_loose(&payload)?;
            }
            Ok(())
        };
        let version = || {
            let watermark = StoreFormatManifest::load(root, vfs.as_ref())
                .unwrap()
                .unwrap();
            if segment {
                watermark.max_segment_version
            } else {
                watermark.max_loose_block_version
            }
        };
        // Two temporary-file syncs precede the first watermark sync.
        vfs.arm_operation_fault(
            Operation::SyncAll,
            3,
            FaultAction::ErrorBefore(io::ErrorKind::Other),
        )
        .unwrap();
        assert_eq!(write(&store).unwrap_err().kind(), io::ErrorKind::Other);
        assert!(vfs.operation_fault_fired().unwrap());
        assert_eq!(version(), 2);
        drop(store);
        vfs.arm_fault(None).unwrap();
        let reopened = BlockStore::open_with_vfs(root, vfs.clone()).unwrap();
        assert!(!vfs.trace().unwrap().contains(&Operation::SyncAll));
        write(&reopened).unwrap();
        drop(reopened);
        vfs.crash().unwrap();
        assert_eq!(version(), 2);
    }

    #[test]
    fn inherited_bumps_retry_both_barriers_once_then_take_the_atomic_fast_path() {
        for fault in [Operation::SyncAll, Operation::SyncDirectory] {
            let (vfs, store) = simulated_store();
            store.put_loose(&vec![1; 128 * 1024]).unwrap();
            drop(store);
            let store = BlockStore::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
            let payload = vec![2; 128 * 1024];
            // Skip the temporary file or shard root's double barrier.
            vfs.arm_operation_fault(fault, 3, FaultAction::ErrorBefore(io::ErrorKind::Other))
                .unwrap();
            assert!(store.put_loose(&payload).is_err());
            assert!(vfs.operation_fault_fired().unwrap());
            assert!(!vfs.trace().unwrap().contains(&Operation::Rename));
            let syncs = || {
                vfs.trace()
                    .unwrap()
                    .into_iter()
                    .filter(|op| *op == Operation::SyncAll)
                    .count()
            };
            vfs.arm_fault(None).unwrap();
            store.put_loose(&payload).unwrap();
            assert_eq!(syncs(), 4);
            vfs.arm_fault(None).unwrap();
            store.put_loose(&vec![3; 128 * 1024]).unwrap();
            assert_eq!(syncs(), 2);
        }
    }

    #[test]
    fn concurrent_format_and_file_sync_failures_never_publish_a_name() {
        for occurrence in 1..=4 {
            let (vfs, store) = simulated_store();
            vfs.allow_concurrent_file_publication().unwrap();
            let payload = vec![42; 128 * 1024];
            vfs.arm_operation_fault(
                Operation::SyncAll,
                occurrence,
                FaultAction::ErrorBefore(io::ErrorKind::Other),
            )
            .unwrap();
            assert!(store.put_loose(&payload).is_err());
            assert!(vfs.operation_fault_fired().unwrap());
            assert!(!vfs.trace().unwrap().contains(&Operation::Rename));
            vfs.arm_fault(None).unwrap();
            let id = store.put_loose(&payload).unwrap();
            drop(store);
            vfs.crash().unwrap();
            let manifest = StoreFormatManifest::load(Path::new("/data"), vfs.as_ref())
                .unwrap()
                .unwrap();
            assert_eq!(manifest.max_loose_block_version, 2);
            let reopened = BlockStore::open_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
            assert_eq!(reopened.get(id).unwrap(), payload);
        }
    }

    #[test]
    fn a_failed_initial_directory_barrier_is_confirmed_before_the_first_bump() {
        let root = Path::new("/data");
        let vfs = Arc::new(DeterministicVfs::new(None));
        vfs.create_dir(root).unwrap();
        vfs.sync_directory(Path::new("/")).unwrap();
        let tracker = StoreFormatTracker::from_loaded(root, vfs.clone(), None).unwrap();
        vfs.arm_operation_fault(
            Operation::SyncDirectory,
            1,
            FaultAction::ErrorBefore(io::ErrorKind::Other),
        )
        .unwrap();
        tracker.persist_initial_if_absent();
        assert!(vfs.operation_fault_fired().unwrap());
        vfs.arm_fault(None).unwrap();
        tracker
            .record_version(
                &mut tracker.state.lock().unwrap(),
                FormatFile::LooseBlock,
                2,
                &root.join("blocks/a.blk"),
            )
            .unwrap();
        drop(tracker);
        vfs.crash().unwrap();
        let loaded = StoreFormatManifest::load(root, vfs.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(loaded.max_loose_block_version, 2);
    }

    #[test]
    fn legacy_v2_scan_persists_both_actual_versions_and_their_witnesses() {
        for standalone_segment_open in [false, true] {
            let (vfs, store) = simulated_store();
            let root = Path::new("/data");
            let payload = vec![7; 128 * 1024];
            let id = store.put_loose(&payload).unwrap();
            store
                .payload_segment_store()
                .unwrap()
                .create(uuid::Uuid::new_v4(), vec![id], |_| Ok(payload.clone()))
                .unwrap();
            drop(store);
            let expected = StoreFormatManifest::load(root, vfs.as_ref())
                .unwrap()
                .unwrap();
            assert_eq!(
                (
                    expected.max_loose_block_version,
                    expected.max_segment_version
                ),
                (2, 2)
            );
            vfs.remove_file(&root.join(STORE_FORMAT_FILE)).unwrap();
            vfs.sync_directory(root).unwrap();
            if standalone_segment_open {
                crate::payload_segment::PayloadSegmentStore::open_with_vfs(root, vfs.clone())
                    .unwrap();
            } else {
                BlockStore::open_with_vfs(root, vfs.clone()).unwrap();
            }
            vfs.crash().unwrap();
            let scanned = StoreFormatManifest::load(root, vfs.as_ref())
                .unwrap()
                .unwrap();
            assert_eq!(
                scanned,
                StoreFormatManifest {
                    generation: 1,
                    ..expected
                }
            );
            let refusal = crate::block::with_supported_block_version_for_test(1, || {
                BlockStore::open_with_vfs(root, vfs.clone())
            })
            .err()
            .unwrap();
            assert_eq!(
                crate::block::unsupported_block_format(&refusal)
                    .unwrap()
                    .found_version(),
                2
            );
        }
    }

    #[test]
    fn legacy_v2_scan_can_retry_an_interrupted_initial_watermark_write() {
        let (vfs, store) = simulated_store();
        let root = Path::new("/data");
        store.put_loose(&vec![8; 128 * 1024]).unwrap();
        drop(store);
        vfs.remove_file(&root.join(STORE_FORMAT_FILE)).unwrap();
        vfs.sync_directory(root).unwrap();
        vfs.arm_operation_fault(Operation::Write, 1, FaultAction::ShortWrite(17))
            .unwrap();
        let reopened = BlockStore::open_with_vfs(root, vfs.clone()).unwrap();
        assert!(vfs.operation_fault_fired().unwrap());
        vfs.arm_fault(None).unwrap();
        reopened.put_loose(&vec![9; 128 * 1024]).unwrap();
        drop(reopened);
        vfs.crash().unwrap();
        let scanned = StoreFormatManifest::load(root, vfs.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(scanned.max_loose_block_version, 2);
    }

    #[test]
    fn scanned_legacy_store_persists_its_watermark_once() {
        let directory = tempfile::tempdir().unwrap();
        let vfs: Arc<dyn Vfs> = Arc::new(RealVfs);
        assert!(StoreFormatManifest::load(directory.path(), vfs.as_ref())
            .unwrap()
            .is_none());
        let tracker =
            StoreFormatTracker::from_loaded(directory.path(), Arc::clone(&vfs), None).unwrap();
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
