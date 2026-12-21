//! Shared byte-level helpers for first-party crates.
//!
//! This leaf exists so exact-copy utilities live in one audited place
//! instead of being reimplemented per crate: the SHA-256 hex digest used
//! for stable identifiers/cache keys, and the ZIP record signatures plus
//! little-endian readers shared by the deterministic ZIP writer and the
//! streaming ZIP64 reader. It depends only on `sha2`/`hex` from the
//! workspace — never on another `tofu-*` crate.

pub mod command_id;
mod legacy_md5;
pub mod redact;
pub use legacy_md5::{md5_digest, md5_hex};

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

/// Truncate `s` to at most `max_chars` Unicode scalar values, returning `(text, was_truncated)`.
pub fn truncate_chars_with_flag(s: &str, max_chars: usize) -> (String, bool) {
    let prefix = truncate_chars_str(s, max_chars);
    (prefix.to_owned(), prefix.len() < s.len())
}

/// Truncate `s` to at most `max_bytes` UTF-8 bytes on a char boundary without allocating.
pub fn truncate_utf8_prefix_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Truncate `s` to at most `max_bytes` UTF-8 bytes on a char boundary into an owned `String`.
pub fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> String {
    truncate_utf8_prefix_str(s, max_bytes).to_owned()
}

/// Truncate `s` to at most `max_bytes` UTF-8 bytes, returning `(text, was_truncated)`.
pub fn truncate_utf8_with_flag(s: &str, max_bytes: usize) -> (String, bool) {
    let prefix = truncate_utf8_prefix_str(s, max_bytes);
    (prefix.to_owned(), prefix.len() < s.len())
}

/// Keep the trailing UTF-8 slice of `s` within `max_bytes` on a char boundary without allocating.
pub fn truncate_utf8_tail_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Keep the trailing UTF-8 slice of `s` within `max_bytes` into an owned `String`.
pub fn truncate_utf8_tail(s: &str, max_bytes: usize) -> String {
    truncate_utf8_tail_str(s, max_bytes).to_owned()
}

/// Strip trailing `/` and `\` project path separators without allocating.
pub fn normalize_project_path_str(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
}

/// Strip trailing `/` and `\` project path separators into an owned `String`.
pub fn normalize_project_path(path: &str) -> String {
    normalize_project_path_str(path).to_owned()
}

/// Constant-time byte-slice comparison (timing-safe for tokens, HMACs, CSRF
/// state, and digests; avoids early exit on both content and length mismatch).
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    let max_len = left.len().max(right.len());
    for i in 0..max_len {
        let a = left.get(i).copied().unwrap_or(0);
        let b = right.get(i).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    std::hint::black_box(diff) == 0
}

/// Format an `f64` matching CPython's `repr(float)` / `json.dumps` rules:
/// shortest round-trip decimal digits, fixed notation for decimal exponents in
/// `[-4, 16)`, and scientific `d[.ddd]e±XX` (two-digit zero-padded exponent)
/// outside that range. Non-finite values yield `"nan"`, `"inf"`, or `"-inf"`.
pub fn python_float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_positive() {
            "inf"
        } else {
            "-inf"
        }
        .to_owned();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .to_owned();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let sci = format!("{:e}", value.abs());
    let (mantissa, exp_str) = sci
        .split_once('e')
        .expect("{:e} always carries an exponent");
    let exponent: i32 = exp_str.parse().expect("{:e} exponent is an integer");
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    if (-4..16).contains(&exponent) {
        let point = exponent + 1;
        let body = if point <= 0 {
            format!("0.{}{digits}", "0".repeat((-point) as usize))
        } else if (point as usize) >= digits.len() {
            format!("{digits}{}.0", "0".repeat((point as usize) - digits.len()))
        } else {
            format!(
                "{}.{}",
                &digits[..point as usize],
                &digits[point as usize..]
            )
        };
        format!("{sign}{body}")
    } else {
        let mantissa_out = if digits.len() > 1 {
            format!("{}.{}", &digits[..1], &digits[1..])
        } else {
            digits
        };
        let exp_sign = if exponent < 0 { '-' } else { '+' };
        format!("{sign}{mantissa_out}e{exp_sign}{:02}", exponent.abs())
    }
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

        assert_eq!(truncate_utf8_prefix_str("你好🦀", 4), "你");
        assert_eq!(truncate_utf8_prefix_str("你好🦀", 6), "你好");
        assert_eq!(truncate_utf8_tail_str("你好🦀", 4), "🦀");
        assert_eq!(truncate_utf8_tail_str("你好🦀", 6), "🦀");
        assert_eq!(truncate_chars_with_flag("你好🦀", 2), ("你好".into(), true));
        assert_eq!(truncate_utf8_with_flag("abc", 3), ("abc".into(), false));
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

    #[test]
    fn constant_time_eq_distinguishes_length_and_single_bit_differences() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"secret-token-123", b"secret-token-123"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"abcd", b"abc"));

        let base = b"0123456789abcdef";
        for pos in 0..base.len() {
            for bit in 0..8 {
                let mut mutated = *base;
                mutated[pos] ^= 1 << bit;
                assert!(
                    !constant_time_eq(base, &mutated),
                    "bit flip at byte {pos} bit {bit} must not compare equal"
                );
            }
        }
    }

    #[test]
    fn python_float_repr_matches_cpython_boundary_cases() {
        assert_eq!(python_float_repr(0.0), "0.0");
        assert_eq!(python_float_repr(-0.0), "-0.0");
        assert_eq!(python_float_repr(1.0), "1.0");
        assert_eq!(python_float_repr(-42.0), "-42.0");
        assert_eq!(python_float_repr(0.1), "0.1");
        assert_eq!(python_float_repr(0.0001), "0.0001");
        assert_eq!(python_float_repr(1e-5), "1e-05");
        assert_eq!(python_float_repr(-1.25e-5), "-1.25e-05");
        assert_eq!(python_float_repr(1e15), "1000000000000000.0");
        assert_eq!(python_float_repr(1e16), "1e+16");
        assert_eq!(python_float_repr(-1.5e20), "-1.5e+20");
        assert_eq!(python_float_repr(f64::NAN), "nan");
        assert_eq!(python_float_repr(f64::INFINITY), "inf");
        assert_eq!(python_float_repr(f64::NEG_INFINITY), "-inf");
    }

    #[test]
    fn normalize_project_path_strips_trailing_slashes_and_backslashes() {
        assert_eq!(normalize_project_path_str(""), "");
        assert_eq!(normalize_project_path(""), "");
        assert_eq!(normalize_project_path_str("/"), "");
        assert_eq!(normalize_project_path_str("/a/b/c///"), "/a/b/c");
        assert_eq!(normalize_project_path(r"C:\repo\proj\\\"), r"C:\repo\proj");
        assert_eq!(normalize_project_path("/a/b/\\"), "/a/b");
    }
}

#[cfg(test)]
mod legacy_digest_tests {
    #[test]
    fn md5_padding_boundaries_and_binary_data_match_existing_identifiers() {
        let bytes: Vec<_> = (0..=255u8).cycle().take(4097).collect();
        for (n, expected) in [
            (0, "d41d8cd98f00b204e9800998ecf8427e"),
            (55, "6912ee65fff2d9f9ce2508cddf8bcda0"),
            (56, "51fdd1acda72405dfdfa03fcb85896d7"),
            (63, "48a6295221902e8e0938f773a7185e72"),
            (64, "b2d3f56bc197fd985d5965079b5e7148"),
            (65, "8bd7053801c768420faf816fadba971c"),
            (119, "1c772251899a7ff007400b888d6b2042"),
            (120, "b7ba1efc6022e9ed272f00b8831e26e6"),
            (4097, "70410aad262cd11e63ae854804c8024b"),
        ] {
            assert_eq!(super::md5_hex(&bytes[..n]), expected, "length {n}");
        }
    }
}
