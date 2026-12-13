//! Lazy historical Turn-image validation and owner-scope hashing, ported from
//! `packages/tofu-conversation-sync/src`.
//!
//! The storage sidecar returns one owner/revision-fenced encoded payload. This
//! module enforces the byte budget, verifies base64, sniffs the real image MIME,
//! and computes the BLAKE2s-96 personalized owner cache scope before an HTTP
//! adapter may expose bytes to a browser.

use base64::Engine;
use sha2::{Digest, Sha256};

pub const MAX_TURN_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_TURN_IMAGE_ENCODED_CHARS: usize = MAX_TURN_IMAGE_BYTES.div_ceil(3) * 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnImageError {
    EmptyPayload,
    EncodedTooLarge,
    CorruptBase64,
    ByteBudget,
    UnsupportedFormat,
}

impl TurnImageError {
    pub fn message(self) -> &'static str {
        match self {
            Self::EmptyPayload => "Stored Turn image payload must be non-empty base64",
            Self::EncodedTooLarge | Self::ByteBudget => "Stored Turn image exceeds its byte budget",
            Self::CorruptBase64 => "Stored Turn image base64 is corrupt",
            Self::UnsupportedFormat => "Stored Turn image has an unsupported binary format",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedTurnImage {
    pub content: Vec<u8>,
    pub media_type: &'static str,
    pub digest: String,
}

/// Return the true image MIME from magic bytes, or `None`.
pub fn sniff_image_mime(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG") {
        return Some("image/png");
    }
    if head.starts_with(b"\xff\xd8") {
        return Some("image/jpeg");
    }
    if head.starts_with(b"GIF8") {
        return Some("image/gif");
    }
    // WebP is a RIFF container. A bare RIFF prefix also identifies WAV/AVI,
    // so both the container and form-type signatures are mandatory.
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

pub fn decode_stored_turn_image(value: &str) -> Result<DecodedTurnImage, TurnImageError> {
    if value.is_empty() {
        return Err(TurnImageError::EmptyPayload);
    }
    if value.chars().count() > MAX_TURN_IMAGE_ENCODED_CHARS {
        return Err(TurnImageError::EncodedTooLarge);
    }
    let content = base64::engine::general_purpose::STANDARD
        .decode(value)
        .map_err(|_| TurnImageError::CorruptBase64)?;
    if content.is_empty() || content.len() > MAX_TURN_IMAGE_BYTES {
        return Err(TurnImageError::ByteBudget);
    }
    let media_type = sniff_image_mime(&content).ok_or(TurnImageError::UnsupportedFormat)?;
    let digest = format!("{:x}", Sha256::digest(&content));
    Ok(DecodedTurnImage {
        content,
        media_type,
        digest,
    })
}

/// Pure-Rust RFC 7693 BLAKE2s with configurable digest length (1..=32) and
/// 8-byte personalization. Zero external crates, `#![forbid(unsafe_code)]`.
fn blake2s_personalized(input: &[u8], out_len: usize, person: &[u8]) -> Vec<u8> {
    const IV: [u32; 8] = [
        0x6A09_E667,
        0xBB67_AE85,
        0x3C6E_F372,
        0xA54F_F53A,
        0x510E_527F,
        0x9B05_688C,
        0x1F83_D9AB,
        0x5BE0_CD19,
    ];
    const SIGMA: [[usize; 16]; 10] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
        [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
        [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
        [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
        [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
        [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
        [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
        [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
        [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
    ];

    let mut param = [0u8; 32];
    param[0] = out_len as u8;
    param[1] = 0; // key length
    param[2] = 1; // fanout
    param[3] = 1; // depth
    let plen = person.len().min(8);
    param[24..24 + plen].copy_from_slice(&person[..plen]);

    let mut h = IV;
    for i in 0..8 {
        let p = u32::from_le_bytes([
            param[4 * i],
            param[4 * i + 1],
            param[4 * i + 2],
            param[4 * i + 3],
        ]);
        h[i] ^= p;
    }

    let compress = |h: &mut [u32; 8], block: &[u8; 64], t: u64, last: bool| {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        let mut v = [0u32; 16];
        v[..8].copy_from_slice(h);
        v[8..].copy_from_slice(&IV);
        v[12] ^= t as u32;
        v[13] ^= (t >> 32) as u32;
        if last {
            v[14] = !v[14];
        }
        #[inline]
        fn g(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
            v[d] = (v[d] ^ v[a]).rotate_right(16);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(12);
            v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
            v[d] = (v[d] ^ v[a]).rotate_right(8);
            v[c] = v[c].wrapping_add(v[d]);
            v[b] = (v[b] ^ v[c]).rotate_right(7);
        }
        for s in &SIGMA {
            g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
            g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
            g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
            g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
            g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
            g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
            g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
            g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
        }
        for i in 0..8 {
            h[i] ^= v[i] ^ v[i + 8];
        }
    };

    if input.is_empty() {
        let block = [0u8; 64];
        compress(&mut h, &block, 0, true);
    } else {
        let mut offset = 0usize;
        let mut t = 0u64;
        while input.len() - offset > 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[offset..offset + 64]);
            t += 64;
            compress(&mut h, &block, t, false);
            offset += 64;
        }
        let rem = input.len() - offset;
        let mut block = [0u8; 64];
        block[..rem].copy_from_slice(&input[offset..]);
        t += rem as u64;
        compress(&mut h, &block, t, true);
    }

    let mut out = Vec::with_capacity(32);
    for word in h {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.truncate(out_len);
    out
}

/// Partition private browser caches without making scope a credential.
/// Matches `hashlib.blake2s(digest_size=12, person=b"tofuimg")` over
/// `f"{user_id}\0{conversation_id}"`.
pub fn turn_image_owner_scope(user_id: i64, conversation_id: &str) -> Result<String, String> {
    if user_id < 1 || conversation_id.is_empty() {
        return Err("Invalid Turn image owner scope".to_owned());
    }
    let mut material = Vec::with_capacity(32 + conversation_id.len());
    material.extend_from_slice(user_id.to_string().as_bytes());
    material.push(0);
    material.extend_from_slice(conversation_id.as_bytes());
    let digest = blake2s_personalized(&material, 12, b"tofuimg");
    let mut hex = String::with_capacity(24);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    Ok(hex)
}

/// Validate request parameters for a lazy historical turn image read.
pub fn validate_turn_image_request(
    conversation_id: &str,
    turn_id: &str,
    user_id: i64,
    projection_revision: i64,
    image_index: i64,
    max_turn_images: i64,
) -> Result<(), String> {
    if conversation_id.is_empty()
        || conversation_id.chars().count() > 256
        || turn_id.is_empty()
        || turn_id.chars().count() > 128
        || user_id < 1
        || projection_revision < 1
        || image_index < 0
        || image_index >= max_turn_images
    {
        return Err("Invalid conversation Turn image request".to_owned());
    }
    Ok(())
}

/// Validate raw JSON-encoded request parameters (including type and i64-range checks).
pub fn validate_turn_image_request_value(
    conversation_id: &serde_json::Value,
    turn_id: &serde_json::Value,
    user_id: &serde_json::Value,
    projection_revision: &serde_json::Value,
    image_index: &serde_json::Value,
    max_turn_images: i64,
) -> Result<(), String> {
    let err = || "Invalid conversation Turn image request".to_owned();
    let exact_i64 = |v: &serde_json::Value| -> Option<i64> {
        match v {
            serde_json::Value::Number(n) if !n.is_f64() => n.as_i64(),
            _ => None,
        }
    };
    let cid = conversation_id.as_str().ok_or_else(err)?;
    let tid = turn_id.as_str().ok_or_else(err)?;
    let uid = exact_i64(user_id).ok_or_else(err)?;
    let rev = exact_i64(projection_revision).ok_or_else(err)?;
    let idx = exact_i64(image_index).ok_or_else(err)?;
    validate_turn_image_request(cid, tid, uid, rev, idx, max_turn_images)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;

    fn encoded(bytes: &[u8]) -> String {
        STANDARD.encode(bytes)
    }

    #[test]
    fn every_supported_magic_sniffs_the_true_type() {
        let png = b"\x89PNG\r\n\x1a\npayload";
        let jpeg = b"\xff\xd8\xff\xe0payload";
        let gif = b"GIF89apayload";
        let mut webp = b"RIFF\x10\x00\x00\x00WEBPpayload".to_vec();
        assert_eq!(sniff_image_mime(png), Some("image/png"));
        assert_eq!(sniff_image_mime(jpeg), Some("image/jpeg"));
        assert_eq!(sniff_image_mime(gif), Some("image/gif"));
        assert_eq!(sniff_image_mime(&webp), Some("image/webp"));
        webp[8..12].copy_from_slice(b"WAVE");
        assert_eq!(sniff_image_mime(&webp), None);
        assert_eq!(sniff_image_mime(b"plain text"), None);
    }

    #[test]
    fn decoding_reports_the_decoded_digest_and_media_type() {
        let raw = b"\x89PNG\r\n\x1a\npayload";
        let decoded = decode_stored_turn_image(&encoded(raw)).unwrap();
        assert_eq!(decoded.content, raw);
        assert_eq!(decoded.media_type, "image/png");
        assert_eq!(decoded.digest, format!("{:x}", Sha256::digest(raw)));
    }

    #[test]
    fn corrupt_or_unbounded_payloads_fail_closed() {
        assert_eq!(
            decode_stored_turn_image(""),
            Err(TurnImageError::EmptyPayload)
        );
        assert_eq!(
            decode_stored_turn_image("not base64!"),
            Err(TurnImageError::CorruptBase64)
        );
        assert_eq!(
            decode_stored_turn_image(&encoded(b"plain text, not an image")),
            Err(TurnImageError::UnsupportedFormat)
        );
        let oversized = "A".repeat(MAX_TURN_IMAGE_ENCODED_CHARS + 1);
        assert_eq!(
            decode_stored_turn_image(&oversized),
            Err(TurnImageError::EncodedTooLarge)
        );
    }

    #[test]
    fn decoded_bytes_over_the_budget_are_refused() {
        let mut raw = vec![0u8; MAX_TURN_IMAGE_BYTES + 1];
        raw[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert_eq!(
            decode_stored_turn_image(&encoded(&raw)),
            Err(TurnImageError::ByteBudget)
        );
    }

    #[test]
    fn owner_scope_matches_python_blake2s_golden_vectors() {
        assert_eq!(
            turn_image_owner_scope(1, "conv-1").unwrap(),
            "522fa7558dd7a0475b345859"
        );
        assert_eq!(
            turn_image_owner_scope(7, "conv").unwrap(),
            "1036b372ac269774a405c9b8"
        );
        let long_cn = format!("中文会话-{}", "x".repeat(80));
        assert_eq!(
            turn_image_owner_scope(42, &long_cn).unwrap(),
            "f4995c5b1a3fff0a1e90cd6a"
        );
        let long_a = "a".repeat(256);
        assert_eq!(
            turn_image_owner_scope(999_999, &long_a).unwrap(),
            "b1e4e11572807dc6f45ae9ef"
        );
        assert_eq!(
            turn_image_owner_scope(0, "conv"),
            Err("Invalid Turn image owner scope".to_owned())
        );
        assert_eq!(
            turn_image_owner_scope(-5, "conv"),
            Err("Invalid Turn image owner scope".to_owned())
        );
        assert_eq!(
            turn_image_owner_scope(1, ""),
            Err("Invalid Turn image owner scope".to_owned())
        );
    }

    #[test]
    fn validate_turn_image_request_value_rejects_bad_types_and_bounds() {
        use serde_json::json;
        let expected_err = Err("Invalid conversation Turn image request".to_owned());

        // Exact inclusive boundaries succeed.
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c1"),
                &json!("t1"),
                &json!(1),
                &json!(1),
                &json!(0),
                8,
            ),
            Ok(())
        );
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c".repeat(256)),
                &json!("t".repeat(128)),
                &json!(i64::MAX),
                &json!(i64::MAX),
                &json!(7),
                8,
            ),
            Ok(())
        );

        // Wrong JSON types: bool, float, integer > i64::MAX, non-string ids.
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c1"),
                &json!("t1"),
                &json!(true),
                &json!(1),
                &json!(0),
                8,
            ),
            expected_err
        );
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c1"),
                &json!("t1"),
                &json!(1),
                &json!(1.0),
                &json!(0),
                8,
            ),
            expected_err
        );
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c1"),
                &json!("t1"),
                &json!(1),
                &json!(9_223_372_036_854_775_808_u64),
                &json!(0),
                8,
            ),
            expected_err
        );
        assert_eq!(
            validate_turn_image_request_value(
                &json!(123),
                &json!("t1"),
                &json!(1),
                &json!(1),
                &json!(0),
                8,
            ),
            expected_err
        );
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c1"),
                &json!(null),
                &json!(1),
                &json!(1),
                &json!(0),
                8,
            ),
            expected_err
        );

        // Out-of-range bounds on every field.
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c1"),
                &json!("t1"),
                &json!(1),
                &json!(1),
                &json!(8),
                8,
            ),
            expected_err
        );
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c1"),
                &json!("t1"),
                &json!(1),
                &json!(1),
                &json!(-1),
                8,
            ),
            expected_err
        );
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c1"),
                &json!("t1"),
                &json!(0),
                &json!(1),
                &json!(0),
                8,
            ),
            expected_err
        );
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c1"),
                &json!("t1"),
                &json!(1),
                &json!(0),
                &json!(0),
                8,
            ),
            expected_err
        );
        assert_eq!(
            validate_turn_image_request_value(
                &json!(""),
                &json!("t1"),
                &json!(1),
                &json!(1),
                &json!(0),
                8,
            ),
            expected_err
        );
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c".repeat(257)),
                &json!("t1"),
                &json!(1),
                &json!(1),
                &json!(0),
                8,
            ),
            expected_err
        );
        assert_eq!(
            validate_turn_image_request_value(
                &json!("c1"),
                &json!("t".repeat(129)),
                &json!(1),
                &json!(1),
                &json!(0),
                8,
            ),
            expected_err
        );
    }
}
