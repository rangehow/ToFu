//! Shared byte-level helpers for first-party crates.
//!
//! This leaf exists so exact-copy utilities live in one audited place
//! instead of being reimplemented per crate: the SHA-256 hex digest used
//! for stable identifiers/cache keys, and the ZIP record signatures plus
//! little-endian readers shared by the deterministic ZIP writer and the
//! streaming ZIP64 reader. It depends only on `sha2`/`hex` from the
//! workspace — never on another `tofu-*` crate.

use sha2::{Digest, Sha256};

/// Lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Lowercase hex SHA-256 digest of UTF-8 `text`.
pub fn sha256_hex_str(text: &str) -> String {
    sha256_hex(text.as_bytes())
}

/// Truncate `s` to at most `max_chars` Unicode scalar values without allocating.
pub fn truncate_chars_str(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

/// Truncate `s` to at most `max_chars` Unicode scalar values into an owned `String`.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    truncate_chars_str(s, max_chars).to_owned()
}

/// ZIP record signatures and little-endian field readers shared by the
/// deterministic writer and the streaming reader.
pub mod zip {
    pub const LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4b50;
    pub const CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4b50;
    pub const EOCD_SIG: u32 = 0x0605_4b50;
    pub const ZIP64_EOCD_LOCATOR_SIG: u32 = 0x0706_4b50;
    pub const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;

    pub fn read_u16_le(data: &[u8], off: usize) -> Option<u16> {
        let slice = data.get(off..off + 2)?;
        Some(u16::from_le_bytes([slice[0], slice[1]]))
    }

    pub fn read_u32_le(data: &[u8], off: usize) -> Option<u32> {
        let slice = data.get(off..off + 4)?;
        Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    pub fn read_u64_le(data: &[u8], off: usize) -> Option<u64> {
        let slice = data.get(off..off + 8)?;
        Some(u64::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn zip_readers_decode_little_endian_and_reject_truncation() {
        let data = [
            0x34u8, 0x12, 0x78, 0x56, 0xbc, 0x9a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(zip::read_u16_le(&data, 0), Some(0x1234));
        assert_eq!(zip::read_u32_le(&data, 0), Some(0x5678_1234));
        assert_eq!(zip::read_u64_le(&data, 4), Some(0x9abc));
        assert_eq!(zip::read_u16_le(&data, 11), None);
        assert_eq!(zip::read_u32_le(&data, 9), None);
        assert_eq!(zip::read_u64_le(&data, 5), None);
        assert_eq!(zip::LOCAL_FILE_HEADER_SIG, 0x0403_4b50);
        assert_eq!(zip::CENTRAL_DIR_HEADER_SIG, 0x0201_4b50);
        assert_eq!(zip::EOCD_SIG, 0x0605_4b50);
    }

    #[test]
    fn truncate_chars_respects_unicode_scalar_boundaries() {
        assert_eq!(truncate_chars_str("hello", 10), "hello");
        assert_eq!(truncate_chars_str("hello", 3), "hel");
        assert_eq!(truncate_chars_str("hello", 0), "");
        assert_eq!(truncate_chars("你好世界!", 2), "你好");
        assert_eq!(truncate_chars("a🦀b", 2), "a🦀");
    }
}
