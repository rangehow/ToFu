//! Signed client-peer and principal headers for the trusted same-host front door.
//!
//! The Python auth gate trusts only the direct socket peer, never
//! `X-Forwarded-For`. A front door on loopback must therefore prove the real
//! client; [`signed_headers`] is the signer half of `lib/trusted_proxy.py`.
//! Once the front door also validates a credential through storage,
//! [`signed_principal_headers`] forwards the resolved [`AuthContext`] under a
//! domain-separated HMAC-SHA256 proof so Python can adopt it directly without
//! repeating `credential.validate`. The application accepts either claim only
//! when its direct peer is loopback, the timestamp is fresh, and the HMAC
//! matches; otherwise it fails closed.

use crate::auth::AuthContext;
use hmac::{Hmac, Mac};
use http::header::{HeaderName, HeaderValue};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

pub const PEER_HEADER: &str = "x-tofu-proxy-peer";
pub const TIMESTAMP_HEADER: &str = "x-tofu-proxy-peer-ts";
pub const PROOF_HEADER: &str = "x-tofu-proxy-peer-proof";

pub const PRINCIPAL_HEADER: &str = "x-tofu-proxy-principal";
pub const PRINCIPAL_TIMESTAMP_HEADER: &str = "x-tofu-proxy-principal-ts";
pub const PRINCIPAL_PROOF_HEADER: &str = "x-tofu-proxy-principal-proof";

type HmacSha256 = Hmac<Sha256>;

/// `hex(HMAC-SHA256(secret, "peer|timestamp"))`, byte-identical to Python's
/// `lib.trusted_proxy.sign`.
pub fn proof(secret: &str, peer: &str, timestamp: i64) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts a key of any length");
    mac.update(format!("{peer}|{timestamp}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Canonical compact UTF-8 JSON for one resolved principal.
///
/// Keys are emitted in lexicographical order with compact separators and sorted
/// `scopes`, byte-identical to Python's
/// `lib.trusted_proxy.canonical_principal_json`.
pub fn canonical_principal_json(context: &AuthContext) -> String {
    let mut map = serde_json::Map::new();
    map.insert(
        "account_user_id".to_string(),
        serde_json::Value::String(context.account_user_id.clone()),
    );
    map.insert(
        "key_id".to_string(),
        serde_json::Value::String(context.key_id.clone()),
    );
    map.insert(
        "name".to_string(),
        serde_json::Value::String(context.name.clone()),
    );
    map.insert(
        "owner_user_id".to_string(),
        match context.owner_user_id {
            Some(owner) => serde_json::Value::from(owner),
            None => serde_json::Value::Null,
        },
    );
    map.insert(
        "rate_limit_rpm".to_string(),
        serde_json::Value::from(context.rate_limit_rpm),
    );
    map.insert(
        "rate_limit_tpd".to_string(),
        serde_json::Value::from(context.rate_limit_tpd),
    );
    map.insert(
        "scopes".to_string(),
        serde_json::Value::Array(
            context
                .scopes
                .iter()
                .map(|scope| serde_json::Value::String(scope.clone()))
                .collect(),
        ),
    );
    map.insert(
        "tenant_id".to_string(),
        match &context.tenant_id {
            Some(tenant) => serde_json::Value::String(tenant.clone()),
            None => serde_json::Value::Null,
        },
    );
    map.insert(
        "via_open_mode".to_string(),
        serde_json::Value::Bool(context.via_open_mode),
    );
    serde_json::to_string(&serde_json::Value::Object(map))
        .expect("canonical AuthContext JSON is always serializable")
}

/// Unpadded URL-safe Base64 (RFC 4648 §5) of [`canonical_principal_json`].
///
/// Carrying the canonical JSON inside an ASCII base64url token keeps the header
/// immune to HTTP whitespace normalization, comma folding, and non-ASCII
/// display names.
pub fn encode_principal(context: &AuthContext) -> String {
    base64url_encode(canonical_principal_json(context).as_bytes())
}

/// `hex(HMAC-SHA256(secret, "principal|<encoded>|<timestamp>"))`,
/// byte-identical to Python's `lib.trusted_proxy.sign_principal`.
pub fn principal_proof(secret: &str, encoded_principal: &str, timestamp: i64) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts a key of any length");
    mac.update(format!("principal|{encoded_principal}|{timestamp}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Current Unix second used for the claim.
pub fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Whether a client-supplied header is a proxy peer or principal claim header
/// that the host must always strip before proxying.
pub fn is_claim_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        PEER_HEADER
            | TIMESTAMP_HEADER
            | PROOF_HEADER
            | PRINCIPAL_HEADER
            | PRINCIPAL_TIMESTAMP_HEADER
            | PRINCIPAL_PROOF_HEADER
    )
}

/// Headers a trusted front door adds for one proxied request's client peer.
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

/// Headers a trusted front door adds for a storage-validated request principal.
pub fn signed_principal_headers(
    secret: &str,
    context: &AuthContext,
    timestamp: i64,
) -> Vec<(HeaderName, HeaderValue)> {
    let encoded = encode_principal(context);
    let proof = principal_proof(secret, &encoded, timestamp);
    vec![
        (
            HeaderName::from_static(PRINCIPAL_HEADER),
            HeaderValue::from_str(&encoded)
                .expect("base64url encoded principal is a valid header value"),
        ),
        (
            HeaderName::from_static(PRINCIPAL_TIMESTAMP_HEADER),
            HeaderValue::from_str(&timestamp.to_string())
                .expect("an integer timestamp is a valid header value"),
        ),
        (
            HeaderName::from_static(PRINCIPAL_PROOF_HEADER),
            HeaderValue::from_str(&proof).expect("hex digest is a valid header value"),
        ),
    ]
}

fn base64url_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(ALPHABET[(b0 >> 2) as usize] as char);
        out.push(ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b2 & 0x3f) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn sample_context() -> AuthContext {
        AuthContext {
            key_id: "key-1".to_string(),
            name: "Owner Key".to_string(),
            scopes: BTreeSet::from(["usage".to_string(), "chat".to_string()]),
            rate_limit_rpm: 60,
            rate_limit_tpd: 10_000,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "acct-7".to_string(),
            tenant_id: Some("tenant-a".to_string()),
        }
        .validate()
        .unwrap()
    }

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

    #[test]
    fn claim_header_filter_covers_peer_and_principal_headers() {
        for name in [
            PEER_HEADER,
            TIMESTAMP_HEADER,
            PROOF_HEADER,
            PRINCIPAL_HEADER,
            PRINCIPAL_TIMESTAMP_HEADER,
            PRINCIPAL_PROOF_HEADER,
        ] {
            assert!(is_claim_header(&HeaderName::from_static(name)), "{name}");
        }
        assert!(!is_claim_header(&HeaderName::from_static("authorization")));
        assert!(!is_claim_header(&HeaderName::from_static("x-client")));
    }

    #[test]
    fn canonical_principal_json_has_sorted_keys_and_sorted_scopes() {
        let json = canonical_principal_json(&sample_context());
        assert_eq!(
            json,
            r#"{"account_user_id":"acct-7","key_id":"key-1","name":"Owner Key","owner_user_id":7,"rate_limit_rpm":60,"rate_limit_tpd":10000,"scopes":["chat","usage"],"tenant_id":"tenant-a","via_open_mode":false}"#
        );
    }

    #[test]
    fn signed_principal_headers_handle_unicode_names_and_domain_separation() {
        let mut unicode = sample_context();
        unicode.name = "测试密钥".to_string();
        unicode.tenant_id = None;
        let headers = signed_principal_headers("front-door-secret", &unicode, 1_800_000_000);
        assert_eq!(headers.len(), 3);
        assert_eq!(headers[0].0, PRINCIPAL_HEADER);
        assert_eq!(headers[1].0, PRINCIPAL_TIMESTAMP_HEADER);
        assert_eq!(headers[1].1, "1800000000");
        assert_eq!(headers[2].0, PRINCIPAL_PROOF_HEADER);
        let encoded = headers[0].1.to_str().unwrap();
        assert!(!encoded.contains('='));
        assert_eq!(
            headers[2].1.to_str().unwrap(),
            principal_proof("front-door-secret", encoded, 1_800_000_000)
        );
        // Domain separation: peer proof over the same payload differs.
        assert_ne!(
            principal_proof("front-door-secret", encoded, 1_800_000_000),
            proof("front-door-secret", encoded, 1_800_000_000)
        );
    }

    #[test]
    fn principal_vector_is_pinned_for_python_cross_language_parity() {
        let ctx = sample_context();
        let encoded = encode_principal(&ctx);
        assert_eq!(
            encoded,
            "eyJhY2NvdW50X3VzZXJfaWQiOiJhY2N0LTciLCJrZXlfaWQiOiJrZXktMSIsIm5hbWUiOiJPd25lciBLZXkiLCJvd25lcl91c2VyX2lkIjo3LCJyYXRlX2xpbWl0X3JwbSI6NjAsInJhdGVfbGltaXRfdHBkIjoxMDAwMCwic2NvcGVzIjpbImNoYXQiLCJ1c2FnZSJdLCJ0ZW5hbnRfaWQiOiJ0ZW5hbnQtYSIsInZpYV9vcGVuX21vZGUiOmZhbHNlfQ"
        );
        let headers = signed_principal_headers("front-door-secret", &ctx, 1_800_000_000);
        assert_eq!(headers[0].1.to_str().unwrap(), encoded);
        assert_eq!(headers[1].1.to_str().unwrap(), "1800000000");
        assert_eq!(
            headers[2].1.to_str().unwrap(),
            "73db2050b23d5fe6cce2ff20d9ae9b49a157efef104002b88a4d087712d3e123"
        );

        let unicode = AuthContext {
            key_id: "key-zh".to_string(),
            name: "测试密钥".to_string(),
            scopes: BTreeSet::from(["admin".to_string()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap();
        let unicode_headers =
            signed_principal_headers("front-door-secret", &unicode, 1_800_000_000);
        assert_eq!(
            unicode_headers[0].1.to_str().unwrap(),
            "eyJhY2NvdW50X3VzZXJfaWQiOiIiLCJrZXlfaWQiOiJrZXktemgiLCJuYW1lIjoi5rWL6K-V5a-G6ZKlIiwib3duZXJfdXNlcl9pZCI6MSwicmF0ZV9saW1pdF9ycG0iOjAsInJhdGVfbGltaXRfdHBkIjowLCJzY29wZXMiOlsiYWRtaW4iXSwidGVuYW50X2lkIjpudWxsLCJ2aWFfb3Blbl9tb2RlIjpmYWxzZX0"
        );
        assert_eq!(unicode_headers[1].1.to_str().unwrap(), "1800000000");
        assert_eq!(
            unicode_headers[2].1.to_str().unwrap(),
            "4a5fdf694d0a9c406fcfbf308a3374fe03c2f69615f152df0b8bba9a80189b23"
        );
    }
}
