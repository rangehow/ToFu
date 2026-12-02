//! Content-addressed immutable block store with transparent Zstd compression,
//! optional AES-256-GCM encryption, packed immutable segments with Bloom
//! filters, and a concurrent bounded LRU cache.
//!
//! ## Responsibility
//! Provides durable, self-verifying storage for immutable byte payloads keyed
//! by [`BlockId`] (`BLAKE3("tofu-engine:block:v1\0" || plaintext)`).
//!
//! ## Physical Layout
//! - Loose blocks: `<data_dir>/blocks/<xx>/<64-hex>.blk` (256 hash buckets).
//! - Packed immutable segments: `<data_dir>/segments/<uuid>.pseg`
//!   - Header (`TPSEG001`) + concatenated `BlockEnvelope`s + sorted 44-byte
//!     binary-search index + 64-bit Bloom filter + 40-byte CRC32C-checked footer
//!     (`TPSEGEND`).
//!
//! ## Invariants
//! - Every `get_block` verifies envelope CRC32C, `BlockId` header match,
//!   optional AEAD tag, bounded Zstd decompression, AND `BLAKE3(plaintext) == id`.
//! - Cache reads take only a shared `parking_lot::RwLock::read()` lock; recency
//!   is tracked via per-entry `AtomicU64` timestamps and evicted via O(1)
//!   amortized clock-LRU on cache miss writes.
//! - Zero panics on truncated, corrupted, or adversarial on-disk bytes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::RwLock;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::crypto::{EncryptionKey, AAD_DOMAIN_BLOCK};
use crate::error::{EngineError, Result};
use crate::vfs::{read_file_all, FileKind, OpenRequest, Vfs, VfsFile};
use crate::wal::Wal;

const BLOCK_HASH_DOMAIN: &[u8] = b"tofu-engine:block:v1\0";
const BLOCK_MAGIC: &[u8; 4] = b"TBLK";
const BLOCK_VERSION: u8 = 1;
const FLAG_ZSTD: u8 = 0x01;
const FLAG_ENCRYPTED: u8 = 0x02;
const BLOCK_HEADER_LEN: usize = 4 + 1 + 1 + 4 + 32 + 4; // 46 bytes
const BLOCK_TRAILER_LEN: usize = 4; // crc32c
const COMPRESSION_THRESHOLD_BYTES: usize = 256;
const ZSTD_LEVEL: i32 = 1;
/// Upper safety cap on a single block's uncompressed size (64 MiB) to guard
/// against corrupted `raw_len` headers triggering OOM during decompression.
const MAX_BLOCK_PLAINTEXT_BYTES: usize = 64 * 1024 * 1024;

const SEGMENT_MAGIC: &[u8; 8] = b"TPSEG001";
const SEGMENT_TRAILER_MAGIC: &[u8; 8] = b"TPSEGEND";
const SEGMENT_HEADER_LEN: usize = 16;
const SEGMENT_INDEX_ENTRY_LEN: usize = 32 + 8 + 4; // 44 bytes
const SEGMENT_FOOTER_LEN: usize = 8 + 8 + 8 + 4 + 4 + 8; // 40 bytes
const BLOOM_BITS_PER_ENTRY: usize = 10;
const BLOOM_PROBES: usize = 7;

/// Default bounded in-memory block cache budget (64 MiB).
pub const DEFAULT_BLOCK_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// 32-byte content address: `BLAKE3("tofu-engine:block:v1\0" || plaintext)`.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct BlockId([u8; 32]);

impl BlockId {
    /// Computes the canonical content address for `plaintext`.
    pub fn from_plaintext(plaintext: &[u8]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(BLOCK_HASH_DOMAIN);
        hasher.update(plaintext);
        Self(*hasher.finalize().as_bytes())
    }

    /// Constructs a `BlockId` from raw 32 bytes.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the raw 32-byte digest.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Encodes this `BlockId` as a 64-character lowercase hexadecimal string.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// Parses a 64-character hexadecimal string into a `BlockId`.
    pub fn from_hex(s: &str) -> Result<Self> {
        let bytes = hex::decode(s).map_err(|e| {
            EngineError::Corruption(format!("invalid hex BlockId '{s}': {e}"))
        })?;
        if bytes.len() != 32 {
            return Err(EngineError::Corruption(format!(
                "invalid BlockId byte length: {} (expected 32)",
                bytes.len()
            )));
        }
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&bytes);
        Ok(Self(arr))
    }

    /// Two-character lowercase hex bucket prefix (`blocks/<xx>/...`).
    pub fn bucket_hex(&self) -> String {
        format!("{:02x}", self.0[0])
    }
}

impl fmt::Debug for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BlockId({})", &self.to_hex()[..16])
    }
}

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for BlockId {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for BlockId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        BlockId::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

// ============================================================================
// Block Envelope Codec (Zstd + Optional AES-256-GCM + CRC32C + BLAKE3)
// ============================================================================

fn encode_block_envelope(
    id: &BlockId,
    plaintext: &[u8],
    key: Option<&EncryptionKey>,
) -> Result<Vec<u8>> {
    if plaintext.len() > MAX_BLOCK_PLAINTEXT_BYTES {
        return Err(EngineError::InvalidArgument(format!(
            "block plaintext {} bytes exceeds maximum {MAX_BLOCK_PLAINTEXT_BYTES}",
            plaintext.len()
        )));
    }

    let mut flags = 0u8;
    let body: Vec<u8> = if plaintext.len() >= COMPRESSION_THRESHOLD_BYTES {
        let compressed = zstd::bulk::compress(plaintext, ZSTD_LEVEL).map_err(|e| {
            EngineError::InvalidArgument(format!("zstd compression failed: {e}"))
        })?;
        if compressed.len() < plaintext.len() {
            flags |= FLAG_ZSTD;
            compressed
        } else {
            plaintext.to_vec()
        }
    } else {
        plaintext.to_vec()
    };

    let wire_payload = if let Some(enc_key) = key {
        flags |= FLAG_ENCRYPTED;
        enc_key.seal(AAD_DOMAIN_BLOCK, id.as_bytes(), &body)?
    } else {
        body
    };

    let mut out = Vec::with_capacity(BLOCK_HEADER_LEN + wire_payload.len() + BLOCK_TRAILER_LEN);
    out.extend_from_slice(BLOCK_MAGIC);
    out.push(BLOCK_VERSION);
    out.push(flags);
    out.extend_from_slice(&(plaintext.len() as u32).to_le_bytes());
    out.extend_from_slice(id.as_bytes());
    out.extend_from_slice(&(wire_payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&wire_payload);
    let crc = crc32c::crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

fn decode_block_envelope(
    expected_id: &BlockId,
    bytes: &[u8],
    key: Option<&EncryptionKey>,
) -> Result<Vec<u8>> {
    let min_len = BLOCK_HEADER_LEN + BLOCK_TRAILER_LEN;
    if bytes.len() < min_len {
        return Err(EngineError::Corruption(format!(
            "block {expected_id} envelope too short: {} bytes",
            bytes.len()
        )));
    }
    if &bytes[0..4] != BLOCK_MAGIC {
        return Err(EngineError::Corruption(format!(
            "block {expected_id} invalid magic"
        )));
    }
    if bytes[4] != BLOCK_VERSION {
        return Err(EngineError::Corruption(format!(
            "block {expected_id} unsupported version {}",
            bytes[4]
        )));
    }

    let crc_offset = bytes.len() - BLOCK_TRAILER_LEN;
    let expected_crc = u32::from_le_bytes(bytes[crc_offset..].try_into().unwrap());
    let actual_crc = crc32c::crc32c(&bytes[..crc_offset]);
    if expected_crc != actual_crc {
        return Err(EngineError::Corruption(format!(
            "block {expected_id} CRC32C mismatch (expected {expected_crc:#010x}, got {actual_crc:#010x})"
        )));
    }

    let flags = bytes[5];
    if flags & !(FLAG_ZSTD | FLAG_ENCRYPTED) != 0 {
        return Err(EngineError::Corruption(format!(
            "block {expected_id} has unknown flags {flags:#04x}"
        )));
    }
    let raw_len = u32::from_le_bytes(bytes[6..10].try_into().unwrap()) as usize;
    if raw_len > MAX_BLOCK_PLAINTEXT_BYTES {
        return Err(EngineError::Corruption(format!(
            "block {expected_id} raw_len {raw_len} exceeds safety limit"
        )));
    }
    let mut stored_id_bytes = [0u8; 32];
    stored_id_bytes.copy_from_slice(&bytes[10..42]);
    let stored_id = BlockId::from_bytes(stored_id_bytes);
    if stored_id != *expected_id {
        return Err(EngineError::Corruption(format!(
            "block id mismatch: header has {stored_id}, requested {expected_id}"
        )));
    }

    let payload_len = u32::from_le_bytes(bytes[42..46].try_into().unwrap()) as usize;
    if BLOCK_HEADER_LEN + payload_len != crc_offset {
        return Err(EngineError::Corruption(format!(
            "block {expected_id} payload length {payload_len} does not match envelope size {}",
            bytes.len()
        )));
    }
    let wire_payload = &bytes[BLOCK_HEADER_LEN..crc_offset];

    let is_encrypted = (flags & FLAG_ENCRYPTED) != 0;
    let body: Vec<u8> = match (is_encrypted, key) {
        (true, Some(enc_key)) => {
            enc_key.open(AAD_DOMAIN_BLOCK, expected_id.as_bytes(), wire_payload)?
        }
        (true, None) => return Err(EngineError::EncryptionKeyRequired),
        (false, Some(_)) => {
            return Err(EngineError::Corruption(format!(
                "block {expected_id} is unencrypted in an encrypted store"
            )));
        }
        (false, None) => wire_payload.to_vec(),
    };

    let plaintext = if (flags & FLAG_ZSTD) != 0 {
        let decompressed = zstd::bulk::decompress(&body, raw_len).map_err(|e| {
            EngineError::Corruption(format!("block {expected_id} zstd decompress failed: {e}"))
        })?;
        if decompressed.len() != raw_len {
            return Err(EngineError::Corruption(format!(
                "block {expected_id} decompressed length {} != header raw_len {raw_len}",
                decompressed.len()
            )));
        }
        decompressed
    } else {
        if body.len() != raw_len {
            return Err(EngineError::Corruption(format!(
                "block {expected_id} uncompressed length {} != header raw_len {raw_len}",
                body.len()
            )));
        }
        body
    };

    let computed_id = BlockId::from_plaintext(&plaintext);
    if computed_id != *expected_id {
        return Err(EngineError::Corruption(format!(
            "block {expected_id} BLAKE3 content verification failed (computed {computed_id})"
        )));
    }

    Ok(plaintext)
}

// ============================================================================
// 64-Bit Bloom Filter for Packed Segments
// ============================================================================

#[derive(Clone, Debug)]
struct BloomFilter64 {
    words: Vec<u64>,
}

impl BloomFilter64 {
    fn new(expected_entries: usize) -> Self {
        let total_bits = (expected_entries.max(1) * BLOOM_BITS_PER_ENTRY).max(64);
        let word_count = total_bits.div_ceil(64);
        Self {
            words: vec![0u64; word_count],
        }
    }

    fn from_words(words: Vec<u64>) -> Self {
        Self { words }
    }

    fn bit_count(&self) -> u64 {
        (self.words.len() as u64) * 64
    }

    fn hashes(id: &BlockId) -> (u64, u64) {
        let b = id.as_bytes();
        let h1 = u64::from_le_bytes(b[0..8].try_into().unwrap());
        let h2 = u64::from_le_bytes(b[8..16].try_into().unwrap()) | 1;
        (h1, h2)
    }

    fn insert(&mut self, id: &BlockId) {
        let bits = self.bit_count();
        let (h1, h2) = Self::hashes(id);
        for i in 0..BLOOM_PROBES {
            let bit = (h1.wrapping_add((i as u64).wrapping_mul(h2))) % bits;
            self.words[(bit / 64) as usize] |= 1u64 << (bit % 64);
        }
    }

    fn may_contain(&self, id: &BlockId) -> bool {
        if self.words.is_empty() {
            return false;
        }
        let bits = self.bit_count();
        let (h1, h2) = Self::hashes(id);
        for i in 0..BLOOM_PROBES {
            let bit = (h1.wrapping_add((i as u64).wrapping_mul(h2))) % bits;
            if (self.words[(bit / 64) as usize] & (1u64 << (bit % 64))) == 0 {
                return false;
            }
        }
        true
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.words.len() * 8);
        out.extend_from_slice(&(self.words.len() as u32).to_le_bytes());
        for &w in &self.words {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 4 {
            return Err(EngineError::Corruption("bloom filter truncated".into()));
        }
        let word_count = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
        if bytes.len() != 4 + word_count * 8 || word_count == 0 {
            return Err(EngineError::Corruption(format!(
                "bloom filter length mismatch: {} bytes for {word_count} words",
                bytes.len()
            )));
        }
        let mut words = Vec::with_capacity(word_count);
        for i in 0..word_count {
            let start = 4 + i * 8;
            words.push(u64::from_le_bytes(bytes[start..start + 8].try_into().unwrap()));
        }
        Ok(Self::from_words(words))
    }
}

// ============================================================================
// Packed Immutable Segment Reader & Writer
// ============================================================================

#[derive(Clone, Copy, Debug)]
struct SegmentIndexEntry {
    block_id: BlockId,
    offset: u64,
    length: u32,
}

struct PackedSegment {
    name: String,
    file: Box<dyn VfsFile>,
    file_len: u64,
    index: Vec<SegmentIndexEntry>,
    bloom: BloomFilter64,
}

impl PackedSegment {
    fn open(vfs: &dyn Vfs, segments_dir: &Path, name: String) -> Result<Self> {
        let path = segments_dir.join(&name);
        let file = vfs.open(&path, OpenRequest::read_only())?;
        let file_len = file.len()?;
        if file_len < (SEGMENT_HEADER_LEN + SEGMENT_FOOTER_LEN) as u64 {
            return Err(EngineError::Corruption(format!(
                "segment {name} too short: {file_len} bytes"
            )));
        }

        let mut header = [0u8; SEGMENT_HEADER_LEN];
        file.read_exact_at(0, &mut header)?;
        if &header[0..8] != SEGMENT_MAGIC {
            return Err(EngineError::Corruption(format!(
                "segment {name} invalid header magic"
            )));
        }
        let entry_count = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;

        let mut footer = [0u8; SEGMENT_FOOTER_LEN];
        file.read_exact_at(file_len - SEGMENT_FOOTER_LEN as u64, &mut footer)?;
        if &footer[32..40] != SEGMENT_TRAILER_MAGIC {
            return Err(EngineError::Corruption(format!(
                "segment {name} invalid footer trailer magic"
            )));
        }

        let index_offset = u64::from_le_bytes(footer[0..8].try_into().unwrap());
        let index_len = u64::from_le_bytes(footer[8..16].try_into().unwrap());
        let bloom_offset = u64::from_le_bytes(footer[16..24].try_into().unwrap());
        let bloom_len = u32::from_le_bytes(footer[24..28].try_into().unwrap()) as u64;
        let expected_crc = u32::from_le_bytes(footer[28..32].try_into().unwrap());

        let expected_index_len = (entry_count as u64) * (SEGMENT_INDEX_ENTRY_LEN as u64);
        if index_len != expected_index_len {
            return Err(EngineError::Corruption(format!(
                "segment {name} index_len {index_len} != expected {expected_index_len}"
            )));
        }
        let footer_start = file_len - SEGMENT_FOOTER_LEN as u64;
        if index_offset < SEGMENT_HEADER_LEN as u64
            || index_offset.saturating_add(index_len) != bloom_offset
            || bloom_offset.saturating_add(bloom_len) != footer_start
        {
            return Err(EngineError::Corruption(format!(
                "segment {name} section offsets invalid"
            )));
        }

        let mut index_bytes = vec![0u8; index_len as usize];
        if !index_bytes.is_empty() {
            file.read_exact_at(index_offset, &mut index_bytes)?;
        }
        let mut bloom_bytes = vec![0u8; bloom_len as usize];
        file.read_exact_at(bloom_offset, &mut bloom_bytes)?;

        // Verify footer CRC32C over index + bloom + footer[0..28].
        let mut crc = crc32c::crc32c(&index_bytes);
        crc = crc32c::crc32c_append(crc, &bloom_bytes);
        crc = crc32c::crc32c_append(crc, &footer[0..28]);
        if crc != expected_crc {
            return Err(EngineError::Corruption(format!(
                "segment {name} footer CRC32C mismatch (expected {expected_crc:#010x}, got {crc:#010x})"
            )));
        }

        let bloom = BloomFilter64::decode(&bloom_bytes)?;

        let mut index = Vec::with_capacity(entry_count);
        let mut prev_id: Option<BlockId> = None;
        for i in 0..entry_count {
            let base = i * SEGMENT_INDEX_ENTRY_LEN;
            let mut id_bytes = [0u8; 32];
            id_bytes.copy_from_slice(&index_bytes[base..base + 32]);
            let block_id = BlockId::from_bytes(id_bytes);
            if let Some(prev) = prev_id {
                if block_id <= prev {
                    return Err(EngineError::Corruption(format!(
                        "segment {name} index is not strictly sorted at entry {i}"
                    )));
                }
            }
            prev_id = Some(block_id);
            let offset = u64::from_le_bytes(index_bytes[base + 32..base + 40].try_into().unwrap());
            let length = u32::from_le_bytes(index_bytes[base + 40..base + 44].try_into().unwrap());
            if offset < SEGMENT_HEADER_LEN as u64
                || offset.saturating_add(length as u64) > index_offset
            {
                return Err(EngineError::Corruption(format!(
                    "segment {name} entry {i} range [{offset}..+{length}] out of data section"
                )));
            }
            index.push(SegmentIndexEntry {
                block_id,
                offset,
                length,
            });
        }

        Ok(Self {
            name,
            file,
            file_len,
            index,
            bloom,
        })
    }

    fn find_entry(&self, id: &BlockId) -> Option<SegmentIndexEntry> {
        if !self.bloom.may_contain(id) {
            return None;
        }
        self.index
            .binary_search_by(|entry| entry.block_id.cmp(id))
            .ok()
            .map(|idx| self.index[idx])
    }

    fn read_envelope(&self, entry: SegmentIndexEntry) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; entry.length as usize];
        self.file.read_exact_at(entry.offset, &mut buf)?;
        Ok(buf)
    }

    fn write_new(
        vfs: &dyn Vfs,
        segments_dir: &Path,
        entries: &[(BlockId, Vec<u8>)],
    ) -> Result<Self> {
        // Sort and deduplicate by BlockId.
        let mut sorted: BTreeMap<BlockId, &[u8]> = BTreeMap::new();
        for (id, env) in entries {
            sorted.insert(*id, env.as_slice());
        }

        let name = format!("{}.pseg", uuid::Uuid::new_v4().simple());
        let tmp_name = format!(".{name}.tmp");
        let tmp_path = segments_dir.join(&tmp_name);
        let final_path = segments_dir.join(&name);

        let entry_count = sorted.len();
        let mut header = [0u8; SEGMENT_HEADER_LEN];
        header[0..8].copy_from_slice(SEGMENT_MAGIC);
        header[8..12].copy_from_slice(&(entry_count as u32).to_le_bytes());

        let mut file_bytes = Vec::new();
        file_bytes.extend_from_slice(&header);

        let mut index_entries = Vec::with_capacity(entry_count);
        let mut bloom = BloomFilter64::new(entry_count);

        for (id, envelope) in sorted {
            let offset = file_bytes.len() as u64;
            let length = envelope.len() as u32;
            file_bytes.extend_from_slice(envelope);
            index_entries.push(SegmentIndexEntry {
                block_id: id,
                offset,
                length,
            });
            bloom.insert(&id);
        }

        let index_offset = file_bytes.len() as u64;
        let mut index_bytes = Vec::with_capacity(entry_count * SEGMENT_INDEX_ENTRY_LEN);
        for entry in &index_entries {
            index_bytes.extend_from_slice(entry.block_id.as_bytes());
            index_bytes.extend_from_slice(&entry.offset.to_le_bytes());
            index_bytes.extend_from_slice(&entry.length.to_le_bytes());
        }
        let index_len = index_bytes.len() as u64;
        file_bytes.extend_from_slice(&index_bytes);

        let bloom_offset = file_bytes.len() as u64;
        let bloom_bytes = bloom.encode();
        let bloom_len = bloom_bytes.len() as u32;
        file_bytes.extend_from_slice(&bloom_bytes);

        let mut footer = [0u8; SEGMENT_FOOTER_LEN];
        footer[0..8].copy_from_slice(&index_offset.to_le_bytes());
        footer[8..16].copy_from_slice(&index_len.to_le_bytes());
        footer[16..24].copy_from_slice(&bloom_offset.to_le_bytes());
        footer[24..28].copy_from_slice(&bloom_len.to_le_bytes());

        let mut crc = crc32c::crc32c(&index_bytes);
        crc = crc32c::crc32c_append(crc, &bloom_bytes);
        crc = crc32c::crc32c_append(crc, &footer[0..28]);
        footer[28..32].copy_from_slice(&crc.to_le_bytes());
        footer[32..40].copy_from_slice(SEGMENT_TRAILER_MAGIC);
        file_bytes.extend_from_slice(&footer);

        {
            let f = vfs.open(&tmp_path, OpenRequest::create_new_rw())?;
            if let Err(err) = f.write_all_at(0, &file_bytes).and_then(|()| f.sync_data()) {
                let _ = vfs.remove_file(&tmp_path);
                return Err(err.into());
            }
        }
        if let Err(err) = vfs.rename(&tmp_path, &final_path) {
            let _ = vfs.remove_file(&tmp_path);
            return Err(err.into());
        }
        vfs.sync_directory(segments_dir)?;

        PackedSegment::open(vfs, segments_dir, name)
    }
}

// ============================================================================
// Concurrent Bounded Clock-LRU Cache (parking_lot::RwLock)
// ============================================================================

struct CacheEntry {
    data: Arc<[u8]>,
    last_access: AtomicU64,
}

struct BlockCacheInner {
    map: HashMap<BlockId, CacheEntry>,
    queue: VecDeque<(BlockId, u64)>,
    current_bytes: usize,
    max_bytes: usize,
}

struct BlockCache {
    inner: RwLock<BlockCacheInner>,
    clock: AtomicU64,
}

impl BlockCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            inner: RwLock::new(BlockCacheInner {
                map: HashMap::new(),
                queue: VecDeque::new(),
                current_bytes: 0,
                max_bytes,
            }),
            clock: AtomicU64::new(1),
        }
    }

    /// Shared-lock concurrent cache lookup returning a zero-copy `Arc<[u8]>` handle.
    fn get_shared(&self, id: &BlockId) -> Option<Arc<[u8]>> {
        let guard = self.inner.read();
        let entry = guard.map.get(id)?;
        let tick = self.clock.fetch_add(1, Ordering::Relaxed);
        entry.last_access.store(tick, Ordering::Relaxed);
        Some(Arc::clone(&entry.data))
    }

    fn contains(&self, id: &BlockId) -> bool {
        self.inner.read().map.contains_key(id)
    }

    fn insert(&self, id: BlockId, data: Vec<u8>) -> Arc<[u8]> {
        let arc: Arc<[u8]> = Arc::from(data.into_boxed_slice());
        self.insert_arc(id, Arc::clone(&arc));
        arc
    }

    fn insert_arc(&self, id: BlockId, arc: Arc<[u8]>) {
        let mut guard = self.inner.write();
        if guard.max_bytes == 0 || arc.len() > guard.max_bytes {
            return;
        }
        if guard.map.contains_key(&id) {
            return;
        }
        let size = arc.len();
        while guard.current_bytes + size > guard.max_bytes {
            let Some((cand_id, queued_tick)) = guard.queue.pop_front() else {
                break;
            };
            let current_tick = match guard.map.get(&cand_id) {
                Some(entry) => entry.last_access.load(Ordering::Relaxed),
                None => continue,
            };
            if current_tick > queued_tick {
                // Entry was touched recently: give it a second chance at the tail.
                guard.queue.push_back((cand_id, current_tick));
                continue;
            }
            if let Some(evicted) = guard.map.remove(&cand_id) {
                guard.current_bytes = guard.current_bytes.saturating_sub(evicted.data.len());
            }
        }
        let tick = self.clock.fetch_add(1, Ordering::Relaxed);
        guard.current_bytes += size;
        guard.map.insert(
            id,
            CacheEntry {
                data: arc,
                last_access: AtomicU64::new(tick),
            },
        );
        guard.queue.push_back((id, tick));
    }

    fn remove(&self, id: &BlockId) {
        let mut guard = self.inner.write();
        if let Some(evicted) = guard.map.remove(id) {
            guard.current_bytes = guard.current_bytes.saturating_sub(evicted.data.len());
        }
    }
}

// ============================================================================
// BlockStore Public Surface
// ============================================================================

/// Location of a sealed `BlockEnvelope` stored inline inside the active WAL file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WalBlockLoc {
    pub frame_offset: u64,
    pub frame_len: u32,
    pub inner_offset: u32,
    pub envelope_len: u32,
}

#[derive(Default)]
struct WalBlockRegistry {
    generation: u64,
    file: Option<Arc<dyn VfsFile>>,
    entries: HashMap<BlockId, WalBlockLoc>,
}

type WalBlockSnapshot = (u64, Arc<dyn VfsFile>, Vec<(BlockId, WalBlockLoc)>);

/// Summary returned after packing loose and WAL-resident blocks into a new immutable segment.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PackLooseResult {
    pub segment_name: Option<String>,
    /// Loose `.blk` block IDs eligible for unlink after `CONTROL` checkpoints the new segment.
    pub packed_block_ids: Vec<BlockId>,
    /// Total distinct blocks packed into the new segment (loose + WAL-resident).
    pub total_blocks_packed: u64,
    pub bytes_packed: u64,
}

/// Result of GC block sweep & segment compaction (stale segment filenames are
/// deleted by the engine AFTER `CONTROL` persists the new segment manifest).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GcBlockResult {
    pub loose_blocks_removed: u64,
    pub loose_bytes_reclaimed: u64,
    pub segments_compacted: u64,
    pub retired_segment_names: Vec<String>,
    pub retired_segment_bytes: u64,
}

/// Content-addressed immutable block store backed by [`Vfs`].
pub struct BlockStore {
    vfs: Arc<dyn Vfs>,
    blocks_dir: PathBuf,
    segments_dir: PathBuf,
    encryption_key: Option<EncryptionKey>,
    cache: BlockCache,
    segments: RwLock<Vec<PackedSegment>>,
    known_buckets: RwLock<HashSet<u8>>,
    wal_blocks: RwLock<WalBlockRegistry>,
}

impl BlockStore {
    /// Opens or initializes a [`BlockStore`] under `data_dir`.
    ///
    /// If `active_segment_names` is provided (from `CONTROL`'s manifest), those
    /// segments are opened and verified. Any additional valid `.pseg` files in
    /// `segments/` are ignored unless listed (or if `active_segment_names` is
    /// `None`, all `.pseg` files in `segments/` are discovered).
    pub fn open(
        vfs: Arc<dyn Vfs>,
        data_dir: &Path,
        encryption_key: Option<EncryptionKey>,
        cache_bytes: usize,
        active_segment_names: Option<&[String]>,
    ) -> Result<Self> {
        let blocks_dir = data_dir.join("blocks");
        let segments_dir = data_dir.join("segments");

        let created_blocks = !vfs.exists(&blocks_dir)?;
        let created_segments = !vfs.exists(&segments_dir)?;
        vfs.create_dir_all(&blocks_dir)?;
        vfs.create_dir_all(&segments_dir)?;
        if created_blocks || created_segments {
            vfs.sync_directory(&blocks_dir)?;
            vfs.sync_directory(&segments_dir)?;
            vfs.sync_directory(data_dir)?;
        }

        let mut known_buckets = HashSet::new();
        for entry in vfs.read_dir(&blocks_dir)? {
            if entry.kind == FileKind::Directory && entry.file_name.len() == 2 {
                if let Ok(b) = u8::from_str_radix(&entry.file_name, 16) {
                    known_buckets.insert(b);
                }
            }
        }

        let seg_names: Vec<String> = match active_segment_names {
            Some(names) => names.to_vec(),
            None => vfs
                .read_dir(&segments_dir)?
                .into_iter()
                .filter(|e| e.kind == FileKind::File && e.file_name.ends_with(".pseg"))
                .map(|e| e.file_name)
                .collect(),
        };

        let mut loaded_segments = Vec::with_capacity(seg_names.len());
        for name in seg_names {
            loaded_segments.push(PackedSegment::open(vfs.as_ref(), &segments_dir, name)?);
        }

        Ok(Self {
            vfs,
            blocks_dir,
            segments_dir,
            encryption_key,
            cache: BlockCache::new(cache_bytes),
            segments: RwLock::new(loaded_segments),
            known_buckets: RwLock::new(known_buckets),
            wal_blocks: RwLock::new(WalBlockRegistry::default()),
        })
    }

    /// Binds this `BlockStore` to the currently active WAL generation and file handle,
    /// resetting any prior generation's WAL-inline block index.
    pub fn bind_active_wal(&self, generation: u64, file: Arc<dyn VfsFile>) {
        let mut reg = self.wal_blocks.write();
        reg.generation = generation;
        reg.file = Some(file);
        reg.entries.clear();
    }

    /// Encodes `plaintext` into a self-verifying sealed `BlockEnvelope` (Zstd +
    /// optional AES-256-GCM + CRC32C) without writing to loose storage.
    pub fn encode_envelope(&self, id: &BlockId, plaintext: &[u8]) -> Result<Vec<u8>> {
        encode_block_envelope(id, plaintext, self.encryption_key.as_ref())
    }

    /// Registers blocks that were durably written inline inside `generation`'s WAL file
    /// and optionally populates the in-memory clock-LRU cache with their plaintexts.
    pub fn register_wal_blocks(
        &self,
        generation: u64,
        blocks: Vec<(BlockId, WalBlockLoc, Option<Vec<u8>>)>,
    ) {
        if blocks.is_empty() {
            return;
        }
        {
            let mut reg = self.wal_blocks.write();
            if reg.generation == generation {
                for &(id, loc, _) in &blocks {
                    reg.entries.entry(id).or_insert(loc);
                }
            }
        }
        for (id, _, plaintext_opt) in blocks {
            if let Some(pt) = plaintext_opt {
                let _ = self.cache.insert(id, pt);
            }
        }
    }

    /// Materializes any WAL-resident blocks not already stored in packed `.pseg`
    /// segments or loose `.blk` files into durable loose `.blk` files (called by
    /// `checkpoint()` right before rotating `CONTROL` and unlinking the old WAL).
    pub fn flush_wal_blocks_to_loose(&self) -> Result<u64> {
        let (wal_gen, wal_file, snapshot): (u64, Arc<dyn VfsFile>, Vec<(BlockId, WalBlockLoc)>) = {
            let reg = self.wal_blocks.read();
            if reg.entries.is_empty() {
                return Ok(0);
            }
            let Some(ref f) = reg.file else {
                return Err(EngineError::Corruption(
                    "WAL block registry has entries without an active WAL file handle".into(),
                ));
            };
            (
                reg.generation,
                Arc::clone(f),
                reg.entries.iter().map(|(&id, &loc)| (id, loc)).collect(),
            )
        };

        let mut flushed = 0u64;
        let mut touched_buckets: BTreeSet<PathBuf> = BTreeSet::new();

        for (id, loc) in snapshot {
            if self.is_in_segments(&id) || self.vfs.exists(&self.loose_path(&id))? {
                continue;
            }
            let envelope = self.read_wal_envelope_with_file(&wal_file, wal_gen, loc)?;
            let bucket_dir = self.ensure_bucket_dir(id.as_bytes()[0])?;
            let target = self.loose_path(&id);
            let tmp = bucket_dir.join(format!(
                ".{}.tmp.{}",
                id.to_hex(),
                uuid::Uuid::new_v4().simple()
            ));
            {
                let f = self.vfs.open(&tmp, OpenRequest::create_new_rw())?;
                if let Err(err) = f.write_all_at(0, &envelope).and_then(|()| f.sync_data()) {
                    let _ = self.vfs.remove_file(&tmp);
                    return Err(err.into());
                }
            }
            if let Err(err) = self.vfs.rename(&tmp, &target) {
                let _ = self.vfs.remove_file(&tmp);
                return Err(err.into());
            }
            touched_buckets.insert(bucket_dir);
            flushed += 1;
        }

        for bucket_dir in touched_buckets {
            self.vfs.sync_directory(&bucket_dir)?;
        }
        Ok(flushed)
    }

    /// Reloads the active segment table from an explicit manifest list (used
    /// right after reading `CONTROL`'s `active_segments_manifest_id`).
    pub fn reload_segments(&self, names: &[String]) -> Result<()> {
        let mut loaded = Vec::with_capacity(names.len());
        for name in names {
            loaded.push(PackedSegment::open(
                self.vfs.as_ref(),
                &self.segments_dir,
                name.clone(),
            )?);
        }
        *self.segments.write() = loaded;
        Ok(())
    }

    /// Returns the currently active packed segment filenames.
    pub fn active_segment_names(&self) -> Vec<String> {
        self.segments
            .read()
            .iter()
            .map(|s| s.name.clone())
            .collect()
    }

    /// Stores `plaintext` durably as a content-addressed block and returns its [`BlockId`].
    pub fn put_block(&self, plaintext: &[u8]) -> Result<BlockId> {
        let id = BlockId::from_plaintext(plaintext);
        if self.is_persisted_outside_wal(&id)? {
            let _ = self.cache.insert(id, plaintext.to_vec());
            return Ok(id);
        }

        let envelope = encode_block_envelope(&id, plaintext, self.encryption_key.as_ref())?;
        let bucket_dir = self.ensure_bucket_dir(id.as_bytes()[0])?;
        let target = self.loose_path(&id);
        let tmp = bucket_dir.join(format!(
            ".{}.tmp.{}",
            id.to_hex(),
            uuid::Uuid::new_v4().simple()
        ));

        {
            let f = self.vfs.open(&tmp, OpenRequest::create_new_rw())?;
            if let Err(err) = f.write_all_at(0, &envelope).and_then(|()| f.sync_data()) {
                let _ = self.vfs.remove_file(&tmp);
                return Err(err.into());
            }
        }
        if let Err(err) = self.vfs.rename(&tmp, &target) {
            let _ = self.vfs.remove_file(&tmp);
            return Err(err.into());
        }
        self.vfs.sync_directory(&bucket_dir)?;

        let _ = self.cache.insert(id, plaintext.to_vec());
        Ok(id)
    }

    /// Stores a batch of blocks durably, coalescing `sync_directory` calls to
    /// once per touched hash bucket.
    pub fn put_blocks_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<BlockId>> {
        let mut ids = Vec::with_capacity(payloads.len());
        let mut touched_buckets: BTreeSet<PathBuf> = BTreeSet::new();
        let mut written_in_batch: HashSet<BlockId> = HashSet::new();

        for plaintext in payloads {
            let id = BlockId::from_plaintext(plaintext);
            ids.push(id);
            if written_in_batch.contains(&id) || self.is_persisted_outside_wal(&id)? {
                let _ = self.cache.insert(id, plaintext.clone());
                continue;
            }

            let envelope = encode_block_envelope(&id, plaintext, self.encryption_key.as_ref())?;
            let bucket_dir = self.ensure_bucket_dir(id.as_bytes()[0])?;
            let target = self.loose_path(&id);
            let tmp = bucket_dir.join(format!(
                ".{}.tmp.{}",
                id.to_hex(),
                uuid::Uuid::new_v4().simple()
            ));

            {
                let f = self.vfs.open(&tmp, OpenRequest::create_new_rw())?;
                if let Err(err) = f.write_all_at(0, &envelope).and_then(|()| f.sync_data()) {
                    let _ = self.vfs.remove_file(&tmp);
                    return Err(err.into());
                }
            }
            if let Err(err) = self.vfs.rename(&tmp, &target) {
                let _ = self.vfs.remove_file(&tmp);
                return Err(err.into());
            }
            touched_buckets.insert(bucket_dir);
            written_in_batch.insert(id);
            let _ = self.cache.insert(id, plaintext.clone());
        }

        for bucket_dir in touched_buckets {
            self.vfs.sync_directory(&bucket_dir)?;
        }
        Ok(ids)
    }

    /// Retrieves and cryptographically verifies the block identified by `id`,
    /// returning a zero-copy shared slice on cache hit.
    pub fn get_block_shared(&self, id: &BlockId) -> Result<Arc<[u8]>> {
        if let Some(cached) = self.cache.get_shared(id) {
            return Ok(cached);
        }

        // 1. Check packed segments first (single positional pread after Bloom + binary search).
        {
            let segments = self.segments.read();
            for seg in segments.iter().rev() {
                if let Some(entry) = seg.find_entry(id) {
                    let envelope = seg.read_envelope(entry)?;
                    let plaintext =
                        decode_block_envelope(id, &envelope, self.encryption_key.as_ref())?;
                    return Ok(self.cache.insert(*id, plaintext));
                }
            }
        }

        // 2. Check WAL-resident inline blocks (positional pread from active WAL).
        if let Some(envelope) = self.read_wal_envelope(id)? {
            let plaintext = decode_block_envelope(id, &envelope, self.encryption_key.as_ref())?;
            return Ok(self.cache.insert(*id, plaintext));
        }

        // 3. Fall back to loose block file.
        let path = self.loose_path(id);
        if !self.vfs.exists(&path)? {
            return Err(EngineError::BlockNotFound(id.to_hex()));
        }
        let envelope = read_file_all(self.vfs.as_ref(), &path)?;
        let plaintext = decode_block_envelope(id, &envelope, self.encryption_key.as_ref())?;
        Ok(self.cache.insert(*id, plaintext))
    }

    /// Retrieves and cryptographically verifies the block identified by `id`.
    pub fn get_block(&self, id: &BlockId) -> Result<Vec<u8>> {
        Ok(self.get_block_shared(id)?.to_vec())
    }

    /// Reads and verifies a block directly from storage, bypassing the in-memory
    /// cache (used by offline verification to validate every disk byte).
    pub fn get_block_uncached(&self, id: &BlockId) -> Result<Vec<u8>> {
        {
            let segments = self.segments.read();
            for seg in segments.iter().rev() {
                if let Some(entry) = seg.find_entry(id) {
                    let envelope = seg.read_envelope(entry)?;
                    return decode_block_envelope(id, &envelope, self.encryption_key.as_ref());
                }
            }
        }
        if let Some(envelope) = self.read_wal_envelope(id)? {
            return decode_block_envelope(id, &envelope, self.encryption_key.as_ref());
        }
        let path = self.loose_path(id);
        if !self.vfs.exists(&path)? {
            return Err(EngineError::BlockNotFound(id.to_hex()));
        }
        let envelope = read_file_all(self.vfs.as_ref(), &path)?;
        decode_block_envelope(id, &envelope, self.encryption_key.as_ref())
    }

    /// Returns `true` if `id` is present in cache, a packed segment, active WAL, or loose storage.
    pub fn has_block(&self, id: &BlockId) -> Result<bool> {
        if self.cache.contains(id) {
            return Ok(true);
        }
        self.is_persisted(id)
    }

    /// Packs all loose `.blk` files AND WAL-resident blocks into a new immutable `.pseg` segment.
    ///
    /// Does NOT delete the loose files yet; the caller persists the updated
    /// segment manifest in `CONTROL` first, then calls [`Self::remove_loose_blocks`].
    pub fn pack_loose_blocks(&self) -> Result<PackLooseResult> {
        let loose_ids = self.list_loose_block_ids()?;
        let wal_snapshot: Option<WalBlockSnapshot> = {
            let reg = self.wal_blocks.read();
            if reg.entries.is_empty() {
                None
            } else {
                reg.file.as_ref().map(|f| {
                    (
                        reg.generation,
                        Arc::clone(f),
                        reg.entries.iter().map(|(&id, &loc)| (id, loc)).collect(),
                    )
                })
            }
        };

        if loose_ids.is_empty() && wal_snapshot.is_none() {
            return Ok(PackLooseResult::default());
        }

        // Identify blocks already present in packed segments so we don't duplicate them.
        let mut already_packed: HashSet<BlockId> = HashSet::new();
        {
            let segments = self.segments.read();
            for seg in segments.iter() {
                for entry in &seg.index {
                    already_packed.insert(entry.block_id);
                }
            }
        }

        let mut to_pack: Vec<(BlockId, Vec<u8>)> = Vec::new();
        let mut seen_to_pack: HashSet<BlockId> = HashSet::new();
        let mut bytes_packed = 0u64;

        for id in &loose_ids {
            if already_packed.contains(id) || !seen_to_pack.insert(*id) {
                continue;
            }
            let path = self.loose_path(id);
            let envelope = read_file_all(self.vfs.as_ref(), &path)?;
            // Verify block integrity before packing into an immutable segment.
            let _ = decode_block_envelope(id, &envelope, self.encryption_key.as_ref())?;
            bytes_packed += envelope.len() as u64;
            to_pack.push((*id, envelope));
        }

        if let Some((wal_gen, wal_file, wal_entries)) = wal_snapshot {
            for (id, loc) in wal_entries {
                if already_packed.contains(&id) || !seen_to_pack.insert(id) {
                    continue;
                }
                let envelope = self.read_wal_envelope_with_file(&wal_file, wal_gen, loc)?;
                let _ = decode_block_envelope(&id, &envelope, self.encryption_key.as_ref())?;
                bytes_packed += envelope.len() as u64;
                to_pack.push((id, envelope));
            }
        }

        if to_pack.is_empty() {
            return Ok(PackLooseResult {
                segment_name: None,
                packed_block_ids: loose_ids,
                total_blocks_packed: 0,
                bytes_packed: 0,
            });
        }

        let total_blocks_packed = to_pack.len() as u64;
        let new_seg = PackedSegment::write_new(self.vfs.as_ref(), &self.segments_dir, &to_pack)?;
        let seg_name = new_seg.name.clone();
        self.segments.write().push(new_seg);

        Ok(PackLooseResult {
            segment_name: Some(seg_name),
            packed_block_ids: loose_ids,
            total_blocks_packed,
            bytes_packed,
        })
    }

    /// Removes the specified loose `.blk` files and syncs each touched bucket directory.
    pub fn remove_loose_blocks(&self, ids: &[BlockId]) -> Result<u64> {
        let mut removed = 0u64;
        let mut touched_buckets: BTreeSet<PathBuf> = BTreeSet::new();
        for id in ids {
            let path = self.loose_path(id);
            if self.vfs.exists(&path)? {
                self.vfs.remove_file(&path)?;
                removed += 1;
                if let Some(parent) = path.parent() {
                    touched_buckets.insert(parent.to_path_buf());
                }
            }
        }
        for bucket in touched_buckets {
            self.vfs.sync_directory(&bucket)?;
        }
        Ok(removed)
    }

    /// Lists all `BlockId`s currently stored in loose files, active WAL, and packed segments.
    pub fn list_stored_block_ids(&self) -> Result<HashSet<BlockId>> {
        let mut ids: HashSet<BlockId> = self.list_loose_block_ids()?.into_iter().collect();
        for seg in self.segments.read().iter() {
            for entry in &seg.index {
                ids.insert(entry.block_id);
            }
        }
        for &id in self.wal_blocks.read().entries.keys() {
            ids.insert(id);
        }
        Ok(ids)
    }

    /// Removes unreachable loose blocks immediately and compacts any packed
    /// segments containing unreachable blocks into a fresh segment.
    ///
    /// Old retired `.pseg` filenames are returned in
    /// [`GcBlockResult::retired_segment_names`] so the engine can checkpoint the
    /// updated segment manifest in `CONTROL` BEFORE unlinking retired `.pseg` files.
    pub fn remove_unreachable_blocks(&self, reachable: &HashSet<BlockId>) -> Result<GcBlockResult> {
        let mut result = GcBlockResult::default();

        // 1. Sweep loose blocks.
        let loose_ids = self.list_loose_block_ids()?;
        let mut touched_buckets: BTreeSet<PathBuf> = BTreeSet::new();
        for id in loose_ids {
            if !reachable.contains(&id) {
                let path = self.loose_path(&id);
                if let Ok(meta) = self.vfs.metadata(&path) {
                    result.loose_bytes_reclaimed += meta.len;
                }
                if self.vfs.remove_file(&path).is_ok() {
                    result.loose_blocks_removed += 1;
                    self.cache.remove(&id);
                    if let Some(parent) = path.parent() {
                        touched_buckets.insert(parent.to_path_buf());
                    }
                }
            }
        }
        for bucket in touched_buckets {
            self.vfs.sync_directory(&bucket)?;
        }

        // 2. Inspect packed segments for unreachable blocks.
        let mut surviving_entries: Vec<(BlockId, Vec<u8>)> = Vec::new();
        let mut keep_indices: Vec<usize> = Vec::new();
        {
            let segments = self.segments.read();
            for (idx, seg) in segments.iter().enumerate() {
                let mut dead_count = 0usize;
                for entry in &seg.index {
                    if !reachable.contains(&entry.block_id) {
                        dead_count += 1;
                    }
                }
                if dead_count == 0 {
                    keep_indices.push(idx);
                } else {
                    result.retired_segment_names.push(seg.name.clone());
                    result.retired_segment_bytes += seg.file_len;
                    for entry in &seg.index {
                        if reachable.contains(&entry.block_id) {
                            let env = seg.read_envelope(*entry)?;
                            surviving_entries.push((entry.block_id, env));
                        } else {
                            self.cache.remove(&entry.block_id);
                        }
                    }
                }
            }
        }

        if !result.retired_segment_names.is_empty() {
            let compacted_seg = if !surviving_entries.is_empty() {
                result.segments_compacted = 1;
                Some(PackedSegment::write_new(
                    self.vfs.as_ref(),
                    &self.segments_dir,
                    &surviving_entries,
                )?)
            } else {
                None
            };

            let mut segs = self.segments.write();
            let retired_set: HashSet<&str> = result
                .retired_segment_names
                .iter()
                .map(String::as_str)
                .collect();
            segs.retain(|s| !retired_set.contains(s.name.as_str()));
            if let Some(new_seg) = compacted_seg {
                segs.push(new_seg);
            }
        }

        Ok(result)
    }

    /// Unlinks retired `.pseg` files after `CONTROL` has durably detached them.
    pub fn remove_segment_files(&self, names: &[String]) -> Result<u64> {
        let mut removed = 0u64;
        for name in names {
            let path = self.segments_dir.join(name);
            if self.vfs.exists(&path)? {
                self.vfs.remove_file(&path)?;
                removed += 1;
            }
        }
        if removed > 0 {
            self.vfs.sync_directory(&self.segments_dir)?;
        }
        Ok(removed)
    }

    /// Re-opens and validates every active packed segment's header, index,
    /// Bloom filter, and footer CRC32C. Returns the number of verified segments.
    pub fn verify_active_segments(&self) -> Result<u64> {
        let names = self.active_segment_names();
        for name in &names {
            let _ = PackedSegment::open(self.vfs.as_ref(), &self.segments_dir, name.clone())?;
        }
        Ok(names.len() as u64)
    }

    /// Returns paths of all loose `.blk` files as `(bucket_hex, file_name, full_path)`.
    pub fn list_loose_files(&self) -> Result<Vec<(String, String, PathBuf)>> {
        let mut out = Vec::new();
        for bucket in self.vfs.read_dir(&self.blocks_dir)? {
            if bucket.kind != FileKind::Directory {
                continue;
            }
            for entry in self.vfs.read_dir(&bucket.path)? {
                if entry.kind == FileKind::File && entry.file_name.ends_with(".blk") {
                    out.push((bucket.file_name.clone(), entry.file_name, entry.path));
                }
            }
        }
        Ok(out)
    }

    /// Returns full paths of active `.pseg` files as `(file_name, full_path)`.
    pub fn list_active_segment_files(&self) -> Vec<(String, PathBuf)> {
        self.active_segment_names()
            .into_iter()
            .map(|name| {
                let p = self.segments_dir.join(&name);
                (name, p)
            })
            .collect()
    }

    /// Returns `true` if `id` is durably stored in packed segments, active WAL, or loose storage.
    pub fn is_persisted(&self, id: &BlockId) -> Result<bool> {
        if self.wal_blocks.read().entries.contains_key(id) {
            return Ok(true);
        }
        self.is_persisted_outside_wal(id)
    }

    fn is_in_segments(&self, id: &BlockId) -> bool {
        let segments = self.segments.read();
        for seg in segments.iter() {
            if seg.find_entry(id).is_some() {
                return true;
            }
        }
        false
    }

    fn is_persisted_outside_wal(&self, id: &BlockId) -> Result<bool> {
        if self.is_in_segments(id) {
            return Ok(true);
        }
        Ok(self.vfs.exists(&self.loose_path(id))?)
    }

    fn read_wal_envelope(&self, id: &BlockId) -> Result<Option<Vec<u8>>> {
        let found: Option<(u64, Arc<dyn VfsFile>, WalBlockLoc)> = {
            let reg = self.wal_blocks.read();
            let loc = reg.entries.get(id).copied();
            match (loc, &reg.file) {
                (Some(loc), Some(file)) => Some((reg.generation, Arc::clone(file), loc)),
                _ => None,
            }
        };
        match found {
            Some((wal_gen, file, loc)) => {
                Ok(Some(self.read_wal_envelope_with_file(&file, wal_gen, loc)?))
            }
            None => Ok(None),
        }
    }

    fn read_wal_envelope_with_file(
        &self,
        file: &Arc<dyn VfsFile>,
        wal_gen: u64,
        loc: WalBlockLoc,
    ) -> Result<Vec<u8>> {
        if self.encryption_key.is_none() {
            Wal::read_plaintext_slice_at(
                file.as_ref(),
                loc.frame_offset,
                loc.inner_offset,
                loc.envelope_len,
            )
        } else {
            let payload = Wal::read_frame_payload_at(
                file.as_ref(),
                wal_gen,
                loc.frame_offset,
                loc.frame_len,
                self.encryption_key.as_ref(),
            )?;
            let start = loc.inner_offset as usize;
            let end = start
                .checked_add(loc.envelope_len as usize)
                .ok_or_else(|| {
                    EngineError::WalCorruption("WAL inline block envelope length overflow".into())
                })?;
            if end > payload.len() {
                return Err(EngineError::WalCorruption(format!(
                    "WAL inline block envelope [{start}..{end}] exceeds decrypted frame payload {}",
                    payload.len()
                )));
            }
            Ok(payload[start..end].to_vec())
        }
    }

    fn loose_path(&self, id: &BlockId) -> PathBuf {
        self.blocks_dir
            .join(id.bucket_hex())
            .join(format!("{}.blk", id.to_hex()))
    }

    fn ensure_bucket_dir(&self, bucket: u8) -> Result<PathBuf> {
        let bucket_dir = self.blocks_dir.join(format!("{bucket:02x}"));
        if self.known_buckets.read().contains(&bucket) && self.vfs.exists(&bucket_dir)? {
            return Ok(bucket_dir);
        }
        let created = !self.vfs.exists(&bucket_dir)?;
        self.vfs.create_dir_all(&bucket_dir)?;
        if created {
            self.vfs.sync_directory(&bucket_dir)?;
            self.vfs.sync_directory(&self.blocks_dir)?;
        }
        self.known_buckets.write().insert(bucket);
        Ok(bucket_dir)
    }

    fn list_loose_block_ids(&self) -> Result<Vec<BlockId>> {
        let mut ids = Vec::new();
        for (_bucket, file_name, _path) in self.list_loose_files()? {
            if let Some(stem) = file_name.strip_suffix(".blk") {
                if let Ok(id) = BlockId::from_hex(stem) {
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::DeterministicVfs;

    #[test]
    fn put_get_compression_encryption_and_packing() {
        let vfs = Arc::new(DeterministicVfs::with_durable_root("/store"));
        let key = EncryptionKey::generate().unwrap();
        let store = BlockStore::open(
            vfs.clone(),
            Path::new("/store"),
            Some(key.clone()),
            1024 * 1024,
            None,
        )
        .unwrap();

        let small = b"short payload".to_vec();
        let compressible = vec![b'A'; 4096];

        let id1 = store.put_block(&small).unwrap();
        let id2 = store.put_block(&compressible).unwrap();
        // Deduplication returns identical BlockId.
        assert_eq!(store.put_block(&small).unwrap(), id1);

        assert_eq!(store.get_block(&id1).unwrap(), small);
        assert_eq!(store.get_block(&id2).unwrap(), compressible);

        // Verify loose encrypted file actually compressed + encrypted (far smaller than 4096).
        let loose_path = PathBuf::from(format!(
            "/store/blocks/{}/{}.blk",
            id2.bucket_hex(),
            id2.to_hex()
        ));
        let on_disk = vfs.working_bytes(&loose_path).unwrap();
        assert!(on_disk.len() < 512, "expected zstd compression on 4KiB block");

        // Pack loose blocks into immutable .pseg and remove loose files.
        let pack = store.pack_loose_blocks().unwrap();
        assert!(pack.segment_name.is_some());
        assert_eq!(pack.packed_block_ids.len(), 2);
        store.remove_loose_blocks(&pack.packed_block_ids).unwrap();

        // Reopen on crashed fork (proves every block, bucket, and segment was synced!).
        let crashed = Arc::new(vfs.crash_fork());
        let reopened = BlockStore::open(
            crashed,
            Path::new("/store"),
            Some(key),
            1024 * 1024,
            None,
        )
        .unwrap();
        assert_eq!(reopened.get_block_uncached(&id1).unwrap(), small);
        assert_eq!(reopened.get_block_uncached(&id2).unwrap(), compressible);
        assert_eq!(reopened.verify_active_segments().unwrap(), 1);
    }

    #[test]
    fn corrupt_block_fails_closed_without_panic() {
        let vfs = Arc::new(DeterministicVfs::with_durable_root("/store"));
        let store =
            BlockStore::open(vfs.clone(), Path::new("/store"), None, 0, None).unwrap();
        let id = store.put_block(b"integrity verified payload").unwrap();
        let path = PathBuf::from(format!(
            "/store/blocks/{}/{}.blk",
            id.bucket_hex(),
            id.to_hex()
        ));
        let mut raw = vfs.working_bytes(&path).unwrap();
        let mid = raw.len() / 2;
        raw[mid] ^= 0xFF;
        vfs.corrupt_file_bytes(&path, raw);

        let err = store.get_block(&id).unwrap_err();
        assert!(matches!(err, EngineError::Corruption(_)));
    }
}
