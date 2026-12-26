//! Audited, hardware-accelerated, constant-time Fernet (`AES-128-CBC` + PKCS#7 +
//! `HMAC-SHA256`) and fail-closed OS CSPRNG primitives.
//!
//! Single canonical Fernet codec shared across `tofu-front-host` and `tofu-core-rs`,
//! backed by workspace-pinned `aes::Aes128`, `hmac::Hmac<Sha256>`, `base64` URL-safe
//! encoding, `tofu_bytes_util::constant_time_eq`, and `ring::rand::SystemRandom`.
//! Byte-for-byte interoperable with Python `cryptography.fernet.Fernet`.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes128;
use base64::engine::general_purpose::URL_SAFE;
use base64::Engine;
use hmac::{Hmac, Mac};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::Sha256;
use tofu_bytes_util::constant_time_eq;

type HmacSha256 = Hmac<Sha256>;

/// Fill a vector of `len` cryptographically secure random bytes from the OS CSPRNG.
/// Fails closed if the OS CSPRNG is unavailable (never falls back to deterministic hashing).
pub fn random_bytes(len: usize) -> Result<Vec<u8>, String> {
    static RNG: OnceLock<SystemRandom> = OnceLock::new();
    let mut buf = vec![0u8; len];
    RNG.get_or_init(SystemRandom::new)
        .fill(&mut buf)
        .map_err(|_| "CSPRNG unavailable".to_owned())?;
    Ok(buf)
}

/// Generate a fresh 16-byte cryptographically random IV for Fernet encryption.
pub fn random_iv() -> Result<[u8; 16], String> {
    static RNG: OnceLock<SystemRandom> = OnceLock::new();
    let mut iv = [0u8; 16];
    RNG.get_or_init(SystemRandom::new)
        .fill(&mut iv)
        .map_err(|_| "CSPRNG unavailable".to_owned())?;
    Ok(iv)
}

/// RFC 4648 §5 URL-safe base64 encoding with standard `=` padding.
pub fn b64url_encode_padded(input: &[u8]) -> String {
    URL_SAFE.encode(input)
}

/// Strict RFC 4648 §5 padded URL-safe base64 decoding.
pub fn b64url_decode_padded(input: &str) -> Result<Vec<u8>, String> {
    #[allow(clippy::manual_is_multiple_of)]
    if input.is_empty() || input.len() % 4 != 0 {
        return Err("invalid base64url length".to_owned());
    }
    URL_SAFE
        .decode(input.as_bytes())
        .map_err(|_| "invalid base64url encoding".to_owned())
}

/// A parsed 32-byte Fernet key (`16-byte HMAC-SHA256 signing key || 16-byte AES-128 key`).
#[derive(Clone)]
pub struct FernetKey {
    signing_key: [u8; 16],
    encryption_key: [u8; 16],
}

impl Drop for FernetKey {
    fn drop(&mut self) {
        self.signing_key.fill(0);
        self.encryption_key.fill(0);
        std::hint::black_box(&self.signing_key);
        std::hint::black_box(&self.encryption_key);
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

impl std::fmt::Debug for FernetKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FernetKey([REDACTED])")
    }
}

impl FernetKey {
    /// Parse a standard base64url-encoded 32-byte Fernet key string.
    pub fn from_b64(key_b64: &str) -> Result<Self, String> {
        let raw = b64url_decode_padded(key_b64.trim())?;
        Self::from_raw_bytes(&raw)
    }

    /// Parse a base64url-encoded 32-byte Fernet key byte slice.
    pub fn from_b64_bytes(key_b64: &[u8]) -> Result<Self, String> {
        let text =
            std::str::from_utf8(key_b64).map_err(|_| "invalid UTF-8 Fernet key".to_owned())?;
        Self::from_b64(text)
    }

    /// Construct from raw 32-byte key material.
    pub fn from_raw_bytes(raw: &[u8]) -> Result<Self, String> {
        if raw.len() != 32 {
            return Err("Fernet key must decode to 32 bytes".to_owned());
        }
        let mut signing_key = [0u8; 16];
        let mut encryption_key = [0u8; 16];
        signing_key.copy_from_slice(&raw[..16]);
        encryption_key.copy_from_slice(&raw[16..32]);
        Ok(Self {
            signing_key,
            encryption_key,
        })
    }

    /// Generate a fresh base64url-encoded 32-byte Fernet key from the OS CSPRNG.
    pub fn generate_b64() -> Result<String, String> {
        let raw = random_bytes(32)?;
        Ok(b64url_encode_padded(&raw))
    }

    /// Encrypt `plaintext` with the current UTC Unix timestamp and a fresh OS CSPRNG IV.
    pub fn encrypt(&self, plaintext: &[u8]) -> Result<String, String> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let iv = random_iv()?;
        Ok(self.encrypt_with_parts(plaintext, ts, &iv))
    }

    /// Encrypt `plaintext` with an explicit Unix timestamp and 16-byte IV.
    pub fn encrypt_with_parts(&self, plaintext: &[u8], ts: u64, iv: &[u8; 16]) -> String {
        let pad_len = 16 - (plaintext.len() % 16);
        let mut padded = Vec::with_capacity(plaintext.len() + pad_len);
        padded.extend_from_slice(plaintext);
        padded.resize(plaintext.len() + pad_len, pad_len as u8);

        let cipher = Aes128::new((&self.encryption_key).into());
        let mut token = Vec::with_capacity(1 + 8 + 16 + padded.len() + 32);
        token.push(0x80);
        token.extend_from_slice(&ts.to_be_bytes());
        token.extend_from_slice(iv);

        let mut prev = *iv;
        for chunk in padded.chunks_exact(16) {
            let mut block = [0u8; 16];
            for i in 0..16 {
                block[i] = chunk[i] ^ prev[i];
            }
            cipher.encrypt_block((&mut block).into());
            token.extend_from_slice(&block);
            prev = block;
        }

        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.signing_key)
            .expect("HMAC accepts 16-byte key");
        mac.update(&token);
        token.extend_from_slice(&mac.finalize().into_bytes());
        b64url_encode_padded(&token)
    }

    /// Verify HMAC-SHA256 in constant time, decrypt AES-128-CBC, and strip PKCS#7 padding.
    pub fn decrypt(&self, token: &str) -> Result<Vec<u8>, String> {
        let raw = b64url_decode_padded(token.trim())?;
        // Min size: 1 (ver) + 8 (ts) + 16 (iv) + 16 (min 1 padded block) + 32 (hmac) = 73
        if raw.len() < 73 || raw[0] != 0x80 {
            return Err("invalid Fernet token".to_owned());
        }
        let ct_end = raw.len() - 32;
        let ct_slice = &raw[25..ct_end];
        #[allow(clippy::manual_is_multiple_of)]
        if ct_slice.len() % 16 != 0 {
            return Err("invalid Fernet ciphertext length".to_owned());
        }

        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.signing_key)
            .expect("HMAC accepts 16-byte key");
        mac.update(&raw[..ct_end]);
        let expected_tag = mac.finalize().into_bytes();
        if !constant_time_eq(&expected_tag, &raw[ct_end..]) {
            return Err("invalid Fernet HMAC".to_owned());
        }

        let cipher = Aes128::new((&self.encryption_key).into());
        let mut prev = [0u8; 16];
        prev.copy_from_slice(&raw[9..25]);
        let mut plain = Vec::with_capacity(ct_slice.len());
        for chunk in ct_slice.chunks_exact(16) {
            let mut block = [0u8; 16];
            block.copy_from_slice(chunk);
            let ct_block = block;
            cipher.decrypt_block((&mut block).into());
            for i in 0..16 {
                plain.push(block[i] ^ prev[i]);
            }
            prev = ct_block;
        }

        let pad = *plain.last().ok_or_else(|| "empty plaintext".to_owned())? as usize;
        if pad == 0 || pad > 16 || pad > plain.len() {
            return Err("invalid PKCS7 padding".to_owned());
        }
        let mut bad = 0u8;
        for &b in &plain[plain.len() - pad..] {
            bad |= b ^ (pad as u8);
        }
        if bad != 0 {
            return Err("invalid PKCS7 padding".to_owned());
        }
        plain.truncate(plain.len() - pad);
        Ok(plain)
    }
}

/// Fernet (`cryptography.fernet`) verification and decryption (no TTL).
pub fn fernet_decrypt(key_b64: &[u8], token: &str) -> Option<Vec<u8>> {
    let key = FernetKey::from_b64_bytes(key_b64).ok()?;
    key.decrypt(token).ok()
}

/// Fernet (`cryptography.fernet`) encryption with explicit IV and timestamp.
pub fn fernet_encrypt(
    key_b64: &[u8],
    plaintext: &[u8],
    iv: [u8; 16],
    timestamp_secs: u64,
) -> Option<String> {
    let key = FernetKey::from_b64_bytes(key_b64).ok()?;
    Some(key.encrypt_with_parts(plaintext, timestamp_secs, &iv))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fernet_matches_python_cryptography_interop_vector_and_rejects_tamper() {
        // NIST FIPS-197 Appendix B AES-128 single-block test vector.
        let nist_key: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let mut block: [u8; 16] = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let expected_ct: [u8; 16] = [
            0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
            0xc5, 0x5a,
        ];
        let aes = Aes128::new((&nist_key).into());
        aes.encrypt_block((&mut block).into());
        assert_eq!(block, expected_ct);
        aes.decrypt_block((&mut block).into());
        assert_eq!(
            block,
            [
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff
            ]
        );

        let key = FernetKey::from_raw_bytes(&[7u8; 32]).expect("key");
        let iv: [u8; 16] = std::array::from_fn(|i| i as u8);
        let token = key.encrypt_with_parts(b"independent Fernet vector", 1_234_567_890, &iv);
        assert_eq!(
            token,
            "gAAAAABJlgLSAAECAwQFBgcICQoLDA0OD526SsWGqj20h0tCB3JLg6Mev89i2pWTUKS21mJISHtFnD5bhzp5GSspXyYtJoaLVtaLhIfykzoO0L2EL_POLcE="
        );
        assert_eq!(
            key.decrypt(&token).expect("decrypt"),
            b"independent Fernet vector"
        );

        // Empty plaintext round-trips (full 16-byte PKCS#7 padding block).
        let empty_tok = key.encrypt(b"").expect("encrypt empty");
        assert_eq!(key.decrypt(&empty_tok).expect("decrypt empty"), b"");

        // Single-bit ciphertext tamper fails HMAC verification.
        let mut raw = b64url_decode_padded(&token).expect("b64");
        raw[30] ^= 0x01;
        let tampered = b64url_encode_padded(&raw);
        assert!(key.decrypt(&tampered).is_err());

        // Wrong key fails.
        let wrong = FernetKey::from_raw_bytes(&[8u8; 32]).expect("wrong");
        assert!(wrong.decrypt(&token).is_err());
    }

    #[test]
    fn fernet_b64_convenience_helpers_round_trip() {
        let key_b64 = FernetKey::generate_b64().expect("gen key");
        let iv = random_iv().expect("iv");
        let ct = fernet_encrypt(key_b64.as_bytes(), b"sk-live-secret", iv, 1_700_000_000)
            .expect("encrypt");
        let pt = fernet_decrypt(key_b64.as_bytes(), &ct).expect("decrypt");
        assert_eq!(pt, b"sk-live-secret");
    }
}
