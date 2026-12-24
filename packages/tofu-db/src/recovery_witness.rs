//! Reconstructible recovery witness for payload-referencing WAL reopens.
//!
//! At every payload-catalog publication the engine durably installs the
//! new manifest in both CONTROL slots and then records this witness:
//! the manifest block ID plus the durable sequence it covered. At open,
//! when CONTROL still names that exact manifest, every identifier-only
//! reference in the WAL was already proven present when its transaction
//! committed against a catalog no newer than this one (segments are
//! immutable and any later catalog change rewrites the witness), so
//! recovery skips the catalog-wide index pass and restages carried
//! payloads from their WAL copies — reopen cost becomes independent of
//! the catalogued block count (docs/TOFUDB_RECOVERY_ATTRIBUTION.md,
//! TOFUDB-REOPEN-1 lever 2).
//!
//! The witness is a hint, never an authority: a missing, stale, torn or
//! unwritable cache leaves the ordinary full-catalog recovery in charge.
//! The save overwrites the cache file in place and syncs it, so a
//! witnessed crash reopens witnessed; a crash inside the save leaves a
//! truncated or checksum-invalid file, which fails closed to the full
//! scan (losing the previous witness costs only the optimization).

use std::io;
use std::path::Path;

use crate::block::BlockId;
use crate::vfs::{sync_all_barrier, sync_directory_barrier, OpenRequest, Vfs};

const MAGIC: &[u8; 8] = b"TDBRCW01";
const CACHE_FILE: &str = "recovery-witness.cache";
const HEADER_BYTES: usize = 8 + 32 + 8;
const CHECKSUM_BYTES: usize = 32;
const FILE_BYTES: usize = HEADER_BYTES + CHECKSUM_BYTES;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RecoveryWitness {
    pub manifest_block_id: BlockId,
    pub covered_sequence: u64,
}

pub(crate) fn load(root: &Path, vfs: &dyn Vfs) -> Option<RecoveryWitness> {
    let mut file = vfs
        .open(
            &root.join(CACHE_FILE),
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )
        .ok()?;
    let bytes = file.read_all(FILE_BYTES).ok()?;
    decode(&bytes)
}

fn decode(bytes: &[u8]) -> Option<RecoveryWitness> {
    if bytes.len() != FILE_BYTES || &bytes[..8] != MAGIC {
        return None;
    }
    let end = bytes.len() - CHECKSUM_BYTES;
    if blake3::hash(&bytes[..end]).as_bytes() != &bytes[end..] {
        return None;
    }
    Some(RecoveryWitness {
        manifest_block_id: BlockId(bytes[8..40].try_into().ok()?),
        covered_sequence: u64::from_le_bytes(bytes[40..48].try_into().ok()?),
    })
}

pub(crate) fn save(root: &Path, vfs: &dyn Vfs, witness: RecoveryWitness) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(FILE_BYTES);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&witness.manifest_block_id.0);
    bytes.extend_from_slice(&witness.covered_sequence.to_le_bytes());
    bytes.extend_from_slice(blake3::hash(&bytes).as_bytes());
    // Overwrite in place (no rename dance): the exclusive lease means no
    // concurrent reader, and a torn overwrite is rejected by length and
    // checksum at load, failing closed to the full catalog scan.
    let mut file = vfs.open(
        &root.join(CACHE_FILE),
        OpenRequest {
            write: true,
            create: true,
            truncate: true,
            ..OpenRequest::default()
        },
    )?;
    file.write_all_at(0, &bytes)?;
    sync_all_barrier(file.as_mut())?;
    drop(file);
    sync_directory_barrier(vfs, root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::RealVfs;

    #[test]
    fn witness_round_trips_and_torn_cache_is_discarded() {
        let root = tempfile::tempdir().unwrap();
        let witness = RecoveryWitness {
            manifest_block_id: BlockId([3; 32]),
            covered_sequence: 41,
        };
        assert_eq!(load(root.path(), &RealVfs), None);
        save(root.path(), &RealVfs, witness).unwrap();
        assert_eq!(load(root.path(), &RealVfs), Some(witness));
        let path = root.path().join(CACHE_FILE);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[10] ^= 1;
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(load(root.path(), &RealVfs), None);
    }

    #[test]
    fn failed_save_leaves_no_usable_witness_and_the_next_save_recovers() {
        let root = tempfile::tempdir().unwrap();
        let witness = RecoveryWitness {
            manifest_block_id: BlockId([2; 32]),
            covered_sequence: 2,
        };
        // A directory at the cache path forces an I/O error even under root.
        std::fs::create_dir(root.path().join(CACHE_FILE)).unwrap();
        assert!(save(root.path(), &RealVfs, witness).is_err());
        assert_eq!(load(root.path(), &RealVfs), None);
        std::fs::remove_dir(root.path().join(CACHE_FILE)).unwrap();
        save(root.path(), &RealVfs, witness).unwrap();
        assert_eq!(load(root.path(), &RealVfs), Some(witness));
    }
}
