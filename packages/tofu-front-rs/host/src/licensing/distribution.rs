//! Only public verification keys belong in commercial builds. A production
//! binary must never turn into an unrestricted source build by editing its env.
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

pub(super) fn public_keys() -> Vec<String> {
    resolve(
        EMBEDDED,
        std::env::var("TOFU_LICENSE_PUBLIC_KEYS").ok().as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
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
