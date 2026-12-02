//! Cloud & shared object-storage abstraction (`ObjectStore`) with three
//! production implementations:
//!
//! 1. [`LocalObjectStore`] — directory-backed atomic-rename store (NFS/EFS/shared
//!    volumes and local testing) with exclusive-lockfile BLAKE3 ETag CAS.
//! 2. [`MemoryObjectStore`] — thread-safe in-memory store with deterministic
//!    fault injection (`fail_after_n_puts`, network partition simulation) for
//!    crash/retry verification.
//! 3. [`S3ObjectStore`] (feature `s3`, enabled by default) — pure-Rust HTTP/HTTPS
//!    client implementing exact **AWS Signature Version 4 (`AWS4-HMAC-SHA256`)**
//!    for AWS S3, Cloudflare R2, MinIO, and Aliyun OSS, including conditional CAS
//!    (`If-None-Match: *` / `If-Match: "<etag>"`) and paginated `ListObjectsV2`.
//!
//! ## Invariants
//! - Zero `unsafe` code.
//! - Zero panics on untrusted keys, XML payloads, or remote HTTP responses.
//! - Compare-and-swap manifest publishes ([`ObjectStore::put_manifest_cas`])
//!   strictly reject drifted ETags with [`EngineError::Conflict`] to prevent
//!   multi-pod split-brain overwrites.
//! - [`S3Config`] zeroizes secret key material on `Drop` and redacts secrets in `Debug`.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use fs2::FileExt as Fs2FileExt;
use parking_lot::Mutex;
use uuid::Uuid;

use crate::error::{EngineError, Result};

#[cfg(feature = "s3")]
use std::fmt;
#[cfg(feature = "s3")]
use std::sync::Arc;
#[cfg(feature = "s3")]
use zeroize::Zeroize;

/// Content-addressed & CAS-fenced cloud object storage abstraction.
pub trait ObjectStore: Send + Sync {
    /// Unconditionally uploads `data` at `key`.
    fn put_object(&self, key: &str, data: &[u8]) -> Result<()>;

    /// Content-addressed idempotent upload: writes `data` ONLY if `key` does not
    /// already exist remotely. Returns `Ok(true)` if newly uploaded, `Ok(false)`
    /// if the object was already present.
    fn put_object_if_absent(&self, key: &str, data: &[u8]) -> Result<bool>;

    /// Downloads the bytes stored at `key`, or `Ok(None)` if absent.
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>>;

    /// Downloads the bytes AND current ETag for `key`, or `Ok(None)` if absent.
    ///
    /// Used by compare-and-swap manifest workflows so real S3 ETags (e.g., MD5
    /// or opaque provider ETags) round-trip verbatim into `If-Match`.
    fn get_object_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
        match self.get_object(key)? {
            Some(bytes) => {
                let etag = blake3_etag(&bytes);
                Ok(Some((bytes, etag)))
            }
            None => Ok(None),
        }
    }

    /// Returns `true` if `key` exists in the remote store.
    fn head_object(&self, key: &str) -> Result<bool>;

    /// Lists all object keys starting with `prefix`, sorted lexicographically.
    fn list_prefix(&self, prefix: &str) -> Result<Vec<String>>;

    /// Deletes `key` (idempotent if `key` does not exist).
    fn delete_object(&self, key: &str) -> Result<()>;

    /// Compare-and-swap manifest publish:
    /// - `expected_etag == None`: succeeds ONLY if `key` does not exist (`If-None-Match: *`).
    /// - `expected_etag == Some(e)`: succeeds ONLY if remote ETag matches `e` (`If-Match`).
    ///
    /// Returns the new ETag on success, or fails with [`EngineError::Conflict`]
    /// if another writer mutated `key` concurrently.
    fn put_manifest_cas(
        &self,
        key: &str,
        expected_etag: Option<&str>,
        data: &[u8],
    ) -> Result<String>;
}

/// Computes the canonical lowercase hexadecimal BLAKE3 ETag of `data`.
pub fn blake3_etag(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

/// Normalizes an HTTP/S3 ETag by trimming whitespace, optional `W/` weak prefix,
/// and surrounding quotation marks.
pub fn normalize_etag(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_weak = trimmed.strip_prefix("W/").unwrap_or(trimmed);
    without_weak.trim_matches('"').to_string()
}

/// Validates a relative object key (no empty key, no traversal, no NUL/backslash).
pub(crate) fn validate_object_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(EngineError::InvalidArgument(
            "object key must not be empty".into(),
        ));
    }
    if key.starts_with('/') || key.ends_with('/') {
        return Err(EngineError::InvalidArgument(format!(
            "object key must not start or end with '/': {key}"
        )));
    }
    if key.contains('\\') || key.as_bytes().contains(&0) {
        return Err(EngineError::InvalidArgument(format!(
            "object key contains forbidden characters: {key}"
        )));
    }
    for segment in key.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(EngineError::InvalidArgument(format!(
                "object key contains invalid path segment: {key}"
            )));
        }
    }
    Ok(())
}

/// Validates a listing prefix (empty prefix allowed; no leading `/`, `..`, `\`, NUL).
pub(crate) fn validate_prefix(prefix: &str) -> Result<()> {
    if prefix.is_empty() {
        return Ok(());
    }
    if prefix.starts_with('/') || prefix.contains('\\') || prefix.as_bytes().contains(&0) {
        return Err(EngineError::InvalidArgument(format!(
            "object prefix contains forbidden characters: {prefix}"
        )));
    }
    for segment in prefix.split('/') {
        if segment == ".." {
            return Err(EngineError::InvalidArgument(format!(
                "object prefix must not contain '..': {prefix}"
            )));
        }
    }
    Ok(())
}

// ============================================================================
// 1. LocalObjectStore — Directory-Backed Atomic Rename + Lockfile BLAKE3 CAS
// ============================================================================

/// Directory-backed [`ObjectStore`] suitable for local disks, NFS, EFS, and
/// shared container volumes.
///
/// All writes use temp-file + `sync_data()` + atomic `rename()` + parent dir
/// sync; [`ObjectStore::put_manifest_cas`] coordinates writers via an exclusive
/// `fs2` advisory lockfile and BLAKE3 ETag verification.
#[derive(Clone, Debug)]
pub struct LocalObjectStore {
    root: PathBuf,
}

impl LocalObjectStore {
    /// Opens or initializes a directory-backed object store at `root`.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        sync_dir_best_effort(&root)?;
        Ok(Self { root })
    }

    /// Returns the filesystem root directory of this object store.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn resolve_key(&self, key: &str) -> Result<PathBuf> {
        validate_object_key(key)?;
        let mut path = self.root.clone();
        for seg in key.split('/') {
            path.push(seg);
        }
        Ok(path)
    }

    fn write_atomic(target: &Path, data: &[u8]) -> Result<()> {
        let parent = target.parent().ok_or_else(|| {
            EngineError::InvalidArgument(format!("object path has no parent: {}", target.display()))
        })?;
        fs::create_dir_all(parent)?;
        let file_name = target
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                EngineError::InvalidArgument(format!("invalid object filename: {}", target.display()))
            })?;
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}", Uuid::new_v4().simple()));
        {
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp_path)?;
            if let Err(err) = f.write_all(data).and_then(|()| f.sync_data()) {
                let _ = fs::remove_file(&tmp_path);
                return Err(err.into());
            }
        }
        if let Err(err) = fs::rename(&tmp_path, target) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }
        sync_dir_best_effort(parent)?;
        Ok(())
    }

    fn collect_keys_recursive(
        base: &Path,
        dir: &Path,
        prefix: &str,
        out: &mut Vec<String>,
    ) -> Result<()> {
        let entries = match fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for entry_res in entries {
            let entry = entry_res?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            // Skip internal atomic staging and CAS lock dotfiles.
            if name_str.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                Self::collect_keys_recursive(base, &path, prefix, out)?;
            } else if ft.is_file() {
                let rel = path.strip_prefix(base).map_err(|e| {
                    EngineError::ObjectStore(format!("strip_prefix failed: {e}"))
                })?;
                let mut parts = Vec::new();
                for c in rel.components() {
                    if let Some(s) = c.as_os_str().to_str() {
                        parts.push(s);
                    }
                }
                let key = parts.join("/");
                if key.starts_with(prefix) {
                    out.push(key);
                }
            }
        }
        Ok(())
    }
}

impl ObjectStore for LocalObjectStore {
    fn put_object(&self, key: &str, data: &[u8]) -> Result<()> {
        let target = self.resolve_key(key)?;
        Self::write_atomic(&target, data)
    }

    fn put_object_if_absent(&self, key: &str, data: &[u8]) -> Result<bool> {
        let target = self.resolve_key(key)?;
        if target.is_file() {
            return Ok(false);
        }
        let parent = target.parent().ok_or_else(|| {
            EngineError::InvalidArgument(format!("object path has no parent: {}", target.display()))
        })?;
        fs::create_dir_all(parent)?;
        let file_name = target
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                EngineError::InvalidArgument(format!("invalid object filename: {}", target.display()))
            })?;
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}", Uuid::new_v4().simple()));
        {
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp_path)?;
            if let Err(err) = f.write_all(data).and_then(|()| f.sync_data()) {
                let _ = fs::remove_file(&tmp_path);
                return Err(err.into());
            }
        }

        // Atomic link(2) fails with AlreadyExists without overwriting an existing object.
        match fs::hard_link(&tmp_path, &target) {
            Ok(()) => {
                let _ = fs::remove_file(&tmp_path);
                sync_dir_best_effort(parent)?;
                Ok(true)
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_file(&tmp_path);
                Ok(false)
            }
            Err(_) => {
                // Fallback for filesystems without hard_link support: coordinate via lockfile.
                let lock_path = parent.join(format!(".{file_name}.cas.lock"));
                let lock = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&lock_path)?;
                lock.lock_exclusive()?;
                if target.is_file() {
                    let _ = fs::remove_file(&tmp_path);
                    return Ok(false);
                }
                if let Err(err) = fs::rename(&tmp_path, &target) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(err.into());
                }
                sync_dir_best_effort(parent)?;
                Ok(true)
            }
        }
    }

    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let target = self.resolve_key(key)?;
        match fs::read(&target) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn get_object_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
        match self.get_object(key)? {
            Some(bytes) => {
                let etag = blake3_etag(&bytes);
                Ok(Some((bytes, etag)))
            }
            None => Ok(None),
        }
    }

    fn head_object(&self, key: &str) -> Result<bool> {
        let target = self.resolve_key(key)?;
        Ok(target.is_file())
    }

    fn list_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        validate_prefix(prefix)?;
        let mut keys = Vec::new();
        Self::collect_keys_recursive(&self.root, &self.root, prefix, &mut keys)?;
        keys.sort();
        Ok(keys)
    }

    fn delete_object(&self, key: &str) -> Result<()> {
        let target = self.resolve_key(key)?;
        match fs::remove_file(&target) {
            Ok(()) => {
                if let Some(parent) = target.parent() {
                    let _ = sync_dir_best_effort(parent);
                }
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn put_manifest_cas(
        &self,
        key: &str,
        expected_etag: Option<&str>,
        data: &[u8],
    ) -> Result<String> {
        let target = self.resolve_key(key)?;
        let parent = target.parent().ok_or_else(|| {
            EngineError::InvalidArgument(format!("object path has no parent: {}", target.display()))
        })?;
        fs::create_dir_all(parent)?;
        let file_name = target
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                EngineError::InvalidArgument(format!("invalid object filename: {}", target.display()))
            })?;
        let lock_path = parent.join(format!(".{file_name}.cas.lock"));
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        lock_file.lock_exclusive()?;

        let current_etag = match fs::read(&target) {
            Ok(bytes) => Some(blake3_etag(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };

        let expected_norm = expected_etag.map(normalize_etag);
        if current_etag != expected_norm {
            return Err(EngineError::Conflict(format!(
                "manifest CAS mismatch for '{key}': expected ETag {expected_norm:?}, actual {current_etag:?}"
            )));
        }

        Self::write_atomic(&target, data)?;
        Ok(blake3_etag(data))
    }
}

fn sync_dir_best_effort(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        if let Ok(f) = File::open(dir) {
            let _ = f.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

// ============================================================================
// 2. MemoryObjectStore — Thread-Safe In-Memory Store with Fault Injection
// ============================================================================

/// Operation counters recorded by [`MemoryObjectStore`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MemoryObjectStoreStats {
    pub puts: u64,
    pub put_if_absent_writes: u64,
    pub put_if_absent_skips: u64,
    pub gets: u64,
    pub heads: u64,
    pub lists: u64,
    pub deletes: u64,
    pub cas_puts: u64,
    pub cas_conflicts: u64,
    pub injected_faults: u64,
    pub bytes_uploaded: u64,
    pub bytes_downloaded: u64,
}

#[derive(Default)]
struct MemoryStoreInner {
    objects: BTreeMap<String, (Vec<u8>, String)>,
    fail_after_n_puts: Option<usize>,
    network_partition: bool,
    stats: MemoryObjectStoreStats,
}

impl MemoryStoreInner {
    fn check_partition(&mut self) -> Result<()> {
        if self.network_partition {
            self.stats.injected_faults += 1;
            return Err(EngineError::ObjectStore(
                "injected fault: simulated network partition".into(),
            ));
        }
        Ok(())
    }

    fn consume_put_budget(&mut self) -> Result<()> {
        self.check_partition()?;
        if let Some(remaining) = self.fail_after_n_puts.as_mut() {
            if *remaining == 0 {
                self.stats.injected_faults += 1;
                return Err(EngineError::ObjectStore(
                    "injected fault: fail_after_n_puts exhausted".into(),
                ));
            }
            *remaining -= 1;
        }
        Ok(())
    }
}

/// Thread-safe in-memory [`ObjectStore`] with deterministic fault injection
/// (`fail_after_n_puts` and network partition simulation) for crash/retry testing.
#[derive(Default)]
pub struct MemoryObjectStore {
    inner: Mutex<MemoryStoreInner>,
}

impl MemoryObjectStore {
    /// Creates an empty in-memory object store with no faults armed.
    pub fn new() -> Self {
        Self::default()
    }

    /// Arms or clears a deterministic put failure after `remaining` successful writes.
    ///
    /// - `Some(0)`: fail the very next write immediately.
    /// - `Some(n)`: allow `n` writes, then fail every subsequent write until cleared.
    /// - `None`: disable put failure injection.
    pub fn set_fail_after_n_puts(&self, remaining: Option<usize>) {
        self.inner.lock().fail_after_n_puts = remaining;
    }

    /// Enables or disables a full simulated network partition (all operations fail).
    pub fn set_network_partition(&self, partitioned: bool) {
        self.inner.lock().network_partition = partitioned;
    }

    /// Returns a snapshot of operation counters for assertions and telemetry.
    pub fn stats(&self) -> MemoryObjectStoreStats {
        self.inner.lock().stats
    }

    /// Returns the total number of objects currently stored in memory.
    pub fn object_count(&self) -> usize {
        self.inner.lock().objects.len()
    }
}

impl ObjectStore for MemoryObjectStore {
    fn put_object(&self, key: &str, data: &[u8]) -> Result<()> {
        validate_object_key(key)?;
        let mut inner = self.inner.lock();
        inner.consume_put_budget()?;
        let etag = blake3_etag(data);
        inner.objects.insert(key.to_string(), (data.to_vec(), etag));
        inner.stats.puts += 1;
        inner.stats.bytes_uploaded += data.len() as u64;
        Ok(())
    }

    fn put_object_if_absent(&self, key: &str, data: &[u8]) -> Result<bool> {
        validate_object_key(key)?;
        let mut inner = self.inner.lock();
        inner.check_partition()?;
        if inner.objects.contains_key(key) {
            inner.stats.put_if_absent_skips += 1;
            return Ok(false);
        }
        inner.consume_put_budget()?;
        let etag = blake3_etag(data);
        inner.objects.insert(key.to_string(), (data.to_vec(), etag));
        inner.stats.put_if_absent_writes += 1;
        inner.stats.bytes_uploaded += data.len() as u64;
        Ok(true)
    }

    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.get_object_with_etag(key)?.map(|(bytes, _)| bytes))
    }

    fn get_object_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
        validate_object_key(key)?;
        let mut inner = self.inner.lock();
        inner.check_partition()?;
        inner.stats.gets += 1;
        match inner.objects.get(key).cloned() {
            Some((bytes, etag)) => {
                inner.stats.bytes_downloaded += bytes.len() as u64;
                Ok(Some((bytes, etag)))
            }
            None => Ok(None),
        }
    }

    fn head_object(&self, key: &str) -> Result<bool> {
        validate_object_key(key)?;
        let mut inner = self.inner.lock();
        inner.check_partition()?;
        inner.stats.heads += 1;
        Ok(inner.objects.contains_key(key))
    }

    fn list_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        validate_prefix(prefix)?;
        let mut inner = self.inner.lock();
        inner.check_partition()?;
        inner.stats.lists += 1;
        Ok(inner
            .objects
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }

    fn delete_object(&self, key: &str) -> Result<()> {
        validate_object_key(key)?;
        let mut inner = self.inner.lock();
        inner.check_partition()?;
        inner.stats.deletes += 1;
        inner.objects.remove(key);
        Ok(())
    }

    fn put_manifest_cas(
        &self,
        key: &str,
        expected_etag: Option<&str>,
        data: &[u8],
    ) -> Result<String> {
        validate_object_key(key)?;
        let mut inner = self.inner.lock();
        inner.check_partition()?;
        let current_etag = inner.objects.get(key).map(|(_, etag)| etag.clone());
        let expected_norm = expected_etag.map(normalize_etag);
        if current_etag != expected_norm {
            inner.stats.cas_conflicts += 1;
            return Err(EngineError::Conflict(format!(
                "manifest CAS mismatch for '{key}': expected ETag {expected_norm:?}, actual {current_etag:?}"
            )));
        }
        inner.consume_put_budget()?;
        let new_etag = blake3_etag(data);
        inner
            .objects
            .insert(key.to_string(), (data.to_vec(), new_etag.clone()));
        inner.stats.cas_puts += 1;
        inner.stats.bytes_uploaded += data.len() as u64;
        Ok(new_etag)
    }
}

// ============================================================================
// 3. S3ObjectStore — Pure-Rust AWS Signature V4 over HTTP & HTTPS (`feature = "s3"`)
// ============================================================================

#[cfg(feature = "s3")]
mod s3_impl {
    use super::*;
    use bytes::Bytes;
    use chrono::Utc;
    use hmac::{Hmac, Mac};
    use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
    use http_body_util::{BodyExt, Full};
    use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
    use hyper_util::client::legacy::connect::HttpConnector;
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;
    use sha2::{Digest, Sha256};
    use url::Url;

    type HmacSha256 = Hmac<Sha256>;

    /// Configuration for [`S3ObjectStore`] supporting AWS S3, Cloudflare R2,
    /// MinIO, Aliyun OSS, and any S3-compatible object store.
    ///
    /// Secret material is zeroized on `Drop` and redacted in [`fmt::Debug`].
    #[derive(Clone)]
    pub struct S3Config {
        /// Base endpoint URL (e.g., `https://s3.us-east-1.amazonaws.com` or `http://127.0.0.1:9000`).
        pub endpoint: String,
        /// AWS/S3 region name (e.g., `us-east-1` or `auto` for R2).
        pub region: String,
        /// Target bucket name.
        pub bucket: String,
        /// Optional key prefix applied to all object keys (e.g., `prod/tenant-a`).
        pub prefix: String,
        /// Access Key ID.
        pub access_key_id: String,
        /// Secret Access Key (zeroized automatically on `Drop`).
        pub secret_access_key: String,
        /// Optional temporary STS session token (`x-amz-security-token`).
        pub session_token: Option<String>,
        /// Use path-style URLs (`/<bucket>/<key>`) instead of virtual-hosted style.
        pub force_path_style: bool,
    }

    impl Zeroize for S3Config {
        fn zeroize(&mut self) {
            self.secret_access_key.zeroize();
            if let Some(ref mut tok) = self.session_token {
                tok.zeroize();
            }
        }
    }

    impl Drop for S3Config {
        fn drop(&mut self) {
            self.zeroize();
        }
    }

    impl fmt::Debug for S3Config {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("S3Config")
                .field("endpoint", &self.endpoint)
                .field("region", &self.region)
                .field("bucket", &self.bucket)
                .field("prefix", &self.prefix)
                .field("access_key_id", &self.access_key_id)
                .field("secret_access_key", &"[REDACTED]")
                .field(
                    "session_token",
                    &self.session_token.as_ref().map(|_| "[REDACTED]"),
                )
                .field("force_path_style", &self.force_path_style)
                .finish()
        }
    }

    /// Output of [`sign_aws_sigv4`], exposed for both client signing and
    /// deterministic Signature V4 verification tests.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct SigV4SignedHeaders {
        pub authorization: String,
        pub amz_date: String,
        pub payload_sha256: String,
        pub signed_headers: String,
        pub canonical_request: String,
        pub string_to_sign: String,
        pub signature: String,
    }

    /// Computes lowercase hexadecimal SHA-256 of `data`.
    pub fn sha256_hex(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hex::encode(hasher.finalize())
    }

    /// AWS Signature V4 strict URI percent-encoding.
    ///
    /// Preserves only RFC 3986 unreserved characters (`A-Z`, `a-z`, `0-9`, `-`,
    /// `_`, `.`, `~`); optionally preserves `/` when `encode_slash == false`.
    pub fn aws_uri_encode(input: &str, encode_slash: bool) -> String {
        let mut out = String::with_capacity(input.len());
        for byte in input.as_bytes() {
            let is_unreserved = byte.is_ascii_alphanumeric()
                || matches!(*byte, b'-' | b'_' | b'.' | b'~')
                || (!encode_slash && *byte == b'/');
            if is_unreserved {
                out.push(*byte as char);
            } else {
                out.push_str(&format!("%{:02X}", byte));
            }
        }
        out
    }

    /// Computes exact **AWS Signature Version 4 (`AWS4-HMAC-SHA256`)** headers.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_aws_sigv4(
        method: &str,
        canonical_uri: &str,
        query_params: &[(String, String)],
        extra_headers: &[(String, String)],
        payload_sha256: &str,
        access_key_id: &str,
        secret_access_key: &str,
        region: &str,
        service: &str,
        amz_date: &str,
    ) -> SigV4SignedHeaders {
        let date_stamp = if amz_date.len() >= 8 {
            &amz_date[..8]
        } else {
            amz_date
        };

        // 1. Canonical query string (sorted by encoded key, then encoded value).
        let mut encoded_query: Vec<(String, String)> = query_params
            .iter()
            .map(|(k, v)| (aws_uri_encode(k, true), aws_uri_encode(v, true)))
            .collect();
        encoded_query.sort();
        let canonical_query = encoded_query
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");

        // 2. Canonical headers + signed headers list (lowercased, trimmed, sorted).
        let mut header_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (k, v) in extra_headers {
            let lk = k.trim().to_ascii_lowercase();
            let cleaned = collapse_header_whitespace(v);
            header_map.entry(lk).or_default().push(cleaned);
        }

        let mut canonical_headers = String::new();
        let mut signed_header_names = Vec::with_capacity(header_map.len());
        for (name, values) in &header_map {
            signed_header_names.push(name.as_str());
            canonical_headers.push_str(name);
            canonical_headers.push(':');
            canonical_headers.push_str(&values.join(","));
            canonical_headers.push('\n');
        }
        let signed_headers = signed_header_names.join(";");

        // 3. Canonical request.
        let canonical_request = format!(
            "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_sha256}"
        );
        let canonical_request_hash = sha256_hex(canonical_request.as_bytes());

        // 4. String to sign.
        let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}"
        );

        // 5. Signing key derivation (4 chained HMAC-SHA256 rounds).
        let k_secret = format!("AWS4{secret_access_key}");
        let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
        let k_region = hmac_sha256(&k_date, region.as_bytes());
        let k_service = hmac_sha256(&k_region, service.as_bytes());
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={access_key_id}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
        );

        SigV4SignedHeaders {
            authorization,
            amz_date: amz_date.to_string(),
            payload_sha256: payload_sha256.to_string(),
            signed_headers,
            canonical_request,
            string_to_sign,
            signature,
        }
    }

    fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
        let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
        mac.update(data);
        mac.finalize().into_bytes().into()
    }

    fn collapse_header_whitespace(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        let mut in_space = false;
        for ch in value.trim().chars() {
            if ch == ' ' || ch == '\t' {
                if !in_space {
                    out.push(' ');
                    in_space = true;
                }
            } else {
                out.push(ch);
                in_space = false;
            }
        }
        out
    }

    /// Pure-Rust HTTP/HTTPS S3-compatible [`ObjectStore`] using `hyper` +
    /// `hyper-rustls` (`ring` + `webpki-roots`) and AWS Signature Version 4.
    pub struct S3ObjectStore {
        config: S3Config,
        scheme: String,
        endpoint_host: String,
        endpoint_port: Option<u16>,
        normalized_prefix: String,
        client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
        runtime: Arc<tokio::runtime::Runtime>,
    }

    impl fmt::Debug for S3ObjectStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("S3ObjectStore")
                .field("config", &self.config)
                .field("scheme", &self.scheme)
                .field("endpoint_host", &self.endpoint_host)
                .field("endpoint_port", &self.endpoint_port)
                .finish()
        }
    }

    impl S3ObjectStore {
        /// Constructs a new [`S3ObjectStore`] validated against `config`.
        pub fn new(config: S3Config) -> Result<Self> {
            if config.bucket.is_empty() {
                return Err(EngineError::InvalidArgument(
                    "S3Config.bucket must not be empty".into(),
                ));
            }
            if config.region.is_empty() {
                return Err(EngineError::InvalidArgument(
                    "S3Config.region must not be empty".into(),
                ));
            }
            if config.access_key_id.is_empty() || config.secret_access_key.is_empty() {
                return Err(EngineError::InvalidArgument(
                    "S3Config credentials must not be empty".into(),
                ));
            }

            let parsed = Url::parse(&config.endpoint).map_err(|e| {
                EngineError::InvalidArgument(format!("invalid S3 endpoint URL: {e}"))
            })?;
            let scheme = parsed.scheme().to_ascii_lowercase();
            if scheme != "http" && scheme != "https" {
                return Err(EngineError::InvalidArgument(format!(
                    "unsupported S3 endpoint scheme '{scheme}' (expected http or https)"
                )));
            }
            let endpoint_host = parsed
                .host_str()
                .ok_or_else(|| {
                    EngineError::InvalidArgument("S3 endpoint URL missing host".into())
                })?
                .to_string();
            let endpoint_port = parsed.port();

            let normalized_prefix = config.prefix.trim_matches('/').to_string();
            if !normalized_prefix.is_empty() {
                validate_prefix(&normalized_prefix)?;
            }

            // Build self-contained TLS config with explicit `ring` provider + webpki roots.
            let mut root_store = rustls::RootCertStore::empty();
            root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let tls_config = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .map_err(|e| EngineError::ObjectStore(format!("TLS config failed: {e}")))?
            .with_root_certificates(root_store)
            .with_no_client_auth();

            let connector = HttpsConnectorBuilder::new()
                .with_tls_config(tls_config)
                .https_or_http()
                .enable_http1()
                .build();
            let client = Client::builder(TokioExecutor::new()).build(connector);

            let runtime = Arc::new(
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("tofu-s3-io")
                    .enable_io()
                    .enable_time()
                    .build()
                    .map_err(|e| {
                        EngineError::ObjectStore(format!("failed to create S3 I/O runtime: {e}"))
                    })?,
            );

            Ok(Self {
                config,
                scheme,
                endpoint_host,
                endpoint_port,
                normalized_prefix,
                client,
                runtime,
            })
        }

        fn full_key(&self, key: &str) -> String {
            if self.normalized_prefix.is_empty() {
                key.to_string()
            } else {
                format!("{}/{key}", self.normalized_prefix)
            }
        }

        fn full_prefix(&self, prefix: &str) -> String {
            match (self.normalized_prefix.is_empty(), prefix.is_empty()) {
                (true, _) => prefix.to_string(),
                (false, true) => format!("{}/", self.normalized_prefix),
                (false, false) => format!("{}/{prefix}", self.normalized_prefix),
            }
        }

        fn strip_configured_prefix(&self, remote_key: &str) -> Option<String> {
            if self.normalized_prefix.is_empty() {
                return Some(remote_key.to_string());
            }
            let pfx = format!("{}/", self.normalized_prefix);
            remote_key.strip_prefix(&pfx).map(ToString::to_string)
        }

        fn build_target(&self, object_key: Option<&str>) -> (String, String) {
            let port_suffix = match (self.scheme.as_str(), self.endpoint_port) {
                ("http", Some(80)) | ("https", Some(443)) | (_, None) => String::new(),
                (_, Some(p)) => format!(":{p}"),
            };
            if self.config.force_path_style {
                let host = format!("{}{}", self.endpoint_host, port_suffix);
                let bucket_enc = aws_uri_encode(&self.config.bucket, true);
                let path = match object_key {
                    Some(k) => format!("/{bucket_enc}/{}", aws_uri_encode(k, false)),
                    None => format!("/{bucket_enc}"),
                };
                (host, path)
            } else {
                let host = format!("{}.{}{}", self.config.bucket, self.endpoint_host, port_suffix);
                let path = match object_key {
                    Some(k) => format!("/{}", aws_uri_encode(k, false)),
                    None => "/".to_string(),
                };
                (host, path)
            }
        }

        fn execute_request(
            &self,
            method: Method,
            object_key: Option<&str>,
            query_params: Vec<(String, String)>,
            conditional_headers: Vec<(String, String)>,
            body: Vec<u8>,
        ) -> Result<(StatusCode, HeaderMap, Vec<u8>)> {
            let (host_header, canonical_uri) = self.build_target(object_key);
            let now = Utc::now();
            let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
            let payload_sha256 = sha256_hex(&body);

            let mut headers_to_sign = vec![
                ("host".to_string(), host_header.clone()),
                ("x-amz-content-sha256".to_string(), payload_sha256.clone()),
                ("x-amz-date".to_string(), amz_date.clone()),
            ];
            if let Some(ref token) = self.config.session_token {
                headers_to_sign.push(("x-amz-security-token".to_string(), token.clone()));
            }
            for (k, v) in &conditional_headers {
                headers_to_sign.push((k.to_ascii_lowercase(), v.clone()));
            }

            let signed = sign_aws_sigv4(
                method.as_str(),
                &canonical_uri,
                &query_params,
                &headers_to_sign,
                &payload_sha256,
                &self.config.access_key_id,
                &self.config.secret_access_key,
                &self.config.region,
                "s3",
                &amz_date,
            );

            let mut encoded_query: Vec<(String, String)> = query_params
                .iter()
                .map(|(k, v)| (aws_uri_encode(k, true), aws_uri_encode(v, true)))
                .collect();
            encoded_query.sort();
            let query_str = encoded_query
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");

            let full_uri = if query_str.is_empty() {
                format!("{}://{}{}", self.scheme, host_header, canonical_uri)
            } else {
                format!(
                    "{}://{}{}?{}",
                    self.scheme, host_header, canonical_uri, query_str
                )
            };

            let mut req_builder = Request::builder().method(method).uri(&full_uri);
            req_builder = req_builder
                .header("host", &host_header)
                .header("x-amz-date", &signed.amz_date)
                .header("x-amz-content-sha256", &signed.payload_sha256)
                .header("authorization", &signed.authorization);
            if let Some(ref token) = self.config.session_token {
                req_builder = req_builder.header("x-amz-security-token", token);
            }
            for (k, v) in &conditional_headers {
                let hname = HeaderName::from_bytes(k.as_bytes()).map_err(|e| {
                    EngineError::InvalidArgument(format!("invalid HTTP header name '{k}': {e}"))
                })?;
                let hval = HeaderValue::from_str(v).map_err(|e| {
                    EngineError::InvalidArgument(format!("invalid HTTP header value '{v}': {e}"))
                })?;
                req_builder = req_builder.header(hname, hval);
            }

            let req = req_builder
                .body(Full::new(Bytes::from(body)))
                .map_err(|e| EngineError::ObjectStore(format!("build S3 request failed: {e}")))?;

            let client = self.client.clone();
            let fut = async move {
                let resp = client
                    .request(req)
                    .await
                    .map_err(|e| EngineError::ObjectStore(format!("S3 HTTP request failed: {e}")))?;
                let status = resp.status();
                let resp_headers = resp.headers().clone();
                let body_bytes = resp
                    .into_body()
                    .collect()
                    .await
                    .map_err(|e| EngineError::ObjectStore(format!("S3 read body failed: {e}")))?
                    .to_bytes()
                    .to_vec();
                Ok::<(StatusCode, HeaderMap, Vec<u8>), EngineError>((
                    status,
                    resp_headers,
                    body_bytes,
                ))
            };

            // Safely execute whether called from a sync OS thread OR inside an active Tokio runtime!
            if tokio::runtime::Handle::try_current().is_ok() {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                self.runtime.spawn(async move {
                    let _ = tx.send(fut.await);
                });
                rx.recv().map_err(|_| {
                    EngineError::ObjectStore("S3 I/O worker channel closed unexpectedly".into())
                })?
            } else {
                self.runtime.block_on(fut)
            }
        }
    }

    impl ObjectStore for S3ObjectStore {
        fn put_object(&self, key: &str, data: &[u8]) -> Result<()> {
            validate_object_key(key)?;
            let fk = self.full_key(key);
            let (status, _, body) = self.execute_request(
                Method::PUT,
                Some(&fk),
                Vec::new(),
                Vec::new(),
                data.to_vec(),
            )?;
            if status.is_success() {
                Ok(())
            } else {
                Err(EngineError::ObjectStore(format!(
                    "S3 PUT '{key}' failed with HTTP {}: {}",
                    status.as_u16(),
                    String::from_utf8_lossy(&body)
                )))
            }
        }

        fn put_object_if_absent(&self, key: &str, data: &[u8]) -> Result<bool> {
            validate_object_key(key)?;
            let fk = self.full_key(key);
            let (status, _, body) = self.execute_request(
                Method::PUT,
                Some(&fk),
                Vec::new(),
                vec![("if-none-match".to_string(), "*".to_string())],
                data.to_vec(),
            )?;
            if status.is_success() {
                Ok(true)
            } else if status == StatusCode::PRECONDITION_FAILED || status == StatusCode::CONFLICT {
                Ok(false)
            } else {
                Err(EngineError::ObjectStore(format!(
                    "S3 conditional PUT '{key}' failed with HTTP {}: {}",
                    status.as_u16(),
                    String::from_utf8_lossy(&body)
                )))
            }
        }

        fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>> {
            Ok(self.get_object_with_etag(key)?.map(|(b, _)| b))
        }

        fn get_object_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
            validate_object_key(key)?;
            let fk = self.full_key(key);
            let (status, headers, body) = self.execute_request(
                Method::GET,
                Some(&fk),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )?;
            if status == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() {
                return Err(EngineError::ObjectStore(format!(
                    "S3 GET '{key}' failed with HTTP {}: {}",
                    status.as_u16(),
                    String::from_utf8_lossy(&body)
                )));
            }
            let etag = headers
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(normalize_etag)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| blake3_etag(&body));
            Ok(Some((body, etag)))
        }

        fn head_object(&self, key: &str) -> Result<bool> {
            validate_object_key(key)?;
            let fk = self.full_key(key);
            let (status, _, _) = self.execute_request(
                Method::HEAD,
                Some(&fk),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )?;
            if status.is_success() {
                Ok(true)
            } else if status == StatusCode::NOT_FOUND {
                Ok(false)
            } else {
                Err(EngineError::ObjectStore(format!(
                    "S3 HEAD '{key}' failed with HTTP {}",
                    status.as_u16()
                )))
            }
        }

        fn list_prefix(&self, prefix: &str) -> Result<Vec<String>> {
            validate_prefix(prefix)?;
            let full_pfx = self.full_prefix(prefix);
            let mut results = Vec::new();
            let mut continuation_token: Option<String> = None;

            loop {
                let mut query = vec![("list-type".to_string(), "2".to_string())];
                if !full_pfx.is_empty() {
                    query.push(("prefix".to_string(), full_pfx.clone()));
                }
                if let Some(ref tok) = continuation_token {
                    query.push(("continuation-token".to_string(), tok.clone()));
                }

                let (status, _, body) =
                    self.execute_request(Method::GET, None, query, Vec::new(), Vec::new())?;
                if !status.is_success() {
                    return Err(EngineError::ObjectStore(format!(
                        "S3 ListObjectsV2 prefix='{prefix}' failed with HTTP {}: {}",
                        status.as_u16(),
                        String::from_utf8_lossy(&body)
                    )));
                }
                let xml = String::from_utf8(body).map_err(|e| {
                    EngineError::ObjectStore(format!("S3 ListObjectsV2 invalid UTF-8 XML: {e}"))
                })?;
                let parsed = parse_list_objects_v2_xml(&xml);
                for raw_key in parsed.keys {
                    if let Some(rel) = self.strip_configured_prefix(&raw_key) {
                        if rel.starts_with(prefix) {
                            results.push(rel);
                        }
                    }
                }
                if parsed.is_truncated {
                    match parsed.next_continuation_token {
                        Some(next_tok) if !next_tok.is_empty() => {
                            continuation_token = Some(next_tok);
                        }
                        _ => break,
                    }
                } else {
                    break;
                }
            }

            results.sort();
            results.dedup();
            Ok(results)
        }

        fn delete_object(&self, key: &str) -> Result<()> {
            validate_object_key(key)?;
            let fk = self.full_key(key);
            let (status, _, body) = self.execute_request(
                Method::DELETE,
                Some(&fk),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )?;
            if status.is_success() || status == StatusCode::NOT_FOUND {
                Ok(())
            } else {
                Err(EngineError::ObjectStore(format!(
                    "S3 DELETE '{key}' failed with HTTP {}: {}",
                    status.as_u16(),
                    String::from_utf8_lossy(&body)
                )))
            }
        }

        fn put_manifest_cas(
            &self,
            key: &str,
            expected_etag: Option<&str>,
            data: &[u8],
        ) -> Result<String> {
            validate_object_key(key)?;
            let fk = self.full_key(key);
            let cond = match expected_etag {
                None => vec![("if-none-match".to_string(), "*".to_string())],
                Some(etag) => {
                    let norm = normalize_etag(etag);
                    vec![("if-match".to_string(), format!("\"{norm}\""))]
                }
            };
            let (status, headers, body) =
                self.execute_request(Method::PUT, Some(&fk), Vec::new(), cond, data.to_vec())?;
            if status.is_success() {
                let new_etag = headers
                    .get("etag")
                    .and_then(|v| v.to_str().ok())
                    .map(normalize_etag)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| blake3_etag(data));
                Ok(new_etag)
            } else if status == StatusCode::PRECONDITION_FAILED || status == StatusCode::CONFLICT {
                Err(EngineError::Conflict(format!(
                    "S3 manifest CAS conflict on '{key}' (HTTP {}): {}",
                    status.as_u16(),
                    String::from_utf8_lossy(&body)
                )))
            } else {
                Err(EngineError::ObjectStore(format!(
                    "S3 manifest CAS PUT '{key}' failed with HTTP {}: {}",
                    status.as_u16(),
                    String::from_utf8_lossy(&body)
                )))
            }
        }
    }

    #[derive(Debug, Default, Eq, PartialEq)]
    pub(crate) struct ListObjectsV2Page {
        pub keys: Vec<String>,
        pub is_truncated: bool,
        pub next_continuation_token: Option<String>,
    }

    /// Minimal, zero-panic, zero-dependency XML extractor for S3 `ListObjectsV2` responses.
    pub(crate) fn parse_list_objects_v2_xml(xml: &str) -> ListObjectsV2Page {
        let mut page = ListObjectsV2Page::default();

        // Extract every `<Contents>...</Contents>` block's `<Key>...</Key>`.
        let mut cursor = xml;
        while let Some(c_start) = cursor.find("<Contents>") {
            let after_start = &cursor[c_start + "<Contents>".len()..];
            let Some(c_end) = after_start.find("</Contents>") else {
                break;
            };
            let block = &after_start[..c_end];
            if let Some(raw_key) = extract_xml_tag(block, "Key") {
                page.keys.push(unescape_xml(&raw_key));
            }
            cursor = &after_start[c_end + "</Contents>".len()..];
        }

        if let Some(trunc) = extract_xml_tag(xml, "IsTruncated") {
            page.is_truncated = trunc.trim().eq_ignore_ascii_case("true");
        }
        if let Some(tok) = extract_xml_tag(xml, "NextContinuationToken") {
            let unescaped = unescape_xml(&tok);
            if !unescaped.is_empty() {
                page.next_continuation_token = Some(unescaped);
            }
        }
        page
    }

    fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let start = xml.find(&open)? + open.len();
        let rest = &xml[start..];
        let end = rest.find(&close)?;
        Some(rest[..end].to_string())
    }

    fn unescape_xml(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut rest = input;
        while let Some(amp) = rest.find('&') {
            out.push_str(&rest[..amp]);
            let after = &rest[amp + 1..];
            let Some(semi) = after.find(';') else {
                out.push('&');
                rest = after;
                continue;
            };
            let entity = &after[..semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    if let Ok(cp) = u32::from_str_radix(&entity[2..], 16) {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push(ch);
                        }
                    }
                }
                _ if entity.starts_with('#') => {
                    if let Ok(cp) = entity[1..].parse::<u32>() {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push(ch);
                        }
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        }
        out.push_str(rest);
        out
    }
}

#[cfg(feature = "s3")]
pub use s3_impl::{
    aws_uri_encode, sha256_hex, sign_aws_sigv4, S3Config, S3ObjectStore, SigV4SignedHeaders,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_object_store_atomic_put_idempotency_prefix_and_cas() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalObjectStore::open(dir.path()).unwrap();

        assert!(!store.head_object("blocks/ab/deadbeef.blk").unwrap());
        assert_eq!(store.get_object("blocks/ab/deadbeef.blk").unwrap(), None);

        assert!(store
            .put_object_if_absent("blocks/ab/deadbeef.blk", b"block-v1")
            .unwrap());
        // Second put_if_absent MUST skip without overwriting.
        assert!(!store
            .put_object_if_absent("blocks/ab/deadbeef.blk", b"overwrite-attempt")
            .unwrap());
        assert_eq!(
            store.get_object("blocks/ab/deadbeef.blk").unwrap(),
            Some(b"block-v1".to_vec())
        );

        // Manifest CAS creation & drift rejection.
        let e1 = store
            .put_manifest_cas("manifests/latest.json", None, b"{\"gen\":1}")
            .unwrap();
        // Trying None again fails with Conflict!
        assert!(matches!(
            store.put_manifest_cas("manifests/latest.json", None, b"{\"gen\":1b}"),
            Err(EngineError::Conflict(_))
        ));
        // Wrong ETag fails with Conflict!
        assert!(matches!(
            store.put_manifest_cas("manifests/latest.json", Some("wrong-etag"), b"{\"gen\":2}"),
            Err(EngineError::Conflict(_))
        ));
        // Correct ETag succeeds!
        let e2 = store
            .put_manifest_cas("manifests/latest.json", Some(&e1), b"{\"gen\":2}")
            .unwrap();
        assert_ne!(e1, e2);

        let all = store.list_prefix("").unwrap();
        assert_eq!(
            all,
            vec![
                "blocks/ab/deadbeef.blk".to_string(),
                "manifests/latest.json".to_string()
            ]
        );
        assert_eq!(
            store.list_prefix("blocks/").unwrap(),
            vec!["blocks/ab/deadbeef.blk".to_string()]
        );

        // Path traversal keys are rejected cleanly without panic.
        assert!(matches!(
            store.put_object("../escape.txt", b"no"),
            Err(EngineError::InvalidArgument(_))
        ));
    }

    #[test]
    fn memory_object_store_fault_injection_and_cas() {
        let store = MemoryObjectStore::new();
        store.set_fail_after_n_puts(Some(2));
        assert!(store.put_object_if_absent("blocks/00/a.blk", b"1").unwrap());
        assert!(store.put_object_if_absent("blocks/00/b.blk", b"2").unwrap());
        // Third put fails deterministically!
        assert!(matches!(
            store.put_object_if_absent("blocks/00/c.blk", b"3"),
            Err(EngineError::ObjectStore(_))
        ));
        // Existing keys still deduplicate cleanly on retry after clearing fault.
        store.set_fail_after_n_puts(None);
        assert!(!store.put_object_if_absent("blocks/00/a.blk", b"1").unwrap());
        assert!(store.put_object_if_absent("blocks/00/c.blk", b"3").unwrap());

        // Network partition fails reads & writes cleanly.
        store.set_network_partition(true);
        assert!(matches!(
            store.get_object("blocks/00/a.blk"),
            Err(EngineError::ObjectStore(_))
        ));
        store.set_network_partition(false);
        assert_eq!(
            store.get_object("blocks/00/a.blk").unwrap(),
            Some(b"1".to_vec())
        );
    }

    #[cfg(feature = "s3")]
    #[test]
    fn aws_sigv4_matches_official_specification_vector() {
        // Official AWS S3 Signature Version 4 test vector (GET Object example from AWS docs):
        // GET /test.txt HTTP/1.1
        // Host: examplebucket.s3.amazonaws.com
        // Date: Fri, 24 May 2013 00:00:00 GMT (x-amz-date: 20130524T000000Z)
        // Range: bytes=0-9
        // x-amz-content-sha256: e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
        let empty_sha = sha256_hex(b"");
        assert_eq!(
            empty_sha,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let signed = sign_aws_sigv4(
            "GET",
            "/test.txt",
            &[],
            &[
                ("host".into(), "examplebucket.s3.amazonaws.com".into()),
                ("range".into(), "bytes=0-9".into()),
                ("x-amz-content-sha256".into(), empty_sha.clone()),
                ("x-amz-date".into(), "20130524T000000Z".into()),
            ],
            &empty_sha,
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "us-east-1",
            "s3",
            "20130524T000000Z",
        );
        assert_eq!(
            signed.signature,
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[cfg(feature = "s3")]
    #[test]
    fn s3_list_objects_v2_xml_parser_unescapes_and_paginates() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>my-bucket</Name>
  <IsTruncated>true</IsTruncated>
  <NextContinuationToken>tok&amp;123</NextContinuationToken>
  <Contents><Key>pfx/blocks/00/abc.blk</Key><Size>42</Size></Contents>
  <Contents><Key>pfx/manifests/latest.json</Key><Size>100</Size></Contents>
</ListBucketResult>"#;
        let parsed = s3_impl::parse_list_objects_v2_xml(xml);
        assert_eq!(
            parsed.keys,
            vec![
                "pfx/blocks/00/abc.blk".to_string(),
                "pfx/manifests/latest.json".to_string()
            ]
        );
        assert!(parsed.is_truncated);
        assert_eq!(parsed.next_continuation_token.as_deref(), Some("tok&123"));
    }
}
