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
        let slice = off.checked_add(2).and_then(|end| data.get(off..end))?;
        Some(u16::from_le_bytes([slice[0], slice[1]]))
    }

    pub fn read_u32_le(data: &[u8], off: usize) -> Option<u32> {
        let slice = off.checked_add(4).and_then(|end| data.get(off..end))?;
        Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    pub fn read_u64_le(data: &[u8], off: usize) -> Option<u64> {
        let slice = off.checked_add(8).and_then(|end| data.get(off..end))?;
        Some(u64::from_le_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_and_str_match_fips_180_4_and_rfc_6234_vectors() {
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let two_block_msg = "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let two_block_digest = "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1";
        let multi_block_msg =
            "abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";
        let multi_block_digest = "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1";

        assert_eq!(sha256_hex(b""), empty);
        assert_eq!(sha256_hex_str(""), empty);
        assert_eq!(sha256_hex(b"abc"), abc);
        assert_eq!(sha256_hex_str("abc"), abc);
        assert_eq!(sha256_hex(two_block_msg.as_bytes()), two_block_digest);
        assert_eq!(sha256_hex_str(two_block_msg), two_block_digest);
        assert_eq!(sha256_hex(multi_block_msg.as_bytes()), multi_block_digest);
        assert_eq!(sha256_hex_str(multi_block_msg), multi_block_digest);

        let utf8 = "你好🦀";
        let utf8_digest = sha256_hex_str(utf8);
        assert_eq!(utf8_digest, sha256_hex(utf8.as_bytes()));
        assert_eq!(utf8_digest.len(), 64);
        assert!(utf8_digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    }

    #[test]
    fn zip_readers_decode_little_endian_and_wire_signatures() {
        let data = [
            0x34u8, 0x12, 0x78, 0x56, 0xbc, 0x9a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        assert_eq!(zip::read_u16_le(&data, 0), Some(0x1234));
        assert_eq!(zip::read_u16_le(&data, 2), Some(0x5678));
        assert_eq!(zip::read_u32_le(&data, 0), Some(0x5678_1234));
        assert_eq!(zip::read_u64_le(&data, 4), Some(0x9abc));

        let ordered = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        assert_eq!(zip::read_u16_le(&ordered, 0), Some(0x0201));
        assert_eq!(zip::read_u32_le(&ordered, 0), Some(0x0403_0201));
        assert_eq!(zip::read_u64_le(&ordered, 0), Some(0x0807_0605_0403_0201));
        assert_eq!(zip::read_u64_le(&[0xff; 8], 0), Some(u64::MAX));
        assert_eq!(zip::read_u64_le(&[0x00; 8], 0), Some(0));

        assert_eq!(
            zip::read_u32_le(b"PK\x03\x04", 0),
            Some(zip::LOCAL_FILE_HEADER_SIG)
        );
        assert_eq!(
            zip::read_u32_le(b"PK\x01\x02", 0),
            Some(zip::CENTRAL_DIR_HEADER_SIG)
        );
        assert_eq!(zip::read_u32_le(b"PK\x05\x06", 0), Some(zip::EOCD_SIG));
        assert_eq!(
            zip::read_u32_le(b"PK\x06\x07", 0),
            Some(zip::ZIP64_EOCD_LOCATOR_SIG)
        );
        assert_eq!(
            zip::read_u32_le(b"PK\x06\x06", 0),
            Some(zip::ZIP64_EOCD_SIG)
        );
    }

    #[test]
    fn zip_readers_reject_empty_truncation_and_usize_overflow_without_panicking() {
        let empty: &[u8] = &[];
        assert_eq!(zip::read_u16_le(empty, 0), None);
        assert_eq!(zip::read_u32_le(empty, 0), None);
        assert_eq!(zip::read_u64_le(empty, 0), None);

        let exact_u16 = [0xaa, 0xbb];
        assert_eq!(zip::read_u16_le(&exact_u16, 0), Some(0xbbaa));
        assert_eq!(zip::read_u16_le(&exact_u16, 1), None);

        let exact_u32 = [0x11, 0x22, 0x33, 0x44];
        assert_eq!(zip::read_u32_le(&exact_u32, 0), Some(0x4433_2211));
        assert_eq!(zip::read_u32_le(&exact_u32, 1), None);

        let exact_u64 = [1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(zip::read_u64_le(&exact_u64, 0), Some(0x0807_0605_0403_0201));
        assert_eq!(zip::read_u64_le(&exact_u64, 1), None);

        let sample = [0u8; 16];
        for overflow_off in [
            usize::MAX,
            usize::MAX - 1,
            usize::MAX - 2,
            usize::MAX - 3,
            usize::MAX - 7,
            usize::MAX - 8,
        ] {
            assert_eq!(zip::read_u16_le(&sample, overflow_off), None);
            assert_eq!(zip::read_u32_le(&sample, overflow_off), None);
            assert_eq!(zip::read_u64_le(&sample, overflow_off), None);
            assert_eq!(zip::read_u16_le(empty, overflow_off), None);
            assert_eq!(zip::read_u32_le(empty, overflow_off), None);
            assert_eq!(zip::read_u64_le(empty, overflow_off), None);
        }
    }

    #[test]
    fn truncate_chars_respects_unicode_scalar_boundaries_and_edges() {
        assert_eq!(truncate_chars_str("", 0), "");
        assert_eq!(truncate_chars_str("", 1), "");
        assert_eq!(truncate_chars_str("", usize::MAX), "");
        assert_eq!(truncate_chars("", 0), "");

        assert_eq!(truncate_chars_str("hello", 0), "");
        assert_eq!(truncate_chars_str("hello", 3), "hel");
        assert_eq!(truncate_chars_str("hello", 5), "hello");
        assert_eq!(truncate_chars_str("hello", 6), "hello");
        assert_eq!(truncate_chars_str("hello", usize::MAX), "hello");

        // 2-byte, 3-byte, and 4-byte UTF-8 scalar values
        assert_eq!(truncate_chars_str("éñü", 2), "éñ");
        assert_eq!(truncate_chars("你好世界!", 2), "你好");
        assert_eq!(truncate_chars("a🦀b🚀", 2), "a🦀");
        assert_eq!(truncate_chars("a🦀b🚀", 3), "a🦀b");
        assert_eq!(truncate_chars("a🦀b🚀", 4), "a🦀b🚀");

        // Combining acute accent is a separate Unicode scalar value from 'e'
        let decomposed = "e\u{0301}x";
        assert_eq!(truncate_chars_str(decomposed, 1), "e");
        assert_eq!(truncate_chars_str(decomposed, 2), "e\u{0301}");
        assert_eq!(truncate_chars(decomposed, 3), decomposed);
    }
}
