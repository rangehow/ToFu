//! Lazy historical Turn-image validation, ported from
//! `lib/conversation_sync/turn_images.py`.
//!
//! The storage sidecar returns one owner/revision-fenced encoded payload. This
//! module enforces the byte budget, verifies base64 and sniffs the real image
//! MIME before an HTTP adapter may expose bytes to a browser.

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
}
