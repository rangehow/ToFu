//! Crash-safe, nonce-reuse-free AES-256-GCM at-rest encryption.
//!
//! ## Responsibility
//! Seals and opens independent blocks and WAL frames with a fresh random 96-bit
//! CSPRNG nonce on every encryption operation and explicit Additional
//! Authenticated Data (AAD) binding `(domain_tag, block_or_record_id)`.
//!
//! ## Wire Format
//! ```text
//! [0..4]   magic:      b"TENC"
//! [4..5]   version:    1u8
//! [5..17]  nonce:      [u8; 12]  (fresh CSPRNG random bytes via getrandom)
//! [17..33] tag:        [u8; 16]  (AES-256-GCM authentication tag)
//! [33..]   ciphertext: [u8; plaintext.len()]
//! ```
//!
//! ## Security & Crash-Safety Invariants
//! - **Zero deterministic nonce reuse**: every `seal()` draws 96 fresh random
//!   bits from the OS CSPRNG (`getrandom`), so WAL tail truncation/rewrite,
//!   identical plaintexts, or CONTROL rewrites NEVER reuse a `(key, nonce)` pair.
//! - **Zero in-place 4 KiB RMW**: WAL frames are sealed atomically before
//!   append; crashing mid-append NEVER mutates previously committed records.
//! - **Zero 2× rename re-encryption**: AAD binds logical content/record
//!   identity (`BlockId`, or `(wal_gen, seq, parent_hash)`), NEVER temporary
//!   filenames or disk paths.
//! - **Key hygiene**: [`EncryptionKey`] implements [`Zeroize`] on `Drop` and
//!   redacts its `Debug` representation.

use std::fmt;

use aes_gcm::aead::AeadInPlace;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, Tag};
use zeroize::Zeroize;

use crate::error::{EngineError, Result};

/// Sealed envelope magic header.
pub const SEALED_MAGIC: &[u8; 4] = b"TENC";
/// Sealed envelope format version.
pub const SEALED_VERSION: u8 = 1;
/// AES-256-GCM nonce length in bytes (96 bits).
pub const NONCE_LEN: usize = 12;
/// AES-256-GCM authentication tag length in bytes (128 bits).
pub const TAG_LEN: usize = 16;
/// Fixed header overhead: magic (4) + version (1) + nonce (12) + tag (16).
pub const SEALED_HEADER_LEN: usize = 4 + 1 + NONCE_LEN + TAG_LEN;

/// Domain tag for content-addressed blocks (`context_id = block_id.as_bytes()`).
pub const AAD_DOMAIN_BLOCK: &[u8] = b"tofu-engine:aead:block:v1";
/// Domain tag for WAL records (`context_id = wal_gen || seq || parent_hash`).
pub const AAD_DOMAIN_WAL: &[u8] = b"tofu-engine:aead:wal:v1";

const FINGERPRINT_DOMAIN: &[u8] = b"tofu-engine:key-fingerprint:v1\0";

/// 256-bit symmetric encryption key that zeroizes its memory on drop.
#[derive(Clone, Eq, PartialEq)]
pub struct EncryptionKey([u8; 32]);

impl EncryptionKey {
    /// Constructs an `EncryptionKey` from raw 32-byte key material.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Generates a fresh cryptographically random 256-bit key using the OS CSPRNG.
    pub fn generate() -> Result<Self> {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes)
            .map_err(|e| EngineError::EncryptionFailed(format!("CSPRNG failed: {e}")))?;
        Ok(Self(bytes))
    }

    /// Computes a non-secret 8-byte BLAKE3 key fingerprint stored in `CONTROL`
    /// to fail closed if a store is reopened with the wrong key.
    pub fn fingerprint(&self) -> [u8; 8] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(FINGERPRINT_DOMAIN);
        hasher.update(&self.0);
        let hash = hasher.finalize();
        let mut fp = [0u8; 8];
        fp.copy_from_slice(&hash.as_bytes()[..8]);
        fp
    }

    /// Seals `plaintext` using AES-256-GCM with a fresh random 96-bit nonce and
    /// AAD binding `(domain_tag, context_id)`.
    pub fn seal(&self, domain_tag: &[u8], context_id: &[u8], plaintext: &[u8]) -> Result<Vec<u8>> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        getrandom::getrandom(&mut nonce_bytes)
            .map_err(|e| EngineError::EncryptionFailed(format!("nonce CSPRNG failed: {e}")))?;

        let cipher = Aes256Gcm::new_from_slice(&self.0)
            .map_err(|e| EngineError::EncryptionFailed(format!("cipher init failed: {e}")))?;
        let aad = build_aad(domain_tag, context_id);
        let nonce = Nonce::from_slice(&nonce_bytes);

        let mut buf = plaintext.to_vec();
        let tag = cipher
            .encrypt_in_place_detached(nonce, &aad, &mut buf)
            .map_err(|e| EngineError::EncryptionFailed(format!("AES-256-GCM seal failed: {e}")))?;

        let mut out = Vec::with_capacity(SEALED_HEADER_LEN + buf.len());
        out.extend_from_slice(SEALED_MAGIC);
        out.push(SEALED_VERSION);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(tag.as_slice());
        out.extend_from_slice(&buf);
        Ok(out)
    }

    /// Authenticates and decrypts a payload produced by [`EncryptionKey::seal`].
    pub fn open(&self, domain_tag: &[u8], context_id: &[u8], sealed: &[u8]) -> Result<Vec<u8>> {
        if sealed.len() < SEALED_HEADER_LEN {
            return Err(EngineError::DecryptionFailed(format!(
                "sealed payload truncated: {} bytes < {SEALED_HEADER_LEN}",
                sealed.len()
            )));
        }
        if &sealed[0..4] != SEALED_MAGIC {
            return Err(EngineError::DecryptionFailed(
                "invalid sealed payload magic".into(),
            ));
        }
        if sealed[4] != SEALED_VERSION {
            return Err(EngineError::DecryptionFailed(format!(
                "unsupported sealed payload version {}",
                sealed[4]
            )));
        }

        let nonce = Nonce::from_slice(&sealed[5..17]);
        let tag = Tag::from_slice(&sealed[17..33]);
        let mut buf = sealed[33..].to_vec();
        let aad = build_aad(domain_tag, context_id);

        let cipher = Aes256Gcm::new_from_slice(&self.0)
            .map_err(|e| EngineError::DecryptionFailed(format!("cipher init failed: {e}")))?;
        cipher
            .decrypt_in_place_detached(nonce, &aad, &mut buf, tag)
            .map_err(|_| {
                EngineError::DecryptionFailed("AES-256-GCM authentication tag mismatch".into())
            })?;
        Ok(buf)
    }
}

impl Zeroize for EncryptionKey {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Drop for EncryptionKey {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl fmt::Debug for EncryptionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EncryptionKey([REDACTED])")
    }
}

fn build_aad(domain_tag: &[u8], context_id: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(domain_tag.len() + 1 + context_id.len());
    aad.extend_from_slice(domain_tag);
    aad.push(0);
    aad.extend_from_slice(context_id);
    aad
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_uses_fresh_random_nonce_every_time_and_verifies_aad() {
        let key = EncryptionKey::generate().unwrap();
        let plaintext = b"same plaintext sealed twice must never reuse nonce";
        let ctx = b"block-id-0123456789abcdef";

        let s1 = key.seal(AAD_DOMAIN_BLOCK, ctx, plaintext).unwrap();
        let s2 = key.seal(AAD_DOMAIN_BLOCK, ctx, plaintext).unwrap();

        assert_eq!(&s1[0..4], SEALED_MAGIC);
        assert_eq!(s1[4], SEALED_VERSION);
        assert_eq!(s1.len(), SEALED_HEADER_LEN + plaintext.len());
        // Distinct random 96-bit nonces and ciphertexts!
        assert_ne!(&s1[5..17], &s2[5..17]);
        assert_ne!(&s1[33..], &s2[33..]);

        // Round-trip open succeeds.
        assert_eq!(key.open(AAD_DOMAIN_BLOCK, ctx, &s1).unwrap(), plaintext);
        assert_eq!(key.open(AAD_DOMAIN_BLOCK, ctx, &s2).unwrap(), plaintext);

        // Wrong context_id (AAD) fails authentication.
        assert!(key.open(AAD_DOMAIN_BLOCK, b"other-block", &s1).is_err());
        // Wrong domain fails authentication.
        assert!(key.open(AAD_DOMAIN_WAL, ctx, &s1).is_err());
        // Wrong key fails authentication.
        let other_key = EncryptionKey::generate().unwrap();
        assert!(other_key.open(AAD_DOMAIN_BLOCK, ctx, &s1).is_err());
        // Bit flip in ciphertext fails authentication.
        let mut tampered = s1.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(key.open(AAD_DOMAIN_BLOCK, ctx, &tampered).is_err());
        // Bit flip in tag fails authentication.
        let mut tampered_tag = s1.clone();
        tampered_tag[20] ^= 0x80;
        assert!(key.open(AAD_DOMAIN_BLOCK, ctx, &tampered_tag).is_err());
    }

    #[test]
    fn debug_redacts_key_material() {
        let key = EncryptionKey::from_bytes([0xAB; 32]);
        let formatted = format!("{key:?}");
        assert_eq!(formatted, "EncryptionKey([REDACTED])");
        assert!(!formatted.contains("ab"));
    }
}
