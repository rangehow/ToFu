//! Signed release manifest (`tofu.release-manifest/v1`) parsing, validation,
//! Ed25519 offline signing/verification, channel/rollout evaluation, and
//! mirror URL resolution.
//!
//! Trust root: `contracts/release_signing_public_v1.json` is embedded at
//! compile time and may be extended/overridden by operators via explicit
//! key files or `TOFU_RELEASE_PUBLIC_KEYS`. Signatures cover domain-separated
//! bytes (`tofu.release-manifest.v1\n` + exact raw manifest JSON) using
//! Ed25519 over `ring` (`#![forbid(unsafe_code)]`).

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::rand::SystemRandom;
use ring::signature::{self, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

use crate::json_store::{
    read_regular_nofollow_bounded, sync_parent_dir, write_bytes_atomic_with_mode,
};

use super::platform::HostPlatform;
use super::version::{parse_semver, parse_semver_full};

pub const RELEASE_MANIFEST_SCHEMA: &str = "tofu.release-manifest/v1";
pub const RELEASE_SIGNATURE_FORMAT: &str = "tofu.release-signature/v1";
pub const RELEASE_SECRET_KEY_FORMAT: &str = "tofu.release-signing-secret/v1";
pub const RELEASE_PUBLIC_KEY_FORMAT: &str = "tofu.release-signing-public/v1";

const SIGNATURE_DOMAIN_PREFIX: &[u8] = b"tofu.release-manifest.v1\n";
const KEY_ID_DOMAIN: &[u8] = b"tofu-db.release-key-identity.v1";

/// Built-in official release signing public key registry (no secrets).
const BUILTIN_PUBLIC_KEYS_JSON: &str =
    include_str!("../../../../contracts/release_signing_public_v1.json");

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseError {
    Io(String),
    InvalidManifest(String),
    InvalidKey(String),
    InvalidSignature(String),
    UntrustedKey(String),
    ChecksumMismatch {
        file: String,
        expected: String,
        actual: String,
    },
    UnsupportedPlatform(String),
    UnsupportedVersion(String),
    Archive(String),
    Slot(String),
}

impl fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReleaseError::Io(msg) => write!(f, "release I/O error: {msg}"),
            ReleaseError::InvalidManifest(msg) => write!(f, "invalid release manifest: {msg}"),
            ReleaseError::InvalidKey(msg) => write!(f, "invalid release signing key: {msg}"),
            ReleaseError::InvalidSignature(msg) => write!(f, "invalid release signature: {msg}"),
            ReleaseError::UntrustedKey(msg) => write!(f, "untrusted release signing key: {msg}"),
            ReleaseError::ChecksumMismatch {
                file,
                expected,
                actual,
            } => write!(
                f,
                "checksum mismatch for {file}: expected {expected}, got {actual}"
            ),
            ReleaseError::UnsupportedPlatform(msg) => {
                write!(f, "no compatible release artifact for platform: {msg}")
            }
            ReleaseError::UnsupportedVersion(msg) => {
                write!(f, "release version constraint failed: {msg}")
            }
            ReleaseError::Archive(msg) => write!(f, "release archive error: {msg}"),
            ReleaseError::Slot(msg) => write!(f, "release slot error: {msg}"),
        }
    }
}

impl std::error::Error for ReleaseError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReleaseChannel {
    #[default]
    Stable,
    Beta,
    Nightly,
}

impl ReleaseChannel {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stable" => Some(Self::Stable),
            "beta" => Some(Self::Beta),
            "nightly" => Some(Self::Nightly),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
            Self::Nightly => "nightly",
        }
    }

    pub fn manifest_filename(&self) -> &'static str {
        match self {
            Self::Stable => "release-manifest.json",
            Self::Beta => "release-manifest-beta.json",
            Self::Nightly => "release-manifest-nightly.json",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArchiveCompression {
    Zstd,
    Gzip,
    Zip,
}

impl ArchiveCompression {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Gzip => "gzip",
            Self::Zip => "zip",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryDigest {
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveArtifact {
    pub file: String,
    pub sha256: String,
    pub size: u64,
    pub compression: ArchiveCompression,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_compression: Option<ArchiveCompression>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformArtifact {
    pub file: String,
    pub sha256: String,
    pub size: u64,
    pub compression: ArchiveCompression,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_compression: Option<ArchiveCompression>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_glibc: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub binaries: BTreeMap<String, BinaryDigest>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadChoice {
    pub file: String,
    pub sha256: String,
    pub size: u64,
    pub compression: ArchiveCompression,
}

impl ArchiveArtifact {
    pub fn select(&self, prefer_zstd: bool) -> DownloadChoice {
        if prefer_zstd || self.compression != ArchiveCompression::Zstd {
            return DownloadChoice {
                file: self.file.clone(),
                sha256: self.sha256.clone(),
                size: self.size,
                compression: self.compression,
            };
        }
        if let (Some(file), Some(sha256), Some(size)) = (
            self.fallback_file.as_ref(),
            self.fallback_sha256.as_ref(),
            self.fallback_size,
        ) {
            return DownloadChoice {
                file: file.clone(),
                sha256: sha256.clone(),
                size,
                compression: self
                    .fallback_compression
                    .unwrap_or(ArchiveCompression::Gzip),
            };
        }
        DownloadChoice {
            file: self.file.clone(),
            sha256: self.sha256.clone(),
            size: self.size,
            compression: self.compression,
        }
    }

    pub fn validate(&self, label: &str) -> Result<(), ReleaseError> {
        validate_archive_filename(&self.file, label)?;
        validate_sha256(&self.sha256, label)?;
        if self.size == 0 {
            return Err(ReleaseError::InvalidManifest(format!(
                "{label}: size must be > 0"
            )));
        }
        if let Some(fallback_file) = self.fallback_file.as_deref() {
            validate_archive_filename(fallback_file, label)?;
            let sha = self.fallback_sha256.as_deref().ok_or_else(|| {
                ReleaseError::InvalidManifest(format!(
                    "{label}: fallback_file requires fallback_sha256"
                ))
            })?;
            validate_sha256(sha, label)?;
            if self.fallback_size.unwrap_or(0) == 0 {
                return Err(ReleaseError::InvalidManifest(format!(
                    "{label}: fallback_size must be > 0"
                )));
            }
        }
        Ok(())
    }
}

impl PlatformArtifact {
    pub fn select(&self, prefer_zstd: bool) -> DownloadChoice {
        if prefer_zstd || self.compression != ArchiveCompression::Zstd {
            return DownloadChoice {
                file: self.file.clone(),
                sha256: self.sha256.clone(),
                size: self.size,
                compression: self.compression,
            };
        }
        if let (Some(file), Some(sha256), Some(size)) = (
            self.fallback_file.as_ref(),
            self.fallback_sha256.as_ref(),
            self.fallback_size,
        ) {
            return DownloadChoice {
                file: file.clone(),
                sha256: sha256.clone(),
                size,
                compression: self
                    .fallback_compression
                    .unwrap_or(ArchiveCompression::Gzip),
            };
        }
        DownloadChoice {
            file: self.file.clone(),
            sha256: self.sha256.clone(),
            size: self.size,
            compression: self.compression,
        }
    }

    pub fn validate(&self, key: &str) -> Result<(), ReleaseError> {
        validate_archive_filename(&self.file, key)?;
        validate_sha256(&self.sha256, key)?;
        if self.size == 0 {
            return Err(ReleaseError::InvalidManifest(format!(
                "platform {key}: size must be > 0"
            )));
        }
        if let Some(fallback_file) = self.fallback_file.as_deref() {
            validate_archive_filename(fallback_file, key)?;
            let sha = self.fallback_sha256.as_deref().ok_or_else(|| {
                ReleaseError::InvalidManifest(format!(
                    "platform {key}: fallback_file requires fallback_sha256"
                ))
            })?;
            validate_sha256(sha, key)?;
            if self.fallback_size.unwrap_or(0) == 0 {
                return Err(ReleaseError::InvalidManifest(format!(
                    "platform {key}: fallback_size must be > 0"
                )));
            }
        }
        for (bin, digest) in &self.binaries {
            let valid_bin = !bin.is_empty()
                && !bin.starts_with('.')
                && !bin.contains('/')
                && !bin.contains('\\')
                && !bin.contains("..")
                && !bin.chars().any(char::is_control);
            if !valid_bin {
                return Err(ReleaseError::InvalidManifest(format!(
                    "platform {key} binary {bin:?}: must be a single safe filename component"
                )));
            }
            validate_sha256(&digest.sha256, bin)?;
            if digest.size == 0 {
                return Err(ReleaseError::InvalidManifest(format!(
                    "platform {key} binary {bin}: size must be > 0"
                )));
            }
        }
        Ok(())
    }
}

fn default_rollout_percent() -> u8 {
    100
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub schema: String,
    pub version: String,
    pub tag: String,
    pub channel: ReleaseChannel,
    pub published_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_supported_version: Option<String>,
    #[serde(default = "default_rollout_percent")]
    pub rollout_percent: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_url: Option<String>,
    pub mirrors: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub components: BTreeMap<String, ArchiveArtifact>,
    pub platforms: BTreeMap<String, PlatformArtifact>,
}

impl ReleaseManifest {
    pub fn parse_bytes(raw: &[u8]) -> Result<Self, ReleaseError> {
        let manifest: Self = serde_json::from_slice(raw)
            .map_err(|err| ReleaseError::InvalidManifest(err.to_string()))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), ReleaseError> {
        if self.schema != RELEASE_MANIFEST_SCHEMA {
            return Err(ReleaseError::InvalidManifest(format!(
                "unsupported schema {:?} (expected {RELEASE_MANIFEST_SCHEMA:?})",
                self.schema
            )));
        }
        if parse_semver(&self.version).is_none() {
            return Err(ReleaseError::InvalidManifest(format!(
                "version {:?} is not semver",
                self.version
            )));
        }
        if self.tag.trim().is_empty() {
            return Err(ReleaseError::InvalidManifest("tag is empty".to_owned()));
        }
        if self.rollout_percent > 100 {
            return Err(ReleaseError::InvalidManifest(format!(
                "rollout_percent {} exceeds 100",
                self.rollout_percent
            )));
        }
        if let Some(min_ver) = self.min_supported_version.as_deref() {
            if parse_semver(min_ver).is_none() {
                return Err(ReleaseError::InvalidManifest(format!(
                    "min_supported_version {min_ver:?} is not semver"
                )));
            }
        }
        if self.mirrors.is_empty() {
            return Err(ReleaseError::InvalidManifest(
                "mirrors list must not be empty".to_owned(),
            ));
        }
        for mirror in &self.mirrors {
            let trimmed = mirror.trim();
            if !(trimmed.starts_with("https://")
                || trimmed.starts_with("http://")
                || trimmed.starts_with("file://"))
            {
                return Err(ReleaseError::InvalidManifest(format!(
                    "mirror URL {trimmed:?} must use https://, http://, or file://"
                )));
            }
        }
        if self.platforms.is_empty() {
            return Err(ReleaseError::InvalidManifest(
                "platforms map must not be empty".to_owned(),
            ));
        }
        for (name, comp) in &self.components {
            comp.validate(name)?;
        }
        for (target, artifact) in &self.platforms {
            artifact.validate(target)?;
        }
        Ok(())
    }

    /// Resolve the best compatible platform artifact for `host`.
    pub fn select_platform(&self, host: &HostPlatform) -> Option<(&str, &PlatformArtifact)> {
        for candidate in host.candidate_targets() {
            if let Some((key, artifact)) = self.platforms.get_key_value(&candidate) {
                if host.satisfies_min_glibc(artifact.min_glibc.as_deref()) {
                    return Some((key.as_str(), artifact));
                }
            }
        }
        None
    }

    /// Build ordered candidate download URLs for an archive filename across mirrors.
    /// Explicit caller-provided mirrors take precedence over manifest mirrors.
    pub fn artifact_urls(&self, file: &str, override_mirrors: &[String]) -> Vec<String> {
        let mut urls = Vec::new();
        for base in override_mirrors.iter().chain(self.mirrors.iter()) {
            let trimmed = base.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            let url = format!("{trimmed}/{file}");
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        urls
    }

    /// Deterministic staged-rollout eligibility for a persistent `machine_id`.
    /// Never flaps across repeated checks for the same `(machine_id, version)`.
    pub fn rollout_eligible(&self, machine_id: &str) -> bool {
        if self.rollout_percent >= 100 {
            return true;
        }
        if self.rollout_percent == 0 {
            return false;
        }
        let mut hasher = Sha256::new();
        hasher.update(b"tofu.release-rollout.v1\0");
        hasher.update(machine_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.version.as_bytes());
        let digest = hasher.finalize();
        let bucket = u16::from_be_bytes([digest[0], digest[1]]) % 100;
        bucket < u16::from(self.rollout_percent)
    }

    /// True if `current_version` is strictly below `min_supported_version`.
    pub fn requires_minimum_upgrade(&self, current_version: &str) -> bool {
        match (
            parse_semver_full(current_version),
            self.min_supported_version
                .as_deref()
                .and_then(parse_semver_full),
        ) {
            (Some(current), Some(min_ver)) => current < min_ver,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSignature {
    pub format: String,
    pub key_id: String,
    pub signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedPublicKey {
    pub key_id: String,
    pub public_bytes: [u8; 32],
    pub label: String,
}

#[derive(Clone, Debug, Default)]
pub struct TrustedReleaseKeys {
    pub keys: Vec<TrustedPublicKey>,
}

#[derive(Deserialize)]
struct PublicKeysRegistryDoc {
    format: String,
    keys: Vec<PublicKeyEntryDoc>,
}

#[derive(Deserialize)]
struct PublicKeyEntryDoc {
    #[serde(default)]
    key_id: Option<String>,
    #[serde(default)]
    public_hex: Option<String>,
    #[serde(default)]
    public_b64: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Deserialize)]
struct SinglePublicKeyDoc {
    format: String,
    public: String,
    #[serde(default)]
    key_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct SecretKeyDoc {
    format: String,
    key_id: String,
    public_hex: String,
    pkcs8_b64: String,
}

pub struct ReleaseSigningKeypair {
    pkcs8_bytes: Vec<u8>,
    keypair: Ed25519KeyPair,
}

impl Drop for ReleaseSigningKeypair {
    fn drop(&mut self) {
        self.pkcs8_bytes.fill(0);
        std::hint::black_box(&self.pkcs8_bytes);
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

impl ReleaseSigningKeypair {
    pub fn generate() -> Result<Self, ReleaseError> {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| ReleaseError::InvalidKey("failed to generate Ed25519 keypair".into()))?;
        Self::from_pkcs8_bytes(pkcs8.as_ref().to_vec())
    }

    pub fn from_pkcs8_bytes(pkcs8_bytes: Vec<u8>) -> Result<Self, ReleaseError> {
        let keypair = Ed25519KeyPair::from_pkcs8(&pkcs8_bytes)
            .map_err(|_| ReleaseError::InvalidKey("invalid Ed25519 PKCS#8 private key".into()))?;
        Ok(Self {
            pkcs8_bytes,
            keypair,
        })
    }

    pub fn load_secret_file(path: &Path) -> Result<Self, ReleaseError> {
        let raw = read_regular_nofollow_bounded(path, MAX_FRAME_BODY_BYTES)
            .map_err(|err| ReleaseError::Io(format!("{}: {err}", path.display())))?;
        let doc: SecretKeyDoc = serde_json::from_slice(&raw)
            .map_err(|err| ReleaseError::InvalidKey(format!("{}: {err}", path.display())))?;
        if doc.format != RELEASE_SECRET_KEY_FORMAT {
            return Err(ReleaseError::InvalidKey(format!(
                "unexpected secret key format {:?}",
                doc.format
            )));
        }
        let pkcs8 = URL_SAFE_NO_PAD
            .decode(doc.pkcs8_b64.trim())
            .map_err(|err| ReleaseError::InvalidKey(format!("invalid pkcs8_b64: {err}")))?;
        let pair = Self::from_pkcs8_bytes(pkcs8)?;
        if !doc.public_hex.eq_ignore_ascii_case(&pair.public_hex()) {
            return Err(ReleaseError::InvalidKey(
                "secret key file public_hex does not match private key".into(),
            ));
        }
        Ok(pair)
    }

    pub fn save_secret_file(&self, path: &Path) -> Result<(), ReleaseError> {
        let doc = SecretKeyDoc {
            format: RELEASE_SECRET_KEY_FORMAT.to_owned(),
            key_id: self.key_id(),
            public_hex: self.public_hex(),
            pkcs8_b64: URL_SAFE_NO_PAD.encode(&self.pkcs8_bytes),
        };
        let bytes = serde_json::to_vec_pretty(&doc)
            .map_err(|err| ReleaseError::Io(format!("serialize secret key: {err}")))?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .map_err(|err| ReleaseError::Io(format!("{}: {err}", parent.display())))?;
        }
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags((OFlags::NOFOLLOW | OFlags::CLOEXEC).bits() as i32);
        }
        use std::io::Write;
        let mut file = opts.open(path).map_err(|err| {
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                ReleaseError::InvalidKey(format!(
                    "refusing to overwrite existing secret key: {}",
                    path.display()
                ))
            } else {
                ReleaseError::Io(format!("{}: {err}", path.display()))
            }
        })?;
        let write_result = file.write_all(&bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(err) = write_result {
            let _ = fs::remove_file(path);
            return Err(ReleaseError::Io(format!("{}: {err}", path.display())));
        }
        if let Some(parent) = path.parent() {
            sync_parent_dir(parent)
                .map_err(|err| ReleaseError::Io(format!("{}: {err}", parent.display())))?;
        }
        Ok(())
    }

    pub fn save_public_file(&self, path: &Path) -> Result<(), ReleaseError> {
        let doc = serde_json::json!({
            "format": RELEASE_PUBLIC_KEY_FORMAT,
            "keys": [{
                "key_id": self.key_id(),
                "public_hex": self.public_hex(),
                "status": "active",
                "label": "operator release signing key"
            }]
        });
        let bytes = serde_json::to_vec_pretty(&doc)
            .map_err(|err| ReleaseError::Io(format!("serialize public key: {err}")))?;
        write_bytes_atomic_with_mode(path, &bytes, 0o644)
            .map_err(|err| ReleaseError::Io(format!("{}: {err}", path.display())))?;
        Ok(())
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        let slice = self.keypair.public_key().as_ref();
        let mut out = [0u8; 32];
        out.copy_from_slice(slice);
        out
    }

    pub fn public_hex(&self) -> String {
        hex::encode(self.public_key_bytes())
    }

    pub fn key_id(&self) -> String {
        key_id_for_public_bytes(&self.public_key_bytes())
    }

    pub fn sign_domain_bytes(
        &self,
        domain_prefix: &[u8],
        payload: &[u8],
        format: &str,
    ) -> ReleaseSignature {
        let mut msg = Vec::with_capacity(domain_prefix.len() + payload.len());
        msg.extend_from_slice(domain_prefix);
        msg.extend_from_slice(payload);
        let sig = self.keypair.sign(&msg);
        ReleaseSignature {
            format: format.to_owned(),
            key_id: self.key_id(),
            signature: URL_SAFE_NO_PAD.encode(sig.as_ref()),
        }
    }

    pub fn sign_manifest_bytes(&self, manifest_bytes: &[u8]) -> ReleaseSignature {
        self.sign_domain_bytes(
            SIGNATURE_DOMAIN_PREFIX,
            manifest_bytes,
            RELEASE_SIGNATURE_FORMAT,
        )
    }
}

pub fn key_id_for_public_bytes(public_bytes: &[u8; 32]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(KEY_ID_DOMAIN);
    hasher.update(public_bytes);
    let digest = hasher.finalize();
    hex::encode(&digest[..8])
}

impl TrustedReleaseKeys {
    /// Load the compile-time built-in official Tofu release signing public keys.
    pub fn builtin() -> Result<Self, ReleaseError> {
        Self::parse_json(BUILTIN_PUBLIC_KEYS_JSON.as_bytes())
    }

    /// Load built-in keys plus any comma-separated hex/base64url keys from
    /// `TOFU_RELEASE_PUBLIC_KEYS` (or replace with an explicit key file when supplied).
    pub fn load_with_overrides(
        explicit_file: Option<&Path>,
        env_keys: Option<&str>,
    ) -> Result<Self, ReleaseError> {
        let mut registry = if let Some(path) = explicit_file {
            let raw = read_regular_nofollow_bounded(path, MAX_FRAME_BODY_BYTES)
                .map_err(|err| ReleaseError::Io(format!("{}: {err}", path.display())))?;
            Self::parse_json(&raw)?
        } else {
            Self::builtin()?
        };
        if let Some(raw_env) = env_keys.map(str::trim).filter(|s| !s.is_empty()) {
            for token in raw_env.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let bytes = decode_ed25519_public_key(token)?;
                registry.push_unique(TrustedPublicKey {
                    key_id: key_id_for_public_bytes(&bytes),
                    public_bytes: bytes,
                    label: "env override key".to_owned(),
                });
            }
        }
        Ok(registry)
    }

    pub fn from_single_public_bytes(public_bytes: [u8; 32], label: &str) -> Self {
        Self {
            keys: vec![TrustedPublicKey {
                key_id: key_id_for_public_bytes(&public_bytes),
                public_bytes,
                label: label.to_owned(),
            }],
        }
    }

    pub fn parse_json(raw: &[u8]) -> Result<Self, ReleaseError> {
        if let Ok(doc) = serde_json::from_slice::<PublicKeysRegistryDoc>(raw) {
            if doc.format == RELEASE_PUBLIC_KEY_FORMAT {
                let mut out = Self::default();
                for entry in doc.keys {
                    if entry.status.as_deref() == Some("revoked") {
                        continue;
                    }
                    let encoded = entry
                        .public_hex
                        .as_deref()
                        .or(entry.public_b64.as_deref())
                        .ok_or_else(|| {
                            ReleaseError::InvalidKey(
                                "key entry missing public_hex/public_b64".into(),
                            )
                        })?;
                    let bytes = decode_ed25519_public_key(encoded)?;
                    let derived = key_id_for_public_bytes(&bytes);
                    if let Some(declared) = entry.key_id.as_deref().map(str::trim) {
                        if !declared.is_empty()
                            && !derived.eq_ignore_ascii_case(declared)
                            && !declared.to_ascii_lowercase().starts_with(&derived)
                        {
                            return Err(ReleaseError::InvalidKey(format!(
                                "key_id {declared:?} does not match public key ({derived})"
                            )));
                        }
                    }
                    out.push_unique(TrustedPublicKey {
                        key_id: derived,
                        public_bytes: bytes,
                        label: entry.label.unwrap_or_else(|| "release key".to_owned()),
                    });
                }
                if out.keys.is_empty() {
                    return Err(ReleaseError::InvalidKey(
                        "public key registry has no active keys".into(),
                    ));
                }
                return Ok(out);
            }
        }
        // Also accept the legacy single-key format from `packages/tofu-db/keys/release-signing-public.json`.
        let single: SinglePublicKeyDoc = serde_json::from_slice(raw)
            .map_err(|err| ReleaseError::InvalidKey(format!("parse public key JSON: {err}")))?;
        if single.format != "tofu-db.release-signing-public.v1" {
            return Err(ReleaseError::InvalidKey(format!(
                "unsupported public key format {:?}",
                single.format
            )));
        }
        let bytes = decode_ed25519_public_key(&single.public)?;
        let derived = key_id_for_public_bytes(&bytes);
        if let Some(declared) = single.key_id.as_deref().map(str::trim) {
            if !declared.is_empty() && !declared.to_ascii_lowercase().starts_with(&derived) {
                return Err(ReleaseError::InvalidKey(format!(
                    "single public key id mismatch: expected prefix {derived}"
                )));
            }
        }
        Ok(Self::from_single_public_bytes(bytes, "tofu release key"))
    }

    fn push_unique(&mut self, key: TrustedPublicKey) {
        if !self
            .keys
            .iter()
            .any(|existing| existing.public_bytes == key.public_bytes)
        {
            self.keys.push(key);
        }
    }

    /// Verify a domain-separated Ed25519 signature envelope over `payload`.
    /// Fails closed on mismatched format, untrusted key_id, malformed signature
    /// encoding, or tampered payload bytes.
    pub fn verify_domain_signature(
        &self,
        domain_prefix: &[u8],
        payload: &[u8],
        expected_format: &str,
        sig_doc: &ReleaseSignature,
    ) -> Result<String, ReleaseError> {
        if sig_doc.format != expected_format {
            return Err(ReleaseError::InvalidSignature(format!(
                "unsupported signature format {:?} (expected {expected_format:?})",
                sig_doc.format
            )));
        }
        let sig_raw = decode_signature_bytes(&sig_doc.signature)?;
        let candidate_keys: Vec<&TrustedPublicKey> = self
            .keys
            .iter()
            .filter(|k| {
                k.key_id.eq_ignore_ascii_case(sig_doc.key_id.trim())
                    || sig_doc
                        .key_id
                        .trim()
                        .to_ascii_lowercase()
                        .starts_with(&k.key_id)
            })
            .collect();
        if candidate_keys.is_empty() {
            return Err(ReleaseError::UntrustedKey(format!(
                "signature key_id {:?} is not in the trusted key set",
                sig_doc.key_id
            )));
        }
        let mut msg = Vec::with_capacity(domain_prefix.len() + payload.len());
        msg.extend_from_slice(domain_prefix);
        msg.extend_from_slice(payload);
        for key in candidate_keys {
            let verifier = UnparsedPublicKey::new(&signature::ED25519, &key.public_bytes);
            if verifier.verify(&msg, &sig_raw).is_ok() {
                return Ok(key.key_id.clone());
            }
        }
        Err(ReleaseError::InvalidSignature(
            "Ed25519 signature verification failed".to_owned(),
        ))
    }

    /// Verify `signature_bytes` (JSON `tofu.release-signature/v1`) over the exact
    /// raw `manifest_bytes`. Fails closed on untrusted keys, malformed envelopes,
    /// or tampered manifest bytes.
    pub fn verify_manifest(
        &self,
        manifest_bytes: &[u8],
        signature_bytes: &[u8],
    ) -> Result<String, ReleaseError> {
        let sig_doc: ReleaseSignature = serde_json::from_slice(signature_bytes).map_err(|err| {
            ReleaseError::InvalidSignature(format!("malformed signature JSON: {err}"))
        })?;
        self.verify_domain_signature(
            SIGNATURE_DOMAIN_PREFIX,
            manifest_bytes,
            RELEASE_SIGNATURE_FORMAT,
            &sig_doc,
        )
    }
}

pub fn decode_ed25519_public_key(encoded: &str) -> Result<[u8; 32], ReleaseError> {
    let trimmed = encoded.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let bytes = hex::decode(trimmed)
            .map_err(|err| ReleaseError::InvalidKey(format!("hex decode failed: {err}")))?;
        return bytes
            .as_slice()
            .try_into()
            .map_err(|_| ReleaseError::InvalidKey("expected 32-byte Ed25519 public key".into()));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(trimmed)
        .map_err(|err| ReleaseError::InvalidKey(format!("base64url decode failed: {err}")))?;
    bytes
        .as_slice()
        .try_into()
        .map_err(|_| ReleaseError::InvalidKey("expected 32-byte Ed25519 public key".into()))
}

fn decode_signature_bytes(encoded: &str) -> Result<[u8; 64], ReleaseError> {
    let trimmed = encoded.trim();
    if trimmed.len() == 128 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let bytes = hex::decode(trimmed)
            .map_err(|err| ReleaseError::InvalidSignature(format!("hex decode failed: {err}")))?;
        return bytes.as_slice().try_into().map_err(|_| {
            ReleaseError::InvalidSignature("expected 64-byte Ed25519 signature".into())
        });
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(trimmed)
        .map_err(|err| ReleaseError::InvalidSignature(format!("base64url decode failed: {err}")))?;
    bytes
        .as_slice()
        .try_into()
        .map_err(|_| ReleaseError::InvalidSignature("expected 64-byte Ed25519 signature".into()))
}

fn validate_sha256(value: &str, label: &str) -> Result<(), ReleaseError> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ReleaseError::InvalidManifest(format!(
            "{label}: sha256 must be 64 hex characters"
        )));
    }
    Ok(())
}

fn validate_archive_filename(file: &str, label: &str) -> Result<(), ReleaseError> {
    if file.is_empty()
        || file.contains('/')
        || file.contains('\\')
        || file.contains("..")
        || file.starts_with('.')
    {
        return Err(ReleaseError::InvalidManifest(format!(
            "{label}: unsafe artifact filename {file:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> ReleaseManifest {
        let mut platforms = BTreeMap::new();
        platforms.insert(
            "linux-x86_64-musl".to_owned(),
            PlatformArtifact {
                file: "tofu-0.20.0-linux-x86_64-musl.tar.zst".to_owned(),
                sha256: "a".repeat(64),
                size: 40_000_000,
                compression: ArchiveCompression::Zstd,
                fallback_file: Some("tofu-0.20.0-linux-x86_64-musl.tar.gz".to_owned()),
                fallback_sha256: Some("b".repeat(64)),
                fallback_size: Some(52_000_000),
                fallback_compression: Some(ArchiveCompression::Gzip),
                min_glibc: None,
                binaries: BTreeMap::from([(
                    "tofu-db".to_owned(),
                    BinaryDigest {
                        sha256: "c".repeat(64),
                        size: 20_000_000,
                    },
                )]),
            },
        );
        ReleaseManifest {
            schema: RELEASE_MANIFEST_SCHEMA.to_owned(),
            version: "0.20.0".to_owned(),
            tag: "v0.20.0".to_owned(),
            channel: ReleaseChannel::Stable,
            published_at: "2026-12-12T05:00:00Z".to_owned(),
            git_commit: Some("fb4c152bbb443795854e047b4a0eaa3ed2b7484c".to_owned()),
            min_supported_version: Some("0.19.2".to_owned()),
            rollout_percent: 100,
            notes_url: None,
            mirrors: vec![
                "https://releases.tofu.studio/v0.20.0".to_owned(),
                "https://github.com/rangehow/ToFu/releases/download/v0.20.0".to_owned(),
            ],
            components: BTreeMap::new(),
            platforms,
        }
    }

    #[test]
    fn builtin_public_keys_load_and_match_repo_key() {
        let keys = TrustedReleaseKeys::builtin().unwrap();
        assert!(!keys.keys.is_empty());
        assert_eq!(keys.keys[0].key_id, "41d14d60ae5d6828");
        assert!(keys.keys.iter().any(|k| k.key_id == "07b690df5d4db176"));
    }

    #[test]
    fn ed25519_sign_and_verify_fail_closed_on_tampering_or_foreign_key() {
        let keypair = ReleaseSigningKeypair::generate().unwrap();
        let trusted =
            TrustedReleaseKeys::from_single_public_bytes(keypair.public_key_bytes(), "test-key");
        let manifest_bytes = serde_json::to_vec_pretty(&sample_manifest()).unwrap();
        let sig = keypair.sign_manifest_bytes(&manifest_bytes);
        let sig_bytes = serde_json::to_vec_pretty(&sig).unwrap();

        let verified_id = trusted
            .verify_manifest(&manifest_bytes, &sig_bytes)
            .unwrap();
        assert_eq!(verified_id, keypair.key_id());

        // Tampering a single byte must fail verification.
        let mut tampered = manifest_bytes.clone();
        tampered.push(b' ');
        assert!(matches!(
            trusted.verify_manifest(&tampered, &sig_bytes),
            Err(ReleaseError::InvalidSignature(_))
        ));

        // Signature from a foreign key must be rejected as untrusted.
        let foreign = ReleaseSigningKeypair::generate().unwrap();
        let foreign_sig =
            serde_json::to_vec(&foreign.sign_manifest_bytes(&manifest_bytes)).unwrap();
        assert!(matches!(
            trusted.verify_manifest(&manifest_bytes, &foreign_sig),
            Err(ReleaseError::UntrustedKey(_))
        ));
    }

    #[test]
    fn rollout_bucketing_is_deterministic_and_bounded() {
        let mut manifest = sample_manifest();
        manifest.rollout_percent = 0;
        assert!(!manifest.rollout_eligible("machine-abc"));

        manifest.rollout_percent = 100;
        assert!(manifest.rollout_eligible("machine-abc"));

        manifest.rollout_percent = 25;
        let first = manifest.rollout_eligible("machine-xyz");
        assert_eq!(first, manifest.rollout_eligible("machine-xyz"));
        let hits = (0..1000)
            .filter(|i| manifest.rollout_eligible(&format!("machine-{i}")))
            .count();
        assert!((180..=320).contains(&hits), "hits={hits}");
    }

    #[test]
    fn zstd_and_gzip_fallback_selection_and_mirror_ordering() {
        let manifest = sample_manifest();
        let host = HostPlatform {
            os: "linux".into(),
            arch: "x86_64".into(),
            is_musl: false,
            glibc_version: Some((2, 35)),
        };
        let (target, artifact) = manifest.select_platform(&host).unwrap();
        assert_eq!(target, "linux-x86_64-musl");
        assert_eq!(artifact.select(true).compression, ArchiveCompression::Zstd);
        assert_eq!(artifact.select(false).compression, ArchiveCompression::Gzip);
        let urls = manifest.artifact_urls(
            &artifact.file,
            &["https://cdn.example.invalid/tofu".to_owned()],
        );
        assert_eq!(
            urls[0],
            "https://cdn.example.invalid/tofu/tofu-0.20.0-linux-x86_64-musl.tar.zst"
        );
        assert_eq!(urls.len(), 3);
    }

    #[test]
    fn key_files_enforce_nofollow_bounds_and_atomic_modes() {
        let dir = tempfile::tempdir().unwrap();
        let keypair = ReleaseSigningKeypair::generate().unwrap();
        let secret_path = dir.path().join("keys").join("release.secret.json");
        keypair.save_secret_file(&secret_path).unwrap();
        let loaded = ReleaseSigningKeypair::load_secret_file(&secret_path).unwrap();
        assert_eq!(loaded.key_id(), keypair.key_id());

        let original_secret = fs::read(&secret_path).unwrap();
        assert!(matches!(
            keypair.save_secret_file(&secret_path),
            Err(ReleaseError::InvalidKey(_))
        ));
        assert_eq!(fs::read(&secret_path).unwrap(), original_secret);

        let oversized_secret = dir.path().join("oversized.secret.json");
        let mut padded_secret = original_secret.clone();
        padded_secret.resize(MAX_FRAME_BODY_BYTES + 1, b' ');
        fs::write(&oversized_secret, &padded_secret).unwrap();
        assert!(matches!(
            ReleaseSigningKeypair::load_secret_file(&oversized_secret),
            Err(ReleaseError::Io(_))
        ));

        let public_path = dir.path().join("pub").join("release.public.json");
        keypair.save_public_file(&public_path).unwrap();
        let trusted = TrustedReleaseKeys::load_with_overrides(Some(&public_path), None).unwrap();
        assert_eq!(trusted.keys.len(), 1);
        assert_eq!(trusted.keys[0].key_id, keypair.key_id());

        let other = ReleaseSigningKeypair::generate().unwrap();
        other.save_public_file(&public_path).unwrap();
        let trusted_other =
            TrustedReleaseKeys::load_with_overrides(Some(&public_path), None).unwrap();
        assert_eq!(trusted_other.keys[0].key_id, other.key_id());

        let oversized_public = dir.path().join("oversized.public.json");
        let mut padded_public = fs::read(&public_path).unwrap();
        padded_public.resize(MAX_FRAME_BODY_BYTES + 1, b' ');
        fs::write(&oversized_public, &padded_public).unwrap();
        assert!(matches!(
            TrustedReleaseKeys::load_with_overrides(Some(&oversized_public), None),
            Err(ReleaseError::Io(_))
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};

            assert_eq!(
                fs::metadata(&secret_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&public_path).unwrap().permissions().mode() & 0o777,
                0o644
            );

            let dangling_secret = dir.path().join("dangling.secret.json");
            let dangling_target = dir.path().join("must-not-exist.secret.json");
            symlink(&dangling_target, &dangling_secret).unwrap();
            assert!(matches!(
                keypair.save_secret_file(&dangling_secret),
                Err(ReleaseError::InvalidKey(_))
            ));
            assert!(fs::symlink_metadata(&dangling_secret)
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(!dangling_target.exists());

            let secret_link = dir.path().join("link.secret.json");
            symlink(&secret_path, &secret_link).unwrap();
            assert!(matches!(
                ReleaseSigningKeypair::load_secret_file(&secret_link),
                Err(ReleaseError::Io(_))
            ));

            let public_victim = dir.path().join("victim.public.json");
            fs::write(&public_victim, b"do-not-overwrite").unwrap();
            let public_link = dir.path().join("link.public.json");
            symlink(&public_victim, &public_link).unwrap();
            assert!(matches!(
                keypair.save_public_file(&public_link),
                Err(ReleaseError::Io(_))
            ));
            assert_eq!(fs::read(&public_victim).unwrap(), b"do-not-overwrite");
            assert!(fs::symlink_metadata(&public_link)
                .unwrap()
                .file_type()
                .is_symlink());
            let dangling_public = dir.path().join("dangling.public.json");
            let dangling_pub_target = dir.path().join("must-not-exist.public.json");
            symlink(&dangling_pub_target, &dangling_public).unwrap();
            assert!(matches!(
                keypair.save_public_file(&dangling_public),
                Err(ReleaseError::Io(_))
            ));
            assert!(!dangling_pub_target.exists());

            let valid_public_link = dir.path().join("valid-link.public.json");
            symlink(&public_path, &valid_public_link).unwrap();
            assert!(matches!(
                TrustedReleaseKeys::load_with_overrides(Some(&valid_public_link), None),
                Err(ReleaseError::Io(_))
            ));

            let fifo = dir.path().join("key.fifo");
            crate::json_store::test_make_fifo(&fifo);
            let fifo_a = fifo.clone();
            assert!(matches!(
                crate::json_store::test_run_nonblocking(&fifo, "load_secret_file", move || {
                    ReleaseSigningKeypair::load_secret_file(&fifo_a)
                }),
                Err(ReleaseError::Io(_))
            ));
            let fifo_b = fifo.clone();
            assert!(matches!(
                crate::json_store::test_run_nonblocking(&fifo, "load_with_overrides", move || {
                    TrustedReleaseKeys::load_with_overrides(Some(&fifo_b), None)
                }),
                Err(ReleaseError::Io(_))
            ));

            for entry in fs::read_dir(dir.path()).unwrap().flatten() {
                assert!(
                    !entry.file_name().to_string_lossy().ends_with(".tmp"),
                    "leftover temp file: {}",
                    entry.path().display()
                );
            }
        }
    }

    #[test]
    fn manifest_rejects_traversal_binary_keys_and_orders_prerelease_minimum_upgrade() {
        let valid_sha = "a".repeat(64);
        for bad_bin in ["../evil", "sub/bin", "a\\b", ".hidden", "", "bad\nname"] {
            let artifact = PlatformArtifact {
                file: "tofu-1.0.0.tar.zst".into(),
                sha256: valid_sha.clone(),
                size: 1024,
                compression: ArchiveCompression::Zstd,
                fallback_file: None,
                fallback_sha256: None,
                fallback_size: None,
                fallback_compression: None,
                min_glibc: None,
                binaries: BTreeMap::from([(
                    bad_bin.into(),
                    BinaryDigest {
                        sha256: valid_sha.clone(),
                        size: 512,
                    },
                )]),
            };
            assert!(
                artifact.validate("linux-x86_64").is_err(),
                "expected traversal/unsafe binary key {bad_bin:?} to be rejected"
            );
        }

        let manifest = ReleaseManifest {
            schema: RELEASE_MANIFEST_SCHEMA.into(),
            version: "0.20.0".into(),
            tag: "v0.20.0".into(),
            channel: ReleaseChannel::Stable,
            published_at: "2026-12-26T00:00:00Z".into(),
            git_commit: None,
            min_supported_version: Some("0.20.0".into()),
            rollout_percent: 100,
            notes_url: None,
            mirrors: vec!["https://example.invalid/releases".into()],
            components: BTreeMap::new(),
            platforms: BTreeMap::from([(
                "linux-x86_64".into(),
                PlatformArtifact {
                    file: "tofu-0.20.0.tar.zst".into(),
                    sha256: valid_sha.clone(),
                    size: 1024,
                    compression: ArchiveCompression::Zstd,
                    fallback_file: None,
                    fallback_sha256: None,
                    fallback_size: None,
                    fallback_compression: None,
                    min_glibc: None,
                    binaries: BTreeMap::new(),
                },
            )]),
        };
        assert!(manifest.requires_minimum_upgrade("0.20.0-rc1"));
        assert!(!manifest.requires_minimum_upgrade("0.20.0"));
    }
}
