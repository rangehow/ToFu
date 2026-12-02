//! Hash-chained append-only Write-Ahead Log (WAL) with durability tiers and
//! atomic AEAD-sealed framing.
//!
//! ## Responsibility
//! Durably logs every committed state mutation in strictly increasing sequence
//! order, cryptographically hash-chained from the `CONTROL` checkpoint anchor.
//!
//! ## Wire Frame Format
//! ```text
//! [0..4]           len:         u32 LE (total byte length of the entire frame)
//! [4..12]          magic:       b"TENGWAL1"
//! [12..20]         seq:         u64 LE (strictly monotonic: prev_seq + 1)
//! [20..52]         parent_hash: [u8; 32] (previous frame's record_hash, or anchor)
//! [52..56]         crc32c:      u32 LE over magic || seq || parent_hash || wire_payload
//! [56..56+N]       wire_payload: raw bytes (plaintext store) OR crypto::seal (encrypted store)
//! [56+N..88+N]     record_hash: [u8; 32] = BLAKE3("tofu-engine:wal:v1\0" || seq || parent_hash || wire_payload)
//! [88+N..92+N]     len_trailer: u32 LE (must equal `len`)
//! ```
//!
//! ## Crash-Safety & Crypto Invariants
//! - **Zero in-place 4 KiB RMW**: every frame is encrypted & framed independently
//!   and appended past EOF; crashing mid-append NEVER touches earlier frames.
//! - **Zero nonce reuse**: each encrypted frame gets a fresh 96-bit random
//!   CSPRNG nonce, even if a torn tail is truncated and a new frame is appended
//!   at the exact same offset and sequence number.
//! - **Fail-closed recovery**:
//!   - If `recovered_seq < required_durable_seq`, recovery fails closed with
//!     [`EngineError::WalTruncatedBelowDurable`].
//!   - If a frame has intact framing (valid `len`, `magic`, `crc32c`,
//!     `record_hash`, `len_trailer`) yet fails hash-chain, sequence continuity,
//!     or AEAD authentication, recovery fails closed (tampering/wrong key, NOT
//!     a torn tail!).
//!   - Incomplete / corrupt uncommitted trailing bytes are cleanly truncated via
//!     `set_len(valid_end_offset)` + `sync_data()`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::crypto::{EncryptionKey, AAD_DOMAIN_WAL};
use crate::error::{EngineError, Result};
use crate::vfs::{OpenRequest, Vfs, VfsFile};

const WAL_MAGIC: &[u8; 8] = b"TENGWAL1";
const WAL_HASH_DOMAIN: &[u8] = b"tofu-engine:wal:v1\0";
/// Overhead per frame: len(4) + magic(8) + seq(8) + parent_hash(32) + crc32c(4) + record_hash(32) + len_trailer(4).
pub const WAL_FRAME_OVERHEAD: usize = 4 + 8 + 8 + 32 + 4 + 32 + 4; // 92 bytes
/// Upper bound on a single WAL frame (64 MiB) to avoid OOM on corrupted `len` prefixes.
const MAX_WAL_FRAME_LEN: usize = 64 * 1024 * 1024;

/// Durability policy controlling when WAL writes flush to stable storage.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Durability {
    /// Flush WAL via `sync_data()` before acknowledging every commit.
    #[default]
    Strict,
    /// Append to OS buffer without immediate `sync_data()`; synced on explicit
    /// `sync()` or `checkpoint()`.
    Normal,
}

/// One decoded WAL frame returned during recovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveredWalFrame {
    pub seq: u64,
    pub parent_hash: [u8; 32],
    pub record_hash: [u8; 32],
    pub payload: Vec<u8>,
}

/// Outcome of opening and recovering a WAL segment.
#[derive(Debug)]
pub struct WalRecovery {
    pub wal: Wal,
    pub frames: Vec<RecoveredWalFrame>,
    pub recovered_seq: u64,
    pub tip_hash: [u8; 32],
    pub truncated_tail_bytes: u64,
}

/// Active append-only WAL writer.
pub struct Wal {
    path: PathBuf,
    generation: u64,
    file: Box<dyn VfsFile>,
    write_offset: u64,
    last_seq: u64,
    tip_hash: [u8; 32],
    durability: Durability,
    encryption_key: Option<EncryptionKey>,
}

impl std::fmt::Debug for Wal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wal")
            .field("path", &self.path)
            .field("generation", &self.generation)
            .field("write_offset", &self.write_offset)
            .field("last_seq", &self.last_seq)
            .field("durability", &self.durability)
            .field("encrypted", &self.encryption_key.is_some())
            .finish()
    }
}

impl Wal {
    /// Returns the canonical filename `active_<generation>.wal`.
    pub fn file_name(generation: u64) -> String {
        format!("active_{generation}.wal")
    }

    /// Returns the full path `<data_dir>/active_<generation>.wal`.
    pub fn path_for(data_dir: &Path, generation: u64) -> PathBuf {
        data_dir.join(Self::file_name(generation))
    }

    /// Creates a fresh empty WAL file for `generation`, syncs it and `data_dir`.
    pub fn create_fresh(
        vfs: &dyn Vfs,
        data_dir: &Path,
        generation: u64,
        base_seq: u64,
        anchor_hash: [u8; 32],
        durability: Durability,
        encryption_key: Option<EncryptionKey>,
    ) -> Result<Self> {
        let path = Self::path_for(data_dir, generation);
        let file = vfs.open(&path, OpenRequest::create_truncate_rw())?;
        file.sync_data()?;
        vfs.sync_directory(data_dir)?;
        Ok(Self {
            path,
            generation,
            file,
            write_offset: 0,
            last_seq: base_seq,
            tip_hash: anchor_hash,
            durability,
            encryption_key,
        })
    }

    /// Opens an existing (or creates a missing when `base_seq == required_durable_seq`)
    /// WAL segment, validates the hash chain from `(base_seq, anchor_hash)`,
    /// fails closed if `recovered_seq < required_durable_seq`, and truncates any
    /// torn uncommitted trailing bytes.
    #[allow(clippy::too_many_arguments)]
    pub fn recover(
        vfs: Arc<dyn Vfs>,
        data_dir: &Path,
        generation: u64,
        base_seq: u64,
        required_durable_seq: u64,
        anchor_hash: [u8; 32],
        durability: Durability,
        encryption_key: Option<EncryptionKey>,
    ) -> Result<WalRecovery> {
        let path = Self::path_for(data_dir, generation);
        let existed = vfs.exists(&path)?;
        if !existed {
            if base_seq < required_durable_seq {
                return Err(EngineError::WalTruncatedBelowDurable {
                    recovered_seq: base_seq,
                    durable_sequence: required_durable_seq,
                });
            }
            let wal = Self::create_fresh(
                vfs.as_ref(),
                data_dir,
                generation,
                base_seq,
                anchor_hash,
                durability,
                encryption_key,
            )?;
            return Ok(WalRecovery {
                wal,
                frames: Vec::new(),
                recovered_seq: base_seq,
                tip_hash: anchor_hash,
                truncated_tail_bytes: 0,
            });
        }

        let file = vfs.open(&path, OpenRequest::read_write_create())?;
        let file_len = file.len()?;
        let mut raw = vec![0u8; file_len as usize];
        if file_len > 0 {
            file.read_exact_at(0, &mut raw)?;
        }

        let mut offset = 0usize;
        let mut expected_seq = base_seq + 1;
        let mut expected_parent = anchor_hash;
        let mut recovered_seq = base_seq;
        let mut frames = Vec::new();

        while offset < raw.len() {
            let remaining = &raw[offset..];
            if remaining.len() < WAL_FRAME_OVERHEAD {
                // Incomplete trailing bytes -> torn tail.
                break;
            }
            let frame_len = u32::from_le_bytes(remaining[0..4].try_into().unwrap()) as usize;
            if !(WAL_FRAME_OVERHEAD..=MAX_WAL_FRAME_LEN).contains(&frame_len)
                || frame_len > remaining.len()
            {
                // Torn/zeroed/partial length prefix at tail.
                break;
            }
            let frame = &remaining[..frame_len];
            if &frame[4..12] != WAL_MAGIC {
                // Non-magic torn or zeroed bytes at tail.
                break;
            }
            let len_trailer =
                u32::from_le_bytes(frame[frame_len - 4..frame_len].try_into().unwrap()) as usize;
            if len_trailer != frame_len {
                // Torn tail: trailer mismatch.
                break;
            }

            let seq = u64::from_le_bytes(frame[12..20].try_into().unwrap());
            let mut parent_hash = [0u8; 32];
            parent_hash.copy_from_slice(&frame[20..52]);
            let stored_crc = u32::from_le_bytes(frame[52..56].try_into().unwrap());
            let payload_end = frame_len - 36; // 32B record_hash + 4B len_trailer
            let wire_payload = &frame[56..payload_end];
            let mut stored_hash = [0u8; 32];
            stored_hash.copy_from_slice(&frame[payload_end..frame_len - 4]);

            // Check CRC32C over magic || seq || parent_hash || wire_payload.
            let mut crc = crc32c::crc32c(&frame[4..52]);
            crc = crc32c::crc32c_append(crc, wire_payload);
            if crc != stored_crc {
                // Torn tail: corrupted payload before flush.
                break;
            }

            // Check BLAKE3 record_hash.
            let computed_hash = compute_record_hash(seq, &parent_hash, wire_payload);
            if computed_hash != stored_hash {
                // Torn tail or partial overwrite.
                break;
            }

            // Frame is structurally & checksum-intact! Now strictly enforce
            // sequence continuity, hash chain, and AEAD decryption (fail-closed!).
            if seq != expected_seq {
                return Err(EngineError::WalCorruption(format!(
                    "WAL sequence gap at offset {offset}: expected seq {expected_seq}, got {seq}"
                )));
            }
            if parent_hash != expected_parent {
                return Err(EngineError::WalCorruption(format!(
                    "WAL hash chain break at seq {seq}"
                )));
            }

            let plaintext_payload = if let Some(key) = &encryption_key {
                let aad_ctx = wal_aad_context(generation, seq, &parent_hash);
                key.open(AAD_DOMAIN_WAL, &aad_ctx, wire_payload)?
            } else {
                wire_payload.to_vec()
            };

            frames.push(RecoveredWalFrame {
                seq,
                parent_hash,
                record_hash: computed_hash,
                payload: plaintext_payload,
            });
            recovered_seq = seq;
            expected_seq += 1;
            expected_parent = computed_hash;
            offset += frame_len;
        }

        if recovered_seq < required_durable_seq {
            return Err(EngineError::WalTruncatedBelowDurable {
                recovered_seq,
                durable_sequence: required_durable_seq,
            });
        }

        let valid_end = offset as u64;
        let truncated_tail_bytes = file_len.saturating_sub(valid_end);
        if truncated_tail_bytes > 0 {
            file.set_len(valid_end)?;
            file.sync_data()?;
        }

        Ok(WalRecovery {
            wal: Self {
                path,
                generation,
                file,
                write_offset: valid_end,
                last_seq: recovered_seq,
                tip_hash: expected_parent,
                durability,
                encryption_key,
            },
            frames,
            recovered_seq,
            tip_hash: expected_parent,
            truncated_tail_bytes,
        })
    }

    /// Appends one payload as an atomic hash-chained frame, syncing immediately
    /// when `Durability::Strict` is active.
    pub fn append(&mut self, payload: &[u8]) -> Result<(u64, [u8; 32])> {
        let next_seq = self.last_seq + 1;
        let parent_hash = self.tip_hash;
        let wire_payload: Vec<u8> = if let Some(key) = &self.encryption_key {
            let aad_ctx = wal_aad_context(self.generation, next_seq, &parent_hash);
            key.seal(AAD_DOMAIN_WAL, &aad_ctx, payload)?
        } else {
            payload.to_vec()
        };

        let frame_len = WAL_FRAME_OVERHEAD + wire_payload.len();
        if frame_len > MAX_WAL_FRAME_LEN {
            return Err(EngineError::InvalidArgument(format!(
                "WAL frame {frame_len} bytes exceeds maximum {MAX_WAL_FRAME_LEN}"
            )));
        }

        let mut frame = Vec::with_capacity(frame_len);
        frame.extend_from_slice(&(frame_len as u32).to_le_bytes());
        frame.extend_from_slice(WAL_MAGIC);
        frame.extend_from_slice(&next_seq.to_le_bytes());
        frame.extend_from_slice(&parent_hash);

        let mut crc = crc32c::crc32c(&frame[4..52]);
        crc = crc32c::crc32c_append(crc, &wire_payload);
        frame.extend_from_slice(&crc.to_le_bytes());
        frame.extend_from_slice(&wire_payload);

        let record_hash = compute_record_hash(next_seq, &parent_hash, &wire_payload);
        frame.extend_from_slice(&record_hash);
        frame.extend_from_slice(&(frame_len as u32).to_le_bytes());
        debug_assert_eq!(frame.len(), frame_len);

        // Write atomically at current append offset (NEVER mutates prior frames!).
        self.file.write_all_at(self.write_offset, &frame)?;
        if self.durability == Durability::Strict {
            self.file.sync_data()?;
        }

        self.write_offset += frame_len as u64;
        self.last_seq = next_seq;
        self.tip_hash = record_hash;
        Ok((next_seq, record_hash))
    }

    /// Explicitly flushes all appended WAL frames to durable storage.
    pub fn sync(&self) -> Result<()> {
        self.file.sync_data()?;
        Ok(())
    }

    /// Current WAL generation number.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Sequence number of the last appended frame.
    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// BLAKE3 hash of the latest WAL frame (or checkpoint anchor if empty).
    pub fn tip_hash(&self) -> [u8; 32] {
        self.tip_hash
    }

    /// Path to this WAL file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn wal_aad_context(wal_gen: u64, seq: u64, parent_hash: &[u8; 32]) -> [u8; 48] {
    let mut out = [0u8; 48];
    out[0..8].copy_from_slice(&wal_gen.to_le_bytes());
    out[8..16].copy_from_slice(&seq.to_le_bytes());
    out[16..48].copy_from_slice(parent_hash);
    out
}

fn compute_record_hash(seq: u64, parent_hash: &[u8; 32], wire_payload: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(WAL_HASH_DOMAIN);
    hasher.update(&seq.to_le_bytes());
    hasher.update(parent_hash);
    hasher.update(wire_payload);
    *hasher.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::DeterministicVfs;

    #[test]
    fn encrypted_wal_torn_tail_recovery_and_no_nonce_reuse_on_rewrite() {
        let vfs = Arc::new(DeterministicVfs::with_durable_root("/store"));
        let dir = Path::new("/store");
        let key = EncryptionKey::generate().unwrap();

        let mut wal = Wal::create_fresh(
            vfs.as_ref(),
            dir,
            1,
            0,
            [0u8; 32],
            Durability::Strict,
            Some(key.clone()),
        )
        .unwrap();

        let (s1, _h1) = wal.append(b"commit-one").unwrap();
        let (s2, _h2) = wal.append(b"commit-two").unwrap();
        assert_eq!((s1, s2), (1, 2));
        let wal_path = wal.path().to_path_buf();
        let pre_torn_bytes = vfs.working_bytes(&wal_path).unwrap();
        drop(wal);

        // Crash with a torn half-written frame 3 appended to WAL!
        let torn_tail = b"\x80\x00\x00\x00TENGWAL1partial-garbage";
        let crashed = Arc::new(vfs.crash_fork_with_torn_tail(&wal_path, torn_tail));

        let rec = Wal::recover(
            crashed.clone(),
            dir,
            1,
            0,
            2,
            [0u8; 32],
            Durability::Strict,
            Some(key.clone()),
        )
        .unwrap();
        assert_eq!(rec.recovered_seq, 2);
        assert_eq!(rec.truncated_tail_bytes, torn_tail.len() as u64);
        assert_eq!(rec.frames.len(), 2);
        assert_eq!(rec.frames[0].payload, b"commit-one");
        assert_eq!(rec.frames[1].payload, b"commit-two");

        // Appending frame 3 after truncation gets a fresh random nonce; prior frames untouched.
        let mut wal2 = rec.wal;
        let (s3, _) = wal2.append(b"commit-three").unwrap();
        assert_eq!(s3, 3);
        let post_bytes = crashed.working_bytes(&wal_path).unwrap();
        assert_eq!(&post_bytes[..pre_torn_bytes.len()], pre_torn_bytes.as_slice());

        // Reopening with wrong key FAILS CLOSED (never truncates intact encrypted frames!).
        let wrong_key = EncryptionKey::generate().unwrap();
        let err = Wal::recover(
            crashed.clone(),
            dir,
            1,
            0,
            0,
            [0u8; 32],
            Durability::Strict,
            Some(wrong_key),
        )
        .unwrap_err();
        assert!(matches!(err, EngineError::DecryptionFailed(_)));

        // Reopening with required_durable_seq > recovered_seq FAILS CLOSED!
        let err2 = Wal::recover(
            crashed,
            dir,
            1,
            0,
            99,
            [0u8; 32],
            Durability::Strict,
            Some(key),
        )
        .unwrap_err();
        assert!(matches!(
            err2,
            EngineError::WalTruncatedBelowDurable {
                recovered_seq: 3,
                durable_sequence: 99
            }
        ));
    }
}
