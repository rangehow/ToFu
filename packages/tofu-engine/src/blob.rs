//! Content-addressed chunked blob store with automatic cross-branch and
//! cross-session deduplication.
//!
//! ## Responsibility
//! Splits arbitrary binary blobs into immutable 1 MiB content-addressed blocks
//! stored in [`BlockStore`], indexed by a canonical manifest block (`BlobRef`).
//!
//! ## Invariants
//! - Chunk size is fixed at [`BLOB_CHUNK_SIZE`] (`1 MiB`).
//! - Identical chunks across any blobs, branches, or sessions deduplicate
//!   automatically by `BlockId`.
//! - Every `get_blob` verifies each chunk's BLAKE3 content address (via
//!   `BlockStore`) AND the full assembled blob's end-to-end SHA-256 digest!

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::block::{BlockId, BlockStore};
use crate::error::{EngineError, Result};

/// Fixed chunk size for content-addressed blob storage (1 MiB).
pub const BLOB_CHUNK_SIZE: usize = 1024 * 1024;

const BLOB_MANIFEST_MAGIC: &[u8; 8] = b"TBLOB001";

/// Content-addressed handle and metadata for a stored chunked blob.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BlobRef {
    /// Content address (`BlockId`) of the canonical blob manifest block.
    pub id: BlockId,
    /// Total uncompressed byte length of the blob.
    pub total_bytes: u64,
    /// End-to-end SHA-256 digest of the complete unchunked blob payload.
    pub sha256: [u8; 32],
    /// Ordered list of 1 MiB chunk `BlockId`s.
    pub chunk_ids: Vec<BlockId>,
}

/// Splits `data` into 1 MiB immutable content-addressed chunks, writes a
/// canonical manifest block to `store`, and returns its [`BlobRef`].
pub fn put_blob(store: &BlockStore, data: &[u8]) -> Result<BlobRef> {
    let mut sha = Sha256::new();
    sha.update(data);
    let sha256: [u8; 32] = sha.finalize().into();

    let mut chunk_ids = Vec::with_capacity(data.len().div_ceil(BLOB_CHUNK_SIZE));
    for chunk in data.chunks(BLOB_CHUNK_SIZE) {
        let cid = store.put_block(chunk)?;
        chunk_ids.push(cid);
    }

    let manifest_bytes = encode_manifest(data.len() as u64, &sha256, &chunk_ids);
    let id = store.put_block(&manifest_bytes)?;

    Ok(BlobRef {
        id,
        total_bytes: data.len() as u64,
        sha256,
        chunk_ids,
    })
}

/// Loads and validates only the [`BlobRef`] manifest without reading chunk bodies.
pub fn get_blob_ref(store: &BlockStore, blob_id: &BlockId) -> Result<BlobRef> {
    let raw = store.get_block(blob_id)?;
    decode_manifest(*blob_id, &raw)
}

/// Loads, reassembles, and end-to-end SHA-256 verifies the blob identified by `blob_id`.
pub fn get_blob(store: &BlockStore, blob_id: &BlockId) -> Result<Vec<u8>> {
    let manifest = get_blob_ref(store, blob_id)?;
    let mut out = Vec::with_capacity(manifest.total_bytes as usize);
    let mut sha = Sha256::new();

    for chunk_id in &manifest.chunk_ids {
        let chunk = store.get_block(chunk_id)?;
        sha.update(&chunk);
        out.extend_from_slice(&chunk);
    }

    if out.len() as u64 != manifest.total_bytes {
        return Err(EngineError::Corruption(format!(
            "blob {} assembled length {} != manifest total_bytes {}",
            manifest.id,
            out.len(),
            manifest.total_bytes
        )));
    }
    let actual_sha: [u8; 32] = sha.finalize().into();
    if actual_sha != manifest.sha256 {
        return Err(EngineError::Corruption(format!(
            "blob {} SHA-256 mismatch",
            manifest.id
        )));
    }
    Ok(out)
}

/// Verifies a blob's manifest and every chunk directly from disk (uncached)
/// and records verified `BlockId`s into `verified_blocks`.
pub fn verify_blob(
    store: &BlockStore,
    blob_id: &BlockId,
    verified_blocks: &mut HashSet<BlockId>,
) -> Result<BlobRef> {
    let raw = if verified_blocks.insert(*blob_id) {
        store.get_block_uncached(blob_id)?
    } else {
        store.get_block(blob_id)?
    };
    let manifest = decode_manifest(*blob_id, &raw)?;
    let mut total_len = 0u64;
    let mut sha = Sha256::new();

    for chunk_id in &manifest.chunk_ids {
        let chunk = if verified_blocks.insert(*chunk_id) {
            store.get_block_uncached(chunk_id)?
        } else {
            store.get_block(chunk_id)?
        };
        total_len += chunk.len() as u64;
        sha.update(&chunk);
    }

    if total_len != manifest.total_bytes {
        return Err(EngineError::Corruption(format!(
            "blob {} chunk sum {total_len} != manifest total_bytes {}",
            manifest.id, manifest.total_bytes
        )));
    }
    let actual_sha: [u8; 32] = sha.finalize().into();
    if actual_sha != manifest.sha256 {
        return Err(EngineError::Corruption(format!(
            "blob {} end-to-end SHA-256 mismatch",
            manifest.id
        )));
    }
    Ok(manifest)
}

/// Adds the blob manifest and every referenced chunk `BlockId` to `reachable` (for GC).
pub fn collect_blob_blocks(
    store: &BlockStore,
    blob_id: &BlockId,
    reachable: &mut HashSet<BlockId>,
) -> Result<()> {
    reachable.insert(*blob_id);
    let manifest = get_blob_ref(store, blob_id)?;
    for chunk_id in manifest.chunk_ids {
        reachable.insert(chunk_id);
    }
    Ok(())
}

fn encode_manifest(total_bytes: u64, sha256: &[u8; 32], chunk_ids: &[BlockId]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + 8 + 32 + 4 + chunk_ids.len() * 32);
    out.extend_from_slice(BLOB_MANIFEST_MAGIC);
    out.extend_from_slice(&total_bytes.to_le_bytes());
    out.extend_from_slice(sha256);
    out.extend_from_slice(&(chunk_ids.len() as u32).to_le_bytes());
    for cid in chunk_ids {
        out.extend_from_slice(cid.as_bytes());
    }
    out
}

fn decode_manifest(id: BlockId, raw: &[u8]) -> Result<BlobRef> {
    const HEADER: usize = 8 + 8 + 32 + 4; // 52 bytes
    if raw.len() < HEADER {
        return Err(EngineError::Corruption(format!(
            "blob manifest {id} truncated: {} bytes",
            raw.len()
        )));
    }
    if &raw[0..8] != BLOB_MANIFEST_MAGIC {
        return Err(EngineError::Corruption(format!(
            "blob manifest {id} invalid magic"
        )));
    }
    let total_bytes = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&raw[16..48]);
    let chunk_count = u32::from_le_bytes(raw[48..52].try_into().unwrap()) as usize;
    let expected_len = HEADER
        .checked_add(
            chunk_count
                .checked_mul(32)
                .ok_or_else(|| EngineError::Corruption("blob chunk_count overflow".into()))?,
        )
        .ok_or_else(|| EngineError::Corruption("blob manifest len overflow".into()))?;
    if raw.len() != expected_len {
        return Err(EngineError::Corruption(format!(
            "blob manifest {id} length {} != expected {expected_len}",
            raw.len()
        )));
    }
    let mut chunk_ids = Vec::with_capacity(chunk_count);
    for i in 0..chunk_count {
        let start = HEADER + i * 32;
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&raw[start..start + 32]);
        chunk_ids.push(BlockId::from_bytes(bytes));
    }
    Ok(BlobRef {
        id,
        total_bytes,
        sha256,
        chunk_ids,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::vfs::DeterministicVfs;

    #[test]
    fn chunked_blob_deduplicates_1mib_chunks_and_verifies_sha256() {
        let vfs = Arc::new(DeterministicVfs::with_durable_root("/store"));
        let store = BlockStore::open(vfs, Path::new("/store"), None, 8 * 1024 * 1024, None).unwrap();

        // 2.5 MiB blob -> 3 chunks (1 MiB, 1 MiB, 0.5 MiB)
        let mut data1 = vec![0x11u8; BLOB_CHUNK_SIZE];
        data1.extend(vec![0x22u8; BLOB_CHUNK_SIZE]);
        data1.extend(vec![0x33u8; BLOB_CHUNK_SIZE / 2]);

        let ref1 = put_blob(&store, &data1).unwrap();
        assert_eq!(ref1.chunk_ids.len(), 3);
        assert_eq!(ref1.total_bytes, data1.len() as u64);
        assert_eq!(get_blob(&store, &ref1.id).unwrap(), data1);

        // Second blob sharing the first two 1 MiB chunks!
        let mut data2 = vec![0x11u8; BLOB_CHUNK_SIZE];
        data2.extend(vec![0x22u8; BLOB_CHUNK_SIZE]);
        data2.extend(vec![0x44u8; 128]);
        let ref2 = put_blob(&store, &data2).unwrap();
        assert_eq!(ref2.chunk_ids[0], ref1.chunk_ids[0]);
        assert_eq!(ref2.chunk_ids[1], ref1.chunk_ids[1]);
        assert_ne!(ref2.chunk_ids[2], ref1.chunk_ids[2]);
        assert_eq!(get_blob(&store, &ref2.id).unwrap(), data2);

        // Empty blob round-trips cleanly.
        let empty_ref = put_blob(&store, b"").unwrap();
        assert_eq!(empty_ref.total_bytes, 0);
        assert!(empty_ref.chunk_ids.is_empty());
        assert_eq!(get_blob(&store, &empty_ref.id).unwrap(), b"");
    }
}
