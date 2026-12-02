//! Alternating dual-slot superblock (`CONTROL`).
//!
//! ## Responsibility
//! Persists the engine's authoritative root pointers, durable sequence watermarks,
//! WAL generation anchor, and encryption witness across two alternating 4 KiB
//! slots in `<data_dir>/CONTROL`.
//!
//! ## On-Disk Layout (`8192` bytes = 2 × `4096`-byte slots)
//! Each 4 KiB slot:
//! ```text
//! [0..8]      magic:          b"TENGCTL1"
//! [8..12]     format_version: u32 LE (= 1)
//! [12..16]    payload_len:    u32 LE (<= 4048)
//! [16..16+N]  payload:        canonical JSON of ControlState
//! [..4064]    zero padding
//! [4064..4096] blake3_hash:   [u8; 32] = BLAKE3("tofu-engine:control:v1\0" || slot[0..4064])
//! ```
//!
//! ## Crash-Safety & Recovery Invariants
//! - Generation `g` is always written to slot `(g % 2) as usize`, so writing
//!   generation `g + 1` NEVER overwrites the last durable committed slot `g`.
//! - Recovery validates both slots independently and selects the valid slot
//!   with the highest `generation`.
//! - If `CONTROL` exists and NEITHER slot passes magic + checksum + decode
//!   validation, recovery FAILS CLOSED with [`EngineError::ControlCorrupted`].

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::block::BlockId;
use crate::error::{EngineError, Result};
use crate::vfs::{OpenRequest, Vfs};

/// Superblock filename inside `<data_dir>`.
pub const CONTROL_FILE_NAME: &str = "CONTROL";
/// Size of one alternating superblock slot (4 KiB).
pub const CONTROL_SLOT_SIZE: usize = 4096;
/// Total size of the dual-slot `CONTROL` file (8 KiB).
pub const CONTROL_FILE_SIZE: usize = CONTROL_SLOT_SIZE * 2;

const CONTROL_MAGIC: &[u8; 8] = b"TENGCTL1";
const CONTROL_FORMAT_VERSION: u32 = 1;
const CONTROL_HASH_DOMAIN: &[u8] = b"tofu-engine:control:v1\0";
const SLOT_HEADER_LEN: usize = 16;
const SLOT_CHECKSUM_LEN: usize = 32;
const SLOT_CHECKSUM_OFFSET: usize = CONTROL_SLOT_SIZE - SLOT_CHECKSUM_LEN; // 4064
const MAX_PAYLOAD_LEN: usize = SLOT_CHECKSUM_OFFSET - SLOT_HEADER_LEN; // 4048

/// Durable metadata stored inside each 4 KiB `CONTROL` slot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ControlState {
    /// Strictly monotonic superblock generation (`1, 2, 3, ...`).
    pub generation: u64,
    /// Highest WAL sequence guaranteed durable at or before this superblock.
    /// Recovery fails closed if WAL replay recovers `< durable_sequence`.
    pub durable_sequence: u64,
    /// Sequence represented by the manifests persisted in this `CONTROL` slot.
    pub checkpoint_sequence: u64,
    /// Immutable store identity generated on initial creation.
    pub store_uuid: Uuid,
    /// Active WAL file generation (`active_<wal_generation>.wal`).
    pub wal_generation: u64,
    /// BLAKE3 hash chain anchor at the beginning of `active_<wal_generation>.wal`.
    pub wal_anchor_hash: [u8; 32],
    /// Root block of the default `"main"` tree (if present).
    pub root_block_id: Option<BlockId>,
    /// Content-addressed manifest of all `(Scope, branch_name)` records.
    pub branch_directory_block_id: Option<BlockId>,
    /// Content-addressed manifest of all snapshot pins and registered blobs.
    pub snapshot_directory_block_id: Option<BlockId>,
    /// Content-addressed manifest of active packed `.pseg` filenames.
    pub active_segments_manifest_id: Option<BlockId>,
    /// Whether this store encrypts blocks and WAL frames at rest.
    pub encrypted: bool,
    /// Non-secret 8-byte key fingerprint witness when `encrypted == true`.
    pub key_fingerprint: Option<[u8; 8]>,
}

impl ControlState {
    /// Creates the initial generation-1 `ControlState` for a brand new store.
    pub fn initial(encrypted: bool, key_fingerprint: Option<[u8; 8]>) -> Self {
        Self {
            generation: 1,
            durable_sequence: 0,
            checkpoint_sequence: 0,
            store_uuid: Uuid::new_v4(),
            wal_generation: 1,
            wal_anchor_hash: [0u8; 32],
            root_block_id: None,
            branch_directory_block_id: None,
            snapshot_directory_block_id: None,
            active_segments_manifest_id: None,
            encrypted,
            key_fingerprint,
        }
    }

    /// Returns the slot index (`0` or `1`) where this generation lives.
    pub const fn slot_index(&self) -> usize {
        (self.generation % 2) as usize
    }
}

/// Recovery report for `CONTROL` dual-slot validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlRecovery {
    pub state: ControlState,
    pub winning_slot: usize,
    pub valid_slots: usize,
}

/// Encodes `state` into a fixed 4096-byte checksummed `CONTROL` slot.
pub fn encode_control_slot(state: &ControlState) -> Result<[u8; CONTROL_SLOT_SIZE]> {
    let payload = serde_json::to_vec(state).map_err(|e| {
        EngineError::InvalidArgument(format!("failed to serialize ControlState: {e}"))
    })?;
    if payload.len() > MAX_PAYLOAD_LEN {
        return Err(EngineError::InvalidArgument(format!(
            "ControlState payload {} bytes exceeds slot capacity {MAX_PAYLOAD_LEN}",
            payload.len()
        )));
    }

    let mut slot = [0u8; CONTROL_SLOT_SIZE];
    slot[0..8].copy_from_slice(CONTROL_MAGIC);
    slot[8..12].copy_from_slice(&CONTROL_FORMAT_VERSION.to_le_bytes());
    slot[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    slot[16..16 + payload.len()].copy_from_slice(&payload);

    let checksum = compute_slot_checksum(&slot[..SLOT_CHECKSUM_OFFSET]);
    slot[SLOT_CHECKSUM_OFFSET..].copy_from_slice(&checksum);
    Ok(slot)
}

/// Validates and decodes a single 4096-byte `CONTROL` slot.
pub fn decode_control_slot(slot: &[u8]) -> Result<ControlState> {
    if slot.len() != CONTROL_SLOT_SIZE {
        return Err(EngineError::ControlCorrupted(format!(
            "invalid slot length {}",
            slot.len()
        )));
    }
    if &slot[0..8] != CONTROL_MAGIC {
        return Err(EngineError::ControlCorrupted("invalid slot magic".into()));
    }
    let version = u32::from_le_bytes(slot[8..12].try_into().unwrap());
    if version != CONTROL_FORMAT_VERSION {
        return Err(EngineError::ControlCorrupted(format!(
            "unsupported format version {version}"
        )));
    }
    let expected = compute_slot_checksum(&slot[..SLOT_CHECKSUM_OFFSET]);
    if expected.as_slice() != &slot[SLOT_CHECKSUM_OFFSET..] {
        return Err(EngineError::ControlCorrupted(
            "BLAKE3 slot checksum mismatch".into(),
        ));
    }
    let payload_len = u32::from_le_bytes(slot[12..16].try_into().unwrap()) as usize;
    if payload_len == 0 || payload_len > MAX_PAYLOAD_LEN {
        return Err(EngineError::ControlCorrupted(format!(
            "invalid payload length {payload_len}"
        )));
    }
    let state: ControlState = serde_json::from_slice(&slot[16..16 + payload_len])
        .map_err(|e| EngineError::ControlCorrupted(format!("malformed payload JSON: {e}")))?;
    if state.generation == 0 {
        return Err(EngineError::ControlCorrupted(
            "generation must be >= 1".into(),
        ));
    }
    if state.checkpoint_sequence > state.durable_sequence {
        return Err(EngineError::ControlCorrupted(format!(
            "checkpoint_sequence {} > durable_sequence {}",
            state.checkpoint_sequence, state.durable_sequence
        )));
    }
    Ok(state)
}

/// Writes `state` to its alternating slot in `<data_dir>/CONTROL` and calls `sync_data()`.
pub fn write_control_state(vfs: &dyn Vfs, data_dir: &Path, state: &ControlState) -> Result<()> {
    let path = control_path(data_dir);
    let existed = vfs.exists(&path)?;
    let slot_bytes = encode_control_slot(state)?;
    let slot_offset = (state.slot_index() * CONTROL_SLOT_SIZE) as u64;

    let file = vfs.open(&path, OpenRequest::read_write_create())?;
    if !existed || file.len()? < CONTROL_FILE_SIZE as u64 {
        // Initialize full 8 KiB file so both slots exist at fixed offsets.
        file.set_len(CONTROL_FILE_SIZE as u64)?;
    }
    file.write_all_at(slot_offset, &slot_bytes)?;
    file.sync_data()?;
    if !existed {
        vfs.sync_directory(data_dir)?;
    }
    Ok(())
}

/// Reads and recovers the highest valid slot from `<data_dir>/CONTROL`.
///
/// Returns `Ok(None)` if `CONTROL` does not exist yet (brand-new store).
/// Returns `Err(EngineError::ControlCorrupted)` if `CONTROL` exists and BOTH
/// slots fail validation (fail-closed!).
pub fn read_control_state(vfs: &dyn Vfs, data_dir: &Path) -> Result<Option<ControlRecovery>> {
    let path = control_path(data_dir);
    let file = match vfs.open(&path, OpenRequest::read_only()) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };

    // Read both 4 KiB slots in a single positional read (falls back to loop on short reads).
    let mut raw = [0u8; CONTROL_FILE_SIZE];
    let mut total_read = 0usize;
    while total_read < CONTROL_FILE_SIZE {
        let n = file.read_at(total_read as u64, &mut raw[total_read..])?;
        if n == 0 {
            break;
        }
        total_read += n;
    }

    if total_read < CONTROL_SLOT_SIZE {
        return Err(EngineError::ControlCorrupted(format!(
            "CONTROL file truncated to {total_read} bytes"
        )));
    }

    let res0 = decode_control_slot(&raw[..CONTROL_SLOT_SIZE]);
    let res1 = if total_read >= CONTROL_FILE_SIZE {
        decode_control_slot(&raw[CONTROL_SLOT_SIZE..CONTROL_FILE_SIZE])
    } else {
        Err(EngineError::ControlCorrupted(
            "slot 1 absent (file shorter than 8 KiB)".into(),
        ))
    };

    match (res0, res1) {
        (Ok(s0), Ok(s1)) => {
            if s1.generation >= s0.generation {
                Ok(Some(ControlRecovery {
                    state: s1,
                    winning_slot: 1,
                    valid_slots: 2,
                }))
            } else {
                Ok(Some(ControlRecovery {
                    state: s0,
                    winning_slot: 0,
                    valid_slots: 2,
                }))
            }
        }
        (Ok(s0), Err(_)) => Ok(Some(ControlRecovery {
            state: s0,
            winning_slot: 0,
            valid_slots: 1,
        })),
        (Err(_), Ok(s1)) => Ok(Some(ControlRecovery {
            state: s1,
            winning_slot: 1,
            valid_slots: 1,
        })),
        (Err(e0), Err(e1)) => Err(EngineError::ControlCorrupted(format!(
            "both CONTROL slots corrupted (slot 0: {e0}; slot 1: {e1})"
        ))),
    }
}

/// Path to `<data_dir>/CONTROL`.
pub fn control_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CONTROL_FILE_NAME)
}

fn compute_slot_checksum(body: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(CONTROL_HASH_DOMAIN);
    hasher.update(body);
    *hasher.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::DeterministicVfs;

    #[test]
    fn alternating_slots_survive_single_slot_corruption_and_fail_closed_on_dual() {
        let vfs = DeterministicVfs::with_durable_root("/store");
        let dir = Path::new("/store");

        let mut st = ControlState::initial(false, None);
        write_control_state(&vfs, dir, &st).unwrap(); // gen 1 -> slot 1

        st.generation = 2;
        st.durable_sequence = 10;
        st.checkpoint_sequence = 10;
        write_control_state(&vfs, dir, &st).unwrap(); // gen 2 -> slot 0

        let rec = read_control_state(&vfs, dir).unwrap().unwrap();
        assert_eq!(rec.state.generation, 2);
        assert_eq!(rec.winning_slot, 0);
        assert_eq!(rec.valid_slots, 2);

        // Corrupt slot 0 (generation 2) -> cleanly falls back to slot 1 (generation 1).
        let p = control_path(dir);
        let mut bytes = vfs.working_bytes(&p).unwrap();
        bytes[100] ^= 0xFF;
        vfs.corrupt_file_bytes(&p, bytes.clone());

        let rec_fallback = read_control_state(&vfs, dir).unwrap().unwrap();
        assert_eq!(rec_fallback.state.generation, 1);
        assert_eq!(rec_fallback.winning_slot, 1);
        assert_eq!(rec_fallback.valid_slots, 1);

        // Corrupt slot 1 as well -> FAILS CLOSED!
        bytes[CONTROL_SLOT_SIZE + 100] ^= 0xFF;
        vfs.corrupt_file_bytes(&p, bytes);
        let err = read_control_state(&vfs, dir).unwrap_err();
        assert!(matches!(err, EngineError::ControlCorrupted(_)));
    }
}
