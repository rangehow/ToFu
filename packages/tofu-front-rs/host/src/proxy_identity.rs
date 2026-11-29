//! Signed client-peer headers for the trusted same-host front door.
//!
//! The Python auth gate trusts only the direct socket peer, never
//! `X-Forwarded-For`. A front door on loopback must therefore prove the real
//! client; [`signed_headers`] is the signer half of `lib/trusted_proxy.py`.
//! The application accepts the claim only when its direct peer is loopback,
//! the timestamp is fresh, and the HMAC matches; otherwise it fails closed.

use hmac::{Hmac, Mac};
use http::header::{HeaderName, HeaderValue};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

pub const PEER_HEADER: &str = "x-tofu-proxy-peer";
pub const TIMESTAMP_HEADER: &str = "x-tofu-proxy-peer-ts";
pub const PROOF_HEADER: &str = "x-tofu-proxy-peer-proof";

type HmacSha256 = Hmac<Sha256>;

/// `hex(HMAC-SHA256(secret, "peer|timestamp"))`, byte-identical to Python's
/// `lib.trusted_proxy.sign`.
pub fn proof(secret: &str, peer: &str, timestamp: i64) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts a key of any length");
    mac.update(format!("{peer}|{timestamp}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Current Unix second used for the claim.
pub fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Whether a client-supplied header is one the host must overwrite.
pub fn is_claim_header(name: &HeaderName) -> bool {
    matches!(name.as_str(), PEER_HEADER | TIMESTAMP_HEADER | PROOF_HEADER)
}

/// Headers a trusted front door adds for one proxied request.
pub fn signed_headers(secret: &str, peer: &str, timestamp: i64) -> Vec<(HeaderName, HeaderValue)> {
    vec![
        (
            HeaderName::from_static(PEER_HEADER),
            HeaderValue::from_str(peer).expect("socket peer is a valid header value"),
        ),
        (
            HeaderName::from_static(TIMESTAMP_HEADER),
            HeaderValue::from_str(&timestamp.to_string())
                .expect("an integer timestamp is a valid header value"),
        ),
        (
            HeaderName::from_static(PROOF_HEADER),
            HeaderValue::from_str(&proof(secret, peer, timestamp))
                .expect("hex digest is a valid header value"),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proof_matches_the_python_vector() {
        assert_eq!(
            proof("front-door-secret", "203.0.113.9", 1_800_000_000),
            "bfaa67977d4d20ee2a0364e5deb87f33c3faa54d04484538b7448d09edb8957d"
        );
    }

    #[test]
    fn headers_name_the_claim_and_its_proof() {
        let headers = signed_headers("secret", "2001:db8::1", 42);
        assert_eq!(headers.len(), 3);
        assert_eq!(headers[0].0, "x-tofu-proxy-peer");
        assert_eq!(headers[0].1, "2001:db8::1");
        assert_eq!(headers[1].0, "x-tofu-proxy-peer-ts");
        assert_eq!(headers[1].1, "42");
        assert_eq!(headers[2].0, "x-tofu-proxy-peer-proof");
        assert_eq!(headers[2].1, proof("secret", "2001:db8::1", 42));
    }
}
