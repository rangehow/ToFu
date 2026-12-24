//! Only public verification keys belong in commercial builds. A production
//! binary must never turn into an unrestricted source build by editing its env.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use sha2::{Digest, Sha256};

const EMBEDDED: Option<&str> = option_env!("TOFU_DISTRIBUTION_PUBLIC_KEYS");

const fn valid_keys(keys: &str) -> bool {
    // Ed25519 public keys use 32 bytes encoded as unpadded base64url.
    let bytes = keys.as_bytes();
    let mut i = 0;
    let mut width = 0;
    while i < bytes.len() {
        let ch = bytes[i];
        if ch == b',' {
            if width != 43 {
                return false;
            }
            width = 0;
        } else {
            if !(ch.is_ascii_alphanumeric() || ch == b'-' || ch == b'_') {
                return false;
            }
            // At 256 bits, the final sextet has two unused bits that must be zero.
            if width == 42
                && !matches!(
                    ch,
                    b'A' | b'E'
                        | b'I'
                        | b'M'
                        | b'Q'
                        | b'U'
                        | b'Y'
                        | b'c'
                        | b'g'
                        | b'k'
                        | b'o'
                        | b's'
                        | b'w'
                        | b'0'
                        | b'4'
                        | b'8'
                )
            {
                return false;
            }
            width += 1;
        }
        i += 1;
    }
    width == 43
}

const _: () = if let Some(keys) = EMBEDDED {
    assert!(valid_keys(keys), "TOFU_DISTRIBUTION_PUBLIC_KEYS must contain comma-separated unpadded base64url Ed25519 keys");
};

fn resolve(embedded: Option<&str>, configured: Option<&str>) -> Vec<String> {
    embedded
        .or(configured)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
        .collect()
}

// The identifier describes the whole verification set. Never report local
// public_keys.json as a commercial build pin, even when its contents match.
pub(super) fn fingerprint(keys: &[String]) -> Option<String> {
    let mut decoded = std::collections::BTreeSet::<[u8; 32]>::new();
    for key in keys {
        let bytes = URL_SAFE_NO_PAD.decode(key).ok()?;
        decoded.insert(bytes.try_into().ok()?);
    }
    if decoded.is_empty() {
        return None;
    }
    let mut digest = Sha256::new();
    for key in decoded {
        digest.update(key);
    }
    Some(format!("{:x}", digest.finalize()))
}

pub(super) fn verification(keys: &[String]) -> String {
    verification_for(keys, EMBEDDED)
}

fn verification_for(keys: &[String], embedded: Option<&str>) -> String {
    if keys.is_empty() {
        return "unrestricted".into();
    }
    let Some(digest) = fingerprint(keys) else {
        return "invalid".into();
    };
    let source = if embedded.is_some() && keys == resolve(embedded, None) {
        "embedded"
    } else {
        "runtime"
    };
    format!("{source}/{digest}")
}

pub(super) fn public_keys() -> Vec<String> {
    resolve(
        EMBEDDED,
        std::env::var("TOFU_LICENSE_PUBLIC_KEYS").ok().as_deref(),
    )
}

pub(super) fn embedded_public_keys() -> Vec<String> {
    resolve(EMBEDDED, None)
}

pub(super) const fn is_embedded_commercial() -> bool {
    EMBEDDED.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preflight_checks_canonical_keys_and_all_rotations_independent_of_order() {
        let a = URL_SAFE_NO_PAD.encode([1; 32]);
        let b = URL_SAFE_NO_PAD.encode([2; 32]);
        let bad = format!("{}B", &a[..42]);
        assert!(!valid_keys(&bad));
        assert_eq!(verification(&[bad]), "invalid");
        assert_eq!(verification(&[]), "unrestricted");
        let rotated = verification(&[a.clone(), b.clone()]);
        assert_eq!(rotated, verification(&[b, a.clone(), a.clone()]));
        let single = std::slice::from_ref(&a);
        assert_ne!(verification(single), rotated);
        let embedded = verification_for(single, Some(&a));
        assert_eq!(embedded, format!("embedded/{:x}", Sha256::digest([1; 32])));
        assert!(verification_for(single, None).starts_with("runtime/"));
    }

    #[test]
    fn commercial_build_ignores_runtime_removal_and_replacement() {
        let key = super::super::SigningKeypair::generate()
            .unwrap()
            .public_key_b64();
        assert!(valid_keys(&key));
        assert!(valid_keys(&format!("{key},{key}")));
        assert!(!valid_keys(""));
        assert!(!valid_keys(&format!("{key},")));
        assert!(!valid_keys("  , "));
        for runtime in [None, Some(""), Some("untrusted")] {
            assert_eq!(resolve(Some(&key), runtime), vec![key.clone()]);
        }
        assert!(resolve(None, None).is_empty());
        assert_eq!(resolve(None, Some(" a , b ")), vec!["a", "b"]);
    }
}
