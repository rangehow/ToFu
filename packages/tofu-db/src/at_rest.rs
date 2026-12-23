//! Crash-safe, nonce-reuse-free block-at-rest encryption behind the VFS seam.
//!
//! ## Responsibility
//! Encrypts payload-bearing files (`blocks/**`, `blocks-overflow/**`,
//! `payload-segments/**`, `active*.wal`) transparently at the [`Vfs`] /
//! [`VfsFile`] boundary while preserving content addressing
//! (`BlockId = BLAKE3(plaintext)`), CRC32C / BLAKE3 / hash-chain verification
//! on plaintext, and 100% read backward compatibility with legacy v1 encrypted
//! files.
//!
//! ## v2 Wire Format (`TDBENC02`)
//! Every newly created encrypted file begins with a 32-byte header written at
//! physical offset 0 on its first non-empty write:
//!
//! ```text
//! Offset  Size  Field
//! 0..8       8  magic     = b"TDBENC02"
//! 8..9       1  file_kind = 1 (RandomAccess) | 2 (AppendOnlyWal)
//! 9..16      7  reserved  = [0; 7]
//! 16..32    16  file_uuid = CSPRNG 128-bit random identifier (getrandom)
//! ```
//!
//! Because `file_uuid` is randomly generated at file creation and bound into
//! every AEAD AAD (instead of the mutable filesystem path), atomic temp-to-final
//! renames (`.new-<uuid>` → `<id>.blk` / `<uuid>.pseg`) perform **zero
//! re-encryption** — just one O(1) `Vfs::rename`. Cross-file region/frame
//! splicing is rejected by GCM authentication (`file_uuid` differs), cross-kind
//! file transplantation (e.g. WAL → block) is rejected by `file_kind`, and
//! whole-file identity is independently enforced by upper-layer content
//! addressing (`BlockId`), segment header UUIDs, and WAL hash chains.
//!
//! ### Random-access files (`blocks/**`, `blocks-overflow/**`, `payload-segments/**`, `file_kind = 1`)
//! Following the 32-byte header, plaintext is partitioned into fixed 4 KiB
//! ([`REGION_BYTES`]) regions. Each stored region at physical offset
//! `32 + region_index * V2_STORED_REGION_BYTES` (`V2_STORED_REGION_BYTES = 4124`)
//! has the inline layout:
//!
//! ```text
//! [12B CSPRNG random nonce | ciphertext(plain_len) | 16B GCM tag]
//! aad = "tofu-db:at-rest:region:v2\0" ‖ file_uuid (16B) ‖ region_index (u64 LE) ‖ plain_len (u64 LE)
//! ```
//!
//! Every seal (including offset-0 header rewrites in `.pseg`/`.blk` staging
//! files, `set_len` truncations, or independent 4 KiB slot overwrites) mints a
//! **fresh CSPRNG 96-bit random nonce** (`rand_core::OsRng`). Overwriting one
//! 4 KiB slot never reuses a nonce and never touches adjacent 4 KiB slots.
//!
//! ### Append-only WAL files (`active*.wal`, `file_kind = 2`)
//! Following the 32-byte header, each append (`write_all_at` at EOF, split at
//! [`WAL_MAX_FRAME_PLAIN_BYTES`] = 256 KiB for large batches) appends one or
//! more independent self-describing authenticated frames:
//!
//! ```text
//! [8B plain_offset (u64 LE) | 4B plain_len (u32 LE) | 12B CSPRNG nonce | ciphertext(plain_len) | 16B GCM tag]
//! aad = "tofu-db:at-rest:wal-frame:v2\0" ‖ file_uuid (16B) ‖ frame_index (u64 LE)
//!       ‖ plain_offset (u64 LE) ‖ plain_len (u32 LE)
//! ```
//!
//! Appending Record N+1 NEVER overwrites or read-modifies physical bytes of
//! previously committed Record N — even when Record N and Record N+1 fall
//! inside the same 4 KiB boundary. A crash or `ShortWrite` mid-append leaves
//! every prior frame 100% intact and exposes a single sentinel torn-tail byte
//! past the last complete frame so `ActiveLog::recover` truncates cleanly to
//! the committed frame boundary (`set_len`) without touching committed bytes,
//! while `ActiveLog::scan` still rejects corrupt sealed predecessors.
//!
//! ## Legacy v1 Read Backward Compatibility
//! Existing v1 encrypted files (no `TDBENC02` header; fixed 4112-byte regions
//! of `ciphertext ‖ 16B tag` using path-derived `file_identity` and
//! deterministic nonces) are detected automatically at open and decrypted
//! transparently. Legacy v1 files keep their exact path-bound identity and
//! rename-reencryption behavior.
//!
//! ## Which files are encrypted
//! - `blocks/**`, `blocks-overflow/**`, `payload-segments/**` — **Encrypted**
//!   (`RandomAccess`).
//! - `active*.wal` — **Encrypted** (`AppendOnlyWal`).
//! - `CONTROL`, `LOCK`, `encryption.keyid`, `store-format.v1`,
//!   `payload-read-hints.cache` — metadata-only (no user payload), **Left
//!   plaintext**.
//!
//! ## Key management and fail-closed reopen
//! The master key is a zeroized 32-byte value supplied via
//! `TOFU_DB_AT_REST_KEY` (read into a bounded buffer, removed from the
//! environment, and zeroized). `key_id = SHA-256(key)[..8]` is published in
//! `encryption.keyid`; opening with a wrong or absent key fails closed.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

use crate::vfs::{
    BoundedDirectoryEntries, BoundedDirectoryMatches, DirectoryEntry, FileKind, OpenRequest, Vfs,
    VfsFile,
};

/// Plaintext region size for random-access encrypted files (4 KiB).
pub const REGION_BYTES: usize = 4096;
/// Inline CSPRNG random 96-bit AES-GCM nonce bytes per v2 region/frame.
pub const V2_NONCE_BYTES: usize = 12;
/// Inline 128-bit AES-GCM authentication tag bytes.
const TAG_BYTES: usize = 16;
/// Fixed 32-byte v2 file header (`TDBENC02` + kind + reserved + 16-byte random UUID).
pub const V2_HEADER_BYTES: usize = 32;
/// Stored bytes for one full v2 random-access region (`12B nonce + 4096B ct + 16B tag`).
pub const V2_STORED_REGION_BYTES: usize = V2_NONCE_BYTES + REGION_BYTES + TAG_BYTES;
const V2_REGION_OVERHEAD_BYTES: usize = V2_NONCE_BYTES + TAG_BYTES;

/// Stored bytes for one full legacy v1 region (`4096B ct + 16B tag`).
const V1_STORED_REGION_BYTES: usize = REGION_BYTES + TAG_BYTES;

const KEY_ID_BYTES: usize = 8;
const WITNESS_FILE: &str = "encryption.keyid";

const V2_MAGIC: &[u8; 8] = b"TDBENC02";
const V2_KIND_RANDOM_ACCESS: u8 = 1;
const V2_KIND_APPEND_ONLY_WAL: u8 = 2;

/// Maximum plaintext bytes stored in one v2 append-only WAL frame.
/// Normal WAL commits fit in a single frame; large group commits split into
/// bounded 256 KiB frames, each with an independent fresh CSPRNG nonce.
const WAL_MAX_FRAME_PLAIN_BYTES: usize = 256 * 1024;
/// Per-frame header: `plain_offset (8B) ‖ plain_len (4B) ‖ nonce (12B)`.
const WAL_FRAME_HEADER_BYTES: usize = 8 + 4 + V2_NONCE_BYTES;
const WAL_FRAME_OVERHEAD_BYTES: usize = WAL_FRAME_HEADER_BYTES + TAG_BYTES;

const V1_AAD_DOMAIN: &[u8] = b"tofu-db:at-rest:aes-256-gcm:v1\0";
const V1_NONCE_DOMAIN: &[u8] = b"tofu-db:at-rest:nonce:v1\0";
const V1_FILE_IDENTITY_DOMAIN: &[u8] = b"tofu-db:at-rest:file:v1\0";
const V2_REGION_AAD_DOMAIN: &[u8] = b"tofu-db:at-rest:region:v2\0";
const V2_WAL_FRAME_AAD_DOMAIN: &[u8] = b"tofu-db:at-rest:wal-frame:v2\0";
const WITNESS_DOMAIN: &[u8] = b"tofu-db:at-rest:witness:v1\0";

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn random_nonce() -> [u8; V2_NONCE_BYTES] {
    let mut nonce = [0_u8; V2_NONCE_BYTES];
    OsRng.fill_bytes(&mut nonce);
    nonce
}

fn random_file_uuid() -> [u8; 16] {
    let mut uuid = [0_u8; 16];
    OsRng.fill_bytes(&mut uuid);
    uuid
}

/// Zeroized 32-byte master key with its derived non-secret fingerprint.
#[derive(Clone)]
pub struct AtRestKey {
    key: [u8; 32],
    key_id: [u8; KEY_ID_BYTES],
}

impl Drop for AtRestKey {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl AtRestKey {
    /// Derives a master key from a bounded ASCII launch secret, mirroring
    /// `daemon::derive_auth_token`. The caller zeroizes the source buffer.
    pub fn derive(secret: &[u8]) -> io::Result<Self> {
        if !(32..=256).contains(&secret.len()) || !secret.is_ascii() {
            return Err(invalid_input(
                "TOFU_DB_AT_REST_KEY must contain 32..256 ASCII bytes",
            ));
        }
        let mut digest = Sha256::new();
        digest.update(b"tofu-db:at-rest:master-key:v1\0");
        digest.update(secret);
        Ok(Self::from_key(digest.finalize().into()))
    }

    /// Wraps an already-derived 32-byte master key.
    pub fn from_key(key: [u8; 32]) -> Self {
        let key_hash = Sha256::digest(key);
        let mut key_id = [0; KEY_ID_BYTES];
        key_id.copy_from_slice(&key_hash[..KEY_ID_BYTES]);
        Self { key, key_id }
    }

    pub fn key_id(&self) -> [u8; KEY_ID_BYTES] {
        self.key_id
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PayloadFileKind {
    RandomAccess,
    AppendOnlyWal,
}

impl PayloadFileKind {
    fn wire_byte(self) -> u8 {
        match self {
            Self::RandomAccess => V2_KIND_RANDOM_ACCESS,
            Self::AppendOnlyWal => V2_KIND_APPEND_ONLY_WAL,
        }
    }
}

/// Classifies a data-dir-relative path into its encryption format kind, or
/// `None` when the file is metadata/control (left plaintext).
fn classify_payload_path(store_relative: &Path) -> Option<PayloadFileKind> {
    let mut components = store_relative.components();
    let first = components.next()?;
    let first = first.as_os_str().to_string_lossy();
    if first == "blocks" || first == crate::block::OVERFLOW_DIRECTORY || first == "payload-segments"
    {
        return Some(PayloadFileKind::RandomAccess);
    }
    if components.next().is_none() {
        let name = first.into_owned();
        if name.starts_with("active") && name.ends_with(".wal") {
            return Some(PayloadFileKind::AppendOnlyWal);
        }
    }
    None
}

fn is_payload_path(store_relative: &Path) -> bool {
    classify_payload_path(store_relative).is_some()
}

fn encode_v2_header(kind: PayloadFileKind, file_uuid: &[u8; 16]) -> [u8; V2_HEADER_BYTES] {
    let mut header = [0_u8; V2_HEADER_BYTES];
    header[..8].copy_from_slice(V2_MAGIC);
    header[8] = kind.wire_byte();
    header[16..32].copy_from_slice(file_uuid);
    header
}

fn decode_v2_header(
    header: &[u8; V2_HEADER_BYTES],
    expected_kind: PayloadFileKind,
) -> io::Result<[u8; 16]> {
    if &header[..8] != V2_MAGIC {
        return Err(invalid_data("at-rest v2 header magic mismatch"));
    }
    if header[8] != expected_kind.wire_byte() {
        return Err(invalid_data("at-rest v2 file kind mismatch"));
    }
    if header[9..16].iter().any(|byte| *byte != 0) {
        return Err(invalid_data("at-rest v2 header reserved bytes are nonzero"));
    }
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&header[16..32]);
    Ok(uuid)
}

fn v2_region_aad(file_uuid: &[u8; 16], region_index: u64, plain_len: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(V2_REGION_AAD_DOMAIN.len() + 16 + 8 + 8);
    aad.extend_from_slice(V2_REGION_AAD_DOMAIN);
    aad.extend_from_slice(file_uuid);
    aad.extend_from_slice(&region_index.to_le_bytes());
    aad.extend_from_slice(&plain_len.to_le_bytes());
    aad
}

fn v2_wal_frame_aad(
    file_uuid: &[u8; 16],
    frame_index: u64,
    plain_offset: u64,
    plain_len: u32,
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(V2_WAL_FRAME_AAD_DOMAIN.len() + 16 + 8 + 8 + 4);
    aad.extend_from_slice(V2_WAL_FRAME_AAD_DOMAIN);
    aad.extend_from_slice(file_uuid);
    aad.extend_from_slice(&frame_index.to_le_bytes());
    aad.extend_from_slice(&plain_offset.to_le_bytes());
    aad.extend_from_slice(&plain_len.to_le_bytes());
    aad
}

/// Legacy v1 per-file identity bound into every v1 region's AAD.
fn v1_file_identity(store_relative: &Path) -> io::Result<[u8; 32]> {
    let text = store_relative.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "at-rest encrypted path is not valid UTF-8",
        )
    })?;
    let mut digest = Sha256::new();
    digest.update(V1_FILE_IDENTITY_DOMAIN);
    digest.update((text.len() as u32).to_le_bytes());
    digest.update(text.as_bytes());
    Ok(digest.finalize().into())
}

fn v1_region_aad(identity: &[u8; 32], region_index: u64, region_len: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(V1_AAD_DOMAIN.len() + 32 + 8 + 8);
    aad.extend_from_slice(V1_AAD_DOMAIN);
    aad.extend_from_slice(identity);
    aad.extend_from_slice(&region_index.to_le_bytes());
    aad.extend_from_slice(&region_len.to_le_bytes());
    aad
}

fn v1_region_nonce(key_id: &[u8; KEY_ID_BYTES], aad: &[u8]) -> [u8; V2_NONCE_BYTES] {
    let mut digest = Sha256::new();
    digest.update(V1_NONCE_DOMAIN);
    digest.update(key_id);
    digest.update(aad);
    let out = digest.finalize();
    let mut nonce = [0; V2_NONCE_BYTES];
    nonce.copy_from_slice(&out[..V2_NONCE_BYTES]);
    nonce
}

fn v2_stored_region_offset(region_index: u64) -> io::Result<u64> {
    region_index
        .checked_mul(V2_STORED_REGION_BYTES as u64)
        .and_then(|offset| offset.checked_add(V2_HEADER_BYTES as u64))
        .ok_or_else(|| invalid_data("at-rest v2 physical offset overflow"))
}

fn v1_stored_region_offset(region_index: u64) -> io::Result<u64> {
    region_index
        .checked_mul(V1_STORED_REGION_BYTES as u64)
        .ok_or_else(|| invalid_data("at-rest v1 physical offset overflow"))
}

#[derive(Clone, Copy, Debug)]
struct WalFrameEntry {
    frame_index: u64,
    plain_offset: u64,
    plain_len: u32,
    phys_offset: u64,
    phys_len: u64,
}

impl WalFrameEntry {
    fn plain_end(self) -> u64 {
        self.plain_offset.saturating_add(u64::from(self.plain_len))
    }

    fn phys_end(self) -> u64 {
        self.phys_offset.saturating_add(self.phys_len)
    }
}

#[derive(Debug)]
struct WalIndex {
    frames: Vec<WalFrameEntry>,
    valid_plain_end: u64,
    valid_phys_end: u64,
    /// True when trailing physical bytes exist beyond the last complete frame
    /// (e.g. a crash or `ShortWrite` mid-append). Exposed as one trailing
    /// zero sentinel byte so `ActiveLog::recover` truncates cleanly to
    /// `valid_plain_end` and `ActiveLog::scan` rejects torn sealed logs.
    torn_tail: bool,
    indexed_inner_len: u64,
}

impl WalIndex {
    fn empty() -> Self {
        Self {
            frames: Vec::new(),
            valid_plain_end: 0,
            valid_phys_end: V2_HEADER_BYTES as u64,
            torn_tail: false,
            indexed_inner_len: V2_HEADER_BYTES as u64,
        }
    }

    fn logical_len(&self) -> u64 {
        if self.torn_tail {
            self.valid_plain_end.saturating_add(1)
        } else {
            self.valid_plain_end
        }
    }

    fn scan(inner: &mut dyn VfsFile) -> io::Result<Self> {
        let mut index = Self::empty();
        index.scan_from_current(inner)?;
        Ok(index)
    }

    fn scan_from_current(&mut self, inner: &mut dyn VfsFile) -> io::Result<()> {
        let stored_len = inner.len()?;
        if stored_len < V2_HEADER_BYTES as u64 {
            return Err(invalid_data("at-rest v2 WAL header is truncated"));
        }
        let mut phys = self.valid_phys_end;
        let mut plain = self.valid_plain_end;
        let mut frame_index = self.frames.len() as u64;
        self.torn_tail = false;

        while phys < stored_len {
            let remaining = stored_len - phys;
            if remaining < WAL_FRAME_OVERHEAD_BYTES as u64 {
                self.torn_tail = true;
                break;
            }
            let mut prefix = [0_u8; 12];
            inner.read_exact_at(phys, &mut prefix)?;
            if prefix == [0_u8; 12] {
                self.torn_tail = true;
                break;
            }
            let mut offset_bytes = [0u8; 8];
            offset_bytes.copy_from_slice(&prefix[0..8]);
            let mut len_bytes = [0u8; 4];
            len_bytes.copy_from_slice(&prefix[8..12]);
            let frame_plain_offset = u64::from_le_bytes(offset_bytes);
            let frame_plain_len = u32::from_le_bytes(len_bytes);
            if frame_plain_offset != plain {
                return Err(invalid_data("at-rest WAL frame offset mismatch"));
            }
            if frame_plain_len == 0 || frame_plain_len as usize > WAL_MAX_FRAME_PLAIN_BYTES {
                return Err(invalid_data("at-rest WAL frame length is out of bounds"));
            }
            let phys_len = WAL_FRAME_OVERHEAD_BYTES as u64 + u64::from(frame_plain_len);
            if phys_len > remaining {
                // Short write / crash mid-append: all prior frames remain intact.
                self.torn_tail = true;
                break;
            }
            self.frames.push(WalFrameEntry {
                frame_index,
                plain_offset: plain,
                plain_len: frame_plain_len,
                phys_offset: phys,
                phys_len,
            });
            phys = phys
                .checked_add(phys_len)
                .ok_or_else(|| invalid_data("at-rest WAL physical offset overflow"))?;
            plain = plain
                .checked_add(u64::from(frame_plain_len))
                .ok_or_else(|| invalid_data("at-rest WAL logical offset overflow"))?;
            frame_index = frame_index
                .checked_add(1)
                .ok_or_else(|| invalid_data("at-rest WAL frame index overflow"))?;
        }
        self.valid_plain_end = plain;
        self.valid_phys_end = phys;
        self.indexed_inner_len = stored_len;
        Ok(())
    }
}

enum FileMode {
    /// Empty file (0 physical bytes); v2 header will be written on first
    /// non-empty write with a fresh random `file_uuid`.
    V2Pending { kind: PayloadFileKind },
    /// v2 random-access region file (`TDBENC02`, `file_kind = 1`).
    V2RandomAccess { file_uuid: [u8; 16] },
    /// v2 append-only framed WAL (`TDBENC02`, `file_kind = 2`).
    V2Wal {
        file_uuid: [u8; 16],
        index: WalIndex,
        cached_frame: Option<(u64, Vec<u8>)>,
    },
    /// v2 WAL whose very first write tore before the 32-byte header finished.
    /// Exposes 1 trailing torn sentinel byte so `ActiveLog::recover` truncates
    /// cleanly to 0 when `durable_sequence == 0`.
    V2WalTornInitialHeader,
    /// Legacy v1 region-encrypted file (read/write backward compatibility).
    V1Legacy { identity: [u8; 32] },
}

/// The encrypting [`VfsFile`]. Supports v2 (`TDBENC02` random-access regions
/// and append-only WAL frames, both with per-write CSPRNG 96-bit nonces) and
/// legacy v1 files transparently.
struct EncryptingFile {
    inner: Box<dyn VfsFile>,
    cipher: Aes256Gcm,
    key_id: [u8; KEY_ID_BYTES],
    mode: FileMode,
}

impl Drop for EncryptingFile {
    fn drop(&mut self) {
        if let FileMode::V2Wal {
            cached_frame: Some((_, ref mut bytes)),
            ..
        } = self.mode
        {
            bytes.zeroize();
        }
    }
}

impl EncryptingFile {
    fn open(
        mut inner: Box<dyn VfsFile>,
        key: &AtRestKey,
        relative: &Path,
        kind: PayloadFileKind,
        freshly_empty: bool,
    ) -> io::Result<Self> {
        let cipher = Aes256Gcm::new_from_slice(&key.key).expect("AES-256 key length is fixed");
        let mode = if freshly_empty {
            FileMode::V2Pending { kind }
        } else {
            let stored_len = inner.len()?;
            if stored_len == 0 {
                FileMode::V2Pending { kind }
            } else if stored_len >= V2_HEADER_BYTES as u64 {
                let mut header = [0_u8; V2_HEADER_BYTES];
                inner.read_exact_at(0, &mut header)?;
                if &header[..8] == V2_MAGIC {
                    let file_uuid = decode_v2_header(&header, kind)?;
                    match kind {
                        PayloadFileKind::RandomAccess => FileMode::V2RandomAccess { file_uuid },
                        PayloadFileKind::AppendOnlyWal => {
                            let index = WalIndex::scan(inner.as_mut())?;
                            FileMode::V2Wal {
                                file_uuid,
                                index,
                                cached_frame: None,
                            }
                        }
                    }
                } else {
                    FileMode::V1Legacy {
                        identity: v1_file_identity(relative)?,
                    }
                }
            } else {
                let mut prefix = vec![0_u8; stored_len as usize];
                inner.read_exact_at(0, &mut prefix)?;
                let matches_v2_prefix = prefix
                    .iter()
                    .zip(V2_MAGIC.iter())
                    .all(|(left, right)| left == right);
                if kind == PayloadFileKind::AppendOnlyWal && matches_v2_prefix {
                    FileMode::V2WalTornInitialHeader
                } else {
                    FileMode::V1Legacy {
                        identity: v1_file_identity(relative)?,
                    }
                }
            }
        };
        Ok(Self {
            inner,
            cipher,
            key_id: key.key_id(),
            mode,
        })
    }

    // ── v2 random-access helpers ──────────────────────────────────────────

    fn seal_v2_region(
        &self,
        file_uuid: &[u8; 16],
        region_index: u64,
        plaintext: &[u8],
    ) -> io::Result<Vec<u8>> {
        debug_assert!(!plaintext.is_empty() && plaintext.len() <= REGION_BYTES);
        let nonce = random_nonce();
        let aad = v2_region_aad(file_uuid, region_index, plaintext.len() as u64);
        let ciphertext = self
            .cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| invalid_data("at-rest v2 region encryption failed"))?;
        debug_assert_eq!(ciphertext.len(), plaintext.len() + TAG_BYTES);
        let mut stored = Vec::with_capacity(V2_NONCE_BYTES + ciphertext.len());
        stored.extend_from_slice(&nonce);
        stored.extend_from_slice(&ciphertext);
        Ok(stored)
    }

    fn open_v2_region(
        &self,
        file_uuid: &[u8; 16],
        region_index: u64,
        stored: &[u8],
    ) -> io::Result<Vec<u8>> {
        if stored.len() <= V2_REGION_OVERHEAD_BYTES || stored.len() > V2_STORED_REGION_BYTES {
            return Err(invalid_data("at-rest v2 region is truncated"));
        }
        let nonce = &stored[..V2_NONCE_BYTES];
        let ciphertext = &stored[V2_NONCE_BYTES..];
        let plain_len = ciphertext.len() - TAG_BYTES;
        let aad = v2_region_aad(file_uuid, region_index, plain_len as u64);
        let plaintext = self
            .cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| invalid_data("at-rest region authentication failed"))?;
        debug_assert_eq!(plaintext.len(), plain_len);
        Ok(plaintext)
    }

    fn v2_random_len(&self) -> io::Result<u64> {
        let stored = self.inner.len()?;
        if stored < V2_HEADER_BYTES as u64 {
            return Err(invalid_data("at-rest v2 file header is truncated"));
        }
        let body = stored - V2_HEADER_BYTES as u64;
        if body == 0 {
            return Ok(0);
        }
        let full_regions = body / V2_STORED_REGION_BYTES as u64;
        let remainder = body % V2_STORED_REGION_BYTES as u64;
        if remainder != 0 && remainder <= V2_REGION_OVERHEAD_BYTES as u64 {
            return Err(invalid_data("at-rest v2 file has a truncated region"));
        }
        let final_plain = if remainder == 0 {
            0
        } else {
            remainder - V2_REGION_OVERHEAD_BYTES as u64
        };
        Ok(full_regions * REGION_BYTES as u64 + final_plain)
    }

    fn read_v2_region(&mut self, file_uuid: &[u8; 16], region_index: u64) -> io::Result<Vec<u8>> {
        let stored_offset = v2_stored_region_offset(region_index)?;
        let stored_len = self.inner.len()?;
        if stored_offset >= stored_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "at-rest region is beyond the stored length",
            ));
        }
        let available = (stored_len - stored_offset) as usize;
        let read_len = available.min(V2_STORED_REGION_BYTES);
        if read_len <= V2_REGION_OVERHEAD_BYTES {
            return Err(invalid_data("at-rest v2 region is truncated"));
        }
        let mut stored = vec![0_u8; read_len];
        self.inner.read_exact_at(stored_offset, &mut stored)?;
        self.open_v2_region(file_uuid, region_index, &stored)
    }

    fn v2_region_plain_len(&self, region_index: u64) -> io::Result<Option<usize>> {
        let stored_offset = v2_stored_region_offset(region_index)?;
        let stored_len = self.inner.len()?;
        if stored_offset >= stored_len {
            return Ok(None);
        }
        let available = (stored_len - stored_offset) as usize;
        let read_len = available.min(V2_STORED_REGION_BYTES);
        if read_len <= V2_REGION_OVERHEAD_BYTES {
            return Err(invalid_data("at-rest v2 region is truncated"));
        }
        Ok(Some(read_len - V2_REGION_OVERHEAD_BYTES))
    }

    fn write_v2_random(
        &mut self,
        file_uuid: [u8; 16],
        offset: u64,
        bytes: &[u8],
    ) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let end_offset = offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| invalid_data("at-rest v2 write offset overflow"))?;
        let last_region = end_offset.saturating_sub(1) / REGION_BYTES as u64;
        let _ = v2_stored_region_offset(last_region)?;
        // If `offset` lies past the current plaintext end, seal zero-filled
        // intermediate regions so later reads never encounter uninitialized gaps.
        let current_total = self.v2_random_len()?;
        if offset > current_total {
            let mut gap_pos = current_total;
            while gap_pos < offset {
                let region_index = gap_pos / REGION_BYTES as u64;
                let region_start = region_index
                    .checked_mul(REGION_BYTES as u64)
                    .ok_or_else(|| invalid_data("at-rest v2 region offset overflow"))?;
                let region_end = region_start
                    .checked_add(REGION_BYTES as u64)
                    .unwrap_or(u64::MAX);
                let target_end = (region_end.min(offset) - region_start) as usize;
                let cur_len = self.v2_region_plain_len(region_index)?.unwrap_or(0);
                if target_end > cur_len {
                    let mut region = vec![0_u8; target_end];
                    if cur_len > 0 {
                        let existing = self.read_v2_region(&file_uuid, region_index)?;
                        region[..cur_len].copy_from_slice(&existing);
                    }
                    let sealed = self.seal_v2_region(&file_uuid, region_index, &region)?;
                    let stored_offset = v2_stored_region_offset(region_index)?;
                    self.inner.write_all_at(stored_offset, &sealed)?;
                }
                gap_pos = region_start
                    .checked_add(target_end as u64)
                    .ok_or_else(|| invalid_data("at-rest v2 gap offset overflow"))?;
            }
        }
        // Fast path: whole-region aligned writes seal each 4 KiB region with a
        // fresh random nonce and write directly without RMW.
        if offset.is_multiple_of(REGION_BYTES as u64)
            && bytes.len() >= REGION_BYTES
            && bytes.len().is_multiple_of(REGION_BYTES)
        {
            for (chunk_index, chunk) in bytes.as_chunks::<REGION_BYTES>().0.iter().enumerate() {
                let region_index = (offset / REGION_BYTES as u64)
                    .checked_add(chunk_index as u64)
                    .ok_or_else(|| invalid_data("at-rest v2 region index overflow"))?;
                let sealed = self.seal_v2_region(&file_uuid, region_index, chunk)?;
                let stored_offset = v2_stored_region_offset(region_index)?;
                self.inner.write_all_at(stored_offset, &sealed)?;
            }
            return Ok(());
        }
        let mut position = offset;
        let mut consumed = 0_usize;
        while consumed < bytes.len() {
            let region_index = position / REGION_BYTES as u64;
            let region_start = region_index
                .checked_mul(REGION_BYTES as u64)
                .ok_or_else(|| invalid_data("at-rest v2 region offset overflow"))?;
            let in_region = (position - region_start) as usize;
            let take = (REGION_BYTES - in_region).min(bytes.len() - consumed);
            let current_len = self.v2_region_plain_len(region_index)?.unwrap_or(0);
            let new_len = (in_region + take).max(current_len);
            let mut region = vec![0_u8; new_len];
            if current_len > 0 {
                let current = self.read_v2_region(&file_uuid, region_index)?;
                region[..current_len].copy_from_slice(&current);
            }
            region[in_region..in_region + take].copy_from_slice(&bytes[consumed..consumed + take]);
            let sealed = self.seal_v2_region(&file_uuid, region_index, &region)?;
            let stored_offset = v2_stored_region_offset(region_index)?;
            self.inner.write_all_at(stored_offset, &sealed)?;
            consumed += take;
            position = position
                .checked_add(take as u64)
                .ok_or_else(|| invalid_data("at-rest v2 write offset overflow"))?;
        }
        Ok(())
    }

    // ── v2 append-only WAL helpers ────────────────────────────────────────

    fn encode_v2_wal_frame(
        &self,
        file_uuid: &[u8; 16],
        frame_index: u64,
        plain_offset: u64,
        plaintext: &[u8],
    ) -> io::Result<Vec<u8>> {
        debug_assert!(!plaintext.is_empty() && plaintext.len() <= WAL_MAX_FRAME_PLAIN_BYTES);
        let plain_len = plaintext.len() as u32;
        let nonce = random_nonce();
        let aad = v2_wal_frame_aad(file_uuid, frame_index, plain_offset, plain_len);
        let ciphertext = self
            .cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| invalid_data("at-rest WAL frame encryption failed"))?;
        debug_assert_eq!(ciphertext.len(), plaintext.len() + TAG_BYTES);
        let mut frame = Vec::with_capacity(WAL_FRAME_HEADER_BYTES + ciphertext.len());
        frame.extend_from_slice(&plain_offset.to_le_bytes());
        frame.extend_from_slice(&plain_len.to_le_bytes());
        frame.extend_from_slice(&nonce);
        frame.extend_from_slice(&ciphertext);
        Ok(frame)
    }

    fn open_v2_wal_frame(
        &self,
        file_uuid: &[u8; 16],
        entry: WalFrameEntry,
        stored: &[u8],
    ) -> io::Result<Vec<u8>> {
        if stored.len() as u64 != entry.phys_len || stored.len() <= WAL_FRAME_OVERHEAD_BYTES {
            return Err(invalid_data("at-rest WAL frame is truncated"));
        }
        let mut offset_bytes = [0u8; 8];
        offset_bytes.copy_from_slice(&stored[0..8]);
        let mut len_bytes = [0u8; 4];
        len_bytes.copy_from_slice(&stored[8..12]);
        let plain_offset = u64::from_le_bytes(offset_bytes);
        let plain_len = u32::from_le_bytes(len_bytes);
        if plain_offset != entry.plain_offset || plain_len != entry.plain_len {
            return Err(invalid_data("at-rest WAL frame header mismatch"));
        }
        let nonce = &stored[12..WAL_FRAME_HEADER_BYTES];
        let ciphertext = &stored[WAL_FRAME_HEADER_BYTES..];
        let aad = v2_wal_frame_aad(file_uuid, entry.frame_index, plain_offset, plain_len);
        let plaintext = self
            .cipher
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| invalid_data("at-rest WAL frame authentication failed"))?;
        debug_assert_eq!(plaintext.len(), plain_len as usize);
        Ok(plaintext)
    }

    fn read_v2_wal_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let (file_uuid, logical_len) = {
            let FileMode::V2Wal {
                file_uuid,
                ref mut index,
                ref mut cached_frame,
            } = self.mode
            else {
                return Err(invalid_data("at-rest WAL read requires v2 WAL mode"));
            };
            if self.inner.len()? != index.indexed_inner_len {
                *index = WalIndex::scan(self.inner.as_mut())?;
                if let Some((_, ref mut old)) = cached_frame {
                    old.zeroize();
                }
                *cached_frame = None;
            }
            (file_uuid, index.logical_len())
        };
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| invalid_data("at-rest WAL read offset overflow"))?;
        if end > logical_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "at-rest WAL read past logical length",
            ));
        }

        let mut position = offset;
        let mut filled = 0_usize;
        while filled < bytes.len() {
            let (entry, cache_hit) = {
                let FileMode::V2Wal {
                    ref index,
                    ref cached_frame,
                    ..
                } = self.mode
                else {
                    return Err(invalid_data("at-rest WAL read requires v2 WAL mode"));
                };
                if position == index.valid_plain_end && index.torn_tail {
                    bytes[filled] = 0;
                    filled += 1;
                    position += 1;
                    continue;
                }
                let idx = index
                    .frames
                    .partition_point(|frame| frame.plain_end() <= position);
                let Some(&entry) = index.frames.get(idx) else {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "at-rest WAL frame missing",
                    ));
                };
                let hit = cached_frame
                    .as_ref()
                    .is_some_and(|(cached_idx, _)| *cached_idx == entry.frame_index);
                (entry, hit)
            };
            let in_frame = (position - entry.plain_offset) as usize;
            let take = (entry.plain_len as usize - in_frame).min(bytes.len() - filled);
            if !cache_hit {
                let mut stored = vec![0_u8; entry.phys_len as usize];
                self.inner.read_exact_at(entry.phys_offset, &mut stored)?;
                let plaintext = self.open_v2_wal_frame(&file_uuid, entry, &stored)?;
                let FileMode::V2Wal {
                    ref mut cached_frame,
                    ..
                } = self.mode
                else {
                    return Err(invalid_data("at-rest WAL read requires v2 WAL mode"));
                };
                if let Some((_, ref mut old)) = cached_frame {
                    old.zeroize();
                }
                let (_, ref plaintext) = cached_frame.insert((entry.frame_index, plaintext));
                bytes[filled..filled + take].copy_from_slice(&plaintext[in_frame..in_frame + take]);
            } else {
                let FileMode::V2Wal {
                    cached_frame: Some((_, ref plaintext)),
                    ..
                } = self.mode
                else {
                    return Err(invalid_data("at-rest WAL frame cache state mismatch"));
                };
                bytes[filled..filled + take].copy_from_slice(&plaintext[in_frame..in_frame + take]);
            }
            filled += take;
            position += take as u64;
        }
        Ok(())
    }

    fn append_v2_wal_frames(
        &mut self,
        file_uuid: [u8; 16],
        offset: u64,
        bytes: &[u8],
    ) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        // Clear any cached decrypted frame before mutating.
        if let FileMode::V2Wal {
            ref mut cached_frame,
            ..
        } = self.mode
        {
            if let Some((_, ref mut old)) = cached_frame {
                old.zeroize();
            }
            *cached_frame = None;
        }
        let valid_plain_end = match &self.mode {
            FileMode::V2Wal { index, .. } => index.valid_plain_end,
            _ => return Err(invalid_data("at-rest WAL append requires v2 WAL mode")),
        };
        if offset < valid_plain_end {
            // Rare overwrite inside an existing WAL (never done by ActiveLog,
            // which only appends or calls set_len): truncate to `offset` with
            // fresh nonce re-sealing if needed, then append the new bytes.
            self.set_len(offset)?;
        }
        // If there was a torn trailing fragment beyond `valid_phys_end`, trim
        // it cleanly before appending the next frame.
        let (mut next_frame_index, mut next_plain_offset, mut next_phys_offset) =
            match &mut self.mode {
                FileMode::V2Wal { index, .. } => {
                    if index.torn_tail {
                        self.inner.set_len(index.valid_phys_end)?;
                        index.torn_tail = false;
                        index.indexed_inner_len = index.valid_phys_end;
                    }
                    (
                        index.frames.len() as u64,
                        index.valid_plain_end,
                        index.valid_phys_end,
                    )
                }
                _ => return Err(invalid_data("at-rest WAL append requires v2 WAL mode")),
            };
        if offset > next_plain_offset {
            let mut gap = (offset - next_plain_offset) as usize;
            let zeros = vec![0_u8; gap.min(WAL_MAX_FRAME_PLAIN_BYTES)];
            while gap > 0 {
                let take = gap.min(zeros.len());
                let encoded = self.encode_v2_wal_frame(
                    &file_uuid,
                    next_frame_index,
                    next_plain_offset,
                    &zeros[..take],
                )?;
                self.inner.write_all_at(next_phys_offset, &encoded)?;
                let entry = WalFrameEntry {
                    frame_index: next_frame_index,
                    plain_offset: next_plain_offset,
                    plain_len: take as u32,
                    phys_offset: next_phys_offset,
                    phys_len: encoded.len() as u64,
                };
                if let FileMode::V2Wal { ref mut index, .. } = self.mode {
                    index.frames.push(entry);
                    index.valid_plain_end = entry.plain_end();
                    index.valid_phys_end = entry.phys_end();
                    index.indexed_inner_len = entry.phys_end();
                }
                next_frame_index += 1;
                next_plain_offset += take as u64;
                next_phys_offset += encoded.len() as u64;
                gap -= take;
            }
        }
        for chunk in bytes.chunks(WAL_MAX_FRAME_PLAIN_BYTES) {
            let encoded =
                self.encode_v2_wal_frame(&file_uuid, next_frame_index, next_plain_offset, chunk)?;
            self.inner.write_all_at(next_phys_offset, &encoded)?;
            let entry = WalFrameEntry {
                frame_index: next_frame_index,
                plain_offset: next_plain_offset,
                plain_len: chunk.len() as u32,
                phys_offset: next_phys_offset,
                phys_len: encoded.len() as u64,
            };
            if let FileMode::V2Wal { ref mut index, .. } = self.mode {
                index.frames.push(entry);
                index.valid_plain_end = entry.plain_end();
                index.valid_phys_end = entry.phys_end();
                index.indexed_inner_len = entry.phys_end();
            }
            next_frame_index += 1;
            next_plain_offset += chunk.len() as u64;
            next_phys_offset += encoded.len() as u64;
        }
        Ok(())
    }

    // ── Legacy v1 helpers (read/write backward compatibility) ─────────────

    fn seal_v1_region(
        &self,
        identity: &[u8; 32],
        region_index: u64,
        plaintext: &[u8],
    ) -> io::Result<Vec<u8>> {
        debug_assert!(!plaintext.is_empty() && plaintext.len() <= REGION_BYTES);
        let aad = v1_region_aad(identity, region_index, plaintext.len() as u64);
        let nonce = v1_region_nonce(&self.key_id, &aad);
        let ciphertext = self
            .cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| invalid_data("at-rest region encryption failed"))?;
        debug_assert_eq!(ciphertext.len(), plaintext.len() + TAG_BYTES);
        Ok(ciphertext)
    }

    fn open_v1_region(
        &self,
        identity: &[u8; 32],
        region_index: u64,
        ciphertext: &[u8],
    ) -> io::Result<Vec<u8>> {
        debug_assert!(ciphertext.len() > TAG_BYTES && ciphertext.len() <= V1_STORED_REGION_BYTES);
        let plain_len = ciphertext.len() - TAG_BYTES;
        let aad = v1_region_aad(identity, region_index, plain_len as u64);
        let nonce = v1_region_nonce(&self.key_id, &aad);
        let plaintext = self
            .cipher
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| invalid_data("at-rest region authentication failed"))?;
        debug_assert_eq!(plaintext.len(), plain_len);
        Ok(plaintext)
    }

    fn read_v1_region(&mut self, identity: &[u8; 32], region_index: u64) -> io::Result<Vec<u8>> {
        let stored_offset = v1_stored_region_offset(region_index)?;
        let stored_len = self.inner.len()?;
        if stored_offset >= stored_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "at-rest region is beyond the stored length",
            ));
        }
        let available = (stored_len - stored_offset) as usize;
        let read_len = available.min(V1_STORED_REGION_BYTES);
        if read_len <= TAG_BYTES {
            return Err(invalid_data("at-rest region is truncated"));
        }
        let mut stored = vec![0_u8; read_len];
        self.inner.read_exact_at(stored_offset, &mut stored)?;
        self.open_v1_region(identity, region_index, &stored)
    }

    fn v1_region_plain_len(&self, region_index: u64) -> io::Result<Option<usize>> {
        let stored_offset = v1_stored_region_offset(region_index)?;
        let stored_len = self.inner.len()?;
        if stored_offset >= stored_len {
            return Ok(None);
        }
        let available = (stored_len - stored_offset) as usize;
        let read_len = available.min(V1_STORED_REGION_BYTES);
        if read_len <= TAG_BYTES {
            return Err(invalid_data("at-rest region is truncated"));
        }
        Ok(Some(read_len - TAG_BYTES))
    }

    fn v1_len(&self) -> io::Result<u64> {
        let stored = self.inner.len()?;
        if stored == 0 {
            return Ok(0);
        }
        let full_regions = stored / V1_STORED_REGION_BYTES as u64;
        let remainder = stored % V1_STORED_REGION_BYTES as u64;
        if remainder != 0 && remainder <= TAG_BYTES as u64 {
            return Err(invalid_data("at-rest file has a truncated region tag"));
        }
        let final_plain = if remainder == 0 {
            0
        } else {
            remainder - TAG_BYTES as u64
        };
        Ok(full_regions * REGION_BYTES as u64 + final_plain)
    }
}

impl VfsFile for EncryptingFile {
    fn len(&self) -> io::Result<u64> {
        match &self.mode {
            FileMode::V2Pending { .. } => Ok(0),
            FileMode::V2RandomAccess { .. } => self.v2_random_len(),
            FileMode::V2Wal { index, .. } => Ok(index.logical_len()),
            FileMode::V2WalTornInitialHeader => Ok(1),
            FileMode::V1Legacy { .. } => self.v1_len(),
        }
    }

    fn read_all(&mut self, maximum_bytes: usize) -> io::Result<Vec<u8>> {
        let length = self.len()?;
        if length > maximum_bytes as u64 {
            return Err(invalid_data("file exceeds its read admission bound"));
        }
        let mut output = vec![0_u8; length as usize];
        self.read_exact_at(0, &mut output)?;
        Ok(output)
    }

    fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        match self.mode {
            FileMode::V2Pending { .. } => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "at-rest empty file read past EOF",
            )),
            FileMode::V2WalTornInitialHeader => {
                if offset == 0 && bytes.len() == 1 {
                    bytes[0] = 0;
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "at-rest torn WAL header read past sentinel byte",
                    ))
                }
            }
            FileMode::V2Wal { .. } => self.read_v2_wal_exact_at(offset, bytes),
            FileMode::V2RandomAccess { file_uuid } => {
                let mut position = offset;
                let mut filled = 0_usize;
                while filled < bytes.len() {
                    let region_index = position / REGION_BYTES as u64;
                    let region_start = region_index * REGION_BYTES as u64;
                    let in_region = (position - region_start) as usize;
                    let take = (REGION_BYTES - in_region).min(bytes.len() - filled);
                    let region = self.read_v2_region(&file_uuid, region_index)?;
                    if in_region + take > region.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "at-rest read past region end",
                        ));
                    }
                    bytes[filled..filled + take]
                        .copy_from_slice(&region[in_region..in_region + take]);
                    filled += take;
                    position += take as u64;
                }
                Ok(())
            }
            FileMode::V1Legacy { identity } => {
                let mut position = offset;
                let mut filled = 0_usize;
                while filled < bytes.len() {
                    let region_index = position / REGION_BYTES as u64;
                    let region_start = region_index * REGION_BYTES as u64;
                    let in_region = (position - region_start) as usize;
                    let take = (REGION_BYTES - in_region).min(bytes.len() - filled);
                    let region = self.read_v1_region(&identity, region_index)?;
                    if in_region + take > region.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "at-rest read past region end",
                        ));
                    }
                    bytes[filled..filled + take]
                        .copy_from_slice(&region[in_region..in_region + take]);
                    filled += take;
                    position += take as u64;
                }
                Ok(())
            }
        }
    }

    fn write_all_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        match self.mode {
            FileMode::V2Pending { kind } => {
                let file_uuid = random_file_uuid();
                let header = encode_v2_header(kind, &file_uuid);
                match kind {
                    PayloadFileKind::RandomAccess => {
                        if offset == 0 {
                            let first_take = bytes.len().min(REGION_BYTES);
                            let sealed_first =
                                self.seal_v2_region(&file_uuid, 0, &bytes[..first_take])?;
                            let mut combined =
                                Vec::with_capacity(V2_HEADER_BYTES + sealed_first.len());
                            combined.extend_from_slice(&header);
                            combined.extend_from_slice(&sealed_first);
                            self.inner.write_all_at(0, &combined)?;
                            self.mode = FileMode::V2RandomAccess { file_uuid };
                            if first_take < bytes.len() {
                                self.write_v2_random(
                                    file_uuid,
                                    first_take as u64,
                                    &bytes[first_take..],
                                )?;
                            }
                        } else {
                            self.inner.write_all_at(0, &header)?;
                            self.mode = FileMode::V2RandomAccess { file_uuid };
                            self.write_v2_random(file_uuid, offset, bytes)?;
                        }
                        Ok(())
                    }
                    PayloadFileKind::AppendOnlyWal => {
                        if offset == 0 {
                            let first_take = bytes.len().min(WAL_MAX_FRAME_PLAIN_BYTES);
                            let encoded_first =
                                self.encode_v2_wal_frame(&file_uuid, 0, 0, &bytes[..first_take])?;
                            let mut combined =
                                Vec::with_capacity(V2_HEADER_BYTES + encoded_first.len());
                            combined.extend_from_slice(&header);
                            combined.extend_from_slice(&encoded_first);
                            self.inner.write_all_at(0, &combined)?;
                            let entry = WalFrameEntry {
                                frame_index: 0,
                                plain_offset: 0,
                                plain_len: first_take as u32,
                                phys_offset: V2_HEADER_BYTES as u64,
                                phys_len: encoded_first.len() as u64,
                            };
                            let mut index = WalIndex::empty();
                            index.frames.push(entry);
                            index.valid_plain_end = entry.plain_end();
                            index.valid_phys_end = entry.phys_end();
                            index.indexed_inner_len = entry.phys_end();
                            self.mode = FileMode::V2Wal {
                                file_uuid,
                                index,
                                cached_frame: None,
                            };
                            if first_take < bytes.len() {
                                self.append_v2_wal_frames(
                                    file_uuid,
                                    first_take as u64,
                                    &bytes[first_take..],
                                )?;
                            }
                        } else {
                            self.inner.write_all_at(0, &header)?;
                            self.mode = FileMode::V2Wal {
                                file_uuid,
                                index: WalIndex::empty(),
                                cached_frame: None,
                            };
                            self.append_v2_wal_frames(file_uuid, offset, bytes)?;
                        }
                        Ok(())
                    }
                }
            }
            FileMode::V2WalTornInitialHeader => {
                // Recover by resetting the torn header before writing anew.
                self.inner.set_len(0)?;
                self.mode = FileMode::V2Pending {
                    kind: PayloadFileKind::AppendOnlyWal,
                };
                self.write_all_at(offset, bytes)
            }
            FileMode::V2RandomAccess { file_uuid } => {
                self.write_v2_random(file_uuid, offset, bytes)
            }
            FileMode::V2Wal { file_uuid, .. } => {
                self.append_v2_wal_frames(file_uuid, offset, bytes)
            }
            FileMode::V1Legacy { identity } => {
                if offset.is_multiple_of(REGION_BYTES as u64)
                    && bytes.len() >= REGION_BYTES
                    && bytes.len().is_multiple_of(REGION_BYTES)
                {
                    for (chunk_index, chunk) in
                        bytes.as_chunks::<REGION_BYTES>().0.iter().enumerate()
                    {
                        let region_index = (offset / REGION_BYTES as u64)
                            .checked_add(chunk_index as u64)
                            .ok_or_else(|| invalid_data("at-rest v1 region index overflow"))?;
                        let sealed = self.seal_v1_region(&identity, region_index, chunk)?;
                        let stored_offset = v1_stored_region_offset(region_index)?;
                        self.inner.write_all_at(stored_offset, &sealed)?;
                    }
                    return Ok(());
                }
                let mut position = offset;
                let mut consumed = 0_usize;
                while consumed < bytes.len() {
                    let region_index = position / REGION_BYTES as u64;
                    let region_start = region_index
                        .checked_mul(REGION_BYTES as u64)
                        .ok_or_else(|| invalid_data("at-rest v1 region offset overflow"))?;
                    let in_region = (position - region_start) as usize;
                    let take = (REGION_BYTES - in_region).min(bytes.len() - consumed);
                    let current_len = self.v1_region_plain_len(region_index)?.unwrap_or(0);
                    let new_len = (in_region + take).max(current_len);
                    let mut region = vec![0_u8; new_len];
                    if current_len > 0 {
                        let current = self.read_v1_region(&identity, region_index)?;
                        region[..current_len].copy_from_slice(&current);
                    }
                    region[in_region..in_region + take]
                        .copy_from_slice(&bytes[consumed..consumed + take]);
                    let sealed = self.seal_v1_region(&identity, region_index, &region)?;
                    let stored_offset = v1_stored_region_offset(region_index)?;
                    self.inner.write_all_at(stored_offset, &sealed)?;
                    let new_stored_len = stored_offset
                        .checked_add(sealed.len() as u64)
                        .ok_or_else(|| invalid_data("at-rest v1 stored length overflow"))?;
                    let region_stored_end = stored_offset
                        .checked_add(V1_STORED_REGION_BYTES as u64)
                        .ok_or_else(|| invalid_data("at-rest v1 stored end overflow"))?;
                    if self.inner.len()? > new_stored_len
                        && region_stored_end >= self.inner.len()?
                    {
                        self.inner.set_len(new_stored_len)?;
                    }
                    consumed += take;
                    position = position
                        .checked_add(take as u64)
                        .ok_or_else(|| invalid_data("at-rest v1 write offset overflow"))?;
                }
                Ok(())
            }
        }
    }

    fn set_len(&mut self, length: u64) -> io::Result<()> {
        match self.mode {
            FileMode::V2Pending { .. } => {
                if length == 0 {
                    Ok(())
                } else {
                    Err(invalid_data("at-rest set_len extends an empty file"))
                }
            }
            FileMode::V2WalTornInitialHeader => {
                if length != 0 {
                    return Err(invalid_data(
                        "at-rest set_len on torn WAL header must truncate to 0",
                    ));
                }
                self.inner.set_len(0)?;
                self.mode = FileMode::V2Pending {
                    kind: PayloadFileKind::AppendOnlyWal,
                };
                Ok(())
            }
            FileMode::V2RandomAccess { file_uuid } => {
                if length == 0 {
                    self.inner.set_len(0)?;
                    self.mode = FileMode::V2Pending {
                        kind: PayloadFileKind::RandomAccess,
                    };
                    return Ok(());
                }
                let full_regions = length / REGION_BYTES as u64;
                let partial = (length % REGION_BYTES as u64) as usize;
                if partial == 0 {
                    return self.inner.set_len(v2_stored_region_offset(full_regions)?);
                }
                let region_index = full_regions;
                let current = self.read_v2_region(&file_uuid, region_index)?;
                if current.len() < partial {
                    return Err(invalid_data("at-rest set_len extends a region"));
                }
                // Fresh random nonce — never reuses the prior region nonce.
                let sealed = self.seal_v2_region(&file_uuid, region_index, &current[..partial])?;
                let stored_offset = v2_stored_region_offset(region_index)?;
                self.inner.write_all_at(stored_offset, &sealed)?;
                let new_len = stored_offset
                    .checked_add(sealed.len() as u64)
                    .ok_or_else(|| invalid_data("at-rest v2 set_len offset overflow"))?;
                self.inner.set_len(new_len)
            }
            FileMode::V2Wal { file_uuid, .. } => {
                if length == 0 {
                    self.inner.set_len(0)?;
                    self.mode = FileMode::V2Pending {
                        kind: PayloadFileKind::AppendOnlyWal,
                    };
                    return Ok(());
                }
                if let FileMode::V2Wal {
                    ref mut cached_frame,
                    ..
                } = self.mode
                {
                    if let Some((_, ref mut old)) = cached_frame {
                        old.zeroize();
                    }
                    *cached_frame = None;
                }
                let (valid_plain_end, split_info) = match &self.mode {
                    FileMode::V2Wal { index, .. } => {
                        if length > index.valid_plain_end {
                            return Err(invalid_data(
                                "at-rest WAL set_len extends past valid prefix",
                            ));
                        }
                        // Find how many complete frames end at or before `length`.
                        let keep_complete = index
                            .frames
                            .partition_point(|frame| frame.plain_end() <= length);
                        let complete_end = if keep_complete == 0 {
                            0
                        } else {
                            index.frames[keep_complete - 1].plain_end()
                        };
                        let complete_phys_end = if keep_complete == 0 {
                            V2_HEADER_BYTES as u64
                        } else {
                            index.frames[keep_complete - 1].phys_end()
                        };
                        let partial_entry = if length > complete_end {
                            Some(index.frames[keep_complete])
                        } else {
                            None
                        };
                        (
                            index.valid_plain_end,
                            (keep_complete, complete_phys_end, partial_entry),
                        )
                    }
                    _ => return Err(invalid_data("at-rest WAL set_len requires v2 WAL mode")),
                };
                let _ = valid_plain_end;
                let (keep_complete, complete_phys_end, partial_entry) = split_info;
                if let Some(entry) = partial_entry {
                    // Truncation falls inside a frame: decrypt only that frame
                    // and re-seal its retained prefix with a FRESH random nonce.
                    let mut stored = vec![0_u8; entry.phys_len as usize];
                    self.inner.read_exact_at(entry.phys_offset, &mut stored)?;
                    let plaintext = self.open_v2_wal_frame(&file_uuid, entry, &stored)?;
                    let retained_len = (length - entry.plain_offset) as usize;
                    let resealed = self.encode_v2_wal_frame(
                        &file_uuid,
                        entry.frame_index,
                        entry.plain_offset,
                        &plaintext[..retained_len],
                    )?;
                    self.inner.write_all_at(entry.phys_offset, &resealed)?;
                    let new_phys_end = entry
                        .phys_offset
                        .checked_add(resealed.len() as u64)
                        .ok_or_else(|| invalid_data("at-rest WAL physical end overflow"))?;
                    self.inner.set_len(new_phys_end)?;
                    if let FileMode::V2Wal { ref mut index, .. } = self.mode {
                        index.frames.truncate(keep_complete);
                        index.frames.push(WalFrameEntry {
                            frame_index: entry.frame_index,
                            plain_offset: entry.plain_offset,
                            plain_len: retained_len as u32,
                            phys_offset: entry.phys_offset,
                            phys_len: resealed.len() as u64,
                        });
                        index.valid_plain_end = length;
                        index.valid_phys_end = new_phys_end;
                        index.torn_tail = false;
                        index.indexed_inner_len = new_phys_end;
                    }
                    Ok(())
                } else {
                    // Exact frame boundary: pure physical truncation, NEVER
                    // touches any byte of any committed frame!
                    self.inner.set_len(complete_phys_end)?;
                    if let FileMode::V2Wal { ref mut index, .. } = self.mode {
                        index.frames.truncate(keep_complete);
                        index.valid_plain_end = length;
                        index.valid_phys_end = complete_phys_end;
                        index.torn_tail = false;
                        index.indexed_inner_len = complete_phys_end;
                    }
                    Ok(())
                }
            }
            FileMode::V1Legacy { identity } => {
                let full_regions = length / REGION_BYTES as u64;
                let partial = (length % REGION_BYTES as u64) as usize;
                if partial == 0 {
                    return self.inner.set_len(v1_stored_region_offset(full_regions)?);
                }
                let region_index = full_regions;
                let current = self.read_v1_region(&identity, region_index)?;
                if current.len() < partial {
                    return Err(invalid_data("at-rest set_len extends a region"));
                }
                let sealed = self.seal_v1_region(&identity, region_index, &current[..partial])?;
                let stored_offset = v1_stored_region_offset(region_index)?;
                self.inner.write_all_at(stored_offset, &sealed)?;
                let new_len = stored_offset
                    .checked_add(sealed.len() as u64)
                    .ok_or_else(|| invalid_data("at-rest v1 set_len offset overflow"))?;
                self.inner.set_len(new_len)
            }
        }
    }

    fn sync_data(&mut self) -> io::Result<()> {
        self.inner.sync_data()
    }

    fn sync_all(&mut self) -> io::Result<()> {
        self.inner.sync_all()
    }

    fn requires_double_sync_barrier(&self) -> bool {
        self.inner.requires_double_sync_barrier()
    }

    fn try_lock_exclusive(&mut self) -> io::Result<()> {
        self.inner.try_lock_exclusive()
    }
}

/// The encrypting VFS. Wraps a real or simulated VFS, encrypting payload-bearing
/// files using v2 (`TDBENC02`) format and passing metadata/control files
/// through unchanged.
pub struct EncryptingVfs {
    inner: Arc<dyn Vfs>,
    data_dir: PathBuf,
    extra_roots: Vec<PathBuf>,
    key: AtRestKey,
}

/// Staging prefix used by legacy v1 `rename_reencrypt` (retained for GC
/// backward compatibility and for re-encrypting legacy v1 files if renamed).
const REENCRYPT_TEMPORARY_PREFIX: &str = ".new-ren-";

/// Whether `name` is exactly a staging name `rename_reencrypt` mints.
pub(crate) fn is_reencrypt_temporary_name(name: &str) -> bool {
    crate::vfs::is_hyphenated_temporary_name(name, REENCRYPT_TEMPORARY_PREFIX)
}

impl EncryptingVfs {
    /// Builds an encrypting VFS rooted at `data_dir`. Only files under that
    /// directory are eligible for wrapping; anything else passes through.
    pub fn new(inner: Arc<dyn Vfs>, data_dir: &Path, key: AtRestKey) -> Self {
        Self {
            inner,
            data_dir: data_dir.to_path_buf(),
            extra_roots: Vec::new(),
            key,
        }
    }

    /// Adds another root whose payload files are eligible for wrapping.
    pub fn with_additional_root(mut self, root: &Path) -> Self {
        self.extra_roots.push(root.to_path_buf());
        self
    }

    fn relative<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        if let Ok(relative) = path.strip_prefix(&self.data_dir) {
            return Some(relative);
        }
        self.extra_roots
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())
    }

    fn wrap(
        &self,
        path: &Path,
        file: Box<dyn VfsFile>,
        freshly_empty: bool,
    ) -> io::Result<Box<dyn VfsFile>> {
        match self
            .relative(path)
            .and_then(|rel| classify_payload_path(rel).map(|kind| (rel, kind)))
        {
            Some((relative, kind)) => Ok(Box::new(EncryptingFile::open(
                file,
                &self.key,
                relative,
                kind,
                freshly_empty,
            )?)),
            None => Ok(file),
        }
    }

    /// Witnesses the key identity for an authority open, mirroring the
    /// `meta:encryption_key_id` pattern in `authority.rs`. Fails closed on a
    /// mismatch; publishes the witness on first initialization.
    pub fn witness_key_identity(&self, initialize: bool) -> io::Result<()> {
        let path = self.data_dir.join(WITNESS_FILE);
        let expected = self.expected_witness();
        match self.inner.metadata(&path) {
            Ok(FileKind::File) => {
                let mut file = self.inner.open(
                    &path,
                    OpenRequest {
                        read: true,
                        ..OpenRequest::default()
                    },
                )?;
                let stored = file.read_all(64)?;
                if stored == expected {
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "at-rest encryption key identity differs",
                    ))
                }
            }
            Ok(FileKind::Directory) => Err(invalid_data("at-rest key witness is a directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if initialize {
                    self.publish_witness(&path, &expected)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "at-rest encryption key identity is missing",
                    ))
                }
            }
            Err(error) => Err(error),
        }
    }

    fn expected_witness(&self) -> Vec<u8> {
        let mut witness = Vec::with_capacity(WITNESS_DOMAIN.len() + KEY_ID_BYTES);
        witness.extend_from_slice(WITNESS_DOMAIN);
        witness.extend_from_slice(&self.key.key_id());
        witness
    }

    fn publish_witness(&self, path: &Path, expected: &[u8]) -> io::Result<()> {
        let temporary = self
            .data_dir
            .join(format!(".new-witness-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut file = self.inner.open(
                &temporary,
                OpenRequest {
                    write: true,
                    create_new: true,
                    ..OpenRequest::default()
                },
            )?;
            file.write_all_at(0, expected)?;
            crate::vfs::sync_all_barrier(file.as_mut())?;
            self.inner.rename(&temporary, path)?;
            crate::vfs::sync_directory_barrier(self.inner.as_ref(), &self.data_dir)
        })();
        if result.is_err() {
            let _ = self.inner.remove_file(&temporary);
        }
        result
    }

    /// Returns `Ok(true)` when `source` is empty or starts with the v2
    /// `TDBENC02` header (meaning its AAD binds `file_uuid` rather than its
    /// filesystem path, so renaming within the same file kind requires zero
    /// re-encryption). Returns `Ok(false)` for legacy v1 files.
    fn is_v2_or_empty(&self, source: &Path) -> io::Result<bool> {
        let mut file = match self.inner.open(
            source,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        ) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error),
        };
        let len = file.len()?;
        if len == 0 {
            return Ok(true);
        }
        if len < V2_HEADER_BYTES as u64 {
            return Ok(false);
        }
        let mut magic = [0_u8; 8];
        file.read_exact_at(0, &mut magic)?;
        Ok(&magic == V2_MAGIC)
    }

    /// Legacy v1 (or cross-kind) rename fallback: decrypts `source` and writes
    /// a freshly encrypted v2 file at `destination`.
    fn rename_reencrypt(&self, source: &Path, destination: &Path) -> io::Result<()> {
        let mut source_file = self.open(
            source,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        )?;
        let source_length = source_file.len()?;
        let parent = destination.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "at-rest rename target has no parent",
            )
        })?;
        let destination_relative = self.relative(destination).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "at-rest rename target escapes the data directory",
            )
        })?;
        let destination_kind = classify_payload_path(destination_relative).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "at-rest rename target is not a payload path",
            )
        })?;
        let temporary = parent.join(crate::vfs::hyphenated_temporary_name(
            REENCRYPT_TEMPORARY_PREFIX,
            uuid::Uuid::new_v4(),
        ));
        let result = (|| {
            let inner = self.inner.open(
                &temporary,
                OpenRequest {
                    read: true,
                    write: true,
                    create_new: true,
                    ..OpenRequest::default()
                },
            )?;
            let mut file = EncryptingFile::open(
                inner,
                &self.key,
                destination_relative,
                destination_kind,
                true,
            )?;
            let mut plaintext = vec![0_u8; REGION_BYTES * 16];
            let mut offset = 0_u64;
            while offset < source_length {
                let count = (source_length - offset).min(plaintext.len() as u64) as usize;
                source_file.read_exact_at(offset, &mut plaintext[..count])?;
                file.write_all_at(offset, &plaintext[..count])?;
                offset += count as u64;
            }
            crate::vfs::sync_all_barrier(&mut file)?;
            drop(file);
            self.inner.rename(&temporary, destination)?;
            crate::vfs::sync_directory_barrier(self.inner.as_ref(), parent)
        })();
        drop(source_file);
        if result.is_err() {
            let _ = self.inner.remove_file(&temporary);
            return result;
        }
        self.inner.remove_file(source)
    }
}

impl Vfs for EncryptingVfs {
    fn open(&self, path: &Path, request: OpenRequest) -> io::Result<Box<dyn VfsFile>> {
        // Writable payload opens need read permission to detect v1/v2 headers
        // on existing files and to perform partial-region RMW when required.
        let mut inner_request = request;
        if inner_request.write {
            if let Some(relative) = self.relative(path) {
                if is_payload_path(relative) {
                    inner_request.read = true;
                }
            }
        }
        let freshly_empty = request.create_new || request.truncate;
        let file = self.inner.open(path, inner_request)?;
        self.wrap(path, file, freshly_empty)
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir(path)
    }

    fn rename(&self, source: &Path, destination: &Path) -> io::Result<()> {
        let source_kind = self.relative(source).and_then(classify_payload_path);
        let destination_kind = self.relative(destination).and_then(classify_payload_path);
        if let (Some(src_kind), Some(dst_kind)) = (source_kind, destination_kind) {
            if self.relative(source) != self.relative(destination) {
                if src_kind == dst_kind && self.is_v2_or_empty(source)? {
                    return self.inner.rename(source, destination);
                }
                return self.rename_reencrypt(source, destination);
            }
        }
        self.inner.rename(source, destination)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }

    fn metadata(&self, path: &Path) -> io::Result<FileKind> {
        self.inner.metadata(path)
    }

    fn read_directory(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.inner.read_directory(path)
    }

    fn read_directory_entries(&self, path: &Path) -> io::Result<Vec<DirectoryEntry>> {
        self.inner.read_directory_entries(path)
    }

    fn read_directory_bounded(
        &self,
        path: &Path,
        maximum_entries: usize,
    ) -> io::Result<BoundedDirectoryEntries> {
        self.inner.read_directory_bounded(path, maximum_entries)
    }

    fn match_directory_prefix_bounded(
        &self,
        path: &Path,
        name_prefix: &str,
        maximum_entries_scanned: usize,
        maximum_matches: usize,
    ) -> io::Result<BoundedDirectoryMatches> {
        self.inner.match_directory_prefix_bounded(
            path,
            name_prefix,
            maximum_entries_scanned,
            maximum_matches,
        )
    }

    fn sync_directory(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_directory(path)
    }

    fn requires_double_sync_barrier(&self) -> bool {
        self.inner.requires_double_sync_barrier()
    }
}

/// Loads the opt-in master key from the bounded launch-secret environment
/// variable, removes it from the environment, and zeroizes the source.
/// Returns `Ok(None)` when the variable is absent (plaintext mode).
pub fn key_from_launch_environment() -> io::Result<Option<AtRestKey>> {
    let Some(value) = std::env::var_os("TOFU_DB_AT_REST_KEY") else {
        return Ok(None);
    };
    let mut secret = value
        .to_str()
        .ok_or_else(|| invalid_input("TOFU_DB_AT_REST_KEY must be ASCII"))?
        .as_bytes()
        .to_vec();
    std::env::remove_var("TOFU_DB_AT_REST_KEY");
    let key = AtRestKey::derive(&secret);
    secret.zeroize();
    key.map(Some)
}

/// Builds the VFS for an authority open/initialize plus a handle to the
/// encrypting wrapper (when a key is supplied) so the caller can witness the
/// key identity before any payload is touched.
pub fn authority_vfs(
    data_dir: &Path,
    key: Option<AtRestKey>,
) -> (Arc<dyn Vfs>, Option<Arc<EncryptingVfs>>) {
    match key {
        Some(key) => {
            let encrypting = Arc::new(EncryptingVfs::new(
                Arc::new(crate::vfs::RealVfs),
                data_dir,
                key,
            ));
            let vfs: Arc<dyn Vfs> = encrypting.clone();
            (vfs, Some(encrypting))
        }
        None => (Arc::new(crate::vfs::RealVfs), None),
    }
}

/// Builds the VFS for an encrypted restore spanning the backup source and the
/// restore target, plus a handle to the wrapper for witnessing the target's
/// key identity.
pub fn restore_vfs(
    backup_dir: &Path,
    target_dir: &Path,
    key: Option<AtRestKey>,
) -> (Arc<dyn Vfs>, Option<Arc<EncryptingVfs>>) {
    match key {
        Some(key) => {
            let encrypting = Arc::new(
                EncryptingVfs::new(Arc::new(crate::vfs::RealVfs), target_dir, key)
                    .with_additional_root(backup_dir),
            );
            let vfs: Arc<dyn Vfs> = encrypting.clone();
            (vfs, Some(encrypting))
        }
        None => (Arc::new(crate::vfs::RealVfs), None),
    }
}

/// Builds the VFS for a backup or restore destination store without a witness
/// file.
pub fn destination_vfs(roots: &[&Path], key: Option<AtRestKey>) -> Arc<dyn Vfs> {
    match key {
        Some(key) => {
            let mut encrypting = EncryptingVfs::new(Arc::new(crate::vfs::RealVfs), roots[0], key);
            for root in &roots[1..] {
                encrypting = encrypting.with_additional_root(root);
            }
            Arc::new(encrypting)
        }
        None => Arc::new(crate::vfs::RealVfs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::BlockStore;
    use crate::vfs::{
        DeterministicVfs, FaultAction, FaultRule, OpenRequest, Operation, RealVfs, Vfs,
    };

    fn test_key(seed: u8) -> AtRestKey {
        AtRestKey::from_key([seed; 32])
    }

    fn encrypting(data_dir: &Path, key: AtRestKey) -> Arc<EncryptingVfs> {
        Arc::new(EncryptingVfs::new(Arc::new(RealVfs), data_dir, key))
    }

    fn writable(create_new: bool) -> OpenRequest {
        OpenRequest {
            read: true,
            write: true,
            create_new,
            ..OpenRequest::default()
        }
    }

    fn raw_bytes(path: &Path) -> Vec<u8> {
        let mut file = RealVfs
            .open(
                path,
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        file.read_all(usize::MAX).unwrap()
    }

    fn raw_block_bytes(data_dir: &Path, id_hex: &str) -> Vec<u8> {
        let path = data_dir
            .join("blocks")
            .join(&id_hex[..2])
            .join(format!("{id_hex}.blk"));
        raw_bytes(&path)
    }

    /// Writes a synthetic legacy v1 encrypted file directly to disk using the
    /// exact v1 wire layout (no TDBENC02 header, path-bound deterministic nonce).
    fn write_legacy_v1_file(data_dir: &Path, relative: &str, key: &AtRestKey, plaintext: &[u8]) {
        let path = data_dir.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let cipher = Aes256Gcm::new_from_slice(&key.key).unwrap();
        let identity = v1_file_identity(Path::new(relative)).unwrap();
        let mut stored = Vec::new();
        for (index, chunk) in plaintext.chunks(REGION_BYTES).enumerate() {
            let aad = v1_region_aad(&identity, index as u64, chunk.len() as u64);
            let nonce = v1_region_nonce(&key.key_id(), &aad);
            let ct = cipher
                .encrypt(
                    Nonce::from_slice(&nonce),
                    Payload {
                        msg: chunk,
                        aad: &aad,
                    },
                )
                .unwrap();
            stored.extend_from_slice(&ct);
        }
        std::fs::write(&path, &stored).unwrap();
    }

    #[test]
    fn block_store_round_trip_encrypts_and_decrypts() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let payload = b"confidential personal payload under block-at-rest encryption";
        let id;
        {
            let store =
                BlockStore::initialize_with_vfs(data_dir, encrypting(data_dir, test_key(7)))
                    .unwrap();
            id = store.put(payload).unwrap();
            assert_eq!(store.get(id).unwrap(), payload);
        }
        let store = BlockStore::open_with_vfs(data_dir, encrypting(data_dir, test_key(7))).unwrap();
        assert_eq!(store.get(id).unwrap(), payload);
        assert_eq!(id, crate::block::BlockId::for_payload(payload));
    }

    #[test]
    fn ciphertext_on_disk_contains_no_plaintext() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let payload = b"a very recognizable plaintext string that must never appear on disk";
        let store =
            BlockStore::initialize_with_vfs(data_dir, encrypting(data_dir, test_key(9))).unwrap();
        let id = store.put(payload).unwrap();
        let raw = raw_block_bytes(data_dir, &id.to_hex());
        assert_eq!(&raw[..8], V2_MAGIC);
        assert!(!raw.windows(payload.len()).any(|window| window == payload));
        assert!(raw.len() > payload.len() + V2_HEADER_BYTES);
    }

    #[test]
    fn wrong_key_reopen_fails_closed() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let payload = b"payload protected by the at-rest key";
        let id;
        {
            let store =
                BlockStore::initialize_with_vfs(data_dir, encrypting(data_dir, test_key(1)))
                    .unwrap();
            id = store.put(payload).unwrap();
        }
        // With O(1) plaintext store-format.v1, BlockStore opens without walking
        // loose blocks; reading the block with a wrong key must fail GCM
        // authentication rather than return plaintext.
        let wrong = BlockStore::open_with_vfs(data_dir, encrypting(data_dir, test_key(2))).unwrap();
        let error = wrong.get(id).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("region authentication failed"),
            "{error}"
        );
    }

    #[test]
    fn authority_open_with_wrong_key_fails_closed_on_witness() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        {
            let mut engine =
                crate::engine::Engine::initialize_with_key(data_dir, Some(test_key(3))).unwrap();
            engine.commit(b"at-rest protected payload").unwrap();
        }
        crate::engine::Engine::open_with_key(data_dir, Some(test_key(3))).unwrap();
        let wrong = match crate::engine::Engine::open_with_key(data_dir, Some(test_key(4))) {
            Ok(_) => panic!("wrong key must fail closed"),
            Err(error) => error,
        };
        assert_eq!(wrong.kind(), io::ErrorKind::PermissionDenied);
        assert!(crate::engine::Engine::open(data_dir).is_err());
    }

    #[test]
    fn region_transplant_within_a_file_fails() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let vfs = encrypting(data_dir, test_key(11));

        // 1. Random-access block file: swap region 0 and region 1 after 32B header.
        std::fs::create_dir_all(data_dir.join("blocks/aa")).unwrap();
        let block_path = data_dir.join("blocks/aa/test.blk");
        let mut region_a = [0_u8; REGION_BYTES];
        let mut region_b = [0_u8; REGION_BYTES];
        for index in 0..REGION_BYTES {
            region_a[index] = (index % 251) as u8;
            region_b[index] = (index % 253) as u8 ^ 0x5a;
        }
        let mut file = vfs.open(&block_path, writable(true)).unwrap();
        file.write_all_at(0, &region_a).unwrap();
        file.write_all_at(REGION_BYTES as u64, &region_b).unwrap();
        drop(file);

        let stored = raw_bytes(&block_path);
        assert_eq!(stored.len(), V2_HEADER_BYTES + 2 * V2_STORED_REGION_BYTES);
        let mut swapped = stored.clone();
        let r0 = V2_HEADER_BYTES..V2_HEADER_BYTES + V2_STORED_REGION_BYTES;
        let r1 = r0.end..r0.end + V2_STORED_REGION_BYTES;
        swapped[r0.clone()].copy_from_slice(&stored[r1.clone()]);
        swapped[r1].copy_from_slice(&stored[r0]);
        std::fs::write(&block_path, &swapped).unwrap();

        let mut file = vfs
            .open(
                &block_path,
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        let mut output = vec![0_u8; 2 * REGION_BYTES];
        assert_eq!(
            file.read_exact_at(0, &mut output).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // 2. Append-only WAL file: swap frame 0 and frame 1 after 32B header.
        let wal_path = data_dir.join("active.wal");
        let mut wal = vfs.open(&wal_path, writable(true)).unwrap();
        wal.write_all_at(0, &region_a).unwrap();
        wal.write_all_at(REGION_BYTES as u64, &region_b).unwrap();
        drop(wal);

        let stored_wal = raw_bytes(&wal_path);
        let frame_len = WAL_FRAME_OVERHEAD_BYTES + REGION_BYTES;
        assert_eq!(stored_wal.len(), V2_HEADER_BYTES + 2 * frame_len);
        let mut swapped_wal = stored_wal.clone();
        let f0 = V2_HEADER_BYTES..V2_HEADER_BYTES + frame_len;
        let f1 = f0.end..f0.end + frame_len;
        swapped_wal[f0.clone()].copy_from_slice(&stored_wal[f1.clone()]);
        swapped_wal[f1].copy_from_slice(&stored_wal[f0]);
        std::fs::write(&wal_path, &swapped_wal).unwrap();

        let opened = vfs.open(
            &wal_path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        );
        match opened {
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::InvalidData),
            Ok(mut wal) => {
                assert_eq!(
                    wal.read_exact_at(0, &mut output).unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
            }
        }
    }

    #[test]
    fn file_transplant_across_files_fails() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let vfs = encrypting(data_dir, test_key(13));
        let first = data_dir.join("active.wal");
        let second = data_dir.join("active-0000000000000002.wal");
        let payload_a = vec![0x11_u8; REGION_BYTES];
        let payload_b = vec![0x22_u8; REGION_BYTES];

        let mut f1 = vfs.open(&first, writable(true)).unwrap();
        f1.write_all_at(0, &payload_a).unwrap();
        drop(f1);
        let mut f2 = vfs.open(&second, writable(true)).unwrap();
        f2.write_all_at(0, &payload_b).unwrap();
        drop(f2);

        // 1. Splicing file one's frame into file two fails GCM auth (distinct file_uuid).
        let stored_one = raw_bytes(&first);
        let mut stored_two = raw_bytes(&second);
        stored_two[V2_HEADER_BYTES..].copy_from_slice(&stored_one[V2_HEADER_BYTES..]);
        std::fs::write(&second, &stored_two).unwrap();
        let mut reopened = vfs
            .open(
                &second,
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        let mut output = vec![0_u8; REGION_BYTES];
        assert_eq!(
            reopened.read_exact_at(0, &mut output).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // 2. Transplanting a whole WAL file onto a block path fails file_kind check.
        std::fs::create_dir_all(data_dir.join("blocks/bb")).unwrap();
        let block_path = data_dir.join("blocks/bb/transplanted.blk");
        std::fs::write(&block_path, &stored_one).unwrap();
        let cross_kind = vfs.open(
            &block_path,
            OpenRequest {
                read: true,
                ..OpenRequest::default()
            },
        );
        assert_eq!(cross_kind.err().unwrap().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn zero_reencrypt_rename_preserves_large_encrypted_file_without_rewriting_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let vfs = encrypting(directory.path(), test_key(17));
        let source = directory.path().join("active.wal");
        let destination = directory.path().join("active-0000000000000002.wal");
        let chunk = vec![0x63; 1024 * 1024];
        let mut file = vfs.open(&source, writable(true)).unwrap();
        for index in 0..8_u64 {
            file.write_all_at(index * chunk.len() as u64, &chunk)
                .unwrap();
        }
        let tail_offset = 8 * chunk.len() as u64;
        let tail = b"exact partial region";
        file.write_all_at(tail_offset, tail).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let raw_before = raw_bytes(&source);
        vfs.rename(&source, &destination).unwrap();
        assert!(!source.exists());
        // Exact same ciphertext bytes — zero re-encryption on rename!
        assert_eq!(raw_bytes(&destination), raw_before);

        drop(vfs);
        let reopened = encrypting(directory.path(), test_key(17));
        let mut file = reopened
            .open(
                &destination,
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        assert_eq!(file.len().unwrap(), tail_offset + tail.len() as u64);
        let mut actual = vec![0; chunk.len()];
        for index in 0..8_u64 {
            file.read_exact_at(index * chunk.len() as u64, &mut actual)
                .unwrap();
            assert_eq!(actual, chunk);
        }
        file.read_exact_at(tail_offset, &mut actual[..tail.len()])
            .unwrap();
        assert_eq!(&actual[..tail.len()], tail);

        // Also prove zero Write operations occur during rename on DeterministicVfs.
        let sim = Arc::new(DeterministicVfs::new(None));
        sim.create_dir(Path::new("/data")).unwrap();
        sim.create_dir(Path::new("/data/blocks")).unwrap();
        sim.create_dir(Path::new("/data/blocks/aa")).unwrap();
        let enc_sim = EncryptingVfs::new(sim.clone(), Path::new("/data"), test_key(17));
        let temp = Path::new("/data/blocks/aa/.new-temp");
        let dest = Path::new("/data/blocks/aa/final.blk");
        let mut block = enc_sim.open(temp, writable(true)).unwrap();
        block.write_all_at(0, &vec![0x42; 32 * 1024]).unwrap();
        drop(block);
        let before_rename = sim.trace().unwrap().len();
        enc_sim.rename(temp, dest).unwrap();
        let rename_ops = &sim.trace().unwrap()[before_rename..];
        assert!(
            !rename_ops.contains(&Operation::Write),
            "v2 rename must not re-encrypt/rewrite bytes: {rename_ops:?}"
        );
        assert_eq!(
            rename_ops
                .iter()
                .filter(|op| **op == Operation::Rename)
                .count(),
            1
        );
    }

    #[test]
    fn length_and_offset_math_match_plaintext() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let vfs = encrypting(data_dir, test_key(17));
        let path = data_dir.join("active.wal");
        let payload = vec![0xab_u8; 5000];
        let mut file = vfs.open(&path, writable(true)).unwrap();
        file.write_all_at(0, &payload).unwrap();
        assert_eq!(file.len().unwrap(), payload.len() as u64);
        let mut output = vec![0_u8; 5000];
        file.read_exact_at(0, &mut output).unwrap();
        assert_eq!(output, payload);
        let mut window = vec![0_u8; 100];
        file.read_exact_at(4090, &mut window).unwrap();
        assert_eq!(window, payload[4090..4190].to_vec());
    }

    #[test]
    fn set_len_truncation_and_reappend_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let vfs = encrypting(data_dir, test_key(19));
        let path = data_dir.join("active.wal");
        let mut file = vfs.open(&path, writable(true)).unwrap();
        let first = vec![1_u8; 5000];
        file.write_all_at(0, &first).unwrap();
        file.set_len(3000).unwrap();
        assert_eq!(file.len().unwrap(), 3000);
        let second = vec![2_u8; 4000];
        file.write_all_at(3000, &second).unwrap();
        assert_eq!(file.len().unwrap(), 7000);
        let mut output = vec![0_u8; 7000];
        file.read_exact_at(0, &mut output).unwrap();
        assert_eq!(&output[..3000], &first[..3000]);
        assert_eq!(&output[3000..], &second[..]);
    }

    /// Proves zero nonce reuse across:
    /// 1. WAL truncate + re-append with identical length;
    /// 2. Alternating 4 KiB slot overwrites (Slot 0 rewrite never reuses a nonce
    ///    and never touches Slot 1 bytes);
    /// 3. Offset-0 header rewrites in staged block/segment files.
    #[test]
    fn zero_nonce_reuse_across_wal_truncate_slot_rewrites_and_header_rewrites() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let vfs = encrypting(data_dir, test_key(23));

        // 1. WAL truncate + re-append at the exact same offset and length.
        let wal_path = data_dir.join("active.wal");
        let mut wal = vfs.open(&wal_path, writable(true)).unwrap();
        wal.write_all_at(0, b"committed-prefix-record-1").unwrap();
        let boundary = wal.len().unwrap();
        wal.write_all_at(boundary, b"tail-payload-alpha-12345")
            .unwrap();
        let raw_first = raw_bytes(&wal_path);
        let frame1_offset = V2_HEADER_BYTES + WAL_FRAME_OVERHEAD_BYTES + boundary as usize;
        let nonce_first = raw_first[frame1_offset + 12..frame1_offset + 24].to_vec();

        wal.set_len(boundary).unwrap();
        wal.write_all_at(boundary, b"tail-payload-bravo-67890")
            .unwrap();
        let raw_second = raw_bytes(&wal_path);
        let nonce_second = raw_second[frame1_offset + 12..frame1_offset + 24].to_vec();
        assert_ne!(
            nonce_first, nonce_second,
            "WAL truncate + re-append must use a fresh random nonce"
        );
        // Committed frame 0 bytes are byte-for-byte untouched!
        assert_eq!(&raw_first[..frame1_offset], &raw_second[..frame1_offset]);

        // 2. Two independent 4 KiB slots: overwriting Slot 0 uses a fresh nonce
        //    and leaves Slot 1 ciphertext completely untouched.
        std::fs::create_dir_all(data_dir.join("blocks/cc")).unwrap();
        let slots_path = data_dir.join("blocks/cc/slots.blk");
        let mut slots = vfs.open(&slots_path, writable(true)).unwrap();
        slots.write_all_at(0, &[0xA1; REGION_BYTES]).unwrap();
        slots
            .write_all_at(REGION_BYTES as u64, &[0xB2; REGION_BYTES])
            .unwrap();
        let before_slots = raw_bytes(&slots_path);
        let slot0_nonce_before =
            before_slots[V2_HEADER_BYTES..V2_HEADER_BYTES + V2_NONCE_BYTES].to_vec();
        let slot1_bytes_before = before_slots[V2_HEADER_BYTES + V2_STORED_REGION_BYTES..].to_vec();

        // Overwrite Slot 0 with new content of the exact same length.
        slots.write_all_at(0, &[0xC3; REGION_BYTES]).unwrap();
        let after_slots = raw_bytes(&slots_path);
        let slot0_nonce_after =
            after_slots[V2_HEADER_BYTES..V2_HEADER_BYTES + V2_NONCE_BYTES].to_vec();
        let slot1_bytes_after = after_slots[V2_HEADER_BYTES + V2_STORED_REGION_BYTES..].to_vec();
        assert_ne!(
            slot0_nonce_before, slot0_nonce_after,
            "Slot 0 rewrite must mint a fresh random nonce"
        );
        assert_eq!(
            slot1_bytes_before, slot1_bytes_after,
            "Overwriting Slot 0 must never modify Slot 1"
        );

        // 3. Offset-0 header rewrite (same pattern as PayloadSegmentStore::create).
        std::fs::create_dir_all(data_dir.join("payload-segments")).unwrap();
        let seg_path = data_dir.join("payload-segments/.new-stage");
        let mut seg = vfs.open(&seg_path, writable(true)).unwrap();
        seg.write_all_at(0, &[0x01; 48]).unwrap();
        seg.write_all_at(48, &[0x55; 1024]).unwrap();
        let before_hdr = raw_bytes(&seg_path);
        let hdr_nonce_before =
            before_hdr[V2_HEADER_BYTES..V2_HEADER_BYTES + V2_NONCE_BYTES].to_vec();
        seg.write_all_at(0, &[0x02; 48]).unwrap();
        let after_hdr = raw_bytes(&seg_path);
        let hdr_nonce_after = after_hdr[V2_HEADER_BYTES..V2_HEADER_BYTES + V2_NONCE_BYTES].to_vec();
        assert_ne!(
            hdr_nonce_before, hdr_nonce_after,
            "Offset-0 header rewrite must mint a fresh random nonce"
        );
    }

    /// Proves torn-write crash immunity on WAL:
    /// Record 1 is committed & synced inside the first 4 KiB. Appending Record 2
    /// into the SAME 4 KiB logical range and tearing mid-write (`ShortWrite`)
    /// NEVER modifies or corrupts committed Record 1!
    #[test]
    fn wal_torn_write_in_same_4k_boundary_preserves_committed_record() {
        let sim = Arc::new(DeterministicVfs::new(None));
        sim.create_dir(Path::new("/data")).unwrap();
        sim.sync_directory(Path::new("/")).unwrap();
        let key = test_key(31);
        let vfs: Arc<dyn Vfs> = Arc::new(EncryptingVfs::new(
            sim.clone(),
            Path::new("/data"),
            key.clone(),
        ));

        let mut wal =
            crate::wal::ActiveLog::initialize_with_vfs(Path::new("/data"), vfs.clone()).unwrap();
        let hash1 = wal.append(1, [0; 32], b"committed-record-one").unwrap();
        let len_after_1 = wal.len();
        assert!(
            len_after_1 < REGION_BYTES as u64,
            "record 1 must sit strictly inside the first 4 KiB"
        );
        let raw_after_1 = sim
            .durable_file(Path::new("/data/active.wal"))
            .unwrap()
            .unwrap();

        // Now inject ShortWrite(7) on the very next Write (Record 2 inside the
        // same 4 KiB region) AND simulate those torn bytes reaching disk.
        for short_bytes in [7_usize, 30, 60] {
            let torn_sim = Arc::new(sim.fork_durable().unwrap());
            let torn_vfs: Arc<dyn Vfs> = Arc::new(EncryptingVfs::new(
                torn_sim.clone(),
                Path::new("/data"),
                key.clone(),
            ));
            let mut active =
                crate::wal::ActiveLog::open_with_vfs(Path::new("/data"), torn_vfs.clone()).unwrap();
            let rec = active.recover(1).unwrap();
            assert_eq!(rec.records.len(), 1);
            assert_eq!(rec.records[0].record_hash, hash1);

            torn_sim
                .arm_fault(Some(FaultRule {
                    operation_number: 1,
                    action: FaultAction::ShortWrite(short_bytes),
                }))
                .unwrap();
            let err = active
                .append(2, hash1, b"torn-record-two-same-4k-region")
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::WriteZero);
            torn_sim.arm_fault(None).unwrap();

            // Persist the torn working file as if dirty page cache flushed the
            // partial write before power loss!
            {
                let mut raw = torn_sim
                    .open(
                        Path::new("/data/active.wal"),
                        OpenRequest {
                            read: true,
                            write: true,
                            ..OpenRequest::default()
                        },
                    )
                    .unwrap();
                let torn_on_disk = raw.read_all(usize::MAX).unwrap();
                assert_eq!(
                    &torn_on_disk[..raw_after_1.len()],
                    &raw_after_1[..],
                    "ShortWrite({short_bytes}) must never overwrite committed Record 1 bytes"
                );
                assert_eq!(torn_on_disk.len(), raw_after_1.len() + short_bytes);
                raw.sync_all().unwrap();
            }
            drop(active);
            torn_sim.crash().unwrap();

            // Recovery MUST preserve Record 1 intact and truncate the torn tail!
            let mut recovered_wal =
                crate::wal::ActiveLog::open_with_vfs(Path::new("/data"), torn_vfs.clone()).unwrap();
            let recovered = recovered_wal.recover(1).unwrap();
            assert_eq!(recovered.records.len(), 1);
            assert_eq!(recovered.records[0].sequence, 1);
            assert_eq!(recovered.records[0].record_hash, hash1);
            assert_eq!(recovered.records[0].payload, b"committed-record-one");
            assert!(recovered.truncated_bytes > 0);
            // Appending Record 2 after recovery succeeds cleanly.
            let hash2 = recovered_wal
                .append(2, hash1, b"clean-record-two-after-recovery")
                .unwrap();
            drop(recovered_wal);
            let mut verify =
                crate::wal::ActiveLog::open_with_vfs(Path::new("/data"), torn_vfs).unwrap();
            let verified = verify.scan(0, [0; 32], 2).unwrap();
            assert_eq!(verified.records.len(), 2);
            assert_eq!(verified.records[1].record_hash, hash2);
            assert_eq!(verified.truncated_bytes, 0);
        }
    }

    /// Proves 100% backward compatibility reading legacy v1 encrypted blocks
    /// and WAL files, including legacy v1 wrong-key & transplant rejection.
    #[test]
    fn legacy_v1_encrypted_files_still_decrypt_and_authenticate() {
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let key = test_key(41);
        let payload = vec![0x7e_u8; REGION_BYTES + 777];

        // Create legacy v1 files (both block and WAL).
        write_legacy_v1_file(data_dir, "blocks/aa/legacy.blk", &key, &payload);
        write_legacy_v1_file(data_dir, "active.wal", &key, &payload);

        let vfs = encrypting(data_dir, key.clone());
        for rel in ["blocks/aa/legacy.blk", "active.wal"] {
            let mut file = vfs
                .open(
                    &data_dir.join(rel),
                    OpenRequest {
                        read: true,
                        ..OpenRequest::default()
                    },
                )
                .unwrap();
            assert_eq!(file.len().unwrap(), payload.len() as u64);
            assert_eq!(file.read_all(usize::MAX).unwrap(), payload);
        }

        // Wrong key on legacy v1 file fails authentication.
        let wrong_vfs = encrypting(data_dir, test_key(42));
        let mut wrong_file = wrong_vfs
            .open(
                &data_dir.join("blocks/aa/legacy.blk"),
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        assert_eq!(
            wrong_file.read_all(usize::MAX).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Legacy v1 cross-file transplant still fails (path-bound v1 AAD).
        let raw_v1 = raw_bytes(&data_dir.join("active.wal"));
        let transplanted = data_dir.join("active-0000000000000002.wal");
        std::fs::write(&transplanted, &raw_v1).unwrap();
        let mut bad = vfs
            .open(
                &transplanted,
                OpenRequest {
                    read: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        assert_eq!(
            bad.read_all(usize::MAX).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn physical_offset_math_rejects_u64_overflow_without_panicking() {
        assert_eq!(
            v2_stored_region_offset(u64::MAX).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            v1_stored_region_offset(u64::MAX).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let directory = tempfile::tempdir().unwrap();
        let data_dir = directory.path();
        let vfs = encrypting(data_dir, test_key(43));
        let path = data_dir.join("blocks/aa/overflow.blk");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = vfs
            .open(
                &path,
                OpenRequest {
                    read: true,
                    write: true,
                    create: true,
                    ..OpenRequest::default()
                },
            )
            .unwrap();
        file.write_all_at(0, b"seed").unwrap();
        assert_eq!(
            file.write_all_at(u64::MAX - 8, b"x").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            file.read_exact_at(u64::MAX - 8, &mut [0u8; 4])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}
