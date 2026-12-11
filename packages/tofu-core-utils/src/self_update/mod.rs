//! Pure-Rust `self_update` domain module: semantic versioning, host platform/ABI
//! resolution, Ed25519-signed release manifests, hardened `.tar.zst`/`.tar.gz`
//! extraction, and atomic versioned release slots with rollback.

pub mod archive;
pub mod manifest;
pub mod platform;
pub mod slots;
mod version;

pub use archive::{
    extract_tar_archive, pack_directory_tar, sha256_file_with_len, verify_file_sha256,
};
pub use manifest::{
    ArchiveArtifact, ArchiveCompression, BinaryDigest, DownloadChoice, PlatformArtifact,
    ReleaseChannel, ReleaseError, ReleaseManifest, ReleaseSignature, ReleaseSigningKeypair,
    TrustedPublicKey, TrustedReleaseKeys, RELEASE_MANIFEST_SCHEMA, RELEASE_PUBLIC_KEY_FORMAT,
    RELEASE_SECRET_KEY_FORMAT, RELEASE_SIGNATURE_FORMAT,
};
pub use platform::{normalize_arch, normalize_os, HostPlatform};
pub use slots::{
    locate_slot_binary, preflight_slot, read_slot_metadata, validate_packaged_vite_manifest,
    write_slot_metadata, ReleaseInstallState, ReleaseSlotMetadata, ReleaseSlotStore,
    RollbackRecord, UpdateLockGuard, UpdatePlan, RELEASE_SLOT_FILE, RELEASE_SLOT_SCHEMA,
    RELEASE_STATE_FILE, RELEASE_STATE_SCHEMA, UPDATE_LOCK_FILE,
};
pub use version::parse_semver;

#[cfg(test)]
use std::fmt::Write as _;

#[cfg(test)]
use serde_json::Value;

#[cfg(test)]
pub(crate) fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

#[cfg(test)]
pub(crate) fn opt_i64(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(Value::as_i64)
}

#[cfg(test)]
pub(crate) fn opt_bool(payload: &Value, key: &str) -> Option<bool> {
    payload.get(key).and_then(Value::as_bool)
}

#[cfg(test)]
pub(crate) fn opt_str_vec(payload: &Value, key: &str) -> Vec<String> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

#[cfg(test)]
pub(crate) fn py_repr_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xff {
                    let _ = write!(out, "\\x{code:02x}");
                } else {
                    let _ = write!(out, "\\u{code:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_semver_extracts_major_minor_patch() {
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("2.10.4-rc1"), Some((2, 10, 4)));
        assert_eq!(parse_semver("not-a-version"), None);
    }
}
