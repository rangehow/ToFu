//! Shared byte-level helpers for first-party crates.
//!
//! This leaf exists so exact-copy utilities live in one audited place
//! instead of being reimplemented per crate: the SHA-256 hex digest used
//! for stable identifiers/cache keys, and the ZIP record signatures plus
//! little-endian readers shared by the deterministic ZIP writer and the
//! streaming ZIP64 reader. It depends only on `sha2`/`hex` from the
//! workspace — never on another `tofu-*` crate.

pub mod civil;
pub mod command_id;
pub mod fs_safe;
pub mod http1;
mod legacy_md5;
pub mod path_norm;
pub mod redact;
pub use fs_safe::{
    create_unique_temp_file, is_nofollow_non_regular_error, is_nofollow_symlink_error,
    open_regular_nofollow, open_regular_nofollow_with_meta, parent_dir_or_dot,
    read_open_regular_bounded, read_regular_nofollow_bounded,
    read_regular_nofollow_bounded_with_file, read_regular_nofollow_to_string_bounded,
    stage_file_atomic, sync_parent_dir, write_file_atomic, write_file_atomic_before_publish,
    write_file_atomic_private, write_file_atomic_with_mode, write_file_atomic_with_options,
    AtomicWriteOptions, StagedAtomicWrite,
};
pub use legacy_md5::{md5_digest, md5_hex};

use std::io::{self, Read};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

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

/// Stream `reader` through SHA-256 without buffering the full payload in memory,
/// returning `(lowercase_hex_digest, byte_count)`.
pub fn sha256_reader<R: Read>(reader: &mut R) -> io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Stream a file at `path` through SHA-256, returning `(lowercase_hex_digest, byte_count)`.
pub fn sha256_file_with_len(path: &Path) -> io::Result<(String, u64)> {
    let mut file = std::fs::File::open(path)?;
    sha256_reader(&mut file)
}

/// Stream a file at `path` through SHA-256, returning its lowercase hex digest.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_file_with_len(path).map(|(digest, _)| digest)
}

/// Decode one ASCII hexadecimal nibble (`0-9`, `a-f`, `A-F`).
pub const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode an even-length ASCII hexadecimal string into raw bytes, strictly
/// rejecting non-hex characters (including `+` and whitespace).
pub fn decode_hex(raw: &str) -> Option<Vec<u8>> {
    let bytes = raw.as_bytes();
    #[allow(clippy::manual_is_multiple_of)]
    if bytes.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_val(pair[0])?;
        let lo = hex_val(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

/// Decode an exact `2 * N`-character ASCII hexadecimal string into `[u8; N]`,
/// strictly rejecting non-hex characters (including `+` and whitespace).
pub fn decode_hex_exact<const N: usize>(raw: &str) -> Option<[u8; N]> {
    let bytes = raw.as_bytes();
    if bytes.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (slot, pair) in out.iter_mut().zip(bytes.chunks_exact(2)) {
        let hi = hex_val(pair[0])?;
        let lo = hex_val(pair[1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

/// Strip a trailing ASCII `.exe` suffix (case-insensitive) without slicing
/// inside a multi-byte UTF-8 character.
pub fn strip_exe_suffix(name: &str) -> &str {
    let bytes = name.as_bytes();
    if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        &name[..name.len() - 4]
    } else {
        name
    }
}

/// Current Unix epoch time in milliseconds (`u64`), saturating to `0` before epoch.
pub fn now_unix_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Current Unix epoch time in milliseconds (`i64`), saturating to `0` before epoch.
pub fn now_unix_ms_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Format an unsigned integer with ASCII thousands separators (`1234567` -> `"1,234,567"`).
pub fn format_commas_u64(n: u64) -> String {
    let digits = n.to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, &byte) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(byte as char);
    }
    out
}

/// Format a `usize` with ASCII thousands separators.
pub fn format_commas_usize(n: usize) -> String {
    format_commas_u64(n as u64)
}

/// Format a signed `i64` with ASCII thousands separators (safe for `i64::MIN`).
pub fn format_commas_i64(n: i64) -> String {
    if n < 0 {
        format!("-{}", format_commas_u64(n.unsigned_abs()))
    } else {
        format_commas_u64(n as u64)
    }
}

/// CPython banker's rounding (`round(value, ndigits)` using half-to-even).
pub fn py_round(value: f64, ndigits: i32) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let factor = 10_f64.powi(ndigits);
    if !factor.is_finite() || factor == 0.0 {
        return value;
    }
    let scaled = value * factor;
    if !scaled.is_finite() {
        return value;
    }
    let rounded = scaled.round_ties_even() / factor;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

/// Python `repr(s)` for a string (single-quoted unless containing `'` without `"`).
pub fn py_str_repr(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Pure-POSIX `posixpath.normpath` (preserves leading `//` per POSIX, collapses
/// `.` and `..`, returns `"."` for empty paths).
pub fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let initial_slashes = if path.starts_with('/') {
        if path.starts_with("//") && !path.starts_with("///") {
            2
        } else {
            1
        }
    } else {
        0
    };
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial_slashes == 0 && parts.is_empty()) || parts.last() == Some(&"..")
        {
            parts.push(comp);
        } else if !parts.is_empty() {
            parts.pop();
        }
    }
    let mut out = "/".repeat(initial_slashes);
    out.push_str(&parts.join("/"));
    if out.is_empty() {
        ".".to_owned()
    } else {
        out
    }
}

/// Expand ASCII `i`/`s`/`k` outside regex character classes to match Python's
/// full Unicode case-insensitive regex fold (`İ`/`ı`, `ſ`, `K`), wrapped in `(?i)`.
pub fn expand_icase_pattern(pat: &str) -> String {
    let mut out = String::with_capacity(pat.len() * 2);
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0;
    let mut in_class = false;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            out.push(ch);
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '[' && !in_class {
            in_class = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ']' && in_class {
            in_class = false;
            out.push(ch);
            i += 1;
            continue;
        }
        if !in_class {
            match ch {
                'i' | 'I' => out.push_str("[iI\u{0130}\u{0131}]"),
                's' | 'S' => out.push_str("[sS\u{017f}]"),
                'k' | 'K' => out.push_str("[kK\u{212a}]"),
                _ => out.push(ch),
            }
        } else {
            out.push(ch);
        }
        i += 1;
    }
    format!("(?i){out}")
}

/// Return the largest UTF-8 char boundary index `<= max_bytes` within `s`.
pub fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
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

/// Escape HTML special characters (`&`, `<`, `>`, `"`, `'`) for safe insertion
/// into both HTML text nodes and quoted attributes.
pub fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escape XML/HTML text characters (`&`, `<`, `>`) without escaping quotes.
pub fn html_escape_no_quote(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// RFC 3986 percent-encoding for a URL path segment or query component
/// (preserving unreserved ASCII bytes `A-Z`, `a-z`, `0-9`, `-`, `_`, `.`, `~`).
pub fn percent_encode_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Decode `%XX` sequences into raw bytes, preserving invalid `%` sequences verbatim.
pub fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Decode `%XX` sequences into UTF-8 (lossy on invalid byte sequences).
pub fn percent_decode_lossy(input: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(input)).into_owned()
}

/// Return `true` when `raw` matches a truthy boolean token (`1`, `true`, `yes`,
/// `on`, ASCII case-insensitive after trimming).
pub fn is_truthy_env_value(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Return `true` when environment variable `name` is set to a truthy boolean token
/// (`1`, `true`, `yes`, `on`, ASCII case-insensitive).
pub fn env_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|raw| is_truthy_env_value(&raw))
}

/// Return `true` when `path` resolves to an existing regular file with execute permission.
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "exe" | "cmd" | "bat" | "com"
                )
            })
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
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

    #[test]
    fn leaf_utilities_handle_boundaries_and_unicode() {
        assert_eq!(hex_val(b'0'), Some(0));
        assert_eq!(hex_val(b'9'), Some(9));
        assert_eq!(hex_val(b'a'), Some(10));
        assert_eq!(hex_val(b'F'), Some(15));
        assert_eq!(hex_val(b'g'), None);

        assert_eq!(format_commas_u64(0), "0");
        assert_eq!(format_commas_u64(999), "999");
        assert_eq!(format_commas_u64(1_000), "1,000");
        assert_eq!(format_commas_u64(1_234_567_890), "1,234,567,890");
        assert_eq!(format_commas_i64(-12_345), "-12,345");
        assert_eq!(format_commas_i64(i64::MIN), "-9,223,372,036,854,775,808");

        assert_eq!(py_round(2.5, 0), 2.0);
        assert_eq!(py_round(3.5, 0), 4.0);
        assert_eq!(py_round(1.235, 2), 1.24);
        assert!(py_round(f64::NAN, 2).is_nan());

        assert_eq!(py_str_repr("hello"), "'hello'");
        assert_eq!(py_str_repr("it's"), "\"it's\"");
        assert_eq!(py_str_repr("a\nb\x01"), "'a\\nb\\x01'");

        assert_eq!(posix_normpath(""), ".");
        assert_eq!(posix_normpath("/a/b/../c/./d"), "/a/c/d");
        assert_eq!(posix_normpath("//a/b/.."), "//a");
        assert_eq!(posix_normpath("///a/b"), "/a/b");
        assert_eq!(posix_normpath("../../a"), "../../a");

        assert_eq!(floor_char_boundary("你好🦀", 4), 3);
        assert_eq!(floor_char_boundary("你好🦀", 99), 10);
        assert_eq!(
            expand_icase_pattern("sk[i]"),
            "(?i)[sS\u{017f}][kK\u{212a}][i]"
        );

        let mut cursor = std::io::Cursor::new(b"abc".as_slice());
        assert_eq!(sha256_reader(&mut cursor).unwrap(), (sha256_hex(b"abc"), 3));
        assert!(now_unix_ms_u64() > 0);
        assert!(now_unix_ms_i64() > 0);

        assert_eq!(
            html_escape("<a href=\"x\" title='y'>&"),
            "&lt;a href=&quot;x&quot; title=&#x27;y&#x27;&gt;&amp;"
        );
        assert_eq!(html_escape_no_quote("<a>\"'&"), "&lt;a&gt;\"'&amp;");
        assert_eq!(percent_encode_component("a b/c~-._"), "a%20b%2Fc~-._");
        assert_eq!(percent_decode_lossy("a%20b%2Fc%ZZ%2"), "a b/c%ZZ%2");
        assert_eq!(percent_decode_lossy("%E4%BD%A0%E5%A5%BD"), "你好");
        assert!(!is_executable_file(Path::new(
            "/definitely/missing/path/xyz"
        )));
        assert_eq!(decode_hex("deadBEEF"), Some(vec![0xde, 0xad, 0xbe, 0xef]));
        assert_eq!(decode_hex("+0"), None);
        assert_eq!(decode_hex("abc"), None);
        assert_eq!(decode_hex_exact::<2>("0aFF"), Some([0x0a, 0xff]));
        assert_eq!(decode_hex_exact::<2>("+100"), None);
        assert_eq!(decode_hex_exact::<2>("0a"), None);
        assert!(is_truthy_env_value(" YES "));
        assert!(!is_truthy_env_value("false"));
        assert_eq!(strip_exe_suffix("tofu.EXE"), "tofu");
        assert_eq!(strip_exe_suffix("你好"), "你好");
        assert_eq!(strip_exe_suffix("你好.exe"), "你好");
        assert_eq!(strip_exe_suffix("🦀"), "🦀");
    }

    #[test]
    fn write_file_atomic_creates_and_replaces_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-bytes-util-atomic-{}-{}",
            std::process::id(),
            now_unix_ms_u64()
        ));
        let path = dir.join("nested").join("config.json");
        write_file_atomic_private(&path, b"first").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        write_file_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        let _ = std::fs::remove_dir_all(&dir);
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
